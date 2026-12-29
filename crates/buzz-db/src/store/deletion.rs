//! Durable whole-community deletion lifecycle and PostgreSQL adapter.
//!
//! This module owns request inventory, approval, claims, fencing, checkpoints,
//! retries, tombstoning, and logical verification. CLI claim-loop policy and
//! external storage adapters live above it; they never implement state changes.

mod media_uploads;
pub use media_uploads::MediaUploadActivity;
mod search_index;
pub use search_index::SEARCH_INDEX_RESWEEP_UNIT;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::Db;

mod lookup;

/// Default PostgreSQL lease duration for one claimed deletion request.
pub const DEFAULT_LEASE_DURATION: Duration = Duration::from_secs(60);
/// Durable name of the schema manifest's PostgreSQL component.
pub const POSTGRES_STORE_NAME: &str = "postgres";
/// Durable name of the object-store manifest component.
pub const OBJECT_STORE_NAME: &str = "object_store";
/// Durable name of the Redis/cache manifest component.
pub const REDIS_STORE_NAME: &str = "redis";
/// Owner acknowledgement contract accepted by the first self-serve deletion API.
pub const OWNER_DELETION_ACKNOWLEDGEMENT_VERSION: i32 = 1;

/// Deployment-global advisory-lock key serializing schema migration with
/// destructive deletion.
///
/// [`crate::migration::run_migrations`] holds the exclusive session lock for
/// its entire run; destructive catalog validation, each purge batch, the
/// tombstone, and final logical verification hold the shared
/// transaction-scoped counterpart and revalidate the catalog under it. Exact
/// catalog equality is therefore stable for each destructive transaction, not
/// just the instant it is checked, and a migration between purge batches is
/// caught before the tombstone. The value is arbitrary (ASCII `buzzdel1`) but
/// permanently stable: changing it silently drops the exclusion contract
/// against replicas still holding the old key during a rolling deploy.
pub const SCHEMA_DESTRUCTION_LOCK_KEY: i64 = 0x62757a7a64656c31;

/// Name of one community's deletion advisory lock; lock it with
/// `hashtextextended($1, 0)`.
///
/// Deletion takes the lock exclusively and community writers take it shared.
/// The bytes are permanent: operator repair scripts build the same key
/// (`docs/database.md`), and a replica holding an older key during a rolling
/// deploy would stop excluding deletion.
pub fn community_deletion_lock_key(community: CommunityId) -> String {
    format!("buzz-community-deletion:{}", community.as_uuid())
}

/// Control-plane tables that survive the community data purge.
pub const CONTROL_PLANE_TABLES: &[&str] = &[
    "community_deletion_approvals",
    "community_deletion_checkpoints",
    "community_deletion_executor_heartbeats",
    "community_deletion_requests",
    "community_serving_write_leases",
];

/// Operator-global staff enforcement tables that still hold one community's
/// rows, keyed by `report_community_id` instead of `community_id`.
///
/// Each entry is `(table, predicate)`; the predicate binds the community as
/// `$1`. Rows go child before parent: outbox rows before their actions, and
/// both before `moderation_reports`.
pub const RELAY_ADMIN_TABLES: &[(&str, &str)] = &[
    (
        "relay_admin_outbox",
        "action_id IN (SELECT id FROM relay_admin_actions WHERE report_community_id = $1)",
    ),
    ("relay_admin_actions", "report_community_id = $1"),
];

/// Most rows one PostgreSQL purge transaction deletes or updates.
///
/// Bounds each purge transaction's runtime, lock hold, and WAL burst, so the
/// purge runs under the writer statement timeout and a migration waits for at
/// most one batch.
pub const PURGE_BATCH_ROWS: i64 = 5_000;

/// Expected community-scoped tables purged by V1.
///
/// Deletion requires every table here to exist. It skips a live table with a
/// `community_id` column that no list names: schema ships before the code
/// that writes it, and migrations may not write rows or add triggers
/// (docs/database.md Rules 1 and 3, both linted), so that table has no rows
/// yet. The exact check,
/// [`DeletionStore::validate_catalog`], runs in CI against the fully migrated
/// schema, so a migration that adds a tenant table must add it here and to
/// [`PURGE_SCOPED_TABLES`], or to [`EXCLUDED_SCOPED_TABLES`], in the same PR.
/// [`PENDING_SCOPED_TABLES`] are accepted present or absent and are not listed
/// here.
pub const EXPECTED_SCOPED_TABLES: &[&str] = &[
    "nip_fi_profile_heads",
    "agent_grant_admissions",
    "api_tokens",
    "archived_identities",
    "artifact_heads",
    "artifact_revisions",
    "audit_log",
    "channel_heads",
    "channel_import_event_map",
    "channel_import_jobs",
    "channel_members",
    "channels",
    "community_bans",
    "community_nip_fi_issuers",
    "event_mentions",
    "user_mentions",
    "events",
    "git_grants",
    "git_repo_names",
    "join_policy_acceptances",
    "media_uploaders",
    "media_publications",
    "moderation_actions",
    "moderation_reports",
    "outbox",
    "parameterized_event_watermarks",
    "personal_read_accounts",
    "personal_read_frontiers",
    "pubkey_allowlist",
    "push_leases",
    "push_match_queue",
    "push_wake_outbox",
    "reactions",
    "relay_invites",
    "relay_members",
    "scheduled_sends",
    "nip_fi_virtual_replays",
    "nip_fi_virtual_grants",
    "scheduled_workflow_fires",
    "search_backfill",
    "search_outbox",
    "thread_heads",
    "thread_metadata",
    "users",
    "workflow_approvals",
    "workflow_runs",
    "workflows",
];

/// Tenant tables that migration 20261209173346 dropped, kept only for frozen approvals.
///
/// No database has these tables at this version: deployments apply migrations
/// before code, and auto-migration runs before the relay serves. A live table
/// with one of these names is an unlisted tenant table: the exact
/// [`DeletionStore::validate_catalog`] check reports it, and deletion skips it
/// like any other unlisted table. The one use is `validate_approved_schema` in
/// `buzz-deletion`: a deletion request approved before migration 20261209173346 froze an
/// inventory that lists these tables, and its executor must still accept that
/// they are gone. Remove this list once no approval from before migration 20261209173346
/// can remain.
pub const DROPPED_SCOPED_TABLES: &[&str] = &["delivery_log", "subscriptions"];

/// Tenant tables that a later release's expand migration adds.
///
/// The catalog accepts each one present or absent; when present, the purge
/// deletes its rows and verification proves it empty. Listing a table here is
/// optional: deletion skips a table no list names, so nothing has to ship
/// before a migration adds one. List a table here in a release deployed
/// before its migration when that release must also delete the table's rows,
/// for example as a rollback target after a newer release has written them.
/// The release that ships the table moves it to [`EXPECTED_SCOPED_TABLES`]
/// and [`PURGE_SCOPED_TABLES`]. These tables have no foreign keys, so purge
/// order does not matter.
pub const PENDING_SCOPED_TABLES: &[&str] = &[
    "identity_retirement_actions",
    "identity_retirement_holds",
    "identity_retirement_workflows",
    "thread_agent_reply_counts",
];

/// Control-plane tables with community provenance that the tenant purge does
/// not own. Keep this list separate from the expected tenant table manifest so
/// catalog validation still detects newly introduced tenant tables.
const EXCLUDED_SCOPED_TABLES: &[&str] = &[
    "community_deletion_requests",
    "community_deletion_approvals",
    "community_serving_write_leases",
    "product_feedback",
    // Retired: no release writes it and the purge no longer touches it. It is
    // dropped by a later contract migration, so a database may still have it
    // (hidden from the catalog here) or not. Remove this entry with that drop.
    "rate_limit_violations",
    "operator_listener_outbox",
];

/// Operator-global tables that the purge keeps, each with the column that
/// names the source community and the `SET` clause that clears it. The clause
/// is a literal so the event-floor source scan
/// (`tests/observability_source.rs`) can read the column it assigns.
const PROVENANCE_TABLES: [(&str, &str, &str); 1] = [(
    "product_feedback",
    "community_id",
    "SET community_id = NULL",
)];

/// Tables the PostgreSQL purge deletes from, child before parent. No foreign
/// key needs the order, but the list must stay complete
/// ([`EXPECTED_SCOPED_TABLES`] gates it).
pub const PURGE_SCOPED_TABLES: &[&str] = &[
    "nip_fi_profile_heads",
    "agent_grant_admissions",
    "personal_read_frontiers",
    "personal_read_accounts",
    "workflow_approvals",
    "scheduled_workflow_fires",
    "workflow_runs",
    "push_wake_outbox",
    "outbox",
    "search_backfill",
    "search_outbox",
    "join_policy_acceptances",
    "scheduled_sends",
    "nip_fi_virtual_replays",
    "nip_fi_virtual_grants",
    "media_uploaders",
    "media_publications",
    "channel_heads",
    "channel_import_event_map",
    "channel_import_jobs",
    "thread_heads",
    "moderation_reports",
    "api_tokens",
    "channel_members",
    "thread_metadata",
    "moderation_actions",
    "workflows",
    "user_mentions",
    "event_mentions",
    "reactions",
    "push_match_queue",
    "push_leases",
    "relay_invites",
    "artifact_heads",
    "artifact_revisions",
    "events",
    "parameterized_event_watermarks",
    "git_grants",
    "git_repo_names",
    "archived_identities",
    "audit_log",
    "community_bans",
    "community_nip_fi_issuers",
    "pubkey_allowlist",
    "relay_members",
    "users",
    "channels",
];

/// Fixed lifecycle order. There are no backwards or skipping transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionStage {
    /// Request exists but has not frozen its inventory.
    Submitted,
    /// PostgreSQL and storage inventory has been frozen.
    Inventoried,
    /// An operator explicitly approved the frozen inventory digest.
    Approved,
    /// Universal serving-path write fence is active.
    Fenced,
    /// In-flight serving writes have drained behind the durable fence.
    Drained,
    /// Tenant-owned S3/media and Git pointer bindings were removed.
    BindingsRemoved,
    /// Tenant-scoped PostgreSQL rows were purged.
    PostgresPurged,
    /// Redis/community process-cache namespace was purged.
    CachePurged,
    /// Cross-store logical absence was verified.
    LogicallyVerified,
    /// Logical deletion complete; shared CAS physical expiry is deferred.
    RetentionPending,
    /// Operator cancelled before irreversible object deletion began.
    Aborted,
}

impl DeletionStage {
    /// Next legal stage, if this is not terminal.
    pub const fn next(self) -> Option<Self> {
        match self {
            Self::Submitted => Some(Self::Inventoried),
            Self::Inventoried => Some(Self::Approved),
            Self::Approved => Some(Self::Fenced),
            Self::Fenced => Some(Self::Drained),
            Self::Drained => Some(Self::BindingsRemoved),
            Self::BindingsRemoved => Some(Self::PostgresPurged),
            Self::PostgresPurged => Some(Self::CachePurged),
            Self::CachePurged => Some(Self::LogicallyVerified),
            Self::LogicallyVerified => Some(Self::RetentionPending),
            Self::RetentionPending | Self::Aborted => None,
        }
    }

    /// Whether execution may claim this stage.
    pub const fn runnable(self) -> bool {
        matches!(
            self,
            Self::Approved
                | Self::Fenced
                | Self::Drained
                | Self::BindingsRemoved
                | Self::PostgresPurged
                | Self::CachePurged
                | Self::LogicallyVerified
        )
    }
}

impl fmt::Display for DeletionStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Submitted => "submitted",
            Self::Inventoried => "inventoried",
            Self::Approved => "approved",
            Self::Fenced => "fenced",
            Self::Drained => "drained",
            Self::BindingsRemoved => "bindings_removed",
            Self::PostgresPurged => "postgres_purged",
            Self::CachePurged => "cache_purged",
            Self::LogicallyVerified => "logically_verified",
            Self::RetentionPending => "retention_pending",
            Self::Aborted => "aborted",
        };
        f.write_str(value)
    }
}

impl FromStr for DeletionStage {
    type Err = DbError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "submitted" => Ok(Self::Submitted),
            "inventoried" => Ok(Self::Inventoried),
            "approved" => Ok(Self::Approved),
            "fenced" => Ok(Self::Fenced),
            "drained" => Ok(Self::Drained),
            "bindings_removed" => Ok(Self::BindingsRemoved),
            "postgres_purged" => Ok(Self::PostgresPurged),
            "cache_purged" => Ok(Self::CachePurged),
            "logically_verified" => Ok(Self::LogicallyVerified),
            "retention_pending" => Ok(Self::RetentionPending),
            "aborted" => Ok(Self::Aborted),
            other => Err(DbError::DeletionSafety(format!(
                "unknown community deletion stage: {other}"
            ))),
        }
    }
}

/// Durable community deletion request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeletionRequest {
    /// Request identifier.
    pub id: Uuid,
    /// Target community.
    #[serde(serialize_with = "serialize_community_id")]
    pub community_id: CommunityId,
    /// Permanently reserved canonical host.
    pub community_host: String,
    /// Current lifecycle stage.
    pub stage: DeletionStage,
    /// Stage at which the current consecutive retry streak started.
    pub retry_stage: Option<DeletionStage>,
    /// Legacy display identity that submitted the request.
    pub requested_by: String,
    /// Whether the request originated from an operator or operator-attested owner intent.
    pub request_origin: DeletionRequestOrigin,
    /// Current owner identity asserted by the mediating operator at admission.
    pub owner_pubkey: Option<String>,
    /// Deployment operator that attested to the owner intent.
    pub mediating_operator_pubkey: Option<String>,
    /// Owner-facing destructive-action acknowledgement contract version.
    pub acknowledgement_version: Option<i32>,
    /// Optional request reason.
    pub reason: Option<String>,
    /// Frozen catalog manifest.
    pub schema_manifest: Option<serde_json::Value>,
    /// Frozen community-prefix storage manifest observed at submission.
    pub storage_manifest: Option<serde_json::Value>,
    /// Destructive storage manifest frozen after the durable fence.
    pub destructive_storage_manifest: Option<serde_json::Value>,
    /// Frozen inventory aggregate.
    pub inventory_manifest: Option<serde_json::Value>,
    /// Hex SHA-256 of the frozen inventory.
    pub inventory_digest: Option<String>,
    /// Durable community fence generation.
    pub fence_generation: Option<i64>,
    /// Current claim owner.
    pub lease_owner: Option<String>,
    /// Monotonic claim generation.
    pub lease_generation: i64,
    /// Claim expiry.
    pub lease_until: Option<DateTime<Utc>>,
    /// Number of claims.
    pub attempts: i32,
    /// Number of consecutive failed execution attempts at `retry_stage`.
    pub retry_count: i32,
    /// Last bounded error.
    pub last_error: Option<String>,
    /// Earliest time a transient failure may be claimed again.
    pub next_attempt_at: DateTime<Utc>,
    /// Permanent fail-closed block reason.
    pub blocked_reason: Option<String>,
    /// Submission time.
    pub created_at: DateTime<Utc>,
    /// Last lifecycle update.
    pub updated_at: DateTime<Utc>,
    /// Archive timestamp captured before quiescing changed serving state.
    pub pre_quiesce_archived_at: Option<DateTime<Utc>>,
    /// Whether the pre-quiesce archive value has been captured (including null).
    pub quiescing_started_at: Option<DateTime<Utc>>,
    /// Operator that terminally aborted the request.
    pub aborted_by: Option<String>,
    /// Reason recorded for terminal abort.
    pub abort_reason: Option<String>,
    /// Abort completion time.
    pub aborted_at: Option<DateTime<Utc>>,
    /// Terminal logical-deletion time.
    pub completed_at: Option<DateTime<Utc>>,
}

/// Durable provenance class for a community deletion request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionRequestOrigin {
    /// Request was submitted directly by a deployment operator.
    Operator,
    /// Request records operator-attested owner intent.
    Owner,
}

impl FromStr for DeletionRequestOrigin {
    type Err = DbError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "operator" => Ok(Self::Operator),
            "owner" => Ok(Self::Owner),
            other => Err(DbError::InvalidData(format!(
                "unknown community deletion request origin: {other}"
            ))),
        }
    }
}

/// Result of atomically admitting operator-attested owner deletion intent.
#[derive(Debug, Clone, PartialEq)]
pub enum OwnerDeletionAdmission {
    /// A new request was created or the stable request UUID converged to its row.
    Accepted(Box<DeletionRequest>),
    /// The exact host is absent or the asserted owner is no longer current.
    NotFoundOrNotOwner,
    /// The community exists and is current-owner controlled, but is not archived.
    NotArchived,
    /// The community is already quiescing, fenced, or deleted.
    LifecycleConflict,
    /// The asserted community UUID does not match the host's community.
    CommunityIdMismatch,
    /// The request UUID targets different intent, or another active request exists.
    RequestConflict,
    /// The owner acknowledgement contract is not supported.
    UnsupportedAcknowledgementVersion,
}

/// Frozen PostgreSQL catalog inventory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SchemaManifest {
    /// Sorted community-scoped table names.
    pub scoped_tables: Vec<String>,
    /// Per-table row counts for the target.
    pub row_counts: BTreeMap<String, i64>,
    /// Legacy fence snapshot retained for existing frozen inventory digests.
    /// New inventories leave it empty after trigger retirement.
    #[serde(default)]
    pub fenced_tables: Vec<String>,
}

/// Frozen storage inventory supplied by the object-store adapter: slim
/// per-prefix summaries for the target community. The concrete key list never
/// lives on the request row — the destructive freeze persists it as chunked
/// `community_deletion_manifest_keys` rows that must hash to these digests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageManifest {
    /// Adapter schema version.
    pub version: i32,
    /// Per-prefix frozen summaries, strictly sorted by prefix.
    pub prefixes: Vec<PrefixManifest>,
}

/// Frozen summary of one community-scoped key prefix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrefixManifest {
    /// Exact community-scoped listing prefix.
    pub prefix: String,
    /// Object versions and delete markers under the prefix at enumeration time.
    pub object_count: u64,
    /// Total object-version bytes under the prefix at enumeration time.
    pub total_bytes: u64,
    /// Hex SHA-256 of the newline-terminated ascending version-entry stream.
    pub keys_digest: String,
}

/// One frozen chunk of the destructive key list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestKeyChunk {
    /// Position in the frozen chunk sequence.
    pub chunk_no: i64,
    /// The tenant prefix every key in this chunk lives under.
    pub prefix: String,
    /// Strictly ascending serialized manifest entries.
    pub keys: Vec<String>,
}

/// One immutable object-store manifest entry.
///
/// Version 5 storage manifests serialize entries as
/// `key\u{1f}version_id\u{1f}kind`, where kind is `object` or
/// `delete_marker`. Version 4 manifests used bare keys. Keeping the side-table
/// column name unchanged avoids a database migration while making the stream
/// explicitly version-aware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageManifestEntry {
    /// Object key.
    pub key: String,
    /// S3 version id.
    pub version_id: String,
    /// Either `object` or `delete_marker`.
    pub kind: String,
}

impl StorageManifestEntry {
    /// Create a manifest entry.
    pub fn new(
        key: impl Into<String>,
        version_id: impl Into<String>,
        kind: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            version_id: version_id.into(),
            kind: kind.into(),
        }
    }

    /// Serialize this entry into the chunk stream.
    pub fn encode(&self) -> Result<String> {
        validate_manifest_component("key", &self.key)?;
        validate_manifest_component("version id", &self.version_id)?;
        validate_manifest_component("kind", &self.kind)?;
        if self.kind != "object" && self.kind != "delete_marker" {
            return Err(DbError::DeletionSafety(format!(
                "unsupported storage manifest entry kind {}",
                self.kind
            )));
        }
        Ok(format!(
            "{}\u{1f}{}\u{1f}{}",
            self.key, self.version_id, self.kind
        ))
    }

    /// Decode a manifest stream entry.
    pub fn decode(value: &str) -> Result<Self> {
        let mut parts = value.split('\u{1f}');
        let key = parts.next().unwrap_or_default();
        let version_id = parts.next().ok_or_else(|| {
            DbError::DeletionSafety("storage manifest entry is missing version id".to_string())
        })?;
        let kind = parts.next().ok_or_else(|| {
            DbError::DeletionSafety("storage manifest entry is missing kind".to_string())
        })?;
        if parts.next().is_some() {
            return Err(DbError::DeletionSafety(
                "storage manifest entry has too many fields".to_string(),
            ));
        }
        let entry = Self::new(key, version_id, kind);
        entry.encode()?;
        Ok(entry)
    }
}

fn validate_manifest_component(name: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.contains(['\n', '\u{1f}']) {
        return Err(DbError::DeletionSafety(format!(
            "storage manifest {name} is empty or contains a reserved delimiter"
        )));
    }
    Ok(())
}

/// One durable fleet-wide object-store taxonomy sweep record.
#[derive(Debug, Clone, Serialize)]
pub struct TaxonomySweep {
    /// Sweep identity.
    pub id: Uuid,
    /// Listing start time.
    pub started_at: DateTime<Utc>,
    /// Record time.
    pub completed_at: DateTime<Utc>,
    /// Total objects listed.
    pub listed_objects: i64,
    /// Exact count of keys outside the known writer taxonomy.
    pub unknown_object_count: i64,
    /// Bounded sample of unknown keys.
    pub unknown_key_sample: Vec<String>,
    /// Fleet object cap the sweep ran under.
    pub object_cap: i64,
}

type TaxonomySweepRow = (
    Uuid,
    DateTime<Utc>,
    DateTime<Utc>,
    i64,
    i64,
    sqlx::types::Json<Vec<String>>,
    i64,
);

/// Streaming SHA-256 over a strictly ascending storage manifest stream.
///
/// The executor's prefix enumeration and the destructive freeze's chunk
/// validation both fold entries through this, so "the chunk rows are exactly
/// the frozen enumeration" reduces to digest equality. Each entry is hashed
/// with a trailing newline so concatenation cannot alias two streams.
pub struct KeyStreamDigest {
    hasher: Sha256,
    last: Option<String>,
    count: u64,
}

impl Default for KeyStreamDigest {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyStreamDigest {
    /// Start an empty stream.
    pub fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            last: None,
            count: 0,
        }
    }

    /// Fold the next key. Keys must arrive strictly ascending — S3
    /// `ListObjectsV2` order — so one out-of-order or duplicate key fails
    /// closed instead of silently producing a different digest.
    pub fn fold(&mut self, key: &str) -> Result<()> {
        if self.last.as_deref().is_some_and(|last| last >= key) {
            return Err(DbError::DeletionSafety(format!(
                "storage key stream is not strictly ascending at {key}"
            )));
        }
        self.fold_unordered(key)
    }

    /// Fold an already-canonical manifest entry whose source ordering is owned
    /// by the object store, not by key lexicographic order.
    ///
    /// S3 `ListObjectVersions` sorts by key but orders multiple versions of one
    /// key by recency with opaque version ids, so version-aware manifests cannot
    /// require strictly ascending serialized entries. Digest equality still
    /// binds the exact stream that was listed and chunked.
    pub fn fold_unordered(&mut self, key: &str) -> Result<()> {
        self.hasher.update(key.as_bytes());
        self.hasher.update(b"\n");
        self.last = Some(key.to_owned());
        self.count += 1;
        Ok(())
    }

    /// Hex digest and key count of everything folded.
    pub fn finish(self) -> (String, u64) {
        (hex::encode(self.hasher.finalize()), self.count)
    }
}

/// Full frozen inventory approved at the destructive boundary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrozenInventory {
    /// PostgreSQL catalog state.
    pub schema: SchemaManifest,
    /// Object-store state.
    pub storage: StorageManifest,
}

impl FrozenInventory {
    /// Canonical JSON bytes and SHA-256 digest used to bind approval.
    pub fn digest(&self) -> Result<Vec<u8>> {
        Ok(Sha256::digest(serde_json::to_vec(self)?).to_vec())
    }
}

/// One durable unit checkpoint.
#[derive(Debug, Clone, Serialize)]
pub struct DeletionCheckpoint {
    /// Stage containing the unit.
    pub stage: String,
    /// Stable unit key.
    pub unit_key: String,
    /// `started`, `completed`, or `failed`.
    pub status: String,
    /// Claim generation that last touched it.
    pub lease_generation: i64,
    /// Attempt count for this unit.
    pub attempts: i32,
    /// Structured bounded details.
    pub detail: serde_json::Value,
    /// Last failure.
    pub error: Option<String>,
    /// Start time.
    pub started_at: DateTime<Utc>,
    /// Completion time.
    pub completed_at: Option<DateTime<Utc>>,
}

/// Full inspect response.
#[derive(Debug, Clone, Serialize)]
pub struct DeletionInspection {
    /// Durable request.
    pub request: DeletionRequest,
    /// Explicit approval evidence, if present.
    pub approval: Option<DeletionApproval>,
    /// Unit checkpoints.
    pub checkpoints: Vec<DeletionCheckpoint>,
}

/// Explicit approval evidence.
#[derive(Debug, Clone, Serialize)]
pub struct DeletionApproval {
    /// Hex frozen inventory digest.
    pub inventory_digest: String,
    /// Approving operator identity.
    pub approved_by: String,
    /// Bounded provenance for the approval decision.
    pub approval_origin: DeletionApprovalOrigin,
    /// Optional approval note.
    pub note: Option<String>,
    /// Approval timestamp.
    pub approved_at: DateTime<Utc>,
}

/// Durable provenance class for an inventory approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionApprovalOrigin {
    /// A deployment operator explicitly approved the inventory.
    Operator,
    /// Privileged policy approved operator-attested owner intent automatically.
    OwnerAutomatic,
}

impl FromStr for DeletionApprovalOrigin {
    type Err = DbError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "operator" => Ok(Self::Operator),
            "owner_automatic" => Ok(Self::OwnerAutomatic),
            other => Err(DbError::InvalidData(format!(
                "unknown community deletion approval origin: {other}"
            ))),
        }
    }
}

/// Monotonic lease token required by every execution mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseToken {
    /// Request id.
    pub request_id: Uuid,
    /// Executor identity.
    pub owner: String,
    /// Monotonic lease generation.
    pub generation: i64,
    /// Target community.
    pub community_id: CommunityId,
    /// Community fence generation, once fenced.
    pub fence_generation: Option<i64>,
}

/// A claimed request with its durable token.
#[derive(Debug, Clone)]
pub struct ClaimedDeletion {
    /// Request snapshot.
    pub request: DeletionRequest,
    /// Required token.
    pub lease: LeaseToken,
}

/// Short-lived durable lease for an external serving side effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServingWriteLease {
    /// Lease row identifier.
    pub id: Uuid,
    /// Community protected by this lease.
    pub community_id: CommunityId,
    /// Operation category for diagnostics.
    pub operation: String,
    /// Process/executor identity.
    pub owner: String,
    /// Monotonic lease generation.
    pub generation: i64,
    /// Community fence generation observed when the lease was acquired.
    pub fence_generation: i64,
    /// Lease expiry.
    pub lease_until: DateTime<Utc>,
}

/// Validate the minimum catalog contract used by serving-path fences.
pub const REQUIRED_SERVING_TABLES: &[&str] = &[
    "communities",
    "community_serving_write_leases",
    "community_deletion_requests",
];

/// Bounded-cardinality operational snapshot for the hot serving-lease table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServingLeaseStats {
    /// Unexpired serving-write leases.
    pub active: i64,
    /// Expired rows awaiting cleanup.
    pub expired: i64,
    /// PostgreSQL's estimated dead tuples for the lease table.
    pub dead_tuples: i64,
}

/// PostgreSQL deletion adapter. Clone is cheap.
#[derive(Clone)]
pub struct DeletionStore {
    pool: PgPool,
}

/// Client-side bound on one serving-write lease call, writer checkout included.
///
/// Serving paths hold session effect permits across these calls, so each must
/// end by construction: `statement_timeout` bounds server execution but not a
/// stalled connection or an unanswered response.
pub const SERVING_WRITE_LEASE_SQL_TIMEOUT: Duration = Duration::from_secs(2);

/// Server-side bound, below the client bound so an ordinary slow statement ends
/// as a normal error on a connection that stays reusable.
const SERVING_WRITE_LEASE_STATEMENT_TIMEOUT_SQL: &str = "SET LOCAL statement_timeout = '1500ms'";

/// Begin a lease transaction whose statements carry the lease statement bound.
async fn serving_lease_transaction(
    connection: &mut PgConnection,
) -> Result<Transaction<'_, Postgres>> {
    let mut tx = sqlx::Connection::begin(connection).await?;
    sqlx::query(SERVING_WRITE_LEASE_STATEMENT_TIMEOUT_SQL)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

impl Db {
    /// Validate the minimum deletion fence catalog required by serving paths.
    pub async fn validate_deletion_serving_catalog(&self) -> Result<()> {
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Bootstrap,
        )
        .await?;
        self.deletion_store()
            .validate_serving_catalog_on(&mut connection)
            .await
    }

    /// Validate the serving catalog inside the readiness request's absolute
    /// deadline, attributing only the one real writer checkout to readiness.
    pub async fn validate_deletion_serving_catalog_for_readiness(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        let mut connection = crate::observability::acquire_writer_until(
            &self.pool,
            crate::observability::WriterOperation::Readiness,
            deadline,
        )
        .await?;
        match tokio::time::timeout_at(
            deadline,
            self.deletion_store()
                .validate_serving_catalog_on(&mut connection),
        )
        .await
        {
            Err(_) => Err(sqlx::Error::PoolTimedOut.into()),
            Ok(result) => result,
        }
    }

    /// Validate the exact live community-deletion tenant catalog for destruction.
    pub async fn validate_deletion_catalog(&self) -> Result<()> {
        self.deletion_store().validate_catalog().await
    }

    /// Return the shared durable whole-community deletion adapter.
    pub fn deletion_store(&self) -> DeletionStore {
        DeletionStore::new(self.pool.clone())
    }
}

impl DeletionStore {
    /// The pool this store's admissions run on.
    pub(crate) fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Construct from the writer pool used by [`crate::Db`].
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Check deletion control-plane/schema connectivity.
    ///
    /// Probe the deployed catalog rather than SQLx's migration ledger. Buzz also
    /// supports desired-state schema application through `pgschema`, which creates
    /// the same deletion objects without creating `_sqlx_migrations`.
    pub async fn ping(&self) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('community_deletion_requests') IS NOT NULL",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap_or(false)
    }

    /// Whether an indexing relay has ever maintained a search index against
    /// this database.
    pub async fn search_index_maintained(&self) -> Result<bool> {
        crate::search_outbox::is_index_maintained(&self.pool).await
    }

    /// Every search index generation whose index may still exist; see
    /// [`crate::search_index::live`]. Empty before a relay records one, or
    /// before the migration that records them has run.
    pub async fn search_index_generations(
        &self,
    ) -> Result<Vec<crate::search_index::IndexGeneration>> {
        let recorded: bool =
            sqlx::query_scalar("SELECT to_regclass('public.search_index_generations') IS NOT NULL")
                .fetch_one(&self.pool)
                .await?;
        if !recorded {
            return Ok(Vec::new());
        }
        crate::search_index::live(&self.pool).await
    }

    /// Take the next monotonic external version for OpenSearch document
    /// deletes during community purge.
    pub async fn next_search_index_version(&self) -> Result<i64> {
        crate::search_outbox::next_index_version(&self.pool).await
    }

    /// Persist a request. Only active non-tombstone communities may be submitted.
    ///
    /// `requested_by` is recorded on a new row and is also the convergence key
    /// when a `submitted` request already exists. With `expected_community`,
    /// admission is create-only and pinned to that ID (and host, if supplied);
    /// existing requests, including aborted ones, are left for the caller to read.
    /// Owner provenance pins an owner-origin request's `requested_by` to its
    /// `owner_pubkey`. Manual takeover must pass that owner pubkey; the operator's
    /// own pubkey conflicts with the existing request instead of converging.
    pub async fn submit(
        &self,
        community_host: Option<&str>,
        requested_by: &str,
        reason: Option<&str>,
        expected_community: Option<CommunityId>,
    ) -> Result<DeletionRequest> {
        if community_host.is_none() && expected_community.is_none() {
            return Err(DbError::DeletionSafety(
                "community host or ID is required".into(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        // Keep resolution and admission together, including when a caller pins
        // the immutable ID. NO KEY UPDATE permits `FOR KEY SHARE` reference checks.
        let target: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM communities
             WHERE ($1::text IS NULL OR lower(host) = lower($1))
               AND ($2::uuid IS NULL OR id = $2)
             FOR NO KEY UPDATE",
        )
        .bind(community_host)
        .bind(expected_community.map(|id| *id.as_uuid()))
        .fetch_optional(&mut *tx)
        .await?;
        if expected_community.is_some() {
            // Parent workflows only create when absent. In particular, never
            // replace an aborted child. The caller can read the existing row.
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM community_deletion_requests WHERE community_id = $1)",
            )
            .bind(target)
            .fetch_one(&mut *tx)
            .await?;
            if exists {
                return Err(DbError::DeletionSafety(
                    "community deletion already requested".into(),
                ));
            }
        }
        let row = sqlx::query(
            r#"
            WITH target AS (
                SELECT id, host
                FROM communities
                WHERE id = $1
                  AND deletion_state = 'active'
                  AND deleted_at IS NULL
            ), inserted AS (
                INSERT INTO community_deletion_requests
                    (id, community_id, community_host, requested_by, reason)
                SELECT $4, id, host, $2, $3 FROM target
                ON CONFLICT (community_id) WHERE stage <> 'aborted' DO NOTHING
                RETURNING *
            )
            SELECT * FROM inserted
            UNION ALL
            SELECT request.*
            FROM community_deletion_requests request
            JOIN target ON target.id = request.community_id
            WHERE request.stage = 'submitted'
              AND request.requested_by = $2
              AND NOT EXISTS (SELECT 1 FROM inserted)
            LIMIT 1
            "#,
        )
        .bind(target)
        .bind(requested_by)
        .bind(reason)
        .bind(buzz_core::new_row_id())
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let target_label = community_host.map(str::to_owned).unwrap_or_else(|| {
            expected_community
                .map(|id| id.as_uuid().to_string())
                .unwrap_or_default()
        });
        match row {
            Some(row) => row_to_request(row),
            None => Err(DbError::DeletionSafety(format!(
                "community {target_label} is missing, already requested, fenced, or tombstoned"
            ))),
        }
    }

    /// Atomically admit an archived current owner's deletion intent.
    ///
    /// `request_id` is both the durable request id and the caller's stable
    /// correlation/idempotency identity. Replays return the existing request at
    /// its current stage. This operation only persists intent; it never
    /// inventories, approves, quiesces, or executes deletion.
    ///
    /// The owner's consent arrives as the calling operator's assertion: the
    /// operator authenticated the owner and collected the acknowledgement
    /// upstream. This layer records that provenance and checks that
    /// `owner_pubkey` is the community's sole current owner; it never verifies an
    /// owner-signed attestation.
    ///
    /// `expected_community_id`, when present, must name the host's community.
    /// It is checked only after sole-owner authority is proven (so non-owners
    /// see the same not-found as an unknown host) and, on replay, only against
    /// a stored request for the same host.
    pub async fn admit_owner_request(
        &self,
        normalized_community_host: &str,
        owner_pubkey: &str,
        mediating_operator_pubkey: &str,
        acknowledgement_version: i32,
        request_id: Uuid,
        expected_community_id: Option<Uuid>,
    ) -> Result<OwnerDeletionAdmission> {
        if acknowledgement_version != OWNER_DELETION_ACKNOWLEDGEMENT_VERSION {
            return Ok(OwnerDeletionAdmission::UnsupportedAcknowledgementVersion);
        }
        let owner_pubkey = owner_pubkey.to_ascii_lowercase();
        let mediating_operator_pubkey = mediating_operator_pubkey.to_ascii_lowercase();
        let mut tx = self.pool.begin().await?;

        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('buzz-owner-deletion-intent:' || $1::text, 0))",
        )
        .bind(request_id)
        .execute(&mut *tx)
        .await?;

        if let Some(row) = sqlx::query("SELECT * FROM community_deletion_requests WHERE id = $1")
            .bind(request_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            let existing = row_to_request(row)?;
            if existing.community_host == normalized_community_host
                && expected_community_id.is_some_and(|id| id != *existing.community_id.as_uuid())
            {
                tx.rollback().await?;
                return Ok(OwnerDeletionAdmission::CommunityIdMismatch);
            }
            let converges = existing.community_host == normalized_community_host
                && existing.request_origin == DeletionRequestOrigin::Owner
                && existing.owner_pubkey.as_deref() == Some(owner_pubkey.as_str())
                && existing.acknowledgement_version == Some(acknowledgement_version);
            tx.rollback().await?;
            return Ok(if converges {
                OwnerDeletionAdmission::Accepted(Box::new(existing))
            } else {
                OwnerDeletionAdmission::RequestConflict
            });
        }

        let target = sqlx::query(
            "SELECT id, host, archived_at, deletion_state, deleted_at \
             FROM communities WHERE host = $1 FOR UPDATE",
        )
        .bind(normalized_community_host)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(target) = target else {
            tx.rollback().await?;
            return Ok(OwnerDeletionAdmission::NotFoundOrNotOwner);
        };
        let community_id: Uuid = target.try_get("id")?;
        let canonical_host: String = target.try_get("host")?;
        let deletion_state: String = target.try_get("deletion_state")?;
        let deleted_at: Option<DateTime<Utc>> = target.try_get("deleted_at")?;
        if deletion_state != "active" || deleted_at.is_some() {
            tx.rollback().await?;
            return Ok(OwnerDeletionAdmission::LifecycleConflict);
        }

        let current_owners: Vec<String> = sqlx::query_scalar(
            "SELECT pubkey FROM relay_members \
             WHERE community_id = $1 AND role = 'owner' ORDER BY pubkey FOR UPDATE",
        )
        .bind(community_id)
        .fetch_all(&mut *tx)
        .await?;
        if current_owners.len() != 1 || current_owners.first() != Some(&owner_pubkey) {
            tx.rollback().await?;
            return Ok(OwnerDeletionAdmission::NotFoundOrNotOwner);
        }
        // Only after sole-owner authority is proven, so non-owners still see the
        // same 404 as an unknown host whatever `community_id` they assert.
        if expected_community_id.is_some_and(|id| id != community_id) {
            tx.rollback().await?;
            return Ok(OwnerDeletionAdmission::CommunityIdMismatch);
        }
        if target
            .try_get::<Option<DateTime<Utc>>, _>("archived_at")?
            .is_none()
        {
            tx.rollback().await?;
            return Ok(OwnerDeletionAdmission::NotArchived);
        }
        let active_request_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM community_deletion_requests \
             WHERE community_id = $1 AND stage <> 'aborted')",
        )
        .bind(community_id)
        .fetch_one(&mut *tx)
        .await?;
        if active_request_exists {
            tx.rollback().await?;
            return Ok(OwnerDeletionAdmission::RequestConflict);
        }

        let row = sqlx::query(
            r#"
            INSERT INTO community_deletion_requests (
                id, community_id, community_host, requested_by, request_origin,
                owner_pubkey, mediating_operator_pubkey, acknowledgement_version
            ) VALUES ($1, $2, $3, $4, 'owner', $4, $5, $6)
            ON CONFLICT (community_id) WHERE stage <> 'aborted' DO NOTHING
            RETURNING *
            "#,
        )
        .bind(request_id)
        .bind(community_id)
        .bind(canonical_host)
        .bind(owner_pubkey)
        .bind(mediating_operator_pubkey)
        .bind(acknowledgement_version)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(OwnerDeletionAdmission::RequestConflict);
        };
        let request = row_to_request(row)?;
        tx.commit().await?;
        Ok(OwnerDeletionAdmission::Accepted(Box::new(request)))
    }

    /// List requests newest first with a hard bound.
    pub async fn list(&self, limit: i64) -> Result<Vec<DeletionRequest>> {
        let rows = sqlx::query(
            "SELECT * FROM community_deletion_requests ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(row_to_request).collect()
    }

    /// Read one request.
    pub async fn get(&self, request_id: Uuid) -> Result<DeletionRequest> {
        let row = sqlx::query("SELECT * FROM community_deletion_requests WHERE id = $1")
            .bind(request_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| DbError::NotFound(format!("community deletion {request_id}")))?;
        row_to_request(row)
    }

    /// Inspect request, approval, checkpoints, and retention holds.
    pub async fn inspect(&self, request_id: Uuid) -> Result<DeletionInspection> {
        let request = self.get(request_id).await?;
        let approval_row = sqlx::query(
            "SELECT inventory_digest, approved_by, approval_origin, note, approved_at \
             FROM community_deletion_approvals WHERE request_id = $1",
        )
        .bind(request_id)
        .fetch_optional(&self.pool)
        .await?;
        let approval = approval_row
            .map(|row| {
                Ok::<DeletionApproval, DbError>(DeletionApproval {
                    inventory_digest: hex::encode(row.try_get::<Vec<u8>, _>("inventory_digest")?),
                    approved_by: row.try_get("approved_by")?,
                    approval_origin: row.try_get::<String, _>("approval_origin")?.parse()?,
                    note: row.try_get("note")?,
                    approved_at: row.try_get("approved_at")?,
                })
            })
            .transpose()?;
        // Rows are keyed by `(request_id, stage, unit_key)`, so the order is
        // the time each unit first started, with the key breaking ties for
        // units that started in one transaction. It never reads the table's
        // identity column, which a later migration drops.
        let checkpoints = sqlx::query(
            "SELECT stage, unit_key, status, lease_generation, attempts, detail, error, \
                    started_at, completed_at \
             FROM community_deletion_checkpoints WHERE request_id = $1 \
             ORDER BY started_at, stage, unit_key",
        )
        .bind(request_id)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            Ok(DeletionCheckpoint {
                stage: row.try_get("stage")?,
                unit_key: row.try_get("unit_key")?,
                status: row.try_get("status")?,
                lease_generation: row.try_get("lease_generation")?,
                attempts: row.try_get("attempts")?,
                detail: row.try_get("detail")?,
                error: row.try_get("error")?,
                started_at: row.try_get("started_at")?,
                completed_at: row.try_get("completed_at")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
        Ok(DeletionInspection {
            request,
            approval,
            checkpoints,
        })
    }

    /// Validate the deletion catalog contract required by relay serving.
    pub async fn validate_serving_catalog(&self) -> Result<()> {
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Bootstrap,
        )
        .await?;
        self.validate_serving_catalog_on(&mut connection).await
    }

    async fn validate_serving_catalog_on(&self, conn: &mut PgConnection) -> Result<()> {
        let runtime_columns = sqlx::query(
            "SELECT attname, format_type(atttypid, atttypmod) AS type_name, attnotnull \
             FROM pg_attribute WHERE attrelid = 'communities'::regclass \
               AND attname IN ('deletion_state', 'deletion_fence_generation', 'deleted_at') \
               AND NOT attisdropped ORDER BY attname",
        )
        .fetch_all(&mut *conn)
        .await?;
        let column_contract = runtime_columns
            .iter()
            .map(|row| {
                Ok::<_, DbError>((
                    row.try_get::<String, _>("attname")?,
                    row.try_get::<String, _>("type_name")?,
                    row.try_get::<bool, _>("attnotnull")?,
                ))
            })
            .collect::<Result<BTreeSet<_>>>()?;
        let expected_columns = BTreeSet::from([
            (
                "deleted_at".to_string(),
                "timestamp with time zone".to_string(),
                false,
            ),
            (
                "deletion_fence_generation".to_string(),
                "bigint".to_string(),
                true,
            ),
            ("deletion_state".to_string(), "text".to_string(), true),
        ]);
        if column_contract != expected_columns {
            return Err(DbError::DeletionSafety(
                "community serving fence columns are missing or incompatible".to_string(),
            ));
        }

        let required_tables = REQUIRED_SERVING_TABLES
            .iter()
            .copied()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let required_table_names = REQUIRED_SERVING_TABLES
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let live_tables: BTreeSet<String> = sqlx::query_scalar(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name = ANY($1) \
             ORDER BY table_name",
        )
        .bind(&required_table_names)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        if live_tables != required_tables {
            return Err(DbError::DeletionSafety(format!(
                "community serving fence tables missing: {}",
                required_tables
                    .difference(&live_tables)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(",")
            )));
        }

        let upload_columns: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_attribute
             WHERE attrelid = 'public.community_serving_write_leases'::regclass
               AND attname = 'actor_pubkey'
               AND atttypid = 'bytea'::regtype AND NOT attisdropped",
        )
        .fetch_one(&mut *conn)
        .await?;
        if upload_columns != 1 {
            return Err(DbError::DeletionSafety(
                "upload attribution column missing or incompatible; apply migration 0111".into(),
            ));
        }

        // The five single-table guards and the deletion lock key are
        // application-owned, so serving needs no trigger or SQL function.
        Ok(())
    }

    /// Validate that the live scoped-table catalog matches this binary exactly.
    ///
    /// This is the coverage check: run against the fully migrated schema, it
    /// fails when a migration adds a table with a `community_id` column that
    /// the deletion lists do not name. Deletion itself does not require
    /// this; it skips unlisted tables (see `deletion_catalog_on`).
    pub async fn validate_catalog(&self) -> Result<()> {
        let mut conn = self.pool.acquire().await?;
        validate_catalog_on(&mut conn).await
    }

    /// Build and validate a live PostgreSQL schema inventory.
    ///
    /// Row counts are observational evidence captured at submission. They bind
    /// operator approval to the target's visible PostgreSQL footprint, but the
    /// executor still revalidates the structural catalog and proves zero rows
    /// after purge rather than requiring these live counts to remain unchanged.
    /// Tables no deletion list names are left out of the manifest, so an
    /// approval binds only tables this binary purges.
    pub async fn inventory_schema(&self, community: CommunityId) -> Result<SchemaManifest> {
        self.inventory_schema_for(community, None).await
    }

    /// [`Self::inventory_schema`] for a known deletion request, so a skip
    /// warning names the request as well as the community.
    pub async fn inventory_request_schema(
        &self,
        request: &DeletionRequest,
    ) -> Result<SchemaManifest> {
        self.inventory_schema_for(request.community_id, Some(request.id))
            .await
    }

    async fn inventory_schema_for(
        &self,
        community: CommunityId,
        request: Option<Uuid>,
    ) -> Result<SchemaManifest> {
        // scope-lint: manual: every count binds community_id = $1 (or the relay-admin predicate on $1)
        let live_tables = {
            let mut conn = self.pool.acquire().await?;
            deletion_catalog_on(&mut conn, "inventory", request, community)
                .await?
                .known
        };
        let mut row_counts = BTreeMap::new();
        for table in &live_tables {
            let sql = format!("SELECT count(*)::BIGINT FROM {table} WHERE community_id = $1");
            row_counts.insert(table.clone(), self.count_tenant_rows(sql, community).await?);
        }
        for (table, predicate) in RELAY_ADMIN_TABLES {
            let sql = format!("SELECT count(*)::BIGINT FROM {table} WHERE {predicate}");
            row_counts.insert(
                (*table).to_owned(),
                self.count_tenant_rows(sql, community).await?,
            );
        }
        Ok(SchemaManifest {
            scoped_tables: live_tables.into_iter().collect(),
            row_counts,
            fenced_tables: Vec::new(),
        })
    }

    /// One inventory count, in its own read-only transaction.
    ///
    /// A whole-tenant count on a large community can outrun the writer
    /// statement timeout, so the transaction lifts it. One transaction per
    /// count releases each table's `AccessShare` lock (and snapshot) as soon
    /// as its count finishes, as autocommit counts did, instead of holding
    /// every table until the last count.
    async fn count_tenant_rows(&self, sql: String, community: CommunityId) -> Result<i64> {
        // scope-lint: manual: callers pass counts on community_id = $1 or a relay-admin predicate
        let mut tx = self.pool.begin().await?;
        lift_statement_timeout(&mut tx).await?;
        let count = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
        tx.rollback().await?;
        Ok(count)
    }

    /// Freeze inventory and move submitted → inventoried atomically.
    pub async fn freeze_inventory(
        &self,
        request_id: Uuid,
        inventory: &FrozenInventory,
    ) -> Result<DeletionRequest> {
        validate_storage_manifest(&inventory.storage)?;
        let digest = inventory.digest()?;
        let schema = serde_json::to_value(&inventory.schema)?;
        let storage = serde_json::to_value(&inventory.storage)?;
        let frozen = serde_json::to_value(inventory)?;
        let row = sqlx::query(
            r#"
            UPDATE community_deletion_requests
            SET stage = 'inventoried', schema_manifest = $2, storage_manifest = $3,
                inventory_manifest = $4, inventory_digest = $5,
                inventory_frozen_at = now(), updated_at = now(),
                last_error = NULL, last_error_at = NULL
            WHERE id = $1 AND stage = 'submitted' AND blocked_at IS NULL
              AND inventory_frozen_at IS NULL
            RETURNING *
            "#,
        )
        .bind(request_id)
        .bind(schema)
        .bind(storage)
        .bind(frozen)
        .bind(&digest)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| {
            DbError::DeletionSafety(format!(
                "deletion {request_id} is not an unfrozen, unblocked submitted request"
            ))
        })?;
        row_to_request(row)
    }

    /// Approve the exact frozen inventory and move inventoried → approved.
    pub async fn approve(
        &self,
        request_id: Uuid,
        approved_by: &str,
        note: Option<&str>,
    ) -> Result<DeletionRequest> {
        let mut tx = self.pool.begin().await?;
        let (community_id, digest, inventory_manifest): (Uuid, Vec<u8>, serde_json::Value) =
            sqlx::query_as(
                "SELECT community_id, inventory_digest, inventory_manifest \
                 FROM community_deletion_requests \
                 WHERE id = $1 AND stage = 'inventoried' AND blocked_at IS NULL FOR UPDATE",
            )
            .bind(request_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                DbError::DeletionSafety(format!(
                    "deletion {request_id} is not an unblocked inventoried request"
                ))
            })?;
        let inventory: FrozenInventory = serde_json::from_value(inventory_manifest)?;
        let recomputed_digest = inventory.digest()?;
        if digest.as_slice() != recomputed_digest {
            return Err(DbError::DeletionSafety(format!(
                "deletion {request_id} frozen inventory digest does not match its manifest"
            )));
        }
        sqlx::query(
            "INSERT INTO community_deletion_approvals \
             (request_id, community_id, inventory_digest, approved_by, approval_origin, note) \
             VALUES ($1, $2, $3, $4, 'operator', $5)",
        )
        .bind(request_id)
        .bind(community_id)
        .bind(&digest)
        .bind(approved_by)
        .bind(note)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            "UPDATE community_deletion_requests \
             SET stage = 'approved', updated_at = now(), next_attempt_at = now() \
             WHERE id = $1 AND stage = 'inventoried' AND blocked_at IS NULL \
             RETURNING *",
        )
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            DbError::DeletionSafety(format!(
                "deletion {request_id} changed before approval could be recorded"
            ))
        })?;
        tx.commit().await?;
        row_to_request(row)
    }

    /// Claim a specific runnable request. Expired claims may be reclaimed.
    pub async fn claim_specific(
        &self,
        request_id: Uuid,
        owner: &str,
        lease_duration: Duration,
    ) -> Result<Option<ClaimedDeletion>> {
        self.claim(Some(request_id), owner, lease_duration).await
    }

    /// Claim the oldest runnable request. Expired claims may be reclaimed.
    pub async fn claim_next(
        &self,
        owner: &str,
        lease_duration: Duration,
    ) -> Result<Option<ClaimedDeletion>> {
        self.claim(None, owner, lease_duration).await
    }

    /// Claim the oldest due operator-attested owner submission for preparation.
    pub async fn claim_next_owner_submission(
        &self,
        owner: &str,
        lease_duration: Duration,
    ) -> Result<Option<ClaimedDeletion>> {
        self.claim_owner_submission(None, owner, lease_duration)
            .await
    }

    /// Claim one due operator-attested owner submission by request id.
    pub async fn claim_specific_owner_submission(
        &self,
        request_id: Uuid,
        owner: &str,
        lease_duration: Duration,
    ) -> Result<Option<ClaimedDeletion>> {
        self.claim_owner_submission(Some(request_id), owner, lease_duration)
            .await
    }

    async fn claim_owner_submission(
        &self,
        request_id: Option<Uuid>,
        owner: &str,
        lease_duration: Duration,
    ) -> Result<Option<ClaimedDeletion>> {
        let lease_seconds = i64::try_from(lease_duration.as_secs()).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            r#"WITH candidate AS (
                SELECT id FROM community_deletion_requests
                WHERE ($1::uuid IS NULL OR id = $1)
                  AND request_origin = 'owner' AND acknowledgement_version = $4
                  AND stage = 'submitted'
                  AND blocked_at IS NULL AND next_attempt_at <= now()
                  AND (lease_until IS NULL OR lease_until < now())
                ORDER BY created_at, id
                FOR UPDATE SKIP LOCKED LIMIT 1
            )
            UPDATE community_deletion_requests request
            SET lease_owner = $2, lease_generation = lease_generation + 1,
                lease_until = now() + make_interval(secs => $3),
                attempts = attempts + 1, updated_at = now()
            FROM candidate WHERE request.id = candidate.id
            RETURNING request.*"#,
        )
        .bind(request_id)
        .bind(owner)
        .bind(lease_seconds)
        .bind(OWNER_DELETION_ACKNOWLEDGEMENT_VERSION)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let request = row_to_request(row)?;
        let lease = LeaseToken {
            request_id: request.id,
            owner: owner.to_owned(),
            generation: request.lease_generation,
            community_id: request.community_id,
            fence_generation: request.fence_generation,
        };
        Ok(Some(ClaimedDeletion { request, lease }))
    }

    /// Renew a live owner-submission preparation lease.
    pub async fn heartbeat_owner_submission(
        &self,
        token: &LeaseToken,
        executor_mode: &str,
        lease_duration: Duration,
        draining: bool,
    ) -> Result<()> {
        let lease_seconds = i64::try_from(lease_duration.as_secs()).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        verify_owner_submission_lease(&mut tx, token).await?;
        let affected = sqlx::query(
            "UPDATE community_deletion_requests SET lease_until = \
             now() + make_interval(secs => $4), updated_at = now() \
             WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(lease_seconds)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(stale_lease_error(token));
        }
        upsert_executor_heartbeat(&mut tx, token, executor_mode, draining).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Atomically freeze inventory and approve operator-attested owner intent.
    pub async fn complete_owner_preparation(
        &self,
        token: &LeaseToken,
        inventory: &FrozenInventory,
    ) -> Result<DeletionRequest> {
        validate_storage_manifest(&inventory.storage)?;
        let digest = inventory.digest()?;
        let schema = serde_json::to_value(&inventory.schema)?;
        let storage = serde_json::to_value(&inventory.storage)?;
        let frozen = serde_json::to_value(inventory)?;
        let mut tx = self.pool.begin().await?;

        lock_community_deletion_shared(&mut tx, token.community_id).await?;
        let community = sqlx::query(
            "SELECT archived_at, deletion_state, deleted_at FROM communities \
             WHERE id = $1 FOR UPDATE",
        )
        .bind(token.community_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            DbError::DeletionSafety(format!(
                "owner deletion {} community is missing before automatic approval",
                token.request_id
            ))
        })?;
        let current_owners: Vec<String> = sqlx::query_scalar(
            "SELECT pubkey FROM relay_members \
             WHERE community_id = $1 AND role = 'owner' ORDER BY pubkey FOR UPDATE",
        )
        .bind(token.community_id.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        let request_row =
            sqlx::query("SELECT * FROM community_deletion_requests WHERE id = $1 FOR UPDATE")
                .bind(token.request_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| stale_lease_error(token))?;
        let request = row_to_request(request_row)?;
        let lease_live: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM community_deletion_requests \
             WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3 \
               AND lease_until >= now())",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .fetch_one(&mut *tx)
        .await?;
        let lease_matches = lease_live
            && request.community_id == token.community_id
            && request.request_origin == DeletionRequestOrigin::Owner
            && request.acknowledgement_version == Some(OWNER_DELETION_ACKNOWLEDGEMENT_VERSION)
            && request.lease_owner.as_deref() == Some(token.owner.as_str())
            && request.lease_generation == token.generation
            && request.blocked_reason.is_none();
        if !lease_matches {
            return Err(stale_lease_error(token));
        }
        let archived_at: Option<DateTime<Utc>> = community.try_get("archived_at")?;
        let deletion_state: String = community.try_get("deletion_state")?;
        let deleted_at: Option<DateTime<Utc>> = community.try_get("deleted_at")?;
        let owner_authority_matches = request.owner_pubkey.as_ref().is_some_and(|owner| {
            current_owners.len() == 1 && current_owners.first() == Some(owner)
        });
        if archived_at.is_none()
            || deletion_state != "active"
            || deleted_at.is_some()
            || !owner_authority_matches
        {
            return Err(DbError::DeletionSafety(format!(
                "owner deletion {} community archive, lifecycle, or sole-owner authority drifted",
                token.request_id
            )));
        }
        if request.stage == DeletionStage::Approved {
            let approval: Option<(Vec<u8>, String, String)> = sqlx::query_as(
                "SELECT inventory_digest, approved_by, approval_origin \
                 FROM community_deletion_approvals WHERE request_id = $1",
            )
            .bind(token.request_id)
            .fetch_optional(&mut *tx)
            .await?;
            let expected_operator = request.mediating_operator_pubkey.as_deref();
            let digest_hex = hex::encode(&digest);
            let converged = request.inventory_digest.as_deref() == Some(digest_hex.as_str())
                && approval
                    .as_ref()
                    .is_some_and(|(approved_digest, approved_by, origin)| {
                        approved_digest.as_slice() == digest
                            && Some(approved_by.as_str()) == expected_operator
                            && origin == "owner_automatic"
                    });
            if converged {
                tx.commit().await?;
                return Ok(request);
            }
            return Err(DbError::DeletionSafety(format!(
                "deletion {} automatic preparation does not match frozen approval evidence",
                token.request_id
            )));
        }
        if request.stage != DeletionStage::Submitted {
            return Err(stale_lease_error(token));
        }
        let mediating_operator = request.mediating_operator_pubkey.clone().ok_or_else(|| {
            DbError::DeletionSafety(format!(
                "owner deletion {} is missing mediating operator provenance",
                token.request_id
            ))
        })?;
        let affected = sqlx::query(
            "UPDATE community_deletion_requests SET stage = 'inventoried', \
             schema_manifest = $2, storage_manifest = $3, inventory_manifest = $4, \
             inventory_digest = $5, inventory_frozen_at = now(), updated_at = now() \
             WHERE id = $1 AND stage = 'submitted' AND blocked_at IS NULL \
               AND inventory_frozen_at IS NULL",
        )
        .bind(token.request_id)
        .bind(schema)
        .bind(storage)
        .bind(frozen)
        .bind(&digest)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(DbError::DeletionSafety(format!(
                "deletion {} is not an unfrozen, unblocked submitted request",
                token.request_id
            )));
        }
        sqlx::query(
            "INSERT INTO community_deletion_approvals \
             (request_id, community_id, inventory_digest, approved_by, approval_origin) \
             VALUES ($1, $2, $3, $4, 'owner_automatic')",
        )
        .bind(token.request_id)
        .bind(token.community_id.as_uuid())
        .bind(digest)
        .bind(mediating_operator)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            "UPDATE community_deletion_requests SET stage = 'approved', \
             retry_count = 0, retry_stage = NULL, next_attempt_at = now(), \
             last_error = NULL, last_error_at = NULL, updated_at = now() \
             WHERE id = $1 AND stage = 'inventoried' RETURNING *",
        )
        .bind(token.request_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row_to_request(row)
    }

    async fn claim(
        &self,
        request_id: Option<Uuid>,
        owner: &str,
        lease_duration: Duration,
    ) -> Result<Option<ClaimedDeletion>> {
        let lease_seconds = i64::try_from(lease_duration.as_secs()).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        let candidate = sqlx::query(
            r#"SELECT request.* FROM community_deletion_requests request
            JOIN community_deletion_approvals approval ON approval.request_id = request.id
             AND approval.community_id = request.community_id
             AND approval.inventory_digest = request.inventory_digest
            WHERE ($1::uuid IS NULL OR request.id = $1)
              AND request.stage IN ('approved', 'fenced', 'drained', 'bindings_removed',
                                    'postgres_purged', 'cache_purged', 'logically_verified')
              AND request.blocked_at IS NULL AND request.next_attempt_at <= now()
              AND (request.lease_until IS NULL OR request.lease_until < now())
            ORDER BY request.created_at, request.id
            FOR UPDATE OF request SKIP LOCKED LIMIT 1"#,
        )
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(candidate_row) = candidate else {
            tx.commit().await?;
            return Ok(None);
        };
        let candidate = row_to_request(candidate_row)?;
        if let Err(error) =
            deletion_catalog_on(&mut tx, "claim", Some(candidate.id), candidate.community_id).await
        {
            let message = bound_text(&error.to_string(), 4096);
            sqlx::query(
                r#"INSERT INTO community_deletion_checkpoints
                    (request_id, stage, unit_key, status, lease_generation, error)
                VALUES ($1, $2, 'claim:catalog_validation', 'failed', $3, $4)
                ON CONFLICT (request_id, stage, unit_key) DO UPDATE
                SET status = 'failed', lease_generation = EXCLUDED.lease_generation,
                    attempts = community_deletion_checkpoints.attempts + 1,
                    error = EXCLUDED.error, completed_at = NULL"#,
            )
            .bind(candidate.id)
            .bind(candidate.stage.to_string())
            .bind(candidate.lease_generation.max(1))
            .bind(&message)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE community_deletion_requests SET blocked_at = now(), blocked_reason = $2, \
                 last_error = $2, last_error_at = now(), lease_owner = NULL, lease_until = NULL, \
                 updated_at = now() WHERE id = $1",
            )
            .bind(candidate.id)
            .bind(&message)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            // The drain run still exits 0 and prints nothing for this
            // request, so this line is what operators and monitors see.
            // It follows the commit so it never reports a block that
            // rolled back.
            tracing::warn!(
                request_id = %candidate.id,
                community_id = %candidate.community_id,
                stage = %candidate.stage,
                blocked_reason = %message,
                "community deletion request blocked at claim"
            );
            return Ok(None);
        }
        let row = sqlx::query(
            "UPDATE community_deletion_requests SET lease_owner = $2, \
             lease_generation = lease_generation + 1, \
             lease_until = now() + make_interval(secs => $3), attempts = attempts + 1, \
             updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(candidate.id)
        .bind(owner)
        .bind(lease_seconds)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let request = row_to_request(row)?;
        let lease = LeaseToken {
            request_id: request.id,
            owner: owner.to_owned(),
            generation: request.lease_generation,
            community_id: request.community_id,
            fence_generation: request.fence_generation,
        };
        Ok(Some(ClaimedDeletion { request, lease }))
    }

    /// Verify that a deletion lease/fence token is still current for a stage.
    pub async fn verify_execution_token(
        &self,
        token: &LeaseToken,
        stage: DeletionStage,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        if let Some(generation) = token.fence_generation {
            verify_lease_and_fence(&mut tx, token, stage, generation).await?;
        } else {
            verify_lease(&mut tx, token, stage).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Renew an owned claim, or a search-index re-sweep lease on a
    /// `retention_pending` request, and persist executor liveness.
    pub async fn heartbeat(
        &self,
        token: &LeaseToken,
        executor_mode: &str,
        lease_duration: Duration,
        draining: bool,
    ) -> Result<()> {
        let lease_seconds = i64::try_from(lease_duration.as_secs()).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        let affected = sqlx::query(
            "UPDATE community_deletion_requests request \
             SET lease_until = now() + make_interval(secs => $4), updated_at = now() \
             WHERE request.id = $1 AND request.lease_owner = $2 \
               AND request.lease_generation = $3 AND request.lease_until >= now() \
               AND request.blocked_at IS NULL \
               AND request.stage IN ('approved', 'fenced', 'drained', 'bindings_removed', \
                                      'postgres_purged', 'cache_purged', 'logically_verified', \
                                      'retention_pending') \
               AND EXISTS (SELECT 1 FROM community_deletion_approvals approval \
                   WHERE approval.request_id = request.id \
                     AND approval.community_id = request.community_id \
                     AND approval.inventory_digest = request.inventory_digest)",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(lease_seconds)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(stale_lease_error(token));
        }
        upsert_executor_heartbeat(&mut tx, token, executor_mode, draining).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Mark an executor stopped and release its current claim if still owned.
    pub async fn stop_executor(&self, token: Option<&LeaseToken>, executor_id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        if let Some(token) = token {
            sqlx::query(
                "UPDATE community_deletion_requests \
                 SET lease_owner = NULL, lease_until = NULL, updated_at = now() \
                 WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3",
            )
            .bind(token.request_id)
            .bind(&token.owner)
            .bind(token.generation)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE community_deletion_executor_heartbeats \
             SET request_id = NULL, draining = true, heartbeat_at = now(), stopped_at = now() \
             WHERE executor_id = $1",
        )
        .bind(executor_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Persist quiescing intent before waiting for active serving leases.
    ///
    /// This is the irreversible fail-closed point: a request intentionally has
    /// no automatic unquiesce/unblock transition after operator approval.
    ///
    /// The transition takes the same exclusive advisory lock as serving lease
    /// acquisition, so after commit no newer external effect can be admitted.
    /// Already-acquired leases remain renewable, verifiable, and releasable so
    /// admitted remote effects retain their exclusion proof until completion.
    pub async fn begin_quiescing(&self, token: &LeaseToken) -> Result<()> {
        let (mut tx, transaction_timer) = crate::observability::begin_transaction(
            &self.pool,
            crate::observability::TransactionOperation::BeginCommunityDeletionQuiescing,
        )
        .await?;
        transaction_timer
            .observe(async {
                verify_lease(&mut tx, token, DeletionStage::Approved).await?;
                lock_community_deletion(&mut tx, token.community_id).await?;
                verify_lease(&mut tx, token, DeletionStage::Approved).await?;
                let community = lock_community_lifecycle(&mut tx, token.community_id).await?;
                verify_lease(&mut tx, token, DeletionStage::Approved).await?;
                sqlx::query(
                    "UPDATE community_deletion_requests SET pre_quiesce_archived_at = $2, \
                    quiescing_started_at = now(), updated_at = now() \
             WHERE id = $1 AND quiescing_started_at IS NULL",
                )
                .bind(token.request_id)
                .bind(community.archived_at)
                .execute(&mut *tx)
                .await?;
                transition_community(
                    &mut tx,
                    token.community_id,
                    community,
                    CommunityTransition::Quiesce,
                )
                .await?;
                checkpoint_completed_tx(
                    &mut tx,
                    token,
                    DeletionStage::Approved,
                    "quiesce_serving_writes",
                    serde_json::json!({"community_state": "quiescing"}),
                )
                .await?;
                tx.commit().await?;
                Ok(())
            })
            .await
    }

    /// Acquire the universal durable fence after all pre-quiesce serving leases drain.
    pub async fn fence(&self, token: &LeaseToken) -> Result<i64> {
        let (mut tx, transaction_timer) = crate::observability::begin_transaction(
            &self.pool,
            crate::observability::TransactionOperation::FenceCommunityDeletion,
        )
        .await?;
        transaction_timer
            .observe(async {
                verify_lease(&mut tx, token, DeletionStage::Approved).await?;
                lock_community_deletion(&mut tx, token.community_id).await?;
                verify_lease(&mut tx, token, DeletionStage::Approved).await?;
                let active_serving_writes = sqlx::query(
                    "SELECT count(*)::BIGINT AS active_count, \
                            COALESCE(array_agg(DISTINCT operation ORDER BY operation), ARRAY[]::TEXT[]) AS operations \
                     FROM community_serving_write_leases \
                     WHERE community_id = $1 AND lease_until >= now()",
                )
                .bind(token.community_id.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
                let active_count: i64 = active_serving_writes.try_get("active_count")?;
                if active_count > 0 {
                    return Err(DbError::ServingWritesNotDrained {
                        community_id: *token.community_id.as_uuid(),
                        active_count,
                        operations: active_serving_writes.try_get("operations")?,
                    });
                }
                let community = lock_community_lifecycle(&mut tx, token.community_id).await?;
                let generation = transition_community(
                    &mut tx,
                    token.community_id,
                    community,
                    CommunityTransition::Fence,
                )
                .await?;
                advance_request_tx(
                    &mut tx,
                    token,
                    DeletionStage::Approved,
                    DeletionStage::Fenced,
                    Some(generation),
                )
                .await?;
                checkpoint_completed_tx(
                    &mut tx,
                    token,
                    DeletionStage::Approved,
                    "activate_fence",
                    serde_json::json!({"fence_generation": generation}),
                )
                .await?;
                tx.commit().await?;
                Ok(generation)
            })
            .await
    }

    /// Freeze the exact post-fence storage binding manifest.
    pub async fn freeze_destructive_storage_manifest(
        &self,
        token: &LeaseToken,
        manifest: &StorageManifest,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        // Serialize the freeze boundary with chunk INSERTs. The database trigger
        // takes the same request-row lock before admitting each new chunk.
        sqlx::query("SELECT id FROM community_deletion_requests WHERE id = $1 FOR UPDATE")
            .bind(token.request_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                DbError::DeletionSafety(format!(
                    "deletion request {} disappeared before manifest freeze",
                    token.request_id
                ))
            })?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::Fenced, generation).await?;
        validate_storage_manifest(manifest)?;
        // The chunk rows are the concrete delete list; the freeze commits only
        // if they hash to the manifest's frozen per-prefix digests. Loading the
        // full chunk stream is a one-time freeze-boundary cost proportional to
        // this community's bindings, never the fleet bucket.
        let chunks: Vec<(i64, String, sqlx::types::Json<Vec<String>>)> = sqlx::query_as(
            "SELECT chunk_no, prefix, keys FROM community_deletion_manifest_keys \
             WHERE request_id = $1 ORDER BY chunk_no",
        )
        .bind(token.request_id)
        .fetch_all(&mut *tx)
        .await?;
        validate_manifest_key_chunks(manifest, &chunks)?;
        let affected = sqlx::query(
            "UPDATE community_deletion_requests \
             SET destructive_storage_manifest = COALESCE(destructive_storage_manifest, $4), \
                 destructive_storage_frozen_at = COALESCE(destructive_storage_frozen_at, now()), \
                 updated_at = now() \
             WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3 \
               AND stage = 'fenced' \
               AND (destructive_storage_manifest IS NULL \
                    OR destructive_storage_manifest = $4) \
               AND (destructive_storage_frozen_at IS NULL \
                    OR destructive_storage_manifest = $4) \
             RETURNING id",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(serde_json::to_value(manifest)?)
        .fetch_optional(&mut *tx)
        .await?;
        if affected.is_none() {
            return Err(DbError::DeletionSafety(format!(
                "destructive storage manifest changed or deletion lease is stale for request {}",
                token.request_id
            )));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Remove key chunks left by an interrupted destructive freeze.
    ///
    /// The chunk-table guard rejects this once the destructive manifest has
    /// frozen, so a retried freeze can only rewrite chunks that were never
    /// bound to a committed manifest.
    pub async fn clear_manifest_key_chunks(&self, token: &LeaseToken) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::Fenced, generation).await?;
        guard_manifest_chunk_write(&mut tx, token, ManifestChunkWrite::Unfrozen).await?;
        sqlx::query("DELETE FROM community_deletion_manifest_keys WHERE request_id = $1")
            .bind(token.request_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Append one immutable chunk of the destructive key list.
    pub async fn append_manifest_key_chunk(
        &self,
        token: &LeaseToken,
        chunk_no: i64,
        prefix: &str,
        keys: &[String],
    ) -> Result<()> {
        if keys.is_empty() {
            return Err(DbError::DeletionSafety(
                "refusing to persist an empty manifest key chunk".to_string(),
            ));
        }
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::Fenced, generation).await?;
        guard_manifest_chunk_write(&mut tx, token, ManifestChunkWrite::Unfrozen).await?;
        sqlx::query(
            "INSERT INTO community_deletion_manifest_keys \
             (request_id, chunk_no, prefix, keys) VALUES ($1, $2, $3, $4)",
        )
        .bind(token.request_id)
        .bind(chunk_no)
        .bind(prefix)
        .bind(sqlx::types::Json(keys))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Return the next frozen chunk not yet confirmed deleted, in chunk order.
    pub async fn next_pending_manifest_chunk(
        &self,
        token: &LeaseToken,
    ) -> Result<Option<ManifestKeyChunk>> {
        let row: Option<(i64, String, sqlx::types::Json<Vec<String>>)> = sqlx::query_as(
            "SELECT chunk_no, prefix, keys FROM community_deletion_manifest_keys \
             WHERE request_id = $1 AND deleted_at IS NULL ORDER BY chunk_no LIMIT 1",
        )
        .bind(token.request_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(chunk_no, prefix, keys)| ManifestKeyChunk {
            chunk_no,
            prefix,
            keys: keys.0,
        }))
    }

    /// Return `(total, deleted)` chunk counts for one request.
    pub async fn manifest_chunk_progress(&self, request_id: Uuid) -> Result<(i64, i64)> {
        sqlx::query_as(
            "SELECT count(*), count(deleted_at) FROM community_deletion_manifest_keys \
             WHERE request_id = $1",
        )
        .bind(request_id)
        .fetch_one(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Stamp one chunk's keys durably removed and checkpoint it atomically.
    pub async fn mark_manifest_chunk_deleted(
        &self,
        token: &LeaseToken,
        chunk_no: i64,
        detail: serde_json::Value,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::Drained, generation).await?;
        let affected = sqlx::query(
            "UPDATE community_deletion_manifest_keys SET deleted_at = now() \
             WHERE request_id = $1 AND chunk_no = $2 AND deleted_at IS NULL",
        )
        .bind(token.request_id)
        .bind(chunk_no)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(DbError::DeletionSafety(format!(
                "manifest key chunk {chunk_no} is missing or already stamped for request {}",
                token.request_id
            )));
        }
        checkpoint_completed_tx(
            &mut tx,
            token,
            DeletionStage::Drained,
            &format!("chunk:{chunk_no}"),
            detail,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record one completed fleet-wide taxonomy sweep.
    pub async fn record_taxonomy_sweep(
        &self,
        started_at: DateTime<Utc>,
        listed_objects: u64,
        unknown_object_count: u64,
        unknown_key_sample: &[String],
        object_cap: u64,
    ) -> Result<TaxonomySweep> {
        let listed = i64::try_from(listed_objects)
            .map_err(|_| DbError::DeletionSafety("sweep object count overflow".to_string()))?;
        let unknown = i64::try_from(unknown_object_count)
            .map_err(|_| DbError::DeletionSafety("sweep unknown count overflow".to_string()))?;
        let cap = i64::try_from(object_cap)
            .map_err(|_| DbError::DeletionSafety("sweep object cap overflow".to_string()))?;
        // Completion is authoritative database time. Small positive sweeper
        // skew is clamped at that boundary; materially future starts are rejected.
        let row: Option<(Uuid, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
            "INSERT INTO storage_taxonomy_sweeps \
             (id, started_at, completed_at, listed_objects, unknown_object_count, \
              unknown_key_sample, object_cap) \
             SELECT $6, LEAST($1, db_now), db_now, $2, $3, $4, $5 \
             FROM (SELECT clock_timestamp() AS db_now) clock \
             WHERE $1 <= db_now + interval '5 minutes' \
             RETURNING id, started_at, completed_at",
        )
        .bind(started_at)
        .bind(listed)
        .bind(unknown)
        .bind(sqlx::types::Json(unknown_key_sample))
        .bind(cap)
        .bind(buzz_core::new_row_id())
        .fetch_optional(&self.pool)
        .await?;
        let (id, started_at, completed_at) = row.ok_or_else(|| {
            DbError::DeletionSafety(
                "taxonomy sweep start time is more than five minutes in the future".to_string(),
            )
        })?;
        Ok(TaxonomySweep {
            id,
            started_at,
            completed_at,
            listed_objects: listed,
            unknown_object_count: unknown,
            unknown_key_sample: unknown_key_sample.to_vec(),
            object_cap: cap,
        })
    }

    /// Return the most recently completed taxonomy sweep, if any.
    pub async fn latest_taxonomy_sweep(&self) -> Result<Option<TaxonomySweep>> {
        let row: Option<TaxonomySweepRow> = sqlx::query_as(
            "SELECT id, started_at, completed_at, listed_objects, unknown_object_count, \
                    unknown_key_sample, object_cap \
             FROM storage_taxonomy_sweeps ORDER BY completed_at DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(id, started_at, completed_at, listed, unknown, sample, cap)| TaxonomySweep {
                id,
                started_at,
                completed_at,
                listed_objects: listed,
                unknown_object_count: unknown,
                unknown_key_sample: sample.0,
                object_cap: cap,
            },
        ))
    }

    /// Return whether all pre-fence external side-effect leases have expired or released.
    pub async fn serving_writes_drained(&self, community: CommunityId) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM community_serving_write_leases \
             WHERE community_id = $1 AND lease_until >= now())",
        )
        .bind(community.as_uuid())
        .fetch_one(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Verify fence ownership and record that serving writes drained.
    pub async fn mark_drained(&self, token: &LeaseToken) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::Fenced, generation).await?;
        let active_serving_writes: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM community_serving_write_leases \
             WHERE community_id = $1 AND lease_until >= now())",
        )
        .bind(token.community_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        if active_serving_writes {
            return Err(DbError::DeletionSafety(
                "serving writes have not drained".to_string(),
            ));
        }
        advance_request_tx(
            &mut tx,
            token,
            DeletionStage::Fenced,
            DeletionStage::Drained,
            Some(generation),
        )
        .await?;
        checkpoint_completed_tx(
            &mut tx,
            token,
            DeletionStage::Fenced,
            "serving_writes_drained",
            serde_json::json!({"fence_generation": generation}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Mark storage binding removal after adapter verification.
    pub async fn mark_bindings_removed(
        &self,
        token: &LeaseToken,
        detail: serde_json::Value,
    ) -> Result<()> {
        self.advance_with_checkpoint(
            token,
            DeletionStage::Drained,
            DeletionStage::BindingsRemoved,
            "remove_storage_bindings",
            detail,
        )
        .await
    }

    /// Purge every scoped PostgreSQL table in bounded batches, then write the
    /// community tombstone and move bindings_removed → postgres_purged.
    ///
    /// The attempt first checks the catalog once and logs the unlisted tables
    /// it skips (see `deletion_catalog_on`). Each batch is its own transaction
    /// under the normal writer statement timeout. It takes the shared
    /// schema/destruction lock, checks the catalog against that first check
    /// (see `purge_catalog_on`), verifies the lease and fence, then picks and
    /// changes at most
    /// [`PURGE_BATCH_ROWS`] rows, walking the primary key where it can (see
    /// `purge_in_batches`). Just before it commits, it locks the request
    /// row and verifies the lease again, so a batch whose executor lost the
    /// lease rolls back. A migration therefore waits for one batch, not for
    /// the whole tenant, and no transaction grows with the tenant.
    ///
    /// The final transaction checks the catalog the same way under the same
    /// lock, locks the community lifecycle row, and checks that no provenance
    /// row names the community, then writes the tombstone. A scoped table a
    /// migration added mid-purge, or a feedback row committed before that
    /// check, fails the attempt. The next attempt purges the feedback row and
    /// skips the new table if this release does not list it.
    ///
    /// Committed batches stay committed. A failed or interrupted attempt
    /// resumes at the same stage, and the scoped predicates find only the
    /// rows that remain. Each batch adds its rows to its table's checkpoint,
    /// and the returned counts come from those `purge:<table>` checkpoints,
    /// so they cover every attempt.
    pub async fn purge_postgres(&self, token: &LeaseToken) -> Result<BTreeMap<String, u64>> {
        self.purge_postgres_in_batches(token, PURGE_BATCH_ROWS)
            .await
    }

    async fn purge_postgres_in_batches(
        &self,
        token: &LeaseToken,
        batch_rows: i64,
    ) -> Result<BTreeMap<String, u64>> {
        let generation = require_fence_generation(token)?;
        // One check and one warning per attempt; each batch checks against it.
        let skipped = {
            let mut tx = self.pool.begin().await?;
            lock_schema_destruction_shared(&mut tx).await?;
            let drift =
                deletion_catalog_on(&mut tx, "purge", Some(token.request_id), token.community_id)
                    .await?;
            tx.commit().await?;
            drift.unknown
        };

        // Preserve deployment-global operator evidence while severing tenant provenance.
        for (table, column, clear) in PROVENANCE_TABLES {
            let unit = PurgeUnit {
                action: PurgeAction::ClearProvenance { clear },
                table,
                predicate: format!("{column} = $1"),
                // Feedback is written without the fence.
                lock_rows: true,
                checkpoint: format!("clear_provenance:{table}"),
            };
            self.purge_in_batches(token, generation, &skipped, &unit, batch_rows)
                .await?;
        }

        let pending = {
            let mut tx = self.begin_purge_batch(token, generation, &skipped).await?;
            let pending = live_pending_tables_on(&mut tx).await?;
            tx.commit().await?;
            pending
        };
        // Staff enforcement rows are operator-global, so the scoped loop never
        // sees them. They go before moderation_reports (child before parent),
        // and the scoped tables go child before parent (see PURGE_SCOPED_TABLES).
        // A batch locks the rows it picks when someone else can change them
        // during the purge: relay-admin rows are operator-global and outside
        // the fence, and the search indexer's reset deletes every
        // search_backfill row without community admission. The fence stops
        // all other writes to the scoped tables, so their batches do not lock.
        let units = RELAY_ADMIN_TABLES
            .iter()
            .map(|(table, predicate)| (*table, *predicate, true))
            .chain(
                pending
                    .iter()
                    .map(|table| (*table, "community_id = $1", false)),
            )
            .chain(
                PURGE_SCOPED_TABLES
                    .iter()
                    .map(|table| (*table, "community_id = $1", *table == "search_backfill")),
            );
        for (table, predicate, lock_rows) in units {
            let unit = PurgeUnit {
                action: PurgeAction::Delete,
                table,
                predicate: predicate.to_owned(),
                lock_rows,
                checkpoint: format!("purge:{table}"),
            };
            self.purge_in_batches(token, generation, &skipped, &unit, batch_rows)
                .await?;
        }

        let mut tx = self.begin_purge_batch(token, generation, &skipped).await?;
        let community = lock_community_lifecycle(&mut tx, token.community_id).await?;
        // Feedback is recorded without the fence, so a row can name the
        // community after its unit finished. Logical verification skips the
        // provenance tables, so check them here and let the retry clear it.
        // The check runs after the lifecycle lock, so it sees a writer that
        // locked the community before this transaction did. A writer that
        // locks it later commits after the tombstone; this check cannot see
        // that one.
        for (table, column, _) in PROVENANCE_TABLES {
            // scope-lint: manual: provenance tables are not tenant tables; WHERE community_id = $1
            let linked: bool = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} = $1)"
            )))
            .bind(token.community_id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            if linked {
                return Err(DbError::InvalidData(format!(
                    "{table} still names community {} after its purge",
                    token.community_id
                )));
            }
        }
        // The scans above can outlast the lease.
        lock_lease_for_commit(&mut tx, token, generation).await?;
        // Every attempt's rows, including a table a migration has since dropped.
        let deleted: BTreeMap<String, u64> = sqlx::query_as::<_, (String, i64)>(
            "SELECT substr(unit_key, length('purge:') + 1), \
                    COALESCE((detail->>'rows')::bigint, 0) \
             FROM community_deletion_checkpoints \
             WHERE request_id = $1 AND stage = $2 AND unit_key LIKE 'purge:%'",
        )
        .bind(token.request_id)
        .bind(DeletionStage::BindingsRemoved.to_string())
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(table, rows)| (table, u64::try_from(rows).unwrap_or(0)))
        .collect();
        transition_community(
            &mut tx,
            token.community_id,
            community,
            CommunityTransition::Tombstone { generation },
        )
        .await?;
        advance_request_tx(
            &mut tx,
            token,
            DeletionStage::BindingsRemoved,
            DeletionStage::PostgresPurged,
            Some(generation),
        )
        .await?;
        checkpoint_completed_tx(
            &mut tx,
            token,
            DeletionStage::BindingsRemoved,
            "postgres_tombstone_committed",
            serde_json::to_value(&deleted)?,
        )
        .await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// Open one purge transaction: shared schema/destruction lock, catalog
    /// checked against the attempt's `skipped` tables, live lease and fence,
    /// and the executor GUCs.
    async fn begin_purge_batch(
        &self,
        token: &LeaseToken,
        generation: i64,
        skipped: &[String],
    ) -> Result<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        lock_schema_destruction_shared(&mut tx).await?;
        purge_catalog_on(&mut tx, skipped).await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::BindingsRemoved, generation).await?;
        set_executor_gucs(&mut tx, token.community_id, generation).await?;
        Ok(tx)
    }

    /// Apply `unit` to every matching row, at most `batch_rows` rows per
    /// transaction.
    ///
    /// When the table's primary key starts with `community_id`, batches walk
    /// the rest of that key in order: each one starts after the last key the
    /// previous batch changed, so no batch rereads the index entries of rows
    /// already deleted. A plain sweep then picks any row the walk missed, so
    /// the unit ends only when a plain pick finds fewer than `batch_rows`
    /// rows. Other tables use the plain pick for every batch.
    ///
    /// Each batch picks row versions through the parent table, so a
    /// partitioned table works like a plain one, then changes them in their
    /// own partition by `ctid` (see [`change_picked_rows`]). A unit with
    /// `lock_rows` locks what it picks; `FOR UPDATE` follows a row a
    /// concurrent write replaced to its newest version and holds it. Each
    /// batch adds its rows to the unit's checkpoint. A batch that changed
    /// rows clears the request's retry streak and marks the attempt as one
    /// that made progress (see `record_retry`). The unit is done, and its
    /// checkpoint completed, when the sweep finishes.
    async fn purge_in_batches(
        &self,
        token: &LeaseToken,
        generation: i64,
        skipped: &[String],
        unit: &PurgeUnit<'_>,
        batch_rows: i64,
    ) -> Result<()> {
        // scope-lint: manual: every pick uses community_id = $1 or a relay-admin predicate on $1
        let PurgeUnit {
            action,
            table,
            predicate,
            lock_rows,
            checkpoint,
        } = unit;
        let keys = purge_key_columns(&self.pool, table).await?;
        let sweep = purge_pick_sql(table, predicate, None, false, *lock_rows);
        let walk = keys.as_deref().map(|keys| {
            (
                purge_pick_sql(table, predicate, Some(keys), false, *lock_rows),
                purge_pick_sql(table, predicate, Some(keys), true, *lock_rows),
            )
        });
        // `Some(cursor)` while walking the key; `None` once sweeping.
        let mut walking = walk.as_ref().map(|_| None::<serde_json::Value>);
        let limit = usize::try_from(batch_rows).unwrap_or(0);
        loop {
            let started = std::time::Instant::now();
            let mut tx = self.begin_purge_batch(token, generation, skipped).await?;
            let mut changed = 0_u64;
            let mut last_key = None;
            let (sql, cursor) = match (&walking, &walk) {
                (Some(None), Some((first, _))) => (first, None),
                (Some(Some(cursor)), Some((_, next))) => (next, Some(cursor)),
                _ => (&sweep, None),
            };
            let mut query = sqlx::query_as::<_, (String, String, Option<serde_json::Value>)>(
                AssertSqlSafe(sql.clone()),
            )
            .bind(token.community_id.as_uuid())
            .bind(batch_rows);
            if let Some(cursor) = cursor {
                query = query.bind(cursor);
            }
            let rows = query.fetch_all(&mut *tx).await?;
            let picked = rows.len();
            let mut by_relation: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (relation, ctid, key) in rows {
                by_relation.entry(relation).or_default().push(ctid);
                last_key = key;
            }
            for (relation, ctids) in by_relation {
                changed += change_picked_rows(
                    &mut tx,
                    *action,
                    &relation,
                    predicate,
                    token.community_id.as_uuid(),
                    ctids,
                )
                .await?;
            }
            let full = picked >= limit;
            let done = walking.is_none() && !full;
            lock_lease_for_commit(&mut tx, token, generation).await?;
            if changed > 0 {
                reset_retry_streak_tx(&mut tx, token).await?;
            }
            checkpoint_purge_progress_tx(
                &mut tx,
                token,
                DeletionStage::BindingsRemoved,
                checkpoint,
                changed,
                done,
            )
            .await?;
            tx.commit().await?;
            tracing::info!(
                request_id = %token.request_id,
                table = %table,
                rows = changed,
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                sweep = walking.is_none(),
                "community deletion purge batch committed"
            );
            if done {
                return Ok(());
            }
            if let Some(cursor) = walking.as_mut() {
                if full {
                    *cursor = last_key;
                } else {
                    walking = None;
                }
            }
        }
    }

    /// Mark cache purge after Redis adapter verification.
    pub async fn mark_cache_purged(
        &self,
        token: &LeaseToken,
        detail: serde_json::Value,
    ) -> Result<()> {
        self.advance_with_checkpoint(
            token,
            DeletionStage::PostgresPurged,
            DeletionStage::CachePurged,
            "purge_cache_namespace",
            detail,
        )
        .await
    }

    /// Verify PostgreSQL logical absence without advancing the cross-store stage.
    ///
    /// The caller must verify object storage and Redis too, then call
    /// [`Self::mark_logically_verified`]. Keeping the transition separate makes
    /// a crash after any partial verification safely repeat the whole proof.
    pub async fn verify_postgres_logically_deleted(&self, token: &LeaseToken) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        // One whole-tenant `EXISTS` per table, run right after the purge while
        // the `community_id` index still points at dead tuples.
        lift_statement_timeout(&mut tx).await?;
        // The absence proof is only as strong as the surface it iterates:
        // validate the live catalog under the shared schema/destruction lock
        // so a listed table dropped after the purge fails this stage closed.
        lock_schema_destruction_shared(&mut tx).await?;
        deletion_catalog_on(
            &mut tx,
            "verify",
            Some(token.request_id),
            token.community_id,
        )
        .await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::CachePurged, generation).await?;
        let tombstone: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM communities WHERE id = $1 \
             AND deletion_state = 'tombstone' AND deleted_at IS NOT NULL \
             AND deletion_fence_generation = $2)",
        )
        .bind(token.community_id.as_uuid())
        .bind(generation)
        .fetch_one(&mut *tx)
        .await?;
        if !tombstone {
            return Err(DbError::DeletionSafety(format!(
                "community {} tombstone/fence verification failed",
                token.community_id
            )));
        }
        let pending = live_pending_tables_on(&mut tx).await?;
        let scoped = EXPECTED_SCOPED_TABLES
            .iter()
            .chain(&pending)
            .map(|table| (*table, "community_id = $1"));
        for (table, predicate) in scoped.chain(RELAY_ADMIN_TABLES.iter().copied()) {
            // scope-lint: manual: every table uses community_id = $1 or a relay-admin predicate
            let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {predicate} LIMIT 1)");
            let remains: bool = sqlx::query_scalar(AssertSqlSafe(sql))
                .bind(token.community_id.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
            if remains {
                return Err(DbError::DeletionSafety(format!(
                    "logical verification found tenant rows in {table}"
                )));
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Commit the cross-store logical verification checkpoint and drop the
    /// frozen key chunks in the same transaction.
    ///
    /// The chunk rows are working data, not audit evidence — per-prefix
    /// counts, digests, and checkpoint history stay on the request row, and
    /// the raw key list of a deleted community should not be retained.
    /// Blocked requests never reach this transition, so their chunks survive
    /// for resumption or operator inspection.
    pub async fn mark_logically_verified(
        &self,
        token: &LeaseToken,
        detail: serde_json::Value,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::CachePurged, generation).await?;
        advance_request_tx(
            &mut tx,
            token,
            DeletionStage::CachePurged,
            DeletionStage::LogicallyVerified,
            Some(generation),
        )
        .await?;
        checkpoint_completed_tx(
            &mut tx,
            token,
            DeletionStage::CachePurged,
            "verify_cross_store_absence",
            detail,
        )
        .await?;
        guard_manifest_chunk_write(&mut tx, token, ManifestChunkWrite::VerifiedCleanup).await?;
        sqlx::query("DELETE FROM community_deletion_manifest_keys WHERE request_id = $1")
            .bind(token.request_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Finish logical deletion and enter the physical-expiry pending state.
    pub async fn mark_retention_pending(
        &self,
        token: &LeaseToken,
        detail: serde_json::Value,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::LogicallyVerified, generation)
            .await?;
        checkpoint_completed_tx(
            &mut tx,
            token,
            DeletionStage::LogicallyVerified,
            "retention_physical_expiry_pending",
            detail,
        )
        .await?;
        let affected = sqlx::query(
            "UPDATE community_deletion_requests \
             SET stage = 'retention_pending', completed_at = now(), updated_at = now(), \
                 lease_owner = NULL, lease_until = NULL, retry_count = 0, retry_stage = NULL, \
                 last_error = NULL, last_error_at = NULL \
             WHERE id = $1 AND stage = 'logically_verified' \
               AND lease_owner = $2 AND lease_generation = $3 AND lease_until >= now() \
               AND fence_generation = $4",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(generation)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(stale_lease_error(token));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Persist a retryable unit failure and release the claim.
    ///
    /// The eighth consecutive failure at the same stage becomes a durable
    /// block. A successful stage transition clears the streak, and so does a
    /// purge batch that changed rows. A failure in the stage and attempt that
    /// committed such a batch records zero, so only attempts without progress
    /// count; an operator may use [`Self::unblock`] after remediating an
    /// exhausted dependency failure.
    pub async fn record_retry(
        &self,
        token: &LeaseToken,
        stage: DeletionStage,
        unit_key: &str,
        error: &str,
        retry_after: Duration,
    ) -> Result<()> {
        let bounded = bound_text(error, 4096);
        let retry_seconds = i64::try_from(retry_after.as_secs()).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        verify_lease(&mut tx, token, stage).await?;
        let (retry_count, retry_stage): (i32, Option<String>) = sqlx::query_as(
            "SELECT retry_count, retry_stage FROM community_deletion_requests WHERE id = $1 FOR UPDATE",
        )
        .bind(token.request_id)
        .fetch_one(&mut *tx)
        .await?;
        // Purge batches commit on their own, so a failed attempt may still
        // have made progress in this stage (see `checkpoint_purge_progress_tx`).
        let stage_name = stage.to_string();
        let progressed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM community_deletion_checkpoints \
             WHERE request_id = $1 AND stage = $3 \
               AND (detail->>'progress_generation')::bigint = $2)",
        )
        .bind(token.request_id)
        .bind(token.generation)
        .bind(&stage_name)
        .fetch_one(&mut *tx)
        .await?;
        let consecutive_retries = if progressed {
            0
        } else if retry_stage.as_deref() == Some(stage_name.as_str()) {
            retry_count.saturating_add(1)
        } else {
            1
        };
        let exhausted = consecutive_retries >= 8;
        checkpoint_failed_tx(&mut tx, token, stage, unit_key, &bounded).await?;
        sqlx::query(
            "UPDATE community_deletion_requests \
             SET retry_count = $7, retry_stage = $8, last_error = $4, last_error_at = now(), \
                 next_attempt_at = CASE WHEN $6 THEN next_attempt_at \
                                        ELSE now() + make_interval(secs => $5) END, \
                 blocked_at = CASE WHEN $6 THEN now() ELSE blocked_at END, \
                 blocked_reason = CASE WHEN $6 THEN $4 ELSE blocked_reason END, \
                 lease_owner = NULL, lease_until = NULL, updated_at = now() \
             WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(&bounded)
        .bind(retry_seconds)
        .bind(exhausted)
        .bind(consecutive_retries)
        .bind(stage_name)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Persist a retryable owner-inventory failure and release its preparation lease.
    pub async fn record_owner_preparation_retry(
        &self,
        token: &LeaseToken,
        unit_key: &str,
        error: &str,
        retry_after: Duration,
    ) -> Result<()> {
        let bounded = bound_text(error, 4096);
        let retry_seconds = i64::try_from(retry_after.as_secs()).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        verify_owner_submission_lease(&mut tx, token).await?;
        let (retry_count, retry_stage): (i32, Option<String>) = sqlx::query_as(
            "SELECT retry_count, retry_stage FROM community_deletion_requests \
             WHERE id = $1 FOR UPDATE",
        )
        .bind(token.request_id)
        .fetch_one(&mut *tx)
        .await?;
        let consecutive_retries = if retry_stage.as_deref() == Some("submitted") {
            retry_count.saturating_add(1)
        } else {
            1
        };
        let exhausted = consecutive_retries >= 8;
        checkpoint_failed_tx(&mut tx, token, DeletionStage::Submitted, unit_key, &bounded).await?;
        sqlx::query(
            "UPDATE community_deletion_requests SET retry_count = $5, \
             retry_stage = 'submitted', last_error = $4, last_error_at = now(), \
             next_attempt_at = CASE WHEN $6 THEN next_attempt_at \
                                    ELSE now() + make_interval(secs => $7) END, \
             blocked_at = CASE WHEN $6 THEN now() ELSE blocked_at END, \
             blocked_reason = CASE WHEN $6 THEN $4 ELSE blocked_reason END, \
             lease_owner = NULL, lease_until = NULL, updated_at = now() \
             WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(&bounded)
        .bind(consecutive_retries)
        .bind(exhausted)
        .bind(retry_seconds)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Permanently block unsafe owner inventory preparation and release its lease.
    pub async fn block_owner_preparation(
        &self,
        token: &LeaseToken,
        unit_key: &str,
        error: &str,
    ) -> Result<()> {
        let bounded = bound_text(error, 4096);
        let mut tx = self.pool.begin().await?;
        verify_owner_submission_lease(&mut tx, token).await?;
        checkpoint_failed_tx(&mut tx, token, DeletionStage::Submitted, unit_key, &bounded).await?;
        sqlx::query(
            "UPDATE community_deletion_requests SET blocked_at = now(), blocked_reason = $4, \
             last_error = $4, last_error_at = now(), lease_owner = NULL, lease_until = NULL, \
             updated_at = now() WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(&bounded)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Terminally abort a request at the reversible pre-destruction boundary.
    ///
    /// `submitted`, `inventoried`, `approved`, and `fenced` are reversible:
    /// nothing tenant-visible has been destroyed, so abort releases the durable
    /// request fence over owner listing, unarchive, and owner rotation. Owner
    /// admission deliberately has no owner-facing cancellation, so this
    /// privileged path is the only recovery when preparation cannot continue.
    /// Abort reverses deletion intent, not the owner's archive decision: the
    /// community stays archived and the owner restores it explicitly.
    /// Stages from `drained` onward stay closed because tenant-state destruction
    /// may have begun.
    pub async fn abort(
        &self,
        request_id: Uuid,
        aborted_by: &str,
        reason: &str,
    ) -> Result<DeletionRequest> {
        let aborted_by = aborted_by.trim();
        let reason = reason.trim();
        if aborted_by.is_empty() || reason.is_empty() {
            return Err(DbError::DeletionSafety(
                "abort requires non-empty operator identity and reason".to_string(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let community_id: CommunityId = sqlx::query_scalar::<_, Uuid>(
            "SELECT community_id FROM community_deletion_requests WHERE id = $1",
        )
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await?
        .map(CommunityId::from_uuid)
        .ok_or_else(|| DbError::NotFound(format!("community deletion {request_id}")))?;
        // Quiesce, fence, and abort take the community advisory lock before any
        // row lock, then the community row before the request row. Inverting
        // either order lets abort and those executor transitions deadlock.
        lock_community_deletion(&mut tx, community_id).await?;
        let community = lock_community_lifecycle(&mut tx, community_id).await?;
        let row = sqlx::query("SELECT * FROM community_deletion_requests WHERE id = $1 FOR UPDATE")
            .bind(request_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DbError::NotFound(format!("community deletion {request_id}")))?;
        let request = row_to_request(row)?;
        if request.community_id != community_id {
            return Err(DbError::DeletionSafety(format!(
                "deletion {request_id} changed community while abort waited for the community lock"
            )));
        }
        if !matches!(
            request.stage,
            DeletionStage::Submitted
                | DeletionStage::Inventoried
                | DeletionStage::Approved
                | DeletionStage::Fenced
        ) {
            return Err(DbError::DeletionSafety(format!(
                "deletion {request_id} at stage {} cannot be aborted",
                request.stage
            )));
        }
        let active_writes: i64 = sqlx::query_scalar(
            "SELECT count(*)::BIGINT FROM community_serving_write_leases \
             WHERE community_id = $1 AND lease_until >= now()",
        )
        .bind(request.community_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        if active_writes > 0 {
            return Err(DbError::DeletionSafety(format!(
                "deletion {request_id} cannot abort while {active_writes} serving write lease(s) remain active"
            )));
        }
        let restored_archived_at = if request.quiescing_started_at.is_some() {
            request.pre_quiesce_archived_at
        } else {
            community.archived_at
        };
        let old_generation = community.generation;
        let new_generation = transition_community(
            &mut tx,
            request.community_id,
            community,
            CommunityTransition::Abort {
                restored_archived_at,
            },
        )
        .await?;
        sqlx::query(
            "INSERT INTO community_deletion_checkpoints \
             (request_id, stage, unit_key, status, lease_generation, detail, completed_at) \
             VALUES ($1, $2, $3, 'completed', $4, $5, now())",
        )
        .bind(request.id)
        .bind(request.stage.to_string())
        .bind(format!("operator_abort:{}", Uuid::new_v4()))
        .bind(request.lease_generation.max(1))
        .bind(serde_json::json!({
            "aborted_by": bound_text(aborted_by, 512),
            "reason": bound_text(reason, 4096),
            "old_fence_generation": old_generation,
            "new_fence_generation": new_generation,
        }))
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            "UPDATE community_deletion_requests SET stage = 'aborted', aborted_by = $2, \
             abort_reason = $3, aborted_at = now(), completed_at = now(), fence_generation = $4, \
             lease_owner = NULL, lease_until = NULL, lease_generation = lease_generation + 1, \
             blocked_at = NULL, blocked_reason = NULL, retry_count = 0, retry_stage = NULL, \
             next_attempt_at = now(), updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(request.id)
        .bind(bound_text(aborted_by, 512))
        .bind(bound_text(reason, 4096))
        .bind(new_generation)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row_to_request(row)
    }

    /// operator checkpoint and only makes runnable stages immediately claimable.
    /// Clear a fail-closed block after an operator has remediated its cause.
    ///
    /// Recovery preserves the immutable target, approval, inventory, stage,
    /// fence generation, and prior failure checkpoint. It appends an auditable
    pub async fn unblock(
        &self,
        request_id: Uuid,
        unblocked_by: &str,
        reason: &str,
    ) -> Result<DeletionRequest> {
        let unblocked_by = unblocked_by.trim();
        let reason = reason.trim();
        if unblocked_by.is_empty() || reason.is_empty() {
            return Err(DbError::InvalidData(
                "unblock requires non-empty operator identity and remediation reason".to_string(),
            ));
        }

        let mut tx = self.pool.begin().await?;
        let request_row = sqlx::query(
            "SELECT * FROM community_deletion_requests \
             WHERE id = $1 AND blocked_at IS NOT NULL FOR UPDATE",
        )
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            DbError::DeletionSafety(format!(
                "deletion {request_id} is missing or is not blocked"
            ))
        })?;
        let request = row_to_request(request_row)?;
        if matches!(
            request.stage,
            DeletionStage::RetentionPending | DeletionStage::Aborted
        ) {
            return Err(DbError::DeletionSafety(format!(
                "blocked deletion {request_id} at terminal stage {} cannot resume",
                request.stage
            )));
        }
        if request.lease_owner.is_some()
            && request
                .lease_until
                .is_some_and(|lease_until| lease_until >= Utc::now())
        {
            return Err(DbError::DeletionSafety(format!(
                "blocked deletion {request_id} still has a live executor lease"
            )));
        }

        let prior_block = request.blocked_reason.clone();
        sqlx::query(
            "INSERT INTO community_deletion_checkpoints \
             (request_id, stage, unit_key, status, lease_generation, detail, completed_at) \
             VALUES ($1, $2, $3, 'completed', $4, $5, now())",
        )
        .bind(request.id)
        .bind(request.stage.to_string())
        .bind(format!("operator_unblock:{}", Uuid::new_v4()))
        .bind(request.lease_generation.max(1))
        .bind(serde_json::json!({
            "unblocked_by": bound_text(unblocked_by, 512),
            "reason": bound_text(reason, 4096),
            "previous_block": prior_block,
        }))
        .execute(&mut *tx)
        .await?;

        let row = sqlx::query(
            "UPDATE community_deletion_requests \
             SET blocked_at = NULL, blocked_reason = NULL, retry_count = 0, retry_stage = NULL, \
                 last_error = NULL, last_error_at = NULL, next_attempt_at = now(), \
                 lease_owner = NULL, lease_until = NULL, updated_at = now() \
             WHERE id = $1 AND blocked_at IS NOT NULL RETURNING *",
        )
        .bind(request_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row_to_request(row)
    }

    /// Persist a fail-closed setup failure before an identifiable request is claimed.
    pub async fn block_preclaim_setup(
        &self,
        request_id: Uuid,
        unit_key: &str,
        error: &str,
    ) -> Result<DeletionRequest> {
        let bounded = bound_text(error, 4096);
        let mut tx = self.pool.begin().await?;
        let request =
            sqlx::query("SELECT * FROM community_deletion_requests WHERE id = $1 FOR UPDATE")
                .bind(request_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| DbError::NotFound(format!("community deletion {request_id}")))?;
        let request = row_to_request(request)?;
        if matches!(
            request.stage,
            DeletionStage::RetentionPending | DeletionStage::Aborted
        ) {
            return Err(DbError::DeletionSafety(format!(
                "deletion {request_id} at terminal stage {} cannot record a setup failure",
                request.stage
            )));
        }
        if request.lease_owner.is_some()
            && request
                .lease_until
                .is_some_and(|lease_until| lease_until >= Utc::now())
        {
            return Err(DbError::DeletionSafety(format!(
                "deletion {request_id} is leased by another executor"
            )));
        }
        sqlx::query(
            r#"
            INSERT INTO community_deletion_checkpoints
                (request_id, stage, unit_key, status, lease_generation, detail, error)
            VALUES ($1, $2, $3, 'failed', $4, $5, $6)
            ON CONFLICT (request_id, stage, unit_key) DO UPDATE
            SET status = 'failed', lease_generation = EXCLUDED.lease_generation,
                attempts = community_deletion_checkpoints.attempts + 1,
                detail = EXCLUDED.detail, error = EXCLUDED.error, completed_at = NULL
            "#,
        )
        .bind(request.id)
        .bind(request.stage.to_string())
        .bind(unit_key)
        .bind(request.lease_generation.max(1))
        .bind(serde_json::json!({"error": &bounded}))
        .bind(&bounded)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            "UPDATE community_deletion_requests \
             SET blocked_at = now(), blocked_reason = $2, last_error = $2, \
                 last_error_at = now(), updated_at = now() \
             WHERE id = $1 RETURNING *",
        )
        .bind(request_id)
        .bind(&bounded)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row_to_request(row)
    }

    /// Persist a fail-closed permanent block and release the claim.
    pub async fn block(
        &self,
        token: &LeaseToken,
        stage: DeletionStage,
        unit_key: &str,
        error: &str,
    ) -> Result<()> {
        let bounded = bound_text(error, 4096);
        let mut tx = self.pool.begin().await?;
        verify_lease(&mut tx, token, stage).await?;
        checkpoint_failed_tx(&mut tx, token, stage, unit_key, &bounded).await?;
        sqlx::query(
            "UPDATE community_deletion_requests \
             SET blocked_at = now(), blocked_reason = $4, last_error = $4, \
                 last_error_at = now(), lease_owner = NULL, lease_until = NULL, updated_at = now() \
             WHERE id = $1 AND lease_owner = $2 AND lease_generation = $3",
        )
        .bind(token.request_id)
        .bind(&token.owner)
        .bind(token.generation)
        .bind(&bounded)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Take the shared community deletion lock inside an existing transaction.
    ///
    /// See `guard_community_write`.
    pub async fn guard_transaction(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        community: CommunityId,
    ) -> Result<()> {
        guard_community_write(tx, community).await
    }

    /// Take the shared community deletion lock inside an existing transaction
    /// and authorize a final mutation under an already-admitted serving lease.
    ///
    /// The lease is checked in the same transaction as the mutation. During
    /// quiescing, only this exact unexpired lease and fence generation may
    /// finish; active communities continue to accept the admitted write too.
    pub async fn guard_transaction_with_serving_lease(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        lease: &ServingWriteLease,
    ) -> Result<()> {
        lock_community_deletion_shared(tx, lease.community_id).await?;
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM community_serving_write_leases lease \
             JOIN communities community ON community.id = lease.community_id \
             WHERE lease.id = $1 AND lease.community_id = $2 AND lease.owner = $3 \
               AND lease.generation = $4 AND lease.fence_generation = $5 \
               AND lease.lease_until >= now() AND community.deleted_at IS NULL \
               AND community.deletion_state IN ('active', 'quiescing') \
               AND community.deletion_fence_generation = lease.fence_generation)",
        )
        .bind(lease.id)
        .bind(lease.community_id.as_uuid())
        .bind(&lease.owner)
        .bind(lease.generation)
        .bind(lease.fence_generation)
        .fetch_one(&mut **tx)
        .await?;
        if !valid {
            return Err(DbError::AccessDenied(format!(
                "stale serving write lease {}",
                lease.id
            )));
        }
        sqlx::query(
            "SELECT set_config('buzz.serving_write_community', $1, true), \
                    set_config('buzz.serving_write_lease_id', $2, true), \
                    set_config('buzz.serving_write_owner', $3, true), \
                    set_config('buzz.serving_write_generation', $4, true), \
                    set_config('buzz.serving_write_fence_generation', $5, true)",
        )
        .bind(lease.community_id.to_string())
        .bind(lease.id.to_string())
        .bind(&lease.owner)
        .bind(lease.generation.to_string())
        .bind(lease.fence_generation.to_string())
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Run one serving-lease SQL operation within `budget`, checkout included.
    ///
    /// On timeout the connection is detached and closed rather than returned:
    /// its protocol state is unknown, so no later writer may inherit it. A
    /// commit cut off this way may still land; the row then self-expires at
    /// `lease_until` and grants nothing, as after a crash mid-operation.
    async fn bounded_serving_lease_sql<T>(
        &self,
        budget: Duration,
        operation: impl AsyncFnOnce(&mut PgConnection) -> Result<T>,
    ) -> Result<T> {
        let deadline = tokio::time::Instant::now() + budget;
        let mut connection = crate::observability::acquire_writer_until(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
            deadline,
        )
        .await?;
        match tokio::time::timeout_at(deadline, operation(&mut connection)).await {
            Ok(result) => result,
            Err(_) => {
                drop(connection.detach());
                Err(sqlx::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "serving write lease SQL exceeded its deadline",
                ))
                .into())
            }
        }
    }

    /// Acquire a durable, expiring lease for an external serving side effect.
    ///
    /// The short transaction shares the same advisory lock as the destructive
    /// fence. The fence therefore orders after all acquisitions that began
    /// first, changes lifecycle state, then refuses every later acquisition.
    pub async fn acquire_serving_write_lease(
        &self,
        community: CommunityId,
        operation: &str,
        owner: &str,
        lease_duration: Duration,
    ) -> Result<ServingWriteLease> {
        self.acquire_attributed_serving_write_lease(
            community,
            operation,
            owner,
            lease_duration,
            None,
        )
        .await
    }

    async fn acquire_attributed_serving_write_lease(
        &self,
        community: CommunityId,
        operation: &str,
        owner: &str,
        lease_duration: Duration,
        actor: Option<&[u8]>,
    ) -> Result<ServingWriteLease> {
        let lease_seconds = i64::try_from(lease_duration.as_secs()).unwrap_or(i64::MAX);
        self.bounded_serving_lease_sql(SERVING_WRITE_LEASE_SQL_TIMEOUT, async |connection| {
            let mut tx = serving_lease_transaction(connection).await?;
            // Admit under the same shared lock as ordinary serving writes.
            // The lease INSERT remains in this transaction and rechecks active
            // state after admission, so a fence cannot interleave.
            guard_community_write(&mut tx, community).await?;
            let row = sqlx::query(
                "INSERT INTO community_serving_write_leases \
             (id, community_id, operation, owner, fence_generation, lease_until, actor_pubkey) \
             SELECT $6, id, $2, $3, deletion_fence_generation, \
                    now() + make_interval(secs => $4), $5 \
             FROM communities WHERE id = $1 AND deletion_state = 'active' \
               AND deleted_at IS NULL \
             RETURNING id, generation, fence_generation, lease_until",
            )
            .bind(community.as_uuid())
            .bind(operation)
            .bind(owner)
            .bind(lease_seconds)
            .bind(actor)
            .bind(buzz_core::new_row_id())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                DbError::AccessDenied(format!("community {community} is write-fenced or missing"))
            })?;
            let lease = ServingWriteLease {
                id: row.try_get("id")?,
                community_id: community,
                operation: operation.to_owned(),
                owner: owner.to_owned(),
                generation: row.try_get("generation")?,
                fence_generation: row.try_get("fence_generation")?,
                lease_until: row.try_get("lease_until")?,
            };
            tx.commit().await?;
            Ok(lease)
        })
        .await
    }

    /// Renew an already-admitted external side-effect lease while the community
    /// is active or quiescing.
    ///
    /// Quiescing rejects new acquisition, but the exact existing, unexpired
    /// lease must remain renewable until its operation finishes. Otherwise the
    /// heartbeat would abandon the exclusion proof while remote I/O may still
    /// commit. Fence generation, owner, generation, expiry, and tombstone checks
    /// continue to reject stale or post-fence renewal.
    pub async fn renew_serving_write_lease(
        &self,
        lease: &mut ServingWriteLease,
        lease_duration: Duration,
    ) -> Result<()> {
        let lease_seconds = i64::try_from(lease_duration.as_secs()).unwrap_or(i64::MAX);
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        lock_community_deletion_shared(&mut tx, lease.community_id).await?;
        let lease_until: Option<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE community_serving_write_leases lease \
             SET lease_until = now() + make_interval(secs => $6), heartbeat_at = now() \
             FROM communities community \
             WHERE lease.id = $1 AND lease.community_id = $2 AND lease.owner = $3 \
               AND lease.generation = $4 AND lease.fence_generation = $5 \
               AND lease.lease_until >= now() \
               AND community.id = lease.community_id \
               AND community.deletion_state IN ('active', 'quiescing') \
               AND community.deleted_at IS NULL \
               AND community.deletion_fence_generation = lease.fence_generation \
             RETURNING lease.lease_until",
        )
        .bind(lease.id)
        .bind(lease.community_id.as_uuid())
        .bind(&lease.owner)
        .bind(lease.generation)
        .bind(lease.fence_generation)
        .bind(lease_seconds)
        .fetch_optional(&mut *tx)
        .await?;
        let lease_until = lease_until.ok_or_else(|| {
            DbError::AccessDenied(format!("stale serving write lease {}", lease.id))
        })?;
        tx.commit().await?;
        lease.lease_until = lease_until;
        Ok(())
    }

    /// Release a serving side-effect lease. A stale release is harmless.
    pub async fn release_serving_write_lease(&self, lease: &ServingWriteLease) -> Result<bool> {
        self.bounded_serving_lease_sql(SERVING_WRITE_LEASE_SQL_TIMEOUT, async |connection| {
            let mut tx = serving_lease_transaction(connection).await?;
            let deleted = sqlx::query(
                "DELETE FROM community_serving_write_leases \
             WHERE id = $1 AND community_id = $2 AND owner = $3 AND generation = $4 \
               AND fence_generation = $5",
            )
            .bind(lease.id)
            .bind(lease.community_id.as_uuid())
            .bind(&lease.owner)
            .bind(lease.generation)
            .bind(lease.fence_generation)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            Ok(deleted == 1)
        })
        .await
    }

    /// Check that an external side-effect lease remains current for finalization.
    ///
    /// A lease admitted before quiescing may renew, complete, and release; new
    /// work remains blocked, preserving an accurate drain without abandoning an
    /// admitted remote effect.
    pub async fn verify_serving_write_lease(&self, lease: &ServingWriteLease) -> Result<()> {
        self.bounded_serving_lease_sql(SERVING_WRITE_LEASE_SQL_TIMEOUT, async |connection| {
            let mut tx = serving_lease_transaction(connection).await?;
            lock_community_deletion_shared(&mut tx, lease.community_id).await?;
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM community_serving_write_leases lease \
             JOIN communities community ON community.id = lease.community_id \
             WHERE lease.id = $1 AND lease.community_id = $2 AND lease.owner = $3 \
               AND lease.generation = $4 AND lease.fence_generation = $5 \
               AND lease.lease_until >= now() \
               AND community.deleted_at IS NULL \
               AND community.deletion_state IN ('active', 'quiescing') \
               AND community.deletion_fence_generation = lease.fence_generation)",
            )
            .bind(lease.id)
            .bind(lease.community_id.as_uuid())
            .bind(&lease.owner)
            .bind(lease.generation)
            .bind(lease.fence_generation)
            .fetch_one(&mut *tx)
            .await?;
            if valid {
                tx.commit().await?;
                Ok(())
            } else {
                Err(DbError::AccessDenied(format!(
                    "stale serving write lease {}",
                    lease.id
                )))
            }
        })
        .await
    }

    /// Delete expired serving leases in a bounded batch.
    pub async fn reap_expired_serving_write_leases(&self, limit: i64) -> Result<u64> {
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        let affected = sqlx::query(
            "WITH expired AS ( \
                 SELECT id FROM community_serving_write_leases \
                 WHERE lease_until < now() ORDER BY lease_until LIMIT $1 \
                 FOR UPDATE SKIP LOCKED \
             ) DELETE FROM community_serving_write_leases lease \
               USING expired WHERE lease.id = expired.id",
        )
        .bind(limit.clamp(1, 10_000))
        .execute(&mut *connection)
        .await?
        .rows_affected();
        Ok(affected)
    }

    /// Return serving-lease counts and dead-tuple estimate for observability.
    pub async fn serving_lease_stats(&self) -> Result<ServingLeaseStats> {
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        let row = sqlx::query(
            "SELECT count(*) FILTER (WHERE lease_until >= now())::BIGINT AS active, \
                    count(*) FILTER (WHERE lease_until < now())::BIGINT AS expired, \
                    COALESCE((SELECT n_dead_tup::BIGINT FROM pg_stat_user_tables \
                              WHERE relname = 'community_serving_write_leases'), 0) AS dead_tuples \
             FROM community_serving_write_leases",
        )
        .fetch_one(&mut *connection)
        .await?;
        Ok(ServingLeaseStats {
            active: row.try_get("active")?,
            expired: row.try_get("expired")?,
            dead_tuples: row.try_get("dead_tuples")?,
        })
    }

    /// Whether a community remains active and serving-write eligible.
    pub async fn is_serving_active(&self, community: CommunityId) -> Result<bool> {
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM communities WHERE id = $1 \
             AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active')",
        )
        .bind(community.as_uuid())
        .fetch_one(&mut *connection)
        .await
        .map_err(Into::into)
    }

    async fn advance_with_checkpoint(
        &self,
        token: &LeaseToken,
        from: DeletionStage,
        to: DeletionStage,
        unit_key: &str,
        detail: serde_json::Value,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, from, generation).await?;
        advance_request_tx(&mut tx, token, from, to, Some(generation)).await?;
        checkpoint_completed_tx(&mut tx, token, from, unit_key, detail).await?;
        tx.commit().await?;
        Ok(())
    }
}

enum ManifestChunkWrite {
    Unfrozen,
    VerifiedCleanup,
}

/// Serialize chunk writes with manifest freeze on the request row. Both chunk
/// insertion and pre-freeze replacement use this check; terminal cleanup is
/// admitted only after the logical-verification stage is persisted in the same
/// transaction.
async fn guard_manifest_chunk_write(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    operation: ManifestChunkWrite,
) -> Result<()> {
    let row: Option<(String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT stage, destructive_storage_frozen_at FROM community_deletion_requests \
         WHERE id = $1 FOR UPDATE",
    )
    .bind(token.request_id)
    .fetch_optional(&mut **tx)
    .await?;
    let allowed = match (operation, row) {
        (ManifestChunkWrite::Unfrozen, Some((stage, None))) => stage == "fenced",
        (ManifestChunkWrite::VerifiedCleanup, Some((stage, _))) => {
            matches!(stage.as_str(), "logically_verified" | "retention_pending")
        }
        _ => false,
    };
    if !allowed {
        return Err(DbError::DeletionSafety(format!(
            "manifest key chunks are frozen or in the wrong stage for deletion {}",
            token.request_id
        )));
    }
    Ok(())
}

async fn lock_community_deletion(
    tx: &mut Transaction<'_, Postgres>,
    community: CommunityId,
) -> Result<()> {
    crate::observability::observe_advisory_lock(
        crate::observability::LockType::Deletion,
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(community_deletion_lock_key(community))
            .execute(&mut **tx),
    )
    .await?;
    Ok(())
}

/// The lifecycle row is locked `FOR UPDATE` in the caller's transaction.
/// Quiesce, fence, and abort also hold the community deletion advisory lock.
/// `purge_postgres` does not; its tombstone transition fails if a concurrent
/// abort won the row lock and changed the lifecycle state.
struct CommunityLifecycle {
    state: String,
    generation: i64,
    deleted_at: Option<DateTime<Utc>>,
    archived_at: Option<DateTime<Utc>>,
}

enum CommunityTransition {
    Quiesce,
    Fence,
    Tombstone {
        generation: i64,
    },
    Abort {
        restored_archived_at: Option<DateTime<Utc>>,
    },
}

async fn lock_community_lifecycle(
    tx: &mut Transaction<'_, Postgres>,
    community: CommunityId,
) -> Result<CommunityLifecycle> {
    let row = sqlx::query(
        "SELECT deletion_state, deletion_fence_generation, deleted_at, archived_at \
         FROM communities WHERE id = $1 FOR UPDATE",
    )
    .bind(community.as_uuid())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| DbError::DeletionSafety(format!("community {community} is missing")))?;
    Ok(CommunityLifecycle {
        state: row.try_get("deletion_state")?,
        generation: row.try_get("deletion_fence_generation")?,
        deleted_at: row.try_get("deleted_at")?,
        archived_at: row.try_get("archived_at")?,
    })
}

/// The sole application writer of community deletion state. The executor GUCs
/// remain for mixed-version database guards, while this state machine rejects
/// invalid transitions before issuing the UPDATE.
async fn transition_community(
    tx: &mut Transaction<'_, Postgres>,
    community: CommunityId,
    old: CommunityLifecycle,
    transition: CommunityTransition,
) -> Result<i64> {
    if old.deleted_at.is_some() {
        return Err(DbError::DeletionSafety(format!(
            "community {community} is permanently tombstoned"
        )));
    }
    // `archive` pins the community archived for every forward step; abort
    // restores the pre-deletion `archived_at` instead.
    let (new_state, generation, archive, restore_archive, tombstone) = match transition {
        CommunityTransition::Quiesce if matches!(old.state.as_str(), "active" | "quiescing") => {
            ("quiescing", old.generation, true, None, false)
        }
        CommunityTransition::Fence if old.state == "quiescing" => (
            "fenced",
            old.generation.checked_add(1).ok_or_else(|| {
                DbError::DeletionSafety("community deletion fence generation overflow".to_string())
            })?,
            true,
            None,
            false,
        ),
        CommunityTransition::Tombstone { generation }
            if old.state == "fenced" && old.generation == generation =>
        {
            ("tombstone", generation, true, None, true)
        }
        CommunityTransition::Abort {
            restored_archived_at,
        } if matches!(old.state.as_str(), "active" | "quiescing" | "fenced") => (
            "active",
            old.generation.checked_add(1).ok_or_else(|| {
                DbError::DeletionSafety("community deletion fence generation overflow".to_string())
            })?,
            false,
            restored_archived_at,
            false,
        ),
        _ => {
            return Err(DbError::DeletionSafety(format!(
                "community {community} cannot make this deletion transition from {} generation {}",
                old.state, old.generation
            )));
        }
    };
    set_executor_gucs(tx, community, generation).await?;
    let affected = sqlx::query(
        "UPDATE communities SET deletion_state = $2, deletion_fence_generation = $3, \
         archived_at = CASE WHEN $4 THEN COALESCE(archived_at, now()) ELSE $5 END, \
         deleted_at = CASE WHEN $6 THEN now() ELSE deleted_at END, \
         signing_key = CASE WHEN $6 THEN NULL ELSE signing_key END, \
         icon = CASE WHEN $6 THEN NULL ELSE icon END \
         WHERE id = $1 AND deletion_state = $7 AND deletion_fence_generation = $8",
    )
    .bind(community.as_uuid())
    .bind(new_state)
    .bind(generation)
    .bind(archive)
    .bind(restore_archive)
    .bind(tombstone)
    .bind(&old.state)
    .bind(old.generation)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if affected != 1 {
        return Err(DbError::DeletionSafety(format!(
            "community {community} changed during deletion transition"
        )));
    }
    Ok(generation)
}

/// Admit a community write inside an existing transaction.
///
/// Takes the shared community deletion lock, then requires the community to
/// be `active` and not tombstoned. Refusal is [`DbError::AccessDenied`];
/// a lock timeout surfaces as the underlying `55P03` database error. The
/// lock is transaction-scoped, so commit, rollback, or a dropped transaction
/// releases it.
pub(crate) async fn guard_community_write(
    tx: &mut Transaction<'_, Postgres>,
    community: CommunityId,
) -> Result<()> {
    match community_write_admission(tx, community).await? {
        CommunityAdmission::Active => Ok(()),
        CommunityAdmission::Fenced(state) => Err(DbError::AccessDenied(format!(
            "community {community} is write-fenced ({state})"
        ))),
        CommunityAdmission::Gone => Err(DbError::AccessDenied(format!(
            "community {community} is missing or tombstoned"
        ))),
    }
}

/// Whether a community admits writes, read under the shared deletion lock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommunityAdmission {
    /// `active` and not tombstoned.
    Active,
    /// Write-fenced by a deletion that may still be aborted.
    Fenced(String),
    /// Missing or tombstoned. Final.
    Gone,
}

/// Take the shared community deletion lock and read whether `community`
/// admits writes. The lock is held until the transaction ends.
pub(crate) async fn community_write_admission(
    tx: &mut Transaction<'_, Postgres>,
    community: CommunityId,
) -> Result<CommunityAdmission> {
    lock_community_deletion_shared(tx, community).await?;
    crate::runtime::request_deadline::limit(tx).await?;
    let state: Option<String> = sqlx::query_scalar(
        "SELECT deletion_state FROM communities WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match state {
        Some(state) if state == "active" => CommunityAdmission::Active,
        Some(state) => CommunityAdmission::Fenced(state),
        None => CommunityAdmission::Gone,
    })
}

/// Take the shared community deletion lock before an admission read.
///
/// Every caller reads lifecycle state after this returns, so the transaction
/// must be READ COMMITTED: the lock statement may pin a snapshot under
/// REPEATABLE READ/SERIALIZABLE, and a later state read would then miss a
/// fence committed while this transaction waited for the lock. The isolation
/// level is read in the same statement as the lock and refused as
/// [`DbError::AccessDenied`].
pub(crate) async fn lock_community_deletion_shared(
    tx: &mut Transaction<'_, Postgres>,
    community: CommunityId,
) -> Result<()> {
    let (_, isolation): ((), String) = crate::observability::observe_advisory_lock(
        crate::observability::LockType::Deletion,
        sqlx::query_as(
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0)), \
             current_setting('transaction_isolation')",
        )
        .bind(community_deletion_lock_key(community))
        .fetch_one(&mut **tx),
    )
    .await?;
    if isolation != "read committed" {
        tracing::error!(%isolation, %community, "deletion-lock admission requires read committed isolation");
        // AccessDenied deliberately refuses writes; the log distinguishes config errors from fences.
        return Err(DbError::AccessDenied(format!(
            "deletion-lock admission requires read committed isolation, got {isolation}"
        )));
    }
    Ok(())
}

/// Take the shared schema/destruction advisory lock for the current
/// transaction.
///
/// Transaction-scoped so every abort path — including executor death —
/// releases it. Migrations hold the exclusive session counterpart for their
/// whole run (see [`crate::migration::run_migrations`]); shared holders do
/// not block each other, so concurrent deletion executors are unaffected.
async fn lock_schema_destruction_shared(conn: &mut PgConnection) -> Result<()> {
    crate::observability::observe_advisory_lock(
        crate::observability::LockType::MigrationSchemaSafety,
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
            .execute(conn),
    )
    .await?;
    Ok(())
}

/// Live scoped tables compared with this binary's catalog.
struct CatalogDrift {
    /// Live tables this binary purges: [`EXPECTED_SCOPED_TABLES`] plus the
    /// [`PENDING_SCOPED_TABLES`] that exist.
    known: BTreeSet<String>,
    /// [`EXPECTED_SCOPED_TABLES`] that do not exist.
    missing: Vec<String>,
    /// Live tables with a `community_id` column that this binary does not list.
    unknown: Vec<String>,
}

impl CatalogDrift {
    fn error(&self) -> DbError {
        DbError::DeletionSafety(format!(
            "community deletion catalog drift (missing={}, unknown={})",
            self.missing.join(","),
            self.unknown.join(",")
        ))
    }
}

async fn catalog_drift_on(conn: &mut PgConnection) -> Result<CatalogDrift> {
    let live = live_scoped_tables_on(conn).await?;
    let missing = EXPECTED_SCOPED_TABLES
        .iter()
        .filter(|table| !live.contains(**table))
        .map(|table| (*table).to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (known, unknown): (BTreeSet<String>, BTreeSet<String>) =
        live.into_iter().partition(|table| {
            EXPECTED_SCOPED_TABLES
                .iter()
                .chain(PENDING_SCOPED_TABLES)
                .any(|listed| listed == table)
        });
    Ok(CatalogDrift {
        known,
        missing,
        unknown: unknown.into_iter().collect(),
    })
}

/// Connection-bound form of [`DeletionStore::validate_catalog`].
async fn validate_catalog_on(conn: &mut PgConnection) -> Result<()> {
    let drift = catalog_drift_on(conn).await?;
    if drift.missing.is_empty() && drift.unknown.is_empty() {
        Ok(())
    } else {
        Err(drift.error())
    }
}

/// Validate the live catalog for deletion and log the tables it skips.
///
/// Every [`EXPECTED_SCOPED_TABLES`] entry must exist, because the purge and
/// the absence proof query each one. A live table that no list names does not
/// block deletion: schema changes ship before the code that writes them, so
/// such a table has no rows yet. CI enforces that premise: migrations may not
/// add triggers (docs/database.md Rule 1) or write rows (Rule 3), so only
/// application code fills a new table. Coverage is enforced before merge too:
/// [`DeletionStore::validate_catalog`] stays exact, and
/// `deletion_catalog_lists_every_tenant_table` and
/// `migration_schema_deletion_catalog_lists_every_tenant_table` run it in CI
/// against the desired-state and migrated schemas.
///
/// Destructive transactions call this on their own transaction after taking
/// the shared schema/destruction lock, so the validated surface cannot change
/// before the transaction commits. The purge calls this once per attempt and
/// checks each batch against it with `purge_catalog_on`. `step`, `request`
/// and `community` only label the skip warning, so an operator can find which
/// deletions left rows in a skipped table once a later release lists it.
async fn deletion_catalog_on(
    conn: &mut PgConnection,
    step: &'static str,
    request: Option<Uuid>,
    community: CommunityId,
) -> Result<CatalogDrift> {
    let drift = catalog_drift_on(conn).await?;
    if !drift.missing.is_empty() {
        return Err(drift.error());
    }
    if !drift.unknown.is_empty() {
        tracing::warn!(
            step,
            request_id = request.map(tracing::field::display),
            community_id = %community,
            tables = ?drift.unknown,
            "community deletion skips tenant tables this release does not list"
        );
    }
    Ok(drift)
}

/// Check the catalog in one purge transaction against the attempt's first
/// check, which skipped and logged the unlisted tables in `skipped`. A missing
/// [`EXPECTED_SCOPED_TABLES`] entry fails closed. An unlisted table that a
/// migration added mid-purge fails the attempt with a retryable error, and the
/// next attempt's first check skips and logs it.
async fn purge_catalog_on(conn: &mut PgConnection, skipped: &[String]) -> Result<()> {
    let drift = catalog_drift_on(conn).await?;
    if !drift.missing.is_empty() {
        return Err(drift.error());
    }
    match drift.unknown.iter().find(|table| !skipped.contains(table)) {
        Some(table) => Err(DbError::InvalidData(format!(
            "tenant table {table} appeared during the purge; the next attempt skips it"
        ))),
        None => Ok(()),
    }
}

/// The [`PENDING_SCOPED_TABLES`] that exist. Call under the shared
/// schema/destruction lock so the answer holds until the transaction ends.
async fn live_pending_tables_on(conn: &mut PgConnection) -> Result<Vec<&'static str>> {
    let live = live_scoped_tables_on(conn).await?;
    Ok(PENDING_SCOPED_TABLES
        .iter()
        .copied()
        .filter(|table| live.contains(*table))
        .collect())
}

async fn live_scoped_tables_on(conn: &mut PgConnection) -> Result<BTreeSet<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT c.relname
        FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_attribute a ON a.attrelid = c.oid
        WHERE n.nspname = 'public'
          AND c.relkind IN ('r', 'p')
          AND NOT c.relispartition
          AND a.attname = 'community_id'
          AND NOT a.attisdropped
          AND c.relname != ALL($1)
        ORDER BY c.relname
        "#,
    )
    .bind(EXCLUDED_SCOPED_TABLES)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Fail closed when a community-prefix inventory has an unsafe shape.
pub fn validate_storage_manifest(manifest: &StorageManifest) -> Result<()> {
    if !matches!(manifest.version, 4 | 5) {
        return Err(DbError::DeletionSafety(format!(
            "unsupported storage manifest version {}",
            manifest.version
        )));
    }
    if manifest.prefixes.is_empty() {
        return Err(DbError::DeletionSafety(
            "storage manifest has no tenant prefixes".to_string(),
        ));
    }
    if manifest
        .prefixes
        .windows(2)
        .any(|pair| pair[0].prefix >= pair[1].prefix)
    {
        return Err(DbError::DeletionSafety(
            "storage manifest prefixes are not strictly sorted".to_string(),
        ));
    }
    for prefix in &manifest.prefixes {
        // An empty prefix would enumerate — and delete — the whole bucket.
        if prefix.prefix.is_empty() {
            return Err(DbError::DeletionSafety(
                "storage manifest contains an empty prefix".to_string(),
            ));
        }
        if prefix.keys_digest.len() != 64
            || !prefix
                .keys_digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(DbError::DeletionSafety(format!(
                "storage manifest digest for {} is not lowercase hex sha-256",
                prefix.prefix
            )));
        }
    }
    Ok(())
}

/// Verify the persisted chunk stream is exactly the frozen enumeration:
/// contiguous chunk numbers, chunks grouped by manifest prefix order, every
/// key under its chunk's prefix, and per-prefix digest/count equality.
fn validate_manifest_key_chunks(
    manifest: &StorageManifest,
    chunks: &[(i64, String, sqlx::types::Json<Vec<String>>)],
) -> Result<()> {
    let close = |summary: &PrefixManifest, digest: KeyStreamDigest| -> Result<()> {
        let (hex_digest, count) = digest.finish();
        if hex_digest != summary.keys_digest || count != summary.object_count {
            return Err(DbError::DeletionSafety(format!(
                "frozen key chunks do not match the destructive manifest for prefix {}",
                summary.prefix
            )));
        }
        Ok(())
    };
    let mut remaining = manifest.prefixes.iter();
    let mut current = remaining.next();
    let mut digest = KeyStreamDigest::new();
    for (index, (chunk_no, chunk_prefix, keys)) in chunks.iter().enumerate() {
        if *chunk_no != i64::try_from(index).unwrap_or(i64::MAX) {
            return Err(DbError::DeletionSafety(
                "frozen key chunk sequence has gaps".to_string(),
            ));
        }
        loop {
            match current {
                Some(summary) if summary.prefix == *chunk_prefix => break,
                Some(summary) => {
                    close(summary, std::mem::take(&mut digest))?;
                    current = remaining.next();
                }
                None => {
                    return Err(DbError::DeletionSafety(format!(
                        "frozen key chunk prefix {chunk_prefix} is not in the destructive manifest"
                    )));
                }
            }
        }
        if keys.0.is_empty() {
            return Err(DbError::DeletionSafety(
                "frozen key chunk is empty".to_string(),
            ));
        }
        for key in &keys.0 {
            let prefix_key = if manifest.version >= 5 {
                StorageManifestEntry::decode(key)?.key
            } else {
                key.clone()
            };
            if !prefix_key.starts_with(chunk_prefix.as_str()) {
                return Err(DbError::DeletionSafety(format!(
                    "frozen key {prefix_key} is outside its chunk prefix {chunk_prefix}"
                )));
            }
            if manifest.version >= 5 {
                digest.fold_unordered(key)?;
            } else {
                digest.fold(key)?;
            }
        }
    }
    if let Some(summary) = current {
        close(summary, digest)?;
    }
    for summary in remaining {
        close(summary, KeyStreamDigest::new())?;
    }
    Ok(())
}

async fn upsert_executor_heartbeat(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    executor_mode: &str,
    draining: bool,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO community_deletion_executor_heartbeats \
         (executor_id, mode, request_id, draining) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (executor_id) DO UPDATE SET mode = EXCLUDED.mode, \
             request_id = EXCLUDED.request_id, heartbeat_at = now(), \
             draining = EXCLUDED.draining, stopped_at = NULL",
    )
    .bind(&token.owner)
    .bind(executor_mode)
    .bind(token.request_id)
    .bind(draining)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn verify_owner_submission_lease(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
) -> Result<()> {
    let valid = sqlx::query_scalar::<_, Uuid>(
        "SELECT request.id FROM community_deletion_requests request \
         WHERE request.id = $1 AND request.community_id = $4 \
           AND request.request_origin = 'owner' AND request.stage = 'submitted' \
           AND request.acknowledgement_version = $5 \
           AND request.lease_owner = $2 AND request.lease_generation = $3 \
           AND request.lease_until >= now() AND request.blocked_at IS NULL \
         FOR UPDATE",
    )
    .bind(token.request_id)
    .bind(&token.owner)
    .bind(token.generation)
    .bind(token.community_id.as_uuid())
    .bind(OWNER_DELETION_ACKNOWLEDGEMENT_VERSION)
    .fetch_optional(&mut **tx)
    .await?;
    if valid.is_some() {
        Ok(())
    } else {
        Err(stale_lease_error(token))
    }
}

async fn verify_lease(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    stage: DeletionStage,
) -> Result<()> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM community_deletion_requests request \
         JOIN community_deletion_approvals approval ON approval.request_id = request.id \
          AND approval.community_id = request.community_id \
          AND approval.inventory_digest = request.inventory_digest \
         WHERE request.id = $1 AND request.community_id = $5 AND request.stage = $2 \
           AND request.lease_owner = $3 AND request.lease_generation = $4 \
           AND request.lease_until >= now() AND request.blocked_at IS NULL)",
    )
    .bind(token.request_id)
    .bind(stage.to_string())
    .bind(&token.owner)
    .bind(token.generation)
    .bind(token.community_id.as_uuid())
    .fetch_one(&mut **tx)
    .await?;
    if valid {
        Ok(())
    } else {
        Err(stale_lease_error(token))
    }
}

async fn verify_lease_and_fence(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    stage: DeletionStage,
    fence_generation: i64,
) -> Result<()> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM community_deletion_requests request \
         JOIN communities community ON community.id = request.community_id \
         JOIN community_deletion_approvals approval ON approval.request_id = request.id \
          AND approval.community_id = request.community_id \
          AND approval.inventory_digest = request.inventory_digest \
         WHERE request.id = $1 AND request.community_id = $6 \
           AND request.stage = $2 AND request.lease_owner = $3 \
           AND request.lease_generation = $4 AND request.lease_until >= clock_timestamp() \
           AND request.blocked_at IS NULL AND request.fence_generation = $5 \
           AND community.deletion_state IN ('fenced', 'tombstone') \
           AND community.deletion_fence_generation = $5)",
    )
    .bind(token.request_id)
    .bind(stage.to_string())
    .bind(&token.owner)
    .bind(token.generation)
    .bind(fence_generation)
    .bind(token.community_id.as_uuid())
    .fetch_one(&mut **tx)
    .await?;
    if valid {
        Ok(())
    } else {
        Err(DbError::AccessDenied(format!(
            "stale lease or fencing generation for deletion {}",
            token.request_id
        )))
    }
}

/// Lock the request row, then verify the lease and fence again. Call just
/// before a purge batch commits: a successor's claim and the heartbeat wait
/// for the commit, and a batch whose executor lost the lease rolls back.
async fn lock_lease_for_commit(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    fence_generation: i64,
) -> Result<()> {
    sqlx::query("SELECT id FROM community_deletion_requests WHERE id = $1 FOR UPDATE")
        .bind(token.request_id)
        .execute(&mut **tx)
        .await?;
    verify_lease_and_fence(tx, token, DeletionStage::BindingsRemoved, fence_generation).await
}

/// The primary-key columns after a leading `community_id`, each as a quoted
/// identifier and a quoted literal, or `None` when the table is gone or its
/// primary key does not start with `community_id`.
async fn purge_key_columns(pool: &PgPool, table: &str) -> Result<Option<Vec<(String, String)>>> {
    // scope-lint: manual: reads only pg_catalog, no tenant table
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT quote_ident(a.attname), quote_literal(a.attname) \
         FROM pg_index i \
         CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
         WHERE i.indrelid = to_regclass($1) AND i.indisprimary \
         ORDER BY k.ord",
    )
    .bind(format!("public.{table}"))
    .fetch_all(pool)
    .await?;
    Ok(match columns.split_first() {
        Some((first, rest)) if first.0 == "community_id" && !rest.is_empty() => Some(rest.to_vec()),
        _ => None,
    })
}

/// One purge batch's pick: each row's relation, `ctid` and, when walking
/// `keys`, its key as JSON. The pick binds the community as `$1`, the batch
/// size as `$2` and, `after_cursor`, the previous batch's last key as `$3`.
fn purge_pick_sql(
    table: &str,
    predicate: &str,
    keys: Option<&[(String, String)]>,
    after_cursor: bool,
    lock_rows: bool,
) -> String {
    // scope-lint: manual: {predicate} is community_id = $1, or a RELAY_ADMIN_TABLES predicate on report_community_id = $1
    let lock = if lock_rows { " FOR UPDATE" } else { "" };
    let Some(keys) = keys else {
        return format!(
            "SELECT tableoid::regclass::text, ctid::text, NULL::jsonb \
             FROM {table} WHERE {predicate} LIMIT $2{lock}"
        );
    };
    let columns = keys
        .iter()
        .map(|(column, _)| column.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let key = keys
        .iter()
        .map(|(column, name)| format!("{name}, {column}"))
        .collect::<Vec<_>>()
        .join(", ");
    let after = if after_cursor {
        let cursor = keys
            .iter()
            .map(|(column, _)| format!("(jsonb_populate_record(NULL::{table}, $3)).{column}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" AND ({columns}) > ({cursor})")
    } else {
        String::new()
    };
    format!(
        "SELECT tableoid::regclass::text, ctid::text, jsonb_build_object({key}) \
         FROM {table} WHERE {predicate}{after} ORDER BY {columns} LIMIT $2{lock}"
    )
}

/// Apply `action` to the picked rows at `ctids` in `relation` that still
/// match `predicate`, which binds the community as `$1`.
///
/// A picked row that has moved, or a reused `ctid` that now holds a row that
/// does not match, is not changed. The shortfall fails the batch, and the
/// attempt retries.
async fn change_picked_rows(
    tx: &mut Transaction<'_, Postgres>,
    action: PurgeAction<'_>,
    relation: &str,
    predicate: &str,
    community: &Uuid,
    ctids: Vec<String>,
) -> Result<u64> {
    // scope-lint: manual: adds AND {predicate}: community_id = $1, or a RELAY_ADMIN_TABLES predicate on report_community_id = $1
    let (change, set) = match action {
        PurgeAction::Delete => ("DELETE FROM", ""),
        PurgeAction::ClearProvenance { clear } => ("UPDATE", clear),
    };
    let expected = u64::try_from(ctids.len()).unwrap_or(u64::MAX);
    let sql =
        format!("{change} {relation} {set} WHERE ctid = ANY($2::text[]::tid[]) AND {predicate}");
    let affected = sqlx::query(AssertSqlSafe(sql))
        .bind(community)
        .bind(ctids)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if affected != expected {
        return Err(DbError::InvalidData(format!(
            "purge of {relation} changed {affected} of {expected} picked rows"
        )));
    }
    Ok(affected)
}

/// Clear the request's retry streak after a purge batch that changed rows.
/// The reset commits with the batch, so it holds even when the attempt ends
/// without [`DeletionStore::record_retry`] (a lost lease or a shutdown). The
/// caller holds the request row lock.
async fn reset_retry_streak_tx(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
) -> Result<()> {
    sqlx::query(
        "UPDATE community_deletion_requests SET retry_count = 0 \
         WHERE id = $1 AND retry_count <> 0",
    )
    .bind(token.request_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Add `rows` to a `stage` purge unit's checkpoint. The checkpoint stays
/// `started` until `done`. A batch that changed rows also records the lease
/// generation as `progress_generation`, so [`DeletionStore::record_retry`]
/// does not count that attempt's failure toward the retry block.
async fn checkpoint_purge_progress_tx(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    stage: DeletionStage,
    unit_key: &str,
    rows: u64,
    done: bool,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO community_deletion_checkpoints
            (request_id, stage, unit_key, status, lease_generation, detail, completed_at)
        VALUES ($1, $2, $3, CASE WHEN $6 THEN 'completed' ELSE 'started' END, $4,
                jsonb_build_object('rows', $5::bigint)
                    || CASE WHEN $5::bigint > 0
                            THEN jsonb_build_object('progress_generation', $4::bigint)
                            ELSE '{}'::jsonb END,
                CASE WHEN $6 THEN now() END)
        ON CONFLICT (request_id, stage, unit_key) DO UPDATE
        SET status = EXCLUDED.status, lease_generation = EXCLUDED.lease_generation,
            attempts = community_deletion_checkpoints.attempts
                + (EXCLUDED.lease_generation <> community_deletion_checkpoints.lease_generation)::int,
            detail = community_deletion_checkpoints.detail || EXCLUDED.detail
                || jsonb_build_object('rows',
                    COALESCE((community_deletion_checkpoints.detail->>'rows')::bigint, 0) + $5::bigint),
            error = NULL, completed_at = EXCLUDED.completed_at
        "#,
    )
    .bind(token.request_id)
    .bind(stage.to_string())
    .bind(unit_key)
    .bind(token.generation)
    .bind(i64::try_from(rows).unwrap_or(i64::MAX))
    .bind(done)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// What a purge unit does to each matching row.
#[derive(Clone, Copy)]
enum PurgeAction<'a> {
    /// Delete the row.
    Delete,
    /// Keep the operator-global row and apply `clear`, the `SET` clause that
    /// clears the column naming the source community.
    ClearProvenance { clear: &'a str },
}

/// One table's purge, checkpointed under `checkpoint`.
struct PurgeUnit<'a> {
    action: PurgeAction<'a>,
    table: &'a str,
    /// SQL condition on `table` that binds the community as `$1`.
    predicate: String,
    /// Lock picked rows, for a table that someone writes without the fence.
    lock_rows: bool,
    checkpoint: String,
}

/// Disable `statement_timeout` for the rest of `tx`.
///
/// Community deletion runs whole-tenant statements (per-table counts at
/// inventory, one `EXISTS ... WHERE community_id` per table at logical
/// verification) whose runtime scales with the tenant. Under the always-on
/// writer cap a large tenant's statement would be cancelled (57014,
/// transient), retried, and eventually blocked. The purge does not need this:
/// it runs in bounded batches ([`PURGE_BATCH_ROWS`]). Like migrations and schema destruction,
/// these paths are operator-approved and fenced; `lock_timeout` and
/// `idle_in_transaction_session_timeout` still bound them. Transaction-local,
/// so the pooled session's cap returns at commit or rollback.
async fn lift_statement_timeout(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    sqlx::query("SELECT set_config('statement_timeout', '0', true)")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn set_executor_gucs(
    tx: &mut Transaction<'_, Postgres>,
    community: CommunityId,
    generation: i64,
) -> Result<()> {
    sqlx::query(
        "SELECT set_config('buzz.deletion_executor_community', $1, true), \
                set_config('buzz.deletion_fence_generation', $2, true)",
    )
    .bind(community.to_string())
    .bind(generation.to_string())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn advance_request_tx(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    from: DeletionStage,
    to: DeletionStage,
    fence_generation: Option<i64>,
) -> Result<()> {
    if from.next() != Some(to) {
        return Err(DbError::DeletionSafety(format!(
            "illegal deletion transition {from} -> {to}"
        )));
    }
    let affected = sqlx::query(
        "UPDATE community_deletion_requests \
         SET stage = $5, fence_generation = COALESCE($6, fence_generation), \
             updated_at = now(), retry_count = 0, retry_stage = NULL, \
             last_error = NULL, last_error_at = NULL \
         WHERE id = $1 AND stage = $4 AND lease_owner = $2 \
           AND lease_generation = $3 AND lease_until >= now() AND blocked_at IS NULL",
    )
    .bind(token.request_id)
    .bind(&token.owner)
    .bind(token.generation)
    .bind(from.to_string())
    .bind(to.to_string())
    .bind(fence_generation)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if affected == 1 {
        Ok(())
    } else {
        Err(stale_lease_error(token))
    }
}

async fn checkpoint_completed_tx(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    stage: DeletionStage,
    unit_key: &str,
    detail: serde_json::Value,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO community_deletion_checkpoints
            (request_id, stage, unit_key, status, lease_generation, detail, completed_at)
        VALUES ($1, $2, $3, 'completed', $4, $5, now())
        ON CONFLICT (request_id, stage, unit_key) DO UPDATE
        SET status = 'completed', lease_generation = EXCLUDED.lease_generation,
            attempts = community_deletion_checkpoints.attempts + 1,
            detail = EXCLUDED.detail, error = NULL, completed_at = now()
        "#,
    )
    .bind(token.request_id)
    .bind(stage.to_string())
    .bind(unit_key)
    .bind(token.generation)
    .bind(detail)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn checkpoint_failed_tx(
    tx: &mut Transaction<'_, Postgres>,
    token: &LeaseToken,
    stage: DeletionStage,
    unit_key: &str,
    error: &str,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO community_deletion_checkpoints
            (request_id, stage, unit_key, status, lease_generation, error)
        VALUES ($1, $2, $3, 'failed', $4, $5)
        ON CONFLICT (request_id, stage, unit_key) DO UPDATE
        SET status = 'failed', lease_generation = EXCLUDED.lease_generation,
            attempts = community_deletion_checkpoints.attempts + 1,
            error = EXCLUDED.error, completed_at = NULL
        "#,
    )
    .bind(token.request_id)
    .bind(stage.to_string())
    .bind(unit_key)
    .bind(token.generation)
    .bind(error)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn serialize_community_id<S>(
    community: &CommunityId,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&community.to_string())
}

fn row_to_request(row: sqlx::postgres::PgRow) -> Result<DeletionRequest> {
    let community_id: Uuid = row.try_get("community_id")?;
    let digest: Option<Vec<u8>> = row.try_get("inventory_digest")?;
    Ok(DeletionRequest {
        id: row.try_get("id")?,
        community_id: CommunityId::from_uuid(community_id),
        community_host: row.try_get("community_host")?,
        stage: row.try_get::<String, _>("stage")?.parse()?,
        retry_stage: row
            .try_get::<Option<String>, _>("retry_stage")?
            .map(|stage| stage.parse())
            .transpose()?,
        requested_by: row.try_get("requested_by")?,
        request_origin: row.try_get::<String, _>("request_origin")?.parse()?,
        owner_pubkey: row.try_get("owner_pubkey")?,
        mediating_operator_pubkey: row.try_get("mediating_operator_pubkey")?,
        acknowledgement_version: row.try_get("acknowledgement_version")?,
        reason: row.try_get("reason")?,
        schema_manifest: row.try_get("schema_manifest")?,
        storage_manifest: row.try_get("storage_manifest")?,
        destructive_storage_manifest: row.try_get("destructive_storage_manifest")?,
        inventory_manifest: row.try_get("inventory_manifest")?,
        inventory_digest: digest.map(hex::encode),
        fence_generation: row.try_get("fence_generation")?,
        lease_owner: row.try_get("lease_owner")?,
        lease_generation: row.try_get("lease_generation")?,
        lease_until: row.try_get("lease_until")?,
        attempts: row.try_get("attempts")?,
        retry_count: row.try_get("retry_count")?,
        last_error: row.try_get("last_error")?,
        next_attempt_at: row.try_get("next_attempt_at")?,
        blocked_reason: row.try_get("blocked_reason")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        pre_quiesce_archived_at: row.try_get("pre_quiesce_archived_at")?,
        quiescing_started_at: row.try_get("quiescing_started_at")?,
        aborted_by: row.try_get("aborted_by")?,
        abort_reason: row.try_get("abort_reason")?,
        aborted_at: row.try_get("aborted_at")?,
        completed_at: row.try_get("completed_at")?,
    })
}

/// Return whether an error is the deletion store's typed ownership-loss class.
pub fn is_stale_deletion_lease(error: &DbError) -> bool {
    matches!(error, DbError::AccessDenied(message) if message.starts_with("stale deletion lease ") || message.starts_with("stale lease or fencing generation for deletion "))
}

fn stale_lease_error(token: &LeaseToken) -> DbError {
    DbError::AccessDenied(format!(
        "stale deletion lease {} owner {:?} generation {}",
        token.request_id, token.owner, token.generation
    ))
}

fn require_fence_generation(token: &LeaseToken) -> Result<i64> {
    token.fence_generation.ok_or_else(|| {
        DbError::DeletionSafety(format!(
            "deletion {} has no durable fence generation",
            token.request_id
        ))
    })
}

fn bound_text(input: &str, max: usize) -> String {
    if input.len() <= max {
        return input.to_owned();
    }
    let mut end = max;
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

/// Test fixture: take the existing community `host` to `quiescing` through the
/// store, as an executor does, with an empty frozen inventory. The request is
/// left at the stage `abort` accepts.
#[cfg(test)]
pub(crate) async fn quiesce_community_for_test(db: &Db, host: &str) -> DeletionRequest {
    let store = db.deletion_store();
    let submitted = store
        .submit(Some(host), "test-operator", Some("test deletion"), None)
        .await
        .expect("submit");
    let empty = |prefix: String| PrefixManifest {
        prefix,
        object_count: 0,
        total_bytes: 0,
        keys_digest: KeyStreamDigest::new().finish().0,
    };
    let community = submitted.community_id;
    let inventory = FrozenInventory {
        schema: store
            .inventory_schema(community)
            .await
            .expect("schema inventory"),
        storage: StorageManifest {
            version: 4,
            prefixes: vec![
                empty(format!("_meta/{community}/")),
                empty(format!("_uploads/{community}/")),
                empty(format!("repos/{community}/")),
            ],
        },
    };
    let request = store
        .freeze_inventory(submitted.id, &inventory)
        .await
        .expect("freeze inventory");
    store
        .approve(request.id, "test-approver", None)
        .await
        .expect("approve");
    let claim = store
        .claim_specific(request.id, "test-executor", DEFAULT_LEASE_DURATION)
        .await
        .expect("claim")
        .expect("won claim");
    store
        .begin_quiescing(&claim.lease)
        .await
        .expect("begin quiescing");
    claim.request
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each provenance `SET` clause clears the column the purge and the
    /// final check match on.
    #[test]
    fn provenance_clear_clauses_name_their_column() {
        for (table, column, clear) in PROVENANCE_TABLES {
            assert_eq!(clear, format!("SET {column} = NULL"), "{table}");
        }
    }

    /// The key bytes are permanent: older replicas and operator repair
    /// scripts build the same string, so any change splits the lock.
    #[test]
    fn community_deletion_lock_key_bytes_are_fixed() {
        for (id, key) in [
            (
                Uuid::nil(),
                "buzz-community-deletion:00000000-0000-0000-0000-000000000000",
            ),
            (
                Uuid::max(),
                "buzz-community-deletion:ffffffff-ffff-ffff-ffff-ffffffffffff",
            ),
            (
                Uuid::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210),
                "buzz-community-deletion:01234567-89ab-cdef-fedc-ba9876543210",
            ),
        ] {
            assert_eq!(community_deletion_lock_key(CommunityId::from_uuid(id)), key);
        }
    }

    /// A pending table is optional: never required by the catalog or the
    /// fixed purge list.
    #[test]
    fn pending_scoped_tables_are_only_optional() {
        for table in PENDING_SCOPED_TABLES {
            assert!(!EXPECTED_SCOPED_TABLES.contains(table), "{table}");
            assert!(!PURGE_SCOPED_TABLES.contains(table), "{table}");
        }
    }

    /// The purge deletes from exactly the required tables. A table that is
    /// required but not purged keeps its rows, and verification then blocks
    /// every deletion at runtime; a duplicate would purge a table twice.
    #[test]
    fn purge_list_matches_expected_tables() {
        let purged = PURGE_SCOPED_TABLES.iter().collect::<BTreeSet<_>>();
        assert_eq!(
            purged.len(),
            PURGE_SCOPED_TABLES.len(),
            "duplicate purge entry"
        );
        let expected = EXPECTED_SCOPED_TABLES.iter().collect::<BTreeSet<_>>();
        assert_eq!(
            expected.len(),
            EXPECTED_SCOPED_TABLES.len(),
            "duplicate expected entry"
        );
        assert_eq!(
            purged.difference(&expected).collect::<Vec<_>>(),
            Vec::<&&&str>::new(),
            "purged but not in EXPECTED_SCOPED_TABLES"
        );
        assert_eq!(
            expected.difference(&purged).collect::<Vec<_>>(),
            Vec::<&&&str>::new(),
            "in EXPECTED_SCOPED_TABLES but not in PURGE_SCOPED_TABLES"
        );
    }

    fn empty_prefix(prefix: &str) -> PrefixManifest {
        PrefixManifest {
            prefix: prefix.to_string(),
            object_count: 0,
            total_bytes: 0,
            keys_digest: KeyStreamDigest::new().finish().0,
        }
    }

    fn storage_manifest() -> StorageManifest {
        StorageManifest {
            version: 4,
            prefixes: vec![
                empty_prefix("_meta/c/"),
                empty_prefix("_uploads/c/"),
                empty_prefix("repos/c/"),
            ],
        }
    }

    #[test]
    fn stage_order_is_exact_and_terminal() {
        let mut stage = DeletionStage::Submitted;
        let mut seen = vec![stage];
        while let Some(next) = stage.next() {
            stage = next;
            seen.push(stage);
        }
        assert_eq!(
            seen,
            vec![
                DeletionStage::Submitted,
                DeletionStage::Inventoried,
                DeletionStage::Approved,
                DeletionStage::Fenced,
                DeletionStage::Drained,
                DeletionStage::BindingsRemoved,
                DeletionStage::PostgresPurged,
                DeletionStage::CachePurged,
                DeletionStage::LogicallyVerified,
                DeletionStage::RetentionPending,
            ]
        );
        assert!(!DeletionStage::Submitted.runnable());
        assert!(!DeletionStage::Inventoried.runnable());
        assert!(DeletionStage::Approved.runnable());
        assert!(!DeletionStage::RetentionPending.runnable());
        assert!(!DeletionStage::Aborted.runnable());
    }

    #[test]
    fn stale_lease_classifier_does_not_swallow_other_access_denials() {
        let stale = stale_lease_error(&LeaseToken {
            request_id: Uuid::new_v4(),
            owner: "owner".to_string(),
            generation: 1,
            community_id: CommunityId::from_uuid(Uuid::new_v4()),
            fence_generation: None,
        });
        assert!(is_stale_deletion_lease(&stale));
        assert!(!is_stale_deletion_lease(&DbError::AccessDenied(
            "ordinary authorization failure".to_string()
        )));
    }

    #[test]
    fn storage_manifest_shape_invariants_fail_closed() {
        assert!(validate_storage_manifest(&storage_manifest()).is_ok());

        let mut unsorted = storage_manifest();
        unsorted.prefixes.swap(0, 1);
        assert!(validate_storage_manifest(&unsorted).is_err());

        let mut whole_bucket = storage_manifest();
        whole_bucket.prefixes[0].prefix = String::new();
        assert!(validate_storage_manifest(&whole_bucket).is_err());

        let mut malformed_digest = storage_manifest();
        malformed_digest.prefixes[0].keys_digest = "not-hex".to_string();
        assert!(validate_storage_manifest(&malformed_digest).is_err());
    }

    #[test]
    fn frozen_inventory_digest_is_canonical_for_v5_manifest_entries() {
        let entry = StorageManifestEntry::new("_meta/c/a.json", "null", "object")
            .encode()
            .expect("entry");
        let mut digest = KeyStreamDigest::new();
        digest.fold_unordered(&entry).expect("fold entry");
        let (keys_digest, object_count) = digest.finish();
        let inventory = FrozenInventory {
            schema: SchemaManifest {
                scoped_tables: vec!["events".to_string()],
                row_counts: BTreeMap::from([("events".to_string(), 1)]),
                fenced_tables: vec!["events".to_string()],
            },
            storage: StorageManifest {
                version: 5,
                prefixes: vec![PrefixManifest {
                    prefix: "_meta/c/".to_string(),
                    object_count,
                    total_bytes: 4,
                    keys_digest,
                }],
            },
        };
        let digest = inventory.digest().unwrap();
        let round_tripped: FrozenInventory =
            serde_json::from_slice(&serde_json::to_vec(&inventory).unwrap()).unwrap();
        assert_eq!(digest, round_tripped.digest().unwrap());
    }

    #[test]
    fn key_stream_digest_requires_strict_order_and_is_chunking_invariant() {
        let keys = ["a/1", "a/2", "a/3"];
        let mut whole = KeyStreamDigest::new();
        for key in keys {
            whole.fold(key).expect("ascending fold");
        }
        // The digest must not depend on where chunk boundaries fall.
        let mut split = KeyStreamDigest::new();
        split.fold(keys[0]).expect("chunk one");
        split.fold(keys[1]).expect("chunk one");
        split.fold(keys[2]).expect("chunk two");
        assert_eq!(whole.finish(), split.finish());

        let mut out_of_order = KeyStreamDigest::new();
        out_of_order.fold("b").expect("first key");
        assert!(out_of_order.fold("a").is_err());
        let mut duplicate = KeyStreamDigest::new();
        duplicate.fold("a").expect("first key");
        assert!(duplicate.fold("a").is_err());
    }

    #[test]
    fn manifest_key_chunks_must_hash_to_the_frozen_summaries() {
        let keys = vec!["_meta/c/1".to_string(), "_meta/c/2".to_string()];
        let mut digest = KeyStreamDigest::new();
        for key in &keys {
            digest.fold(key).expect("fold");
        }
        let (hex_digest, count) = digest.finish();
        let mut manifest = storage_manifest();
        manifest.prefixes[0].object_count = count;
        manifest.prefixes[0].keys_digest = hex_digest;

        let chunk = |chunk_no: i64, keys: &[String]| {
            (
                chunk_no,
                "_meta/c/".to_string(),
                sqlx::types::Json(keys.to_vec()),
            )
        };
        assert!(validate_manifest_key_chunks(
            &manifest,
            &[chunk(0, &keys[..1]), chunk(1, &keys[1..])]
        )
        .is_ok());
        // Missing, reordered, or extra keys change the digest.
        assert!(validate_manifest_key_chunks(&manifest, &[chunk(0, &keys[..1])]).is_err());
        // A gap in the chunk sequence is an interrupted write, not a manifest.
        assert!(validate_manifest_key_chunks(&manifest, &[chunk(1, &keys)]).is_err());
        // A key outside its chunk's prefix must never freeze.
        let foreign = vec!["_uploads/other/1".to_string()];
        assert!(
            validate_manifest_key_chunks(&manifest, &[chunk(0, &keys), chunk(1, &foreign)])
                .is_err()
        );
        // No chunks at all only matches an all-empty manifest.
        assert!(validate_manifest_key_chunks(&manifest, &[]).is_err());
        assert!(validate_manifest_key_chunks(&storage_manifest(), &[]).is_ok());
    }

    #[test]
    fn versioned_manifest_entries_decode_and_validate_chunks() {
        let entries = vec![
            StorageManifestEntry::new("_meta/c/1", "v2", "object")
                .encode()
                .expect("entry 1"),
            StorageManifestEntry::new("_meta/c/1", "v1", "delete_marker")
                .encode()
                .expect("entry 2"),
        ];
        let mut digest = KeyStreamDigest::new();
        for entry in &entries {
            digest.fold_unordered(entry).expect("fold version entry");
        }
        let (hex_digest, count) = digest.finish();
        let mut manifest = storage_manifest();
        manifest.version = 5;
        manifest.prefixes[0].object_count = count;
        manifest.prefixes[0].keys_digest = hex_digest;

        let chunk = |entries: &[String]| {
            vec![(
                0,
                "_meta/c/".to_string(),
                sqlx::types::Json(entries.to_vec()),
            )]
        };
        // v5 freeze validation is retry-stable: a retried freeze with the
        // same canonical version-entry stream is accepted, while a drifted
        // stream is rejected.
        assert!(validate_manifest_key_chunks(&manifest, &chunk(&entries)).is_ok());
        assert!(validate_manifest_key_chunks(&manifest, &chunk(&entries)).is_ok());

        let foreign = vec![StorageManifestEntry::new("_uploads/c/1", "v1", "object")
            .encode()
            .expect("foreign entry")];
        assert!(validate_manifest_key_chunks(&manifest, &chunk(&foreign)).is_err());
        assert!(StorageManifestEntry::decode("_meta/c/1").is_err());
        assert!(StorageManifestEntry::new("_meta/c/1", "v1", "unknown")
            .encode()
            .is_err());
    }

    #[test]
    fn frozen_inventory_digest_is_stable() {
        let inventory = FrozenInventory {
            schema: SchemaManifest {
                scoped_tables: vec!["events".to_string()],
                row_counts: BTreeMap::from([("events".to_string(), 3)]),
                fenced_tables: vec!["events".to_string()],
            },
            storage: storage_manifest(),
        };
        assert_eq!(inventory.digest().unwrap(), inventory.digest().unwrap());
        assert_eq!(inventory.digest().unwrap().len(), 32);
    }

    #[test]
    fn errors_are_utf8_bounded() {
        let input = format!("{}🛸", "x".repeat(4095));
        let bounded = bound_text(&input, 4096);
        assert!(bounded.len() <= 4096);
        assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
    }
}

/// Shared `community_deletion_owner_provenance` contract cases.
///
/// The same table is asserted against the migration-upgrade schema
/// (`runtime::migration::postgres_tests`) and the desired-state bootstrap
/// schema (`postgres_tests` below), so the two schema sources cannot drift
/// into different owner-provenance guarantees.
#[cfg(test)]
pub(crate) mod owner_provenance_contract {
    use sqlx::{PgPool, Row};
    use uuid::Uuid;

    /// Constraint that must reject every malformed owner-provenance row.
    pub(crate) const CONSTRAINT: &str = "community_deletion_owner_provenance";

    const VALID_OWNER: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const VALID_OPERATOR: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    /// One rejected owner-origin row: `(case name, owner, mediator, ack, requested_by)`.
    type Case = (
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
        Option<i32>,
        &'static str,
    );

    /// Every owner-origin row the constraint must refuse.
    pub(crate) fn rejected_cases() -> Vec<Case> {
        vec![
            (
                "missing owner_pubkey",
                None,
                Some(VALID_OPERATOR),
                Some(1),
                VALID_OWNER,
            ),
            (
                "missing mediating_operator_pubkey",
                Some(VALID_OWNER),
                None,
                Some(1),
                VALID_OWNER,
            ),
            (
                "missing acknowledgement_version",
                Some(VALID_OWNER),
                Some(VALID_OPERATOR),
                None,
                VALID_OWNER,
            ),
            (
                "owner_pubkey too short",
                Some("abc"),
                Some(VALID_OPERATOR),
                Some(1),
                "abc",
            ),
            (
                "owner_pubkey uppercase hex",
                Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
                Some(VALID_OPERATOR),
                Some(1),
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            ),
            (
                "owner_pubkey non-hex",
                Some("zzzz111111111111111111111111111111111111111111111111111111111111"),
                Some(VALID_OPERATOR),
                Some(1),
                "zzzz111111111111111111111111111111111111111111111111111111111111",
            ),
            (
                "mediating_operator_pubkey too short",
                Some(VALID_OWNER),
                Some("abc"),
                Some(1),
                VALID_OWNER,
            ),
            (
                "mediating_operator_pubkey uppercase hex",
                Some(VALID_OWNER),
                Some("BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
                Some(1),
                VALID_OWNER,
            ),
            (
                "acknowledgement_version zero",
                Some(VALID_OWNER),
                Some(VALID_OPERATOR),
                Some(0),
                VALID_OWNER,
            ),
            (
                "acknowledgement_version negative",
                Some(VALID_OWNER),
                Some(VALID_OPERATOR),
                Some(-1),
                VALID_OWNER,
            ),
            (
                "requested_by is not the owner",
                Some(VALID_OWNER),
                Some(VALID_OPERATOR),
                Some(1),
                VALID_OPERATOR,
            ),
        ]
    }

    async fn seed_community(pool: &PgPool) -> Uuid {
        let host = format!("owner-provenance-{}.example", Uuid::new_v4().simple());
        sqlx::query_scalar::<_, Uuid>("INSERT INTO communities (host) VALUES ($1) RETURNING id")
            .bind(&host)
            .fetch_one(pool)
            .await
            .expect("seed owner-provenance community")
    }

    async fn insert_owner_row(
        pool: &PgPool,
        owner: Option<&str>,
        mediator: Option<&str>,
        acknowledgement: Option<i32>,
        requested_by: &str,
    ) -> Result<(), sqlx::Error> {
        let community_id = seed_community(pool).await;
        let host: String = sqlx::query("SELECT host FROM communities WHERE id = $1")
            .bind(community_id)
            .fetch_one(pool)
            .await
            .expect("seeded host")
            .try_get("host")
            .expect("host column");
        sqlx::query(
            "INSERT INTO community_deletion_requests \
             (id, community_id, community_host, requested_by, request_origin, \
              owner_pubkey, mediating_operator_pubkey, acknowledgement_version) \
             VALUES ($1, $2, $3, $4, 'owner', $5, $6, $7)",
        )
        .bind(Uuid::new_v4())
        .bind(community_id)
        .bind(host)
        .bind(requested_by)
        .bind(owner)
        .bind(mediator)
        .bind(acknowledgement)
        .execute(pool)
        .await
        .map(|_| ())
    }

    /// Assert the live schema refuses every malformed owner row and still
    /// admits a well-formed one.
    pub(crate) async fn assert_contract(pool: &PgPool) {
        for (name, owner, mediator, acknowledgement, requested_by) in rejected_cases() {
            let error = insert_owner_row(pool, owner, mediator, acknowledgement, requested_by)
                .await
                .expect_err(&format!("owner-provenance case must be rejected: {name}"));
            let constraint = error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::constraint);
            assert_eq!(
                constraint,
                Some(CONSTRAINT),
                "case {name:?} must fail {CONSTRAINT}, got: {error}"
            );
        }

        // Falsifiability: the constraint must still admit well-formed intent.
        insert_owner_row(
            pool,
            Some(VALID_OWNER),
            Some(VALID_OPERATOR),
            Some(1),
            VALID_OWNER,
        )
        .await
        .expect("well-formed owner provenance must be accepted");

        // The operator branch stays exclusive of owner columns.
        let community_id = seed_community(pool).await;
        let operator_with_owner_columns = sqlx::query(
            "INSERT INTO community_deletion_requests \
             (id, community_id, community_host, requested_by, request_origin, owner_pubkey) \
             VALUES ($1, $2, 'operator.example', 'operator', 'operator', $3)",
        )
        .bind(Uuid::new_v4())
        .bind(community_id)
        .bind(VALID_OWNER)
        .execute(pool)
        .await;
        assert_eq!(
            operator_with_owner_columns
                .expect_err("operator-origin rows must not carry owner provenance")
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::constraint),
            Some(CONSTRAINT)
        );
    }
}

#[cfg(test)]
pub(crate) mod postgres_tests {
    use super::*;
    use crate::test_support::ScratchDb;
    use crate::Scope;
    use crate::{
        relay_members::{ProvisionOwnerResult, TransferResult},
        CreateCommunityWithOwnerResult, Db, DbConfig, UnarchiveCommunityResult,
    };
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use std::str::FromStr;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn user_fences_survive_community_and_profile_deletion() {
        assert_user_fence_retention().await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_user_fences_survive_community_and_profile_deletion() {
        assert_user_fence_retention().await;
    }

    async fn assert_user_fence_retention() {
        use crate::user_deletion_fences::{self as fences, FenceIdentity};
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let human_key = nostr::Keys::generate().public_key();
        let entity = db
            .user_deletion_store()
            .submit(&human_key.to_hex(), "operator", None)
            .await
            .unwrap();
        let entities = db.entity_deletion_store();
        entities
            .approve(
                entity.id,
                "approver",
                entity.inventory_digest.as_deref().unwrap(),
            )
            .await
            .unwrap();
        let entity_lease = entities
            .claim(entity.id, "fence-worker", Duration::from_secs(300))
            .await
            .unwrap()
            .unwrap();
        let agent_key = nostr::Keys::generate().public_key();
        let human = FenceIdentity::user(human_key);
        let agent = FenceIdentity::agent(request.community_id, agent_key);
        sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
            .bind(request.community_id.as_uuid())
            .bind(human_key.to_bytes().to_vec())
            .execute(&db.pool)
            .await
            .unwrap();
        let mut tx = db.pool.begin().await.unwrap();
        fences::lock_request(&mut tx, &entity_lease).await.unwrap();
        fences::lock_exclusive(&mut tx, &[human, agent])
            .await
            .unwrap();
        let global = fences::insert(&mut tx, human, &entity_lease, None)
            .await
            .unwrap();
        let scoped = fences::insert(&mut tx, agent, &entity_lease, Some(human_key))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        sqlx::query("DELETE FROM users WHERE community_id = $1 AND pubkey = $2")
            .bind(request.community_id.as_uuid())
            .bind(human_key.to_bytes().to_vec())
            .execute(&db.pool)
            .await
            .unwrap();
        let mut tx = db.pool.begin().await.unwrap();
        assert_eq!(
            fences::find(&mut tx, human).await.unwrap(),
            Some(global.clone())
        );
        tx.commit().await.unwrap();

        store.approve(request.id, "approver", None).await.unwrap();
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .unwrap()
            .unwrap();
        store.begin_quiescing(&claim.lease).await.unwrap();
        let generation = store.fence(&claim.lease).await.unwrap();
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .unwrap();
        store.mark_drained(&token).await.unwrap();
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .unwrap();
        store.purge_postgres(&token).await.unwrap();
        // This database-only fixture models the external cache adapter's
        // completion before exercising PostgreSQL's logical-absence verifier.
        store
            .mark_cache_purged(&token, serde_json::json!({"test_cache": "empty"}))
            .await
            .unwrap();
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .unwrap();
        // Full row equality also proves that scoped restrictions were not
        // widened to global ones by clearing scope_community_id.
        let mut tx = db.pool.begin().await.unwrap();
        assert_eq!(fences::find(&mut tx, human).await.unwrap(), Some(global));
        assert_eq!(fences::find(&mut tx, agent).await.unwrap(), Some(scoped));
        tx.commit().await.unwrap();
    }

    async fn store() -> (Db, DeletionStore) {
        let db = Db::new(&DbConfig {
            database_url: crate::test_support::database_url(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect deletion test DB");
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            db.migrate().await.expect("migrate deletion test DB");
        }
        let store = db.deletion_store();
        (db, store)
    }

    /// The deletion lists name every table with a `community_id` column.
    ///
    /// Deletion skips a table no list names, so this is the check that a new
    /// tenant table is deleted: it fails the PR that adds the table, before
    /// the table reaches any deployment.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn deletion_catalog_lists_every_tenant_table() {
        assert_deletion_catalog_lists_every_tenant_table().await;
    }

    /// [`deletion_catalog_lists_every_tenant_table`] on the schema the SQLx
    /// migrations build, which deployments run.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_deletion_catalog_lists_every_tenant_table() {
        assert_deletion_catalog_lists_every_tenant_table().await;
    }

    /// `EXCLUDED_SCOPED_TABLES` hides a table from the catalog, so the list is
    /// pinned against control-plane tables written out here, not derived from
    /// either tenant manifest, and each must still exist with community
    /// provenance. A retired table stays excluded whether or not a database
    /// still has it, so it is the one exclusion that may be live or absent.
    async fn assert_deletion_catalog_lists_every_tenant_table() {
        const COMMUNITY_SCOPED_CONTROL_PLANE_TABLES: [&str; 5] = [
            "community_deletion_approvals",
            "community_deletion_requests",
            "community_serving_write_leases",
            "operator_listener_outbox",
            "product_feedback",
        ];
        const RETIRED_EXCLUDED_TABLES: [&str; 1] = ["rate_limit_violations"];
        let control_plane = BTreeSet::from(COMMUNITY_SCOPED_CONTROL_PLANE_TABLES);
        let excluded = EXCLUDED_SCOPED_TABLES
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            excluded,
            control_plane
                .iter()
                .chain(RETIRED_EXCLUDED_TABLES.iter())
                .copied()
                .collect::<BTreeSet<_>>()
        );
        for table in EXPECTED_SCOPED_TABLES.iter().chain(PURGE_SCOPED_TABLES) {
            assert!(
                !control_plane.contains(table),
                "tenant table {table} must not be excluded"
            );
        }

        let (db, store) = store().await;
        let live: BTreeSet<String> = sqlx::query_scalar(
            "SELECT c.relname FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = c.oid \
             WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p') \
               AND NOT c.relispartition AND a.attname = 'community_id' \
               AND NOT a.attisdropped",
        )
        .fetch_all(&db.pool)
        .await
        .expect("community provenance tables")
        .into_iter()
        .collect();
        for table in COMMUNITY_SCOPED_CONTROL_PLANE_TABLES {
            assert!(live.contains(table), "stale exclusion {table}");
        }
        let accounted = EXPECTED_SCOPED_TABLES
            .iter()
            .chain(COMMUNITY_SCOPED_CONTROL_PLANE_TABLES.iter())
            .chain(RETIRED_EXCLUDED_TABLES.iter())
            .map(|table| (*table).to_owned())
            .collect::<BTreeSet<_>>();
        let unlisted = live.difference(&accounted).collect::<Vec<_>>();
        assert!(
            unlisted.is_empty(),
            "community deletion does not delete {unlisted:?}: add each table to \
             EXPECTED_SCOPED_TABLES and PURGE_SCOPED_TABLES, or to \
             EXCLUDED_SCOPED_TABLES if it is control-plane data \
             (crates/buzz-db/src/store/deletion.rs, docs/database.md)"
        );
        let absent = accounted.difference(&live).collect::<Vec<_>>();
        assert!(absent.is_empty(), "listed tables do not exist: {absent:?}");
        store
            .validate_catalog()
            .await
            .expect("exact catalog matches the schema");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn desired_state_catalog_has_no_universal_fence_and_still_boots() {
        let (db, store) = store().await;
        store
            .validate_serving_catalog()
            .await
            .expect("serving startup catalog");
        store.validate_catalog().await.expect("deletion catalog");
        let retired_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_trigger WHERE NOT tgisinternal AND tgname LIKE 'community_write_fence_%'",
        )
        .fetch_one(&db.pool)
        .await
        .expect("count retired triggers");
        assert_eq!(retired_count, 0);
        let retired_function: bool = sqlx::query_scalar(
            "SELECT to_regprocedure('community_write_allowed(uuid)') IS NOT NULL",
        )
        .fetch_one(&db.pool)
        .await
        .expect("lookup retired function");
        assert!(!retired_function);
        let retired: (bool, bool, bool) = sqlx::query_as(
            "SELECT to_regprocedure('community_deletion_lock_key(uuid)') IS NOT NULL, \
             to_regprocedure('profile_name_fields(text)') IS NOT NULL, \
             EXISTS(SELECT 1 FROM pg_trigger WHERE tgname = 'communities_deletion_tombstone')",
        )
        .fetch_one(&db.pool)
        .await
        .expect("lookup retired functions and guard");
        // 0094 retired the functions; 0096 retired the tombstone trigger.
        assert_eq!(retired, (false, false, false));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_fence_objects_are_optional_for_serving_and_deletion() {
        let db = Db::new(&DbConfig {
            database_url: crate::test_support::database_url(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect isolated migration DB");
        // Stop just before the retirement migration so every current table
        // exists and the universal fence objects are still present.
        crate::migration::run_migrations_through(&db.pool, 89)
            .await
            .expect("migrate with fence objects present");
        crate::migration::add_catalog_schema_after_fence_retirement(&db.pool)
            .await
            .expect("current catalog prerequisites");
        crate::test_support::stand_in_later_expected_tables(&db.pool).await;
        let store = db.deletion_store();
        let community = db
            .ensure_configured_community(Scope::Fleet, "optional-fences.example")
            .await
            .expect("community")
            .id;
        for objects_present in [true, false] {
            if !objects_present {
                // Drop the fence objects by hand, as the retirement migration
                // will; this change itself ships no schema changes.
                sqlx::raw_sql(r#"
DROP TRIGGER IF EXISTS community_write_fence_api_tokens ON api_tokens;
DROP TRIGGER IF EXISTS community_write_fence_archived_identities ON archived_identities;
DROP TRIGGER IF EXISTS community_write_fence_artifact_heads ON artifact_heads;
DROP TRIGGER IF EXISTS community_write_fence_artifact_revisions ON artifact_revisions;
DROP TRIGGER IF EXISTS community_write_fence_audit_log ON audit_log;
DROP TRIGGER IF EXISTS community_write_fence_channel_members ON channel_members;
DROP TRIGGER IF EXISTS community_write_fence_channels ON channels;
DROP TRIGGER IF EXISTS community_write_fence_community_bans ON community_bans;
DROP TRIGGER IF EXISTS community_write_fence_community_nip_fi_issuers ON community_nip_fi_issuers;
DROP TRIGGER IF EXISTS community_write_fence_event_mentions ON event_mentions;
DROP TRIGGER IF EXISTS community_write_fence_events ON events;
DROP TRIGGER IF EXISTS community_write_fence_git_repo_names ON git_repo_names;
DROP TRIGGER IF EXISTS community_write_fence_join_policy_acceptances ON join_policy_acceptances;
DROP TRIGGER IF EXISTS community_write_fence_moderation_actions ON moderation_actions;
DROP TRIGGER IF EXISTS community_write_fence_moderation_reports ON moderation_reports;
DROP TRIGGER IF EXISTS community_write_fence_parameterized_event_watermarks ON parameterized_event_watermarks;
DROP TRIGGER IF EXISTS community_write_fence_personal_read_accounts ON personal_read_accounts;
DROP TRIGGER IF EXISTS community_write_fence_personal_read_frontiers ON personal_read_frontiers;
DROP TRIGGER IF EXISTS community_write_fence_pubkey_allowlist ON pubkey_allowlist;
DROP TRIGGER IF EXISTS community_write_fence_push_leases ON push_leases;
DROP TRIGGER IF EXISTS community_write_fence_push_match_queue ON push_match_queue;
DROP TRIGGER IF EXISTS community_write_fence_push_wake_outbox ON push_wake_outbox;
DROP TRIGGER IF EXISTS community_write_fence_reactions ON reactions;
DROP TRIGGER IF EXISTS community_write_fence_relay_invites ON relay_invites;
DROP TRIGGER IF EXISTS community_write_fence_relay_members ON relay_members;
DROP TRIGGER IF EXISTS community_write_fence_scheduled_workflow_fires ON scheduled_workflow_fires;
DROP TRIGGER IF EXISTS community_write_fence_thread_metadata ON thread_metadata;
DROP TRIGGER IF EXISTS community_write_fence_users ON users;
DROP TRIGGER IF EXISTS community_write_fence_workflow_approvals ON workflow_approvals;
DROP TRIGGER IF EXISTS community_write_fence_workflow_runs ON workflow_runs;
DROP TRIGGER IF EXISTS community_write_fence_workflows ON workflows;

DROP FUNCTION attach_community_write_fence(REGCLASS);
DROP FUNCTION enforce_community_write_fence();
DROP FUNCTION assert_community_write_allowed(UUID);
DROP FUNCTION community_write_allowed(UUID);
DROP FUNCTION community_write_fence_excluded_table(NAME);
DROP FUNCTION community_deletion_lock_key(UUID);

                "#)
                .execute(&db.pool)
                .await
                .expect("retire universal fence objects and the lock-key function");
            }
            store
                .validate_serving_catalog()
                .await
                .expect("serving startup");
            db.validate_deletion_serving_catalog_for_readiness(
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await
            .expect("readiness");
            store.validate_catalog().await.expect("deletion catalog");
            let inventory = store.inventory_schema(community).await.expect("inventory");
            assert_eq!(inventory.scoped_tables.len(), EXPECTED_SCOPED_TABLES.len());
            assert!(inventory.fenced_tables.is_empty());
            let lease = store
                .acquire_serving_write_lease(
                    community,
                    "optional_fences",
                    "test-owner",
                    DEFAULT_LEASE_DURATION,
                )
                .await
                .expect("active serving lease");
            store
                .release_serving_write_lease(&lease)
                .await
                .expect("release lease");
            db.bind_nip_fi_issuers_to_active(
                Scope::Fleet,
                &[community],
                &["https://issuer.example".to_string()],
            )
            .await
            .expect("bulk bind takes the shared deletion locks");
            let mut deletion = db.pool.begin().await.expect("begin deletion");
            lock_community_deletion(&mut deletion, community)
                .await
                .expect("exclusive deletion lock");
            deletion.rollback().await.expect("release deletion lock");
            for state in ["quiescing", "fenced", "tombstone"] {
                crate::test_support::set_deletion_state(&db.pool, *community.as_uuid(), state)
                    .await;
                assert!(
                    matches!(
                        store
                            .acquire_serving_write_lease(
                                community,
                                "denied",
                                "test-owner",
                                DEFAULT_LEASE_DURATION
                            )
                            .await,
                        Err(DbError::AccessDenied(_))
                    ),
                    "{state} must map to AccessDenied with objects_present={objects_present}"
                );
            }
            assert!(matches!(
                store
                    .acquire_serving_write_lease(
                        CommunityId::from_uuid(Uuid::new_v4()),
                        "missing",
                        "test-owner",
                        DEFAULT_LEASE_DURATION
                    )
                    .await,
                Err(DbError::AccessDenied(_))
            ));
            crate::test_support::set_deletion_state(&db.pool, *community.as_uuid(), "active").await;
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_single_table_guards_are_optional_for_serving_and_deletion() {
        let db = Db::new(&DbConfig {
            database_url: crate::test_support::database_url(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("isolated migration database");
        // Pin the pre-contract schema so this expand regression also covers
        // the old catalog after the contract migration has been added.
        crate::migration::run_migrations_through(&db.pool, 86)
            .await
            .expect("phase-one schema");
        crate::migration::add_catalog_schema_after_fence_retirement(&db.pool)
            .await
            .expect("current catalog prerequisites");
        crate::test_support::stand_in_later_expected_tables(&db.pool).await;
        let community = db
            .ensure_configured_community(Scope::Fleet, "optional-guards.example")
            .await
            .expect("active community")
            .id;
        let store = db.deletion_store();
        for objects_present in [true, false] {
            if !objects_present {
                sqlx::raw_sql(
                    r#"
DROP TRIGGER trg_channels_community_id_immutable ON channels;
DROP TRIGGER communities_deletion_tombstone ON communities;
DROP TRIGGER community_deletion_request_retargeting_guard ON community_deletion_requests;
DROP TRIGGER community_deletion_approval_removal_guard ON community_deletion_approvals;
DROP TRIGGER community_deletion_manifest_keys_guard ON community_deletion_manifest_keys;
DROP FUNCTION channels_community_id_immutable();
DROP FUNCTION enforce_community_tombstone();
DROP FUNCTION prevent_community_deletion_request_retargeting();
DROP FUNCTION prevent_community_deletion_approval_removal();
DROP FUNCTION protect_community_deletion_manifest_keys();
"#,
                )
                .execute(&db.pool)
                .await
                .expect("retire only the five single-table guards");
            }
            store
                .validate_serving_catalog()
                .await
                .expect("startup catalog");
            db.validate_deletion_serving_catalog_for_readiness(
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await
            .expect("readiness catalog");
            store.validate_catalog().await.expect("destruction catalog");
            let lease = store
                .acquire_serving_write_lease(
                    community,
                    "optional-guards",
                    "test-owner",
                    DEFAULT_LEASE_DURATION,
                )
                .await
                .expect("active admission");
            store
                .release_serving_write_lease(&lease)
                .await
                .expect("release admission");
            let (request, _) = inventoried_request(&db, &store).await;
            store
                .approve(request.id, "approver", None)
                .await
                .expect("approval");
            let claim = store
                .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
                .await
                .expect("claim")
                .expect("approved claim");
            store
                .begin_quiescing(&claim.lease)
                .await
                .expect("quiesce before fence");
            store
                .fence(&claim.lease)
                .await
                .expect("app lifecycle transition");
            assert!(
                matches!(
                    store
                        .acquire_serving_write_lease(
                            request.community_id,
                            "fenced",
                            "test-owner",
                            DEFAULT_LEASE_DURATION,
                        )
                        .await,
                    Err(DbError::AccessDenied(_))
                ),
                "fenced admission with objects_present={objects_present}"
            );
        }
    }

    /// Assert the contract catalog, including disabled copies and overloads.
    pub(crate) async fn assert_single_table_guards_retired(pool: &sqlx::PgPool) {
        let retired_triggers = [
            "trg_channels_community_id_immutable",
            "communities_deletion_tombstone",
            "community_deletion_request_retargeting_guard",
            "community_deletion_approval_removal_guard",
            "community_deletion_manifest_keys_guard",
        ];
        let retired_functions = [
            "channels_community_id_immutable",
            "enforce_community_tombstone",
            "prevent_community_deletion_request_retargeting",
            "prevent_community_deletion_approval_removal",
            "protect_community_deletion_manifest_keys",
        ];
        let remaining: Vec<String> = sqlx::query_scalar(
            "SELECT 'trigger:' || c.relname || '.' || t.tgname FROM pg_trigger t \
             JOIN pg_class c ON c.oid=t.tgrelid JOIN pg_namespace n ON n.oid=c.relnamespace \
             WHERE n.nspname='public' AND t.tgname=ANY($1) \
             UNION ALL SELECT 'function:' || p.proname FROM pg_proc p \
             JOIN pg_namespace n ON n.oid=p.pronamespace \
             WHERE n.nspname='public' AND p.proname=ANY($2) ORDER BY 1",
        )
        .bind(&retired_triggers[..])
        .bind(&retired_functions[..])
        .fetch_all(pool)
        .await
        .expect("inspect retired guard objects");
        assert!(
            remaining.is_empty(),
            "single-table guard objects remain: {remaining:?}"
        );
        let db = Db::from_pool(pool.clone());
        db.validate_deletion_serving_catalog()
            .await
            .expect("serving startup after retirement");
        db.validate_deletion_serving_catalog_for_readiness(
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .expect("readiness after retirement");
        db.validate_deletion_catalog()
            .await
            .expect("deletion catalog after retirement");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn desired_schema_single_table_guards_are_retired() {
        let (db, _) = store().await;
        assert_single_table_guards_retired(&db.pool).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_single_table_guards_are_retired() {
        let (db, _) = store().await;
        assert_single_table_guards_retired(&db.pool).await;
    }

    fn empty_prefix_manifest(prefix: String) -> PrefixManifest {
        PrefixManifest {
            prefix,
            object_count: 0,
            total_bytes: 0,
            keys_digest: KeyStreamDigest::new().finish().0,
        }
    }

    fn empty_storage_manifest(community: CommunityId) -> StorageManifest {
        StorageManifest {
            version: 4,
            prefixes: vec![
                empty_prefix_manifest(format!("_meta/{community}/")),
                empty_prefix_manifest(format!("_uploads/{community}/")),
                empty_prefix_manifest(format!("repos/{community}/")),
            ],
        }
    }

    async fn inventoried_request(
        db: &Db,
        store: &DeletionStore,
    ) -> (DeletionRequest, FrozenInventory) {
        let host = format!("deletion-{}.example", Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create community");
        let submitted = store
            .submit(Some(&host), "test-operator", Some("test deletion"), None)
            .await
            .expect("submit");
        assert_eq!(submitted.community_id, community.id);
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community.id)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(community.id),
        };
        let request = store
            .freeze_inventory(submitted.id, &inventory)
            .await
            .expect("freeze inventory");
        (request, inventory)
    }

    async fn archived_owned_community(db: &Db) -> (String, String, CommunityId) {
        let host = format!("owner-delete-{}.example", Uuid::new_v4().simple());
        let owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let CreateCommunityWithOwnerResult::Created(created) = db
            .create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create owned community")
        else {
            panic!("expected a fresh community")
        };
        db.archive_community_owned_by(Scope::Fleet, &host, &owner, "protected.example")
            .await
            .expect("archive community")
            .expect("owned community");
        (host, owner, created.id)
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn single_table_guard_channels_remain_tenant_bound() {
        let (db, _) = store().await;
        let first = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("channel-a-{}.example", Uuid::new_v4()),
            )
            .await
            .expect("first community");
        let second = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("channel-b-{}.example", Uuid::new_v4()),
            )
            .await
            .expect("second community");
        let channel = db
            .create_channel(
                Scope::Home(first.id),
                "original",
                crate::channel::ChannelType::Stream,
                crate::channel::ChannelVisibility::Open,
                None,
                &[1; 32],
                None,
            )
            .await
            .expect("create first-community channel");
        assert!(matches!(
            db.update_channel(
                Scope::Channel(second.id, channel.id),
                crate::channel::ChannelUpdate {
                    name: Some("wrong-community".to_string()),
                    ..Default::default()
                },
                &[1; 32]
            )
            .await,
            Err(DbError::ChannelNotFound(_))
        ));
        db.update_channel(
            Scope::Channel(first.id, channel.id),
            crate::channel::ChannelUpdate {
                name: Some("same-community".to_string()),
                ..Default::default()
            },
            &[1; 32],
        )
        .await
        .expect("same-community metadata update");
        let owner: Uuid = sqlx::query_scalar("SELECT community_id FROM channels WHERE id = $1")
            .bind(channel.id)
            .fetch_one(&db.pool)
            .await
            .expect("channel owner");
        assert_eq!(owner, *first.id.as_uuid());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn single_table_guard_community_lifecycle_rejects_deleted_row() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        db.set_community_icon(Scope::Home(request.community_id), Some("active-icon"))
            .await
            .expect("active community icon update");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        assert!(matches!(
            db.set_community_icon(Scope::Home(request.community_id), Some("quiescing-icon"))
                .await,
            Err(DbError::AccessDenied(_))
        ));
        sqlx::query("UPDATE communities SET deleted_at = now() WHERE id = $1")
            .bind(request.community_id.as_uuid())
            .execute(&db.pool)
            .await
            .expect("simulate malformed deleted row");
        assert!(matches!(
            store.fence(&claim.lease).await,
            Err(DbError::DeletionSafety(message)) if message.contains("permanently tombstoned")
        ));
        sqlx::query("UPDATE communities SET deleted_at = NULL WHERE id = $1")
            .bind(request.community_id.as_uuid())
            .execute(&db.pool)
            .await
            .expect("repair test fixture");
        let generation = store.fence(&claim.lease).await.expect("valid fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze empty manifest");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings removed");
        store.purge_postgres(&token).await.expect("tombstone");
        let (state, stored_generation, deleted_at): (String, i64, Option<DateTime<Utc>>) =
            sqlx::query_as(
                "SELECT deletion_state, deletion_fence_generation, deleted_at FROM communities WHERE id = $1",
            )
            .bind(request.community_id.as_uuid())
            .fetch_one(&db.pool)
            .await
            .expect("tombstone row");
        assert_eq!(state, "tombstone");
        assert_eq!(stored_generation, generation);
        assert!(deleted_at.is_some());
        assert!(store
            .abort(request.id, "operator", "too late")
            .await
            .is_err());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn single_table_guard_abort_invalidates_generation() {
        let (db, store) = store().await;
        for pre_archived in [false, true] {
            for fenced in [false, true] {
                let (request, _) = inventoried_request(&db, &store).await;
                if pre_archived {
                    sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
                        .bind(request.community_id.as_uuid())
                        .execute(&db.pool)
                        .await
                        .expect("pre-archive fixture");
                }
                let pre_quiesce_archived_at: Option<DateTime<Utc>> =
                    sqlx::query_scalar("SELECT archived_at FROM communities WHERE id = $1")
                        .bind(request.community_id.as_uuid())
                        .fetch_one(&db.pool)
                        .await
                        .expect("original archive state");
                assert_eq!(pre_quiesce_archived_at.is_some(), pre_archived);
                store
                    .approve(request.id, "approver", None)
                    .await
                    .expect("approve");
                let claim = store
                    .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
                    .await
                    .expect("claim")
                    .expect("won claim");
                store.begin_quiescing(&claim.lease).await.expect("quiesce");
                if fenced {
                    store.fence(&claim.lease).await.expect("fence");
                }
                let (state, fenced_gen): (String, i64) = sqlx::query_as(
                    "SELECT deletion_state, deletion_fence_generation FROM communities WHERE id = $1",
                )
                .bind(request.community_id.as_uuid())
                .fetch_one(&db.pool)
                .await
                .expect("pre-abort lifecycle");
                assert_eq!(state, if fenced { "fenced" } else { "quiescing" });
                assert_eq!(fenced_gen, if fenced { 1 } else { 0 });
                let aborted = store
                    .abort(request.id, "operator", "generation regression")
                    .await
                    .expect("abort through app path");
                assert_eq!(aborted.stage, DeletionStage::Aborted);
                assert_eq!(aborted.pre_quiesce_archived_at, pre_quiesce_archived_at);
                assert_eq!(aborted.fence_generation, Some(fenced_gen + 1));
                let (state, generation, archived_at, deleted_at): (
                    String,
                    i64,
                    Option<DateTime<Utc>>,
                    Option<DateTime<Utc>>,
                ) = sqlx::query_as(
                    "SELECT deletion_state, deletion_fence_generation, archived_at, deleted_at \
                         FROM communities WHERE id = $1",
                )
                .bind(request.community_id.as_uuid())
                .fetch_one(&db.pool)
                .await
                .expect("post-abort lifecycle");
                assert_eq!(state, "active");
                assert_eq!(generation, fenced_gen + 1);
                assert_eq!(archived_at, pre_quiesce_archived_at);
                assert_eq!(deleted_at, None);
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn single_table_guard_request_inventory_freeze_is_one_way() {
        let (db, store) = store().await;
        let host = format!("request-{}.example", Uuid::new_v4());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("community");
        let request = store
            .submit(Some(&host), "operator", None, None)
            .await
            .expect("submit");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community.id)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(community.id),
        };
        sqlx::query(
            "UPDATE community_deletion_requests SET inventory_frozen_at = now(), \
             inventory_digest = decode(repeat('00', 32), 'hex') WHERE id = $1",
        )
        .bind(request.id)
        .execute(&db.pool)
        .await
        .expect("simulate earlier inventory freeze");
        assert!(matches!(
            store.freeze_inventory(request.id, &inventory).await,
            Err(DbError::DeletionSafety(message)) if message.contains("unfrozen")
        ));
        sqlx::query(
            "UPDATE community_deletion_requests SET inventory_frozen_at = NULL, \
             inventory_digest = NULL WHERE id = $1",
        )
        .bind(request.id)
        .execute(&db.pool)
        .await
        .expect("repair test fixture");
        store
            .freeze_inventory(request.id, &inventory)
            .await
            .expect("first freeze");
        assert_eq!(
            store.get(request.id).await.expect("request").community_id,
            community.id
        );
        let (owner_host, owner, owner_community) = archived_owned_community(&db).await;
        let (other_host, other_owner, _) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let owner_request_id = Uuid::new_v4();
        assert!(matches!(
            store
                .admit_owner_request(&owner_host, &owner, operator, 1, owner_request_id, None)
                .await
                .expect("owner request"),
            OwnerDeletionAdmission::Accepted(_)
        ));
        assert_eq!(
            store
                .admit_owner_request(
                    &other_host,
                    &other_owner,
                    operator,
                    1,
                    owner_request_id,
                    None
                )
                .await
                .expect("retarget attempt"),
            OwnerDeletionAdmission::RequestConflict
        );

        let owner_claim = store
            .claim_specific_owner_submission(owner_request_id, "preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim owner preparation")
            .expect("owner request is preparable");
        let owner_inventory = FrozenInventory {
            schema: store
                .inventory_schema(owner_community)
                .await
                .expect("owner schema inventory"),
            storage: empty_storage_manifest(owner_community),
        };
        sqlx::query(
            "UPDATE community_deletion_requests SET inventory_frozen_at = now(), \
             inventory_digest = decode(repeat('00', 32), 'hex') WHERE id = $1",
        )
        .bind(owner_request_id)
        .execute(&db.pool)
        .await
        .expect("simulate earlier owner inventory freeze");
        assert!(matches!(
            store.complete_owner_preparation(&owner_claim.lease, &owner_inventory).await,
            Err(DbError::DeletionSafety(message)) if message.contains("unfrozen")
        ));
        let owner_request = store
            .get(owner_request_id)
            .await
            .expect("unchanged owner request");
        assert_eq!(owner_request.stage, DeletionStage::Submitted);
        assert_eq!(owner_request.inventory_digest, Some("00".repeat(32)));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM community_deletion_approvals WHERE request_id = $1",
            )
            .bind(owner_request_id)
            .fetch_one(&db.pool)
            .await
            .expect("no approval after rejected owner freeze"),
            0
        );

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        sqlx::query(
            "UPDATE community_deletion_requests SET destructive_storage_frozen_at = now() \
             WHERE id = $1",
        )
        .bind(request.id)
        .execute(&db.pool)
        .await
        .expect("simulate frozen manifest with missing JSON");
        assert!(matches!(
            store
                .freeze_destructive_storage_manifest(&token, &inventory.storage)
                .await,
            Err(DbError::DeletionSafety(message)) if message.contains("manifest changed")
        ));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn single_table_guard_approval_evidence_is_append_only() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "first", None)
            .await
            .expect("first approval");
        assert!(matches!(
            store.approve(request.id, "second", None).await,
            Err(DbError::DeletionSafety(message))
                if message == format!("deletion {} is not an unblocked inventoried request", request.id)
        ));
        let approved_by: String = sqlx::query_scalar(
            "SELECT approved_by FROM community_deletion_approvals WHERE request_id = $1",
        )
        .bind(request.id)
        .fetch_one(&db.pool)
        .await
        .expect("retained approval");
        assert_eq!(approved_by, "first");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn single_table_guard_manifest_chunks_stop_at_freeze() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        let prefix = format!("_meta/{}/", request.community_id);
        let key = format!("{prefix}{}.json", "a".repeat(64));
        store
            .append_manifest_key_chunk(&token, 0, &prefix, std::slice::from_ref(&key))
            .await
            .expect("pre-freeze append");
        let mut digest = KeyStreamDigest::new();
        digest.fold(&key).expect("fold key");
        let (hash, count) = digest.finish();
        let mut manifest = inventory.storage;
        manifest.prefixes[0].object_count = count;
        manifest.prefixes[0].keys_digest = hash;
        store
            .freeze_destructive_storage_manifest(&token, &manifest)
            .await
            .expect("freeze matching manifest");
        assert!(matches!(
            store.append_manifest_key_chunk(&token, 1, &prefix, std::slice::from_ref(&key)).await,
            Err(DbError::DeletionSafety(message)) if message.contains("frozen")
        ));
        assert!(matches!(
            store.clear_manifest_key_chunks(&token).await,
            Err(DbError::DeletionSafety(message)) if message.contains("frozen")
        ));
        assert_eq!(
            store
                .manifest_chunk_progress(request.id)
                .await
                .expect("progress"),
            (1, 0)
        );
        store.mark_drained(&token).await.expect("drained");
        store
            .mark_manifest_chunk_deleted(&token, 0, serde_json::json!({"deleted": 1}))
            .await
            .expect("one-way deleted stamp");
        assert_eq!(
            store
                .manifest_chunk_progress(request.id)
                .await
                .expect("progress"),
            (1, 1)
        );
    }

    struct AdmissionInsertGate {
        connection: sqlx::pool::PoolConnection<Postgres>,
        trigger_name: String,
        function_name: String,
        first_key: i32,
        second_key: i32,
    }

    async fn install_admission_insert_gate(db: &Db, request_id: Uuid) -> AdmissionInsertGate {
        let suffix = Uuid::new_v4().simple().to_string();
        let trigger_name = format!("owner_admission_gate_{suffix}");
        let function_name = format!("owner_admission_gate_fn_{suffix}");
        let first_key = (request_id.as_u128() as u32 & 0x7fff_ffff) as i32;
        let second_key = ((request_id.as_u128() >> 32) as u32 & 0x7fff_ffff) as i32;
        let mut connection = db.pool.acquire().await.expect("acquire gate connection");
        sqlx::query("SELECT pg_advisory_lock(712345, 193847)")
            .execute(&mut *connection)
            .await
            .expect("serialize admission gate fixtures");
        sqlx::query("SELECT pg_advisory_lock($1, $2)")
            .bind(first_key)
            .bind(second_key)
            .execute(&mut *connection)
            .await
            .expect("hold admission gate");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE FUNCTION {function_name}() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN \
               IF NEW.id = '{request_id}'::uuid THEN \
                 PERFORM pg_advisory_xact_lock({first_key}, {second_key}); \
               END IF; \
               RETURN NEW; \
             END $$"
        )))
        .execute(&db.pool)
        .await
        .expect("install admission gate function");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TRIGGER {trigger_name} BEFORE INSERT ON community_deletion_requests \
             FOR EACH ROW EXECUTE FUNCTION {function_name}()"
        )))
        .execute(&db.pool)
        .await
        .expect("install admission gate trigger");
        AdmissionInsertGate {
            connection,
            trigger_name,
            function_name,
            first_key,
            second_key,
        }
    }

    async fn wait_for_admission_gate(db: &Db, gate: &AdmissionInsertGate) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks \
                     WHERE locktype = 'advisory' AND classid = $1::oid AND objid = $2::oid \
                       AND objsubid = 2 AND NOT granted)",
                )
                .bind(gate.first_key)
                .bind(gate.second_key)
                .fetch_one(&db.pool)
                .await
                .expect("inspect admission gate");
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owner admission reached gated insert");
    }

    async fn release_admission_insert_gate(gate: &mut AdmissionInsertGate) {
        sqlx::query("SELECT pg_advisory_unlock($1, $2)")
            .bind(gate.first_key)
            .bind(gate.second_key)
            .execute(&mut *gate.connection)
            .await
            .expect("release admission gate");
    }

    async fn remove_admission_insert_gate(db: &Db, mut gate: AdmissionInsertGate) {
        sqlx::query(AssertSqlSafe(format!(
            "DROP TRIGGER {} ON community_deletion_requests",
            gate.trigger_name
        )))
        .execute(&db.pool)
        .await
        .expect("remove admission gate trigger");
        sqlx::query(AssertSqlSafe(format!(
            "DROP FUNCTION {}()",
            gate.function_name
        )))
        .execute(&db.pool)
        .await
        .expect("remove admission gate function");
        sqlx::query("SELECT pg_advisory_unlock(712345, 193847)")
            .execute(&mut *gate.connection)
            .await
            .expect("release admission fixture serialization");
    }

    struct OwnerConvergenceGate {
        connection: sqlx::pool::PoolConnection<Postgres>,
        trigger_name: String,
        function_name: String,
        first_key: i32,
        second_key: i32,
    }

    async fn install_owner_convergence_gate(
        db: &Db,
        community: CommunityId,
        owner: &str,
    ) -> OwnerConvergenceGate {
        let suffix = Uuid::new_v4().simple().to_string();
        let trigger_name = format!("a_owner_convergence_gate_{suffix}");
        let function_name = format!("owner_convergence_gate_fn_{suffix}");
        let gate_id = Uuid::new_v4();
        let first_key = (gate_id.as_u128() as u32 & 0x7fff_ffff) as i32;
        let second_key = ((gate_id.as_u128() >> 32) as u32 & 0x7fff_ffff) as i32;
        let mut connection = db.pool.acquire().await.expect("acquire gate connection");
        sqlx::query("SELECT pg_advisory_lock($1, $2)")
            .bind(first_key)
            .bind(second_key)
            .execute(&mut *connection)
            .await
            .expect("hold owner convergence gate");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE FUNCTION {function_name}() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN \
               IF NEW.community_id = '{}'::uuid AND NEW.pubkey = '{}' THEN \
                 PERFORM pg_advisory_xact_lock({first_key}, {second_key}); \
               END IF; \
               RETURN NEW; \
             END $$",
            community.as_uuid(),
            owner
        )))
        .execute(&db.pool)
        .await
        .expect("install owner convergence gate function");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TRIGGER {trigger_name} BEFORE INSERT ON relay_members \
             FOR EACH ROW EXECUTE FUNCTION {function_name}()"
        )))
        .execute(&db.pool)
        .await
        .expect("install owner convergence gate trigger");
        OwnerConvergenceGate {
            connection,
            trigger_name,
            function_name,
            first_key,
            second_key,
        }
    }

    async fn wait_for_owner_convergence_gate(db: &Db, gate: &OwnerConvergenceGate) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks \
                     WHERE locktype = 'advisory' AND classid = $1::oid AND objid = $2::oid \
                       AND objsubid = 2 AND NOT granted)",
                )
                .bind(gate.first_key)
                .bind(gate.second_key)
                .fetch_one(&db.pool)
                .await
                .expect("inspect owner convergence gate");
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owner convergence reached gated member update");
    }

    async fn release_owner_convergence_gate(gate: &mut OwnerConvergenceGate) {
        sqlx::query("SELECT pg_advisory_unlock($1, $2)")
            .bind(gate.first_key)
            .bind(gate.second_key)
            .execute(&mut *gate.connection)
            .await
            .expect("release owner convergence gate");
    }

    async fn remove_owner_convergence_gate(db: &Db, gate: OwnerConvergenceGate) {
        sqlx::query(AssertSqlSafe(format!(
            "DROP TRIGGER {} ON relay_members",
            gate.trigger_name
        )))
        .execute(&db.pool)
        .await
        .expect("remove owner convergence gate trigger");
        sqlx::query(AssertSqlSafe(format!(
            "DROP FUNCTION {}()",
            gate.function_name
        )))
        .execute(&db.pool)
        .await
        .expect("remove owner convergence gate function");
    }

    async fn contender_db(application_name: &str) -> Db {
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1 -- local test-only credentials
        let options = PgConnectOptions::from_str(&database_url)
            .expect("parse test database URL")
            .application_name(application_name);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("connect contender DB");
        Db::from_pool(pool)
    }

    async fn wait_for_contender_lock(db: &Db, application_name: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                     WHERE datname = current_database() AND application_name = $1 \
                       AND wait_event_type = 'Lock')",
                )
                .bind(application_name)
                .fetch_one(&db.pool)
                .await
                .expect("inspect contender lock");
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("contender reached community row lock");
    }

    async fn wait_for_community_lock_waiters(db: &Db, community: CommunityId, waiters: i64) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let queued: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks \
                     WHERE locktype = 'advisory' AND objsubid = 1 AND NOT granted \
                       AND ((classid::bigint << 32) | objid::bigint) \
                           = hashtextextended($1, 0)",
                )
                .bind(community_deletion_lock_key(community))
                .fetch_one(&db.pool)
                .await
                .expect("inspect community lock queue");
                if queued >= waiters {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("contenders queued on community lock");
    }

    async fn membership_roles(db: &Db, community: CommunityId) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT pubkey, role FROM relay_members WHERE community_id = $1 ORDER BY pubkey",
        )
        .bind(community.as_uuid())
        .fetch_all(&db.pool)
        .await
        .expect("read membership roles")
    }

    async fn assert_owner_admission_is_only_committed_mutation(
        db: &Db,
        community: CommunityId,
        request_id: Uuid,
    ) {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM community_deletion_requests \
                 WHERE id = $1 AND community_id = $2 AND stage = 'submitted'",
            )
            .bind(request_id)
            .bind(community.as_uuid())
            .fetch_one(&db.pool)
            .await
            .expect("count admitted request"),
            1
        );
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT archived_at IS NOT NULL FROM communities WHERE id = $1",
            )
            .bind(community.as_uuid())
            .fetch_one(&db.pool)
            .await
            .expect("read archive state"),
            "the losing mutation must not clear archive state"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_admission_requires_current_owner_and_archived_active_target() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();

        let admitted = store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit archived owner request");
        let OwnerDeletionAdmission::Accepted(request) = admitted else {
            panic!("expected accepted owner request")
        };
        assert_eq!(request.id, request_id);
        assert_eq!(request.community_id, community);
        assert_eq!(request.community_host, host);
        assert_eq!(request.stage, DeletionStage::Submitted);
        assert_eq!(request.request_origin, DeletionRequestOrigin::Owner);
        assert_eq!(request.owner_pubkey.as_deref(), Some(owner.as_str()));
        assert_eq!(request.mediating_operator_pubkey.as_deref(), Some(operator));
        assert_eq!(request.acknowledgement_version, Some(1));
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT deletion_state FROM communities WHERE id = $1")
                .bind(community.as_uuid())
                .fetch_one(&db.pool)
                .await
                .expect("community lifecycle"),
            "active",
            "admission must not prematurely quiesce the community"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_admission_rejects_non_archived_non_owner_and_stale_owner() {
        let (db, store) = store().await;
        let host = format!("owner-delete-active-{}.example", Uuid::new_v4().simple());
        let owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let replacement = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let outsider = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let CreateCommunityWithOwnerResult::Created(created) = db
            .create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        else {
            panic!("expected fresh community")
        };
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        assert_eq!(
            store
                .admit_owner_request(&host, &owner, operator, 1, Uuid::new_v4(), None)
                .await
                .expect("non-archived admission result"),
            OwnerDeletionAdmission::NotArchived
        );
        db.archive_community_owned_by(Scope::Fleet, &host, &owner, "protected.example")
            .await
            .expect("archive")
            .expect("owned community");
        assert_eq!(
            store
                .admit_owner_request(&host, &outsider, operator, 1, Uuid::new_v4(), None)
                .await
                .expect("non-owner admission result"),
            OwnerDeletionAdmission::NotFoundOrNotOwner
        );
        assert_eq!(
            db.transfer_ownership(
                Scope::Home(created.id),
                &replacement,
                &owner,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("reject archived owner rotation"),
            TransferResult::LifecycleConflict
        );
        assert!(matches!(
            store
                .admit_owner_request(&host, &owner, operator, 1, Uuid::new_v4(), None)
                .await
                .expect("current-owner admission result"),
            OwnerDeletionAdmission::Accepted(_)
        ));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_admission_rejects_legacy_co_owners_without_persisting_a_request() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let extra_owner = "f".repeat(64);
        assert!(
            extra_owner > owner,
            "extra owner must sort after the admitted owner"
        );
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'owner')",
        )
        .bind(community.as_uuid())
        .bind(&extra_owner)
        .execute(&db.pool)
        .await
        .expect("seed legacy co-owner");

        assert_eq!(
            store
                .admit_owner_request(
                    &host,
                    &owner,
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    1,
                    Uuid::new_v4(),
                    None,
                )
                .await
                .expect("legacy co-owner admission result"),
            OwnerDeletionAdmission::NotFoundOrNotOwner,
        );
        let request_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM community_deletion_requests WHERE community_id = $1",
        )
        .bind(community.as_uuid())
        .fetch_one(&db.pool)
        .await
        .expect("count deletion requests");
        assert_eq!(request_count, 0, "failed admission must not persist intent");
        assert_eq!(
            membership_roles(&db, community).await.len(),
            2,
            "failed admission must not alter either legacy owner",
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn accepted_owner_deletion_blocks_legacy_owner_convergence_without_membership_change() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let replacement = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let before = membership_roles(&db, community).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert!(matches!(
            store
                .admit_owner_request(&host, &owner, operator, 1, Uuid::new_v4(), None)
                .await
                .expect("admit owner request"),
            OwnerDeletionAdmission::Accepted(_)
        ));

        assert_eq!(
            db.provision_owner(
                Scope::Home(community),
                &replacement,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("legacy convergence result"),
            ProvisionOwnerResult::DeletionPending
        );
        assert_eq!(membership_roles(&db, community).await, before);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn same_owner_convergence_serializes_with_abort_without_deadlock() {
        let mut deadlocks = Vec::new();
        for stage in [DeletionStage::Submitted, DeletionStage::Inventoried] {
            let (db, store) = store().await;
            let (host, owner, community) = archived_owned_community(&db).await;
            let OwnerDeletionAdmission::Accepted(request) = store
                .admit_owner_request(
                    &host,
                    &owner,
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    1,
                    Uuid::new_v4(),
                    None,
                )
                .await
                .expect("admit owner deletion")
            else {
                panic!("expected accepted owner deletion")
            };
            if stage == DeletionStage::Inventoried {
                let inventory = FrozenInventory {
                    schema: store
                        .inventory_schema(community)
                        .await
                        .expect("inventory schema"),
                    storage: empty_storage_manifest(community),
                };
                let inventoried = store
                    .freeze_inventory(request.id, &inventory)
                    .await
                    .expect("freeze inventory");
                assert_eq!(inventoried.stage, DeletionStage::Inventoried);
            }

            let mut gate = install_owner_convergence_gate(&db, community, &owner).await;
            let convergence_db =
                contender_db(&format!("owner-convergence-{}", Uuid::new_v4().simple())).await;
            let converging = tokio::spawn({
                let owner = owner.clone();
                async move {
                    convergence_db
                        .provision_owner(Scope::Home(community), &owner, &nostr::Keys::generate())
                        .await
                        .map(|write| write.outcome)
                }
            });
            wait_for_owner_convergence_gate(&db, &gate).await;

            let abort_application = format!("owner-abort-{}", Uuid::new_v4().simple());
            let abort_store = contender_db(&abort_application).await.deletion_store();
            let aborting = tokio::spawn(async move {
                abort_store
                    .abort(request.id, "operator", "same-owner convergence race")
                    .await
            });
            wait_for_contender_lock(&db, &abort_application).await;
            release_owner_convergence_gate(&mut gate).await;

            let (convergence_join, abort_join) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(5), converging),
                tokio::time::timeout(Duration::from_secs(5), aborting),
            );
            remove_owner_convergence_gate(&db, gate).await;
            let convergence_result = convergence_join
                .expect("same-owner convergence must not hang")
                .expect("join same-owner convergence");
            let abort_result = abort_join
                .expect("abort must not hang")
                .expect("join abort");
            if matches!(&convergence_result, Err(DbError::Deadlock(_)))
                || matches!(&abort_result, Err(DbError::Deadlock(_)))
            {
                deadlocks.push(format!(
                    "{stage}: convergence={convergence_result:?}, abort={abort_result:?}"
                ));
                continue;
            }
            assert_eq!(
                convergence_result.expect("same-owner convergence"),
                ProvisionOwnerResult::Applied
            );
            assert_eq!(
                abort_result.expect("abort request").stage,
                DeletionStage::Aborted
            );
        }
        assert!(
            deadlocks.is_empty(),
            "same-owner convergence and abort must serialize without 40P01:\n{}",
            deadlocks.join("\n")
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_owner_admission_serializes_before_normal_transfer() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let replacement = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let before = membership_roles(&db, community).await;
        let request_id = Uuid::new_v4();
        let mut gate = install_admission_insert_gate(&db, request_id).await;
        let admission = tokio::spawn({
            let store = store.clone();
            let host = host.clone();
            let owner = owner.clone();
            async move {
                store
                    .admit_owner_request(
                        &host,
                        &owner,
                        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        1,
                        request_id,
                        None,
                    )
                    .await
            }
        });
        wait_for_admission_gate(&db, &gate).await;

        let application_name = format!("owner-transfer-{}", Uuid::new_v4().simple());
        let contender = contender_db(&application_name).await;
        let transfer = tokio::spawn({
            let owner = owner.clone();
            let replacement = replacement.clone();
            async move {
                contender
                    .transfer_ownership(
                        Scope::Home(community),
                        &replacement,
                        &owner,
                        &nostr::Keys::generate(),
                    )
                    .await
                    .map(|write| write.outcome)
            }
        });
        wait_for_contender_lock(&db, &application_name).await;
        release_admission_insert_gate(&mut gate).await;

        let admission_result = admission.await.expect("join admission").expect("admission");
        let transfer_result = transfer.await.expect("join transfer").expect("transfer");
        remove_admission_insert_gate(&db, gate).await;
        assert!(matches!(
            admission_result,
            OwnerDeletionAdmission::Accepted(_)
        ));
        assert_eq!(transfer_result, TransferResult::DeletionPending);
        assert_eq!(membership_roles(&db, community).await, before);
        assert_owner_admission_is_only_committed_mutation(&db, community, request_id).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_owner_admission_serializes_before_unarchive() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let before = membership_roles(&db, community).await;
        let request_id = Uuid::new_v4();
        let mut gate = install_admission_insert_gate(&db, request_id).await;
        let admission = tokio::spawn({
            let store = store.clone();
            let host = host.clone();
            let owner = owner.clone();
            async move {
                store
                    .admit_owner_request(
                        &host,
                        &owner,
                        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        1,
                        request_id,
                        None,
                    )
                    .await
            }
        });
        wait_for_admission_gate(&db, &gate).await;

        let application_name = format!("owner-unarchive-{}", Uuid::new_v4().simple());
        let contender = contender_db(&application_name).await;
        let unarchive = tokio::spawn({
            let host = host.clone();
            let owner = owner.clone();
            async move {
                contender
                    .unarchive_community_owned_by(Scope::Fleet, &host, &owner)
                    .await
            }
        });
        wait_for_contender_lock(&db, &application_name).await;
        release_admission_insert_gate(&mut gate).await;

        let admission_result = admission.await.expect("join admission").expect("admission");
        let unarchive_result = unarchive.await.expect("join unarchive").expect("unarchive");
        remove_admission_insert_gate(&db, gate).await;
        assert!(matches!(
            admission_result,
            OwnerDeletionAdmission::Accepted(_)
        ));
        assert_eq!(unarchive_result, UnarchiveCommunityResult::DeletionPending);
        assert_eq!(membership_roles(&db, community).await, before);
        assert_owner_admission_is_only_committed_mutation(&db, community, request_id).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_owner_admission_serializes_before_legacy_owner_rotation() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let replacement = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let before = membership_roles(&db, community).await;
        let request_id = Uuid::new_v4();
        let mut gate = install_admission_insert_gate(&db, request_id).await;
        let admission = tokio::spawn({
            let store = store.clone();
            let host = host.clone();
            let owner = owner.clone();
            async move {
                store
                    .admit_owner_request(
                        &host,
                        &owner,
                        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        1,
                        request_id,
                        None,
                    )
                    .await
            }
        });
        wait_for_admission_gate(&db, &gate).await;

        let application_name = format!("owner-legacy-{}", Uuid::new_v4().simple());
        let contender = contender_db(&application_name).await;
        let provision = tokio::spawn({
            let replacement = replacement.clone();
            async move {
                contender
                    .provision_owner(
                        Scope::Home(community),
                        &replacement,
                        &nostr::Keys::generate(),
                    )
                    .await
                    .map(|write| write.outcome)
            }
        });
        wait_for_contender_lock(&db, &application_name).await;
        release_admission_insert_gate(&mut gate).await;

        let admission_result = admission.await.expect("join admission").expect("admission");
        let provision_result = provision
            .await
            .expect("join legacy convergence")
            .expect("legacy convergence");
        remove_admission_insert_gate(&db, gate).await;
        assert!(matches!(
            admission_result,
            OwnerDeletionAdmission::Accepted(_)
        ));
        assert_eq!(provision_result, ProvisionOwnerResult::DeletionPending);
        assert_eq!(membership_roles(&db, community).await, before);
        assert_owner_admission_is_only_committed_mutation(&db, community, request_id).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_admission_replay_converges_after_stage_advancement_and_rejects_retargeting() {
        let (db, store) = store().await;
        let (host, owner, _) = archived_owned_community(&db).await;
        let (other_host, other_owner, _) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        let OwnerDeletionAdmission::Accepted(first) = store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("first admission")
        else {
            panic!("expected accepted request")
        };
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(first.community_id)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(first.community_id),
        };
        store
            .freeze_inventory(first.id, &inventory)
            .await
            .expect("advance request");

        let OwnerDeletionAdmission::Accepted(replayed) = store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("replay admission")
        else {
            panic!("expected converged replay")
        };
        assert_eq!(replayed.id, first.id);
        assert_eq!(replayed.stage, DeletionStage::Inventoried);
        assert_eq!(
            store
                .admit_owner_request(&other_host, &other_owner, operator, 1, request_id, None)
                .await
                .expect("retargeting result"),
            OwnerDeletionAdmission::RequestConflict
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_owner_admission_duplicates_return_one_stable_request() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        let (first, second) = tokio::join!(
            store.admit_owner_request(&host, &owner, operator, 1, request_id, None),
            store.admit_owner_request(&host, &owner, operator, 1, request_id, None),
        );
        let accepted_id = |result: Result<OwnerDeletionAdmission>| {
            let OwnerDeletionAdmission::Accepted(request) = result.expect("admission") else {
                panic!("expected accepted request")
            };
            request.id
        };
        assert_eq!(accepted_id(first), request_id);
        assert_eq!(accepted_id(second), request_id);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM community_deletion_requests WHERE community_id = $1 AND stage <> 'aborted'"
            )
            .bind(community.as_uuid())
            .fetch_one(&db.pool)
            .await
            .expect("active request count"),
            1
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn accepted_owner_request_blocks_unarchive_and_transfer_and_suppresses_owner_list_row() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let new_owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let OwnerDeletionAdmission::Accepted(_) = store
            .admit_owner_request(&host, &owner, operator, 1, Uuid::new_v4(), None)
            .await
            .expect("admit owner request")
        else {
            panic!("expected accepted request")
        };

        assert_eq!(
            db.unarchive_community_owned_by(Scope::Fleet, &host, &owner)
                .await
                .expect("unarchive result"),
            UnarchiveCommunityResult::DeletionPending
        );
        assert_eq!(
            db.transfer_ownership(
                Scope::Home(community),
                &new_owner,
                &owner,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("transfer result"),
            TransferResult::DeletionPending
        );
        assert!(
            db.list_communities_owned_by(Scope::Fleet, &owner)
                .await
                .expect("owner list")
                .communities
                .iter()
                .all(|row| row.id != community),
            "accepted deletion requests must not remain actionable archived rows"
        );
    }

    /// Desired-state bootstrap half of the owner-provenance contract.
    ///
    /// The migration-upgrade half lives in `runtime::migration::postgres_tests`
    /// and asserts the same shared case table.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn desired_state_schema_enforces_owner_provenance_contract() {
        let (db, _) = store().await;
        owner_provenance_contract::assert_contract(&db.pool).await;
    }

    /// Privileged recovery abort at the reversible pre-approval boundary.
    ///
    /// Owner admission has no owner-facing cancellation. When preparation
    /// cannot safely continue, an operator aborts the request; that must
    /// release the durable request fence over listing, unarchive, and owner
    /// rotation without silently unarchiving the community behind the owner.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn privileged_abort_of_submitted_owner_request_releases_the_request_fence() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let new_owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        let OwnerDeletionAdmission::Accepted(request) = store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request")
        else {
            panic!("expected accepted request")
        };
        assert_eq!(request.stage, DeletionStage::Submitted);
        assert_eq!(
            db.transfer_ownership(
                Scope::Home(community),
                &new_owner,
                &owner,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("fenced transfer"),
            TransferResult::DeletionPending
        );

        let aborted = store
            .abort(
                request_id,
                "recovery-operator",
                "owner preparation cannot continue",
            )
            .await
            .expect("privileged abort at the reversible submitted boundary");
        assert_eq!(aborted.stage, DeletionStage::Aborted);
        assert_eq!(aborted.aborted_by.as_deref(), Some("recovery-operator"));
        assert_eq!(
            db.list_communities_owned_by(Scope::Fleet, &owner)
                .await
                .expect("quota after abort")
                .quota_used,
            1,
            "abort releases the request reservation but preserved membership still counts"
        );

        // Abort reverses deletion intent, not the owner's archive decision.
        let (deletion_state, archived_at): (String, Option<DateTime<Utc>>) =
            sqlx::query_as("SELECT deletion_state, archived_at FROM communities WHERE id = $1")
                .bind(community.as_uuid())
                .fetch_one(&db.pool)
                .await
                .expect("community lifecycle after abort");
        assert_eq!(deletion_state, "active");
        assert!(
            archived_at.is_some(),
            "abort must not unarchive the community on the owner's behalf"
        );

        assert!(
            db.list_communities_owned_by(Scope::Fleet, &owner)
                .await
                .expect("owner list after abort")
                .communities
                .iter()
                .any(|row| row.id == community),
            "aborting the request must restore the owner's actionable archived row"
        );
        let UnarchiveCommunityResult::Unarchived(restored) = db
            .unarchive_community_owned_by(Scope::Fleet, &host, &owner)
            .await
            .expect("unarchive after abort")
        else {
            panic!("aborting the request must restore owner-authorized unarchive")
        };
        assert_eq!(restored.id, community);
        assert_eq!(
            db.transfer_ownership(
                Scope::Home(community),
                &new_owner,
                &owner,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("transfer after abort"),
            TransferResult::Transferred {
                previous_owner: Some(owner.clone()),
            }
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn privileged_abort_fences_a_live_owner_preparation_lease() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request");
        let claim = store
            .claim_specific_owner_submission(request_id, "preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim owner request")
            .expect("owner request is preparable");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(community),
        };
        let (lease_owner, lease_generation, lease_is_live): (Option<String>, i64, bool) =
            sqlx::query_as(
                "SELECT lease_owner, lease_generation, lease_until >= now() \
                 FROM community_deletion_requests WHERE id = $1",
            )
            .bind(request_id)
            .fetch_one(&db.pool)
            .await
            .expect("read live preparation lease");
        assert_eq!(lease_owner.as_deref(), Some("preparer"));
        assert_eq!(lease_generation, claim.lease.generation);
        assert!(lease_is_live, "preparation lease must be live before abort");

        let aborted = store
            .abort(request_id, "recovery-operator", "cancel live preparation")
            .await
            .expect("abort live preparation");
        assert_eq!(aborted.stage, DeletionStage::Aborted);
        assert_eq!(aborted.lease_generation, claim.lease.generation + 1);
        assert!(aborted.lease_owner.is_none());
        assert!(aborted.lease_until.is_none());

        let heartbeat_error = store
            .heartbeat_owner_submission(&claim.lease, "drain", DEFAULT_LEASE_DURATION, false)
            .await
            .expect_err("aborted preparation lease cannot heartbeat");
        assert!(is_stale_deletion_lease(&heartbeat_error));
        let completion_error = store
            .complete_owner_preparation(&claim.lease, &inventory)
            .await
            .expect_err("aborted preparation lease cannot approve");
        assert!(is_stale_deletion_lease(&completion_error));

        let request = store.get(request_id).await.expect("load aborted request");
        assert_eq!(request.stage, DeletionStage::Aborted);
        assert!(request.inventory_digest.is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM community_deletion_approvals WHERE request_id = $1",
            )
            .bind(request_id)
            .fetch_one(&db.pool)
            .await
            .expect("count automatic approvals"),
            0
        );
    }

    /// The reversible boundary extends through `fenced`. From `drained`
    /// onward, destruction may have begun, so abort must stay closed.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn privileged_abort_spans_only_the_reversible_pre_destruction_boundary() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        assert_eq!(request.stage, DeletionStage::Inventoried);
        let aborted = store
            .abort(request.id, "recovery-operator", "inventory needs recovery")
            .await
            .expect("privileged abort at the inventoried boundary");
        assert_eq!(aborted.stage, DeletionStage::Aborted);

        for irreversible in [
            DeletionStage::Drained,
            DeletionStage::BindingsRemoved,
            DeletionStage::PostgresPurged,
            DeletionStage::CachePurged,
            DeletionStage::LogicallyVerified,
            DeletionStage::RetentionPending,
        ] {
            let (later, _) = inventoried_request(&db, &store).await;
            sqlx::query("UPDATE community_deletion_requests SET stage = $2 WHERE id = $1")
                .bind(later.id)
                .bind(irreversible.to_string())
                .execute(&db.pool)
                .await
                .expect("advance stage");
            let error = store
                .abort(later.id, "recovery-operator", "too late")
                .await
                .expect_err("abort must stay closed after destruction begins");
            assert!(
                error.to_string().contains("cannot be aborted"),
                "unexpected error at {irreversible}: {error}"
            );
            assert_eq!(
                store.get(later.id).await.expect("unchanged request").stage,
                irreversible,
                "a refused abort must not move the request"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_claim_is_owner_only_concurrent_and_reclaimable() {
        let (db, store) = store().await;
        let (owner_host, owner, _) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        let OwnerDeletionAdmission::Accepted(owner_request) = store
            .admit_owner_request(&owner_host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request")
        else {
            panic!("expected accepted owner request")
        };
        let operator_host = format!("operator-delete-{}.example", Uuid::new_v4().simple());
        db.ensure_configured_community(Scope::Fleet, &operator_host)
            .await
            .expect("create operator community");
        let operator_request = store
            .submit(Some(&operator_host), "manual-operator", None, None)
            .await
            .expect("submit manual request");

        let (first, second) = tokio::join!(
            store.claim_specific_owner_submission(
                owner_request.id,
                "preparer-a",
                DEFAULT_LEASE_DURATION,
            ),
            store.claim_specific_owner_submission(
                owner_request.id,
                "preparer-b",
                DEFAULT_LEASE_DURATION,
            ),
        );
        let claims = [first.expect("first claim"), second.expect("second claim")];
        assert_eq!(claims.iter().filter(|claim| claim.is_some()).count(), 1);
        let claim = claims.into_iter().flatten().next().expect("one winner");
        assert_eq!(claim.request.id, owner_request.id);
        assert_eq!(claim.request.request_origin, DeletionRequestOrigin::Owner);
        assert_ne!(claim.request.id, operator_request.id);
        assert!(store
            .claim_specific_owner_submission(
                operator_request.id,
                "operator-preparer",
                DEFAULT_LEASE_DURATION,
            )
            .await
            .expect("operator request selection")
            .is_none());

        store
            .heartbeat_owner_submission(&claim.lease, "drain", DEFAULT_LEASE_DURATION, false)
            .await
            .expect("heartbeat owner preparation");
        sqlx::query(
            "UPDATE community_deletion_requests SET lease_until = now() - interval '1 second' WHERE id = $1",
        )
        .bind(owner_request.id)
        .execute(&db.pool)
        .await
        .expect("expire preparation lease");
        let successor = store
            .claim_specific_owner_submission(owner_request.id, "preparer-c", DEFAULT_LEASE_DURATION)
            .await
            .expect("reclaim expired preparation")
            .expect("expired owner preparation is reclaimable");
        assert_eq!(successor.request.id, owner_request.id);
        assert!(successor.lease.generation > claim.lease.generation);
        assert!(store
            .heartbeat_owner_submission(&claim.lease, "drain", DEFAULT_LEASE_DURATION, false)
            .await
            .is_err());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn blocked_owner_submission_cannot_be_claimed() {
        let (db, store) = store().await;
        let (host, owner, _) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request");
        sqlx::query(
            "UPDATE community_deletion_requests SET blocked_at = now(), \
             blocked_reason = 'operator hold' WHERE id = $1",
        )
        .bind(request_id)
        .execute(&db.pool)
        .await
        .expect("block owner submission before claim");

        assert!(store
            .claim_specific_owner_submission(
                request_id,
                "specific-preparer",
                DEFAULT_LEASE_DURATION
            )
            .await
            .expect("specific claim selection")
            .is_none());
        assert!(store
            .claim_next_owner_submission("next-preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("next claim selection")
            .is_none());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn blocked_claimed_owner_submission_cannot_heartbeat_or_approve() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request");
        let claim = store
            .claim_specific_owner_submission(request_id, "preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim owner request")
            .expect("owner request is preparable");
        sqlx::query(
            "UPDATE community_deletion_requests SET blocked_at = now(), \
             blocked_reason = 'operator hold' WHERE id = $1",
        )
        .bind(request_id)
        .execute(&db.pool)
        .await
        .expect("block owner submission while retaining lease");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(community),
        };

        assert!(store
            .heartbeat_owner_submission(&claim.lease, "drain", DEFAULT_LEASE_DURATION, false)
            .await
            .is_err());
        assert!(store
            .complete_owner_preparation(&claim.lease, &inventory)
            .await
            .is_err());
        assert_eq!(
            store
                .get(request_id)
                .await
                .expect("load blocked request")
                .stage,
            DeletionStage::Submitted
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM community_deletion_approvals WHERE request_id = $1",
            )
            .bind(request_id)
            .fetch_one(&db.pool)
            .await
            .expect("count automatic approvals"),
            0
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_atomically_approves_exact_inventory_and_converges() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        assert_eq!(
            db.list_communities_owned_by(Scope::Fleet, &owner)
                .await
                .expect("initial owner quota")
                .quota_used,
            1
        );
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request");
        let pending_quota = db
            .list_communities_owned_by(Scope::Fleet, &owner)
            .await
            .expect("pending owner quota");
        assert!(pending_quota.communities.is_empty());
        assert_eq!(
            pending_quota.quota_used, 1,
            "membership and incomplete request must deduplicate"
        );
        let claim = store
            .claim_specific_owner_submission(request_id, "preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim owner request")
            .expect("owner request is preparable");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(community),
        };

        let approved = store
            .complete_owner_preparation(&claim.lease, &inventory)
            .await
            .expect("complete owner preparation");
        assert_eq!(approved.stage, DeletionStage::Approved);
        assert_eq!(
            approved.inventory_digest,
            Some(hex::encode(inventory.digest().unwrap()))
        );
        let replay = store
            .complete_owner_preparation(&claim.lease, &inventory)
            .await
            .expect("ambiguous commit replay converges");
        assert_eq!(replay, approved);
        let inspection = store.inspect(request_id).await.expect("inspect approval");
        let approval = inspection.approval.expect("automatic approval evidence");
        assert_eq!(
            approval.approval_origin,
            DeletionApprovalOrigin::OwnerAutomatic
        );
        assert_eq!(approval.approved_by, operator);
        assert!(store
            .claim_specific(request_id, "other-executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("existing execution claim remains approval-bound")
            .is_none());
        store
            .verify_execution_token(&claim.lease, DeletionStage::Approved)
            .await
            .expect("retained lease is immediately execution eligible");

        let changed = FrozenInventory {
            schema: inventory.schema.clone(),
            storage: StorageManifest {
                version: inventory.storage.version,
                prefixes: inventory
                    .storage
                    .prefixes
                    .iter()
                    .cloned()
                    .map(|mut prefix| {
                        prefix.total_bytes += 1;
                        prefix
                    })
                    .collect(),
            },
        };
        assert!(store
            .complete_owner_preparation(&claim.lease, &changed)
            .await
            .is_err());

        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(
            db.list_communities_owned_by(Scope::Fleet, &owner)
                .await
                .expect("quota after membership purge")
                .quota_used,
            1,
            "the incomplete owner request must reserve the slot after membership purge"
        );
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("logical postgres verify");
        store
            .mark_logically_verified(&token, serde_json::json!({"all": true}))
            .await
            .expect("mark verified");
        assert_eq!(
            db.list_communities_owned_by(Scope::Fleet, &owner)
                .await
                .expect("quota before logical completion")
                .quota_used,
            1
        );
        store
            .mark_retention_pending(&token, serde_json::json!({"shared_cas": "retained"}))
            .await
            .expect("production terminal transition");
        assert_eq!(
            db.list_communities_owned_by(Scope::Fleet, &owner)
                .await
                .expect("quota after logical completion")
                .quota_used,
            0,
            "the production logical-completion transition releases the slot"
        );
        assert!(db
            .lookup_community_by_host_for_management(Scope::Fleet, &host)
            .await
            .expect("permanent tombstone lookup")
            .is_some());
        assert_eq!(
            db.create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
                .await
                .map(|write| write.outcome)
                .expect("recreate tombstoned host"),
            CreateCommunityWithOwnerResult::HostExists
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_rechecks_archived_current_owner_before_automatic_approval() {
        enum AuthorityDrift {
            Unarchived,
            OwnerChanged,
        }

        let mut failures = Vec::new();
        for drift in [AuthorityDrift::Unarchived, AuthorityDrift::OwnerChanged] {
            let label = match drift {
                AuthorityDrift::Unarchived => "unarchived",
                AuthorityDrift::OwnerChanged => "owner-changed",
            };
            let (db, store) = store().await;
            let (host, owner, community) = archived_owned_community(&db).await;
            let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            let request_id = Uuid::new_v4();
            store
                .admit_owner_request(&host, &owner, operator, 1, request_id, None)
                .await
                .expect("admit owner request");
            let claim = store
                .claim_specific_owner_submission(request_id, "preparer", DEFAULT_LEASE_DURATION)
                .await
                .expect("claim owner request")
                .expect("owner request is preparable");
            let inventory = FrozenInventory {
                schema: store
                    .inventory_schema(community)
                    .await
                    .expect("schema inventory"),
                storage: empty_storage_manifest(community),
            };

            match drift {
                AuthorityDrift::Unarchived => {
                    sqlx::query("UPDATE communities SET archived_at = NULL WHERE id = $1")
                        .bind(community.as_uuid())
                        .execute(&db.pool)
                        .await
                        .expect("simulate stale archive authority");
                }
                AuthorityDrift::OwnerChanged => {
                    sqlx::query(
                        "UPDATE relay_members SET role = 'member' \
                         WHERE community_id = $1 AND pubkey = $2 AND role = 'owner'",
                    )
                    .bind(community.as_uuid())
                    .bind(&owner)
                    .execute(&db.pool)
                    .await
                    .expect("simulate stale owner authority");
                }
            }

            let completion = store
                .complete_owner_preparation(&claim.lease, &inventory)
                .await;
            let request = store.get(request_id).await.expect("load request");
            let approval_count = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM community_deletion_approvals WHERE request_id = $1",
            )
            .bind(request_id)
            .fetch_one(&db.pool)
            .await
            .expect("count automatic approvals");
            if completion.is_ok()
                || request.stage != DeletionStage::Submitted
                || request.inventory_digest.is_some()
                || approval_count != 0
            {
                failures.push(format!(
                    "{label}: completion={completion:?}, stage={}, inventory_frozen={}, approvals={approval_count}",
                    request.stage,
                    request.inventory_digest.is_some(),
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "stale owner authority reached automatic approval: {failures:#?}"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum OwnerPreparationAuthorityDrift {
        ReplacedSoleOwner,
        ExtraCoOwner,
        InactiveDeletionState,
        DeletedAtSet,
    }

    async fn assert_owner_preparation_rejects_authority_drift(
        drift: OwnerPreparationAuthorityDrift,
    ) {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit sole owner's intent");
        let claim = store
            .claim_specific_owner_submission(request_id, "preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim owner submission")
            .expect("owner submission is preparable");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(community),
        };
        let extra_owner = "f".repeat(64);
        assert!(
            extra_owner > owner,
            "extra owner must sort after admitted owner"
        );

        match drift {
            OwnerPreparationAuthorityDrift::ReplacedSoleOwner => {
                sqlx::query(
                    "UPDATE relay_members SET role = 'member' \
                     WHERE community_id = $1 AND pubkey = $2 AND role = 'owner'",
                )
                .bind(community.as_uuid())
                .bind(&owner)
                .execute(&db.pool)
                .await
                .expect("remove admitted owner's authority");
                sqlx::query(
                    "INSERT INTO relay_members (community_id, pubkey, role) \
                     VALUES ($1, $2, 'owner')",
                )
                .bind(community.as_uuid())
                .bind(&extra_owner)
                .execute(&db.pool)
                .await
                .expect("install different sole owner");
            }
            OwnerPreparationAuthorityDrift::ExtraCoOwner => {
                sqlx::query(
                    "INSERT INTO relay_members (community_id, pubkey, role) \
                     VALUES ($1, $2, 'owner')",
                )
                .bind(community.as_uuid())
                .bind(&extra_owner)
                .execute(&db.pool)
                .await
                .expect("install later-sorting legacy co-owner");
            }
            OwnerPreparationAuthorityDrift::InactiveDeletionState
            | OwnerPreparationAuthorityDrift::DeletedAtSet => {
                let mut tx = db.pool.begin().await.expect("open fixture transaction");
                sqlx::query("SELECT set_config('buzz.deletion_executor_community', $1, true)")
                    .bind(community.as_uuid().to_string())
                    .execute(&mut *tx)
                    .await
                    .expect("scope fixture to this community");
                sqlx::query("SELECT set_config('buzz.deletion_fence_generation', '0', true)")
                    .execute(&mut *tx)
                    .await
                    .expect("scope fixture generation");
                let statement = match drift {
                    OwnerPreparationAuthorityDrift::InactiveDeletionState => {
                        "UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1"
                    }
                    OwnerPreparationAuthorityDrift::DeletedAtSet => {
                        "UPDATE communities SET deleted_at = now() WHERE id = $1"
                    }
                    _ => unreachable!("matched only lifecycle fixture variants"),
                };
                sqlx::query(statement)
                    .bind(community.as_uuid())
                    .execute(&mut *tx)
                    .await
                    .expect("establish independent lifecycle drift");
                tx.commit().await.expect("commit fixture drift");
            }
        }

        let current_owners: Vec<String> = sqlx::query_scalar(
            "SELECT pubkey FROM relay_members WHERE community_id = $1 AND role = 'owner' \
             ORDER BY pubkey",
        )
        .bind(community.as_uuid())
        .fetch_all(&db.pool)
        .await
        .expect("inspect current owners");
        let (archived_at, deletion_state, deleted_at): (
            Option<DateTime<Utc>>,
            String,
            Option<DateTime<Utc>>,
        ) = sqlx::query_as(
            "SELECT archived_at, deletion_state, deleted_at FROM communities WHERE id = $1",
        )
        .bind(community.as_uuid())
        .fetch_one(&db.pool)
        .await
        .expect("inspect lifecycle fixture");
        assert!(archived_at.is_some(), "archive guard must remain satisfied");
        match drift {
            OwnerPreparationAuthorityDrift::ReplacedSoleOwner => {
                assert_eq!(current_owners, vec![extra_owner]);
                assert_eq!(deletion_state, "active");
                assert!(deleted_at.is_none());
            }
            OwnerPreparationAuthorityDrift::ExtraCoOwner => {
                assert_eq!(current_owners, vec![owner, extra_owner]);
                assert_eq!(deletion_state, "active");
                assert!(deleted_at.is_none());
            }
            OwnerPreparationAuthorityDrift::InactiveDeletionState => {
                assert_eq!(current_owners, vec![owner]);
                assert_eq!(deletion_state, "quiescing");
                assert!(deleted_at.is_none());
            }
            OwnerPreparationAuthorityDrift::DeletedAtSet => {
                assert_eq!(current_owners, vec![owner]);
                assert_eq!(deletion_state, "active");
                assert!(deleted_at.is_some());
            }
        }

        let before = store
            .get(request_id)
            .await
            .expect("request before preparation");
        assert_eq!(before.stage, DeletionStage::Submitted);
        assert!(before.inventory_digest.is_none());
        let failure = store
            .complete_owner_preparation(&claim.lease, &inventory)
            .await
            .expect_err("drift must prevent automatic approval");
        assert!(
            matches!(failure, DbError::DeletionSafety(_))
                && failure.to_string().contains("sole-owner authority drifted"),
            "{failure}"
        );
        assert_eq!(
            store
                .get(request_id)
                .await
                .expect("request after rejection"),
            before
        );
        let approvals: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM community_deletion_approvals WHERE request_id = $1",
        )
        .bind(request_id)
        .fetch_one(&db.pool)
        .await
        .expect("count approvals after rejection");
        assert_eq!(approvals, 0, "no digest-bound approval may be recorded");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_rejects_different_sole_owner_before_approval() {
        assert_owner_preparation_rejects_authority_drift(
            OwnerPreparationAuthorityDrift::ReplacedSoleOwner,
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_rejects_later_co_owner_before_approval() {
        assert_owner_preparation_rejects_authority_drift(
            OwnerPreparationAuthorityDrift::ExtraCoOwner,
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_rejects_inactive_state_before_approval() {
        assert_owner_preparation_rejects_authority_drift(
            OwnerPreparationAuthorityDrift::InactiveDeletionState,
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_rejects_deleted_at_before_approval() {
        assert_owner_preparation_rejects_authority_drift(
            OwnerPreparationAuthorityDrift::DeletedAtSet,
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn stale_owner_preparation_generation_cannot_freeze_or_approve() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request");
        let stale = store
            .claim_specific_owner_submission(request_id, "stale-preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim owner request")
            .expect("owner request is preparable");
        sqlx::query(
            "UPDATE community_deletion_requests SET lease_until = now() - interval '1 second' WHERE id = $1",
        )
        .bind(stale.request.id)
        .execute(&db.pool)
        .await
        .expect("expire stale lease");
        let successor = store
            .claim_specific_owner_submission(
                request_id,
                "successor-preparer",
                DEFAULT_LEASE_DURATION,
            )
            .await
            .expect("reclaim owner request")
            .expect("expired request is reclaimable");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("schema inventory"),
            storage: empty_storage_manifest(community),
        };
        assert!(is_stale_deletion_lease(
            &store
                .complete_owner_preparation(&stale.lease, &inventory)
                .await
                .expect_err("stale generation cannot commit")
        ));
        let approved = store
            .complete_owner_preparation(&successor.lease, &inventory)
            .await
            .expect("successor commits preparation");
        assert_eq!(approved.stage, DeletionStage::Approved);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_preparation_retry_block_and_privileged_abort_are_recoverable() {
        let (db, store) = store().await;
        let (host, owner, community) = archived_owned_community(&db).await;
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let request_id = Uuid::new_v4();
        store
            .admit_owner_request(&host, &owner, operator, 1, request_id, None)
            .await
            .expect("admit owner request");
        let claim = store
            .claim_specific_owner_submission(request_id, "preparer", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim owner request")
            .expect("owner request is preparable");
        store
            .record_owner_preparation_retry(
                &claim.lease,
                "inventory",
                "temporary object-store failure",
                Duration::ZERO,
            )
            .await
            .expect("record preparation retry");
        let retried = store.get(request_id).await.expect("load retried request");
        assert_eq!(retried.retry_stage, Some(DeletionStage::Submitted));
        assert_eq!(retried.retry_count, 1);
        assert!(retried.lease_owner.is_none());

        let claim = store
            .claim_specific_owner_submission(request_id, "preparer-2", DEFAULT_LEASE_DURATION)
            .await
            .expect("reclaim owner request")
            .expect("retried request is due");
        store
            .block_owner_preparation(&claim.lease, "inventory", "unsafe storage taxonomy")
            .await
            .expect("block preparation");
        assert_eq!(
            store
                .get(request_id)
                .await
                .expect("load blocked request")
                .blocked_reason
                .as_deref(),
            Some("unsafe storage taxonomy")
        );
        let aborted = store
            .abort(
                request_id,
                "recovery-operator",
                "cannot safely enumerate storage",
            )
            .await
            .expect("abort submitted request");
        assert_eq!(aborted.stage, DeletionStage::Aborted);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT deletion_state FROM communities WHERE id = $1")
                .bind(community.as_uuid())
                .fetch_one(&db.pool)
                .await
                .expect("community lifecycle"),
            "active"
        );
        assert!(sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "SELECT archived_at FROM communities WHERE id = $1"
        )
        .bind(community.as_uuid())
        .fetch_one(&db.pool)
        .await
        .expect("community archive state")
        .is_some());
        assert!(matches!(
            store
                .admit_owner_request(&host, &owner, operator, 1, Uuid::new_v4(), None)
                .await
                .expect("fresh owner request after recovery abort"),
            OwnerDeletionAdmission::Accepted(_)
        ));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn approval_boundary_blocks_claim_until_exact_inventory_is_approved() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        assert_eq!(request.stage, DeletionStage::Inventoried);
        assert!(store
            .claim_specific(request.id, "executor-a", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim before approval")
            .is_none());

        // Row counts are frozen observational evidence. Ordinary serving
        // churn after inventory does not invalidate approval: execution fences,
        // purges, and verifies the live tenant state independently.
        db.add_to_allowlist(
            Scope::Home(request.community_id),
            &[7_u8; 32],
            &[8_u8; 32],
            None,
        )
        .await
        .expect("post-inventory serving write");
        let current_schema = store
            .inventory_schema(request.community_id)
            .await
            .expect("live schema after row churn");
        assert_eq!(
            current_schema.row_counts["pubkey_allowlist"],
            inventory.schema.row_counts["pubkey_allowlist"] + 1
        );
        assert_eq!(current_schema.scoped_tables, inventory.schema.scoped_tables);
        assert_eq!(current_schema.fenced_tables, inventory.schema.fenced_tables);

        let approved = store
            .approve(request.id, "approver-a", Some("reviewed"))
            .await
            .expect("approve");
        assert_eq!(approved.stage, DeletionStage::Approved);
        assert_eq!(
            store
                .inspect(request.id)
                .await
                .expect("inspect manual approval")
                .approval
                .expect("manual approval evidence")
                .approval_origin,
            DeletionApprovalOrigin::Operator
        );
        assert_eq!(
            approved.inventory_digest,
            Some(hex::encode(inventory.digest().unwrap()))
        );
        // No foreign key binds the approval to the request digest. Every claim
        // and lease check joins on it instead, so a tampered digest on either
        // side grants nothing.
        let digest = inventory.digest().unwrap();
        let tampers = [
            "UPDATE community_deletion_approvals SET inventory_digest = $2 WHERE request_id = $1",
            "UPDATE community_deletion_requests SET inventory_digest = $2 WHERE id = $1",
        ];
        let set_digest = |sql: &'static str, value: Vec<u8>| {
            sqlx::query(sql)
                .bind(request.id)
                .bind(value)
                .execute(&db.pool)
        };
        for sql in tampers {
            set_digest(sql, vec![0_u8; 32])
                .await
                .expect("tamper digest");
            assert!(
                store
                    .claim_specific(request.id, "executor-a", DEFAULT_LEASE_DURATION)
                    .await
                    .expect("claim with a mismatched digest")
                    .is_none(),
                "a mismatched digest must not authorize a claim: {sql}"
            );
            set_digest(sql, digest.clone())
                .await
                .expect("restore digest");
        }
        let claim = store
            .claim_specific(request.id, "executor-a", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim approved")
            .expect("matching digests authorize a claim");

        // An executor that already holds the lease loses it the same way, and
        // the failed calls leave the lease and stage as they were.
        for sql in tampers {
            let held = store.get(request.id).await.expect("held lease");
            set_digest(sql, vec![0_u8; 32])
                .await
                .expect("tamper digest");
            assert!(
                store
                    .heartbeat(&claim.lease, "worker", DEFAULT_LEASE_DURATION, false)
                    .await
                    .is_err(),
                "a mismatched digest must not renew a lease: {sql}"
            );
            assert!(
                store
                    .verify_execution_token(&claim.lease, DeletionStage::Approved)
                    .await
                    .is_err(),
                "a mismatched digest must not keep a lease valid: {sql}"
            );
            let after = store.get(request.id).await.expect("lease after rejection");
            assert_eq!(
                (after.stage, after.lease_generation, after.lease_until),
                (held.stage, held.lease_generation, held.lease_until),
                "{sql}"
            );
            set_digest(sql, digest.clone())
                .await
                .expect("restore digest");
            store
                .verify_execution_token(&claim.lease, DeletionStage::Approved)
                .await
                .expect("restored digest keeps the lease valid");
            store
                .heartbeat(&claim.lease, "worker", DEFAULT_LEASE_DURATION, false)
                .await
                .expect("restored digest renews the lease");
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn approved_request_requires_approval_and_blocked_claim_cannot_renew() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve request");
        let claim = store
            .claim_specific(request.id, "forged-executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim approved request")
            .expect("approved request is claimable");
        store
            .verify_execution_token(&claim.lease, DeletionStage::Approved)
            .await
            .expect("matching approval keeps lease valid");
        sqlx::query(
            "UPDATE community_deletion_requests \
             SET blocked_at = now(), blocked_reason = 'operator hold' WHERE id = $1",
        )
        .bind(request.id)
        .execute(&db.pool)
        .await
        .expect("block claimed request");
        assert!(
            store
                .heartbeat(&claim.lease, "worker", DEFAULT_LEASE_DURATION, false,)
                .await
                .is_err(),
            "blocked requests must not renew destructive leases"
        );

        let (forged, _) = inventoried_request(&db, &store).await;
        sqlx::query("UPDATE community_deletion_requests SET stage = 'approved' WHERE id = $1")
            .bind(forged.id)
            .execute(&db.pool)
            .await
            .expect("forge runnable stage without approval");
        assert!(store
            .claim_specific(forged.id, "forged-executor-2", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim forged request")
            .is_none());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn retry_exhaustion_blocks_only_the_consecutive_stage_and_progress_resets_it() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");

        for attempt in 1..=8 {
            let claim = store
                .claim_specific(
                    request.id,
                    &format!("executor-{attempt}"),
                    DEFAULT_LEASE_DURATION,
                )
                .await
                .expect("claim retryable request")
                .expect("request remains claimable before exhaustion");
            store
                .record_retry(
                    &claim.lease,
                    DeletionStage::Approved,
                    "dependency",
                    "dependency unavailable",
                    Duration::ZERO,
                )
                .await
                .expect("record retry");

            let observed = store.get(request.id).await.expect("load retry state");
            assert_eq!(observed.retry_count, attempt);
            assert_eq!(observed.retry_stage, Some(DeletionStage::Approved));
            assert_eq!(observed.blocked_reason.is_some(), attempt == 8);
        }
        assert!(store
            .claim_specific(request.id, "blocked-executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim blocked request")
            .is_none());

        let recovered = store
            .unblock(request.id, "operator", "dependency repaired")
            .await
            .expect("unblock exhausted request");
        assert_eq!(recovered.retry_count, 0);
        assert_eq!(recovered.retry_stage, None);
        assert!(recovered.blocked_reason.is_none());

        let claim = store
            .claim_specific(request.id, "successor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim recovered request")
            .expect("recovered request is claimable");
        store
            .begin_quiescing(&claim.lease)
            .await
            .expect("begin quiescing after recovery");
        store.fence(&claim.lease).await.expect("advance stage");
        let advanced = store.get(request.id).await.expect("load advanced request");
        assert_eq!(advanced.stage, DeletionStage::Fenced);
        assert_eq!(advanced.retry_count, 0);
        assert_eq!(advanced.retry_stage, None);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn abort_serializes_before_quiescing_without_deadlock() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        let mut gate = db.pool.begin().await.expect("begin lock gate");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(community_deletion_lock_key(request.community_id))
            .execute(&mut *gate)
            .await
            .expect("hold community lock");
        let mut request_gate = db.pool.begin().await.expect("begin request gate");
        sqlx::query("SELECT id FROM community_deletion_requests WHERE id = $1 FOR UPDATE")
            .bind(request.id)
            .execute(&mut *request_gate)
            .await
            .expect("hold request row gate");

        let abort_store = store.clone();
        let aborting = tokio::spawn(async move {
            abort_store
                .abort(request.id, "operator", "race recovery")
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !aborting.is_finished(),
            "abort must wait for the community lock"
        );
        let forward_store = store.clone();
        let lease = claim.lease.clone();
        let forwarding = tokio::spawn(async move { forward_store.begin_quiescing(&lease).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !forwarding.is_finished(),
            "forward transition must queue on the same lock"
        );
        gate.commit().await.expect("release lock gate");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !aborting.is_finished(),
            "abort must still be queued while the request row stays locked"
        );
        assert!(
            !forwarding.is_finished(),
            "quiescing must still be queued while the request row stays locked"
        );
        request_gate
            .commit()
            .await
            .expect("release request row gate");

        let aborted = tokio::time::timeout(Duration::from_secs(5), aborting)
            .await
            .expect("abort must not deadlock")
            .expect("abort task");
        let forwarding = tokio::time::timeout(Duration::from_secs(5), forwarding)
            .await
            .expect("forward transition must not deadlock")
            .expect("forward task");

        assert!(
            !matches!(&aborted, Err(DbError::Deadlock(_))),
            "abort must not report a PostgreSQL deadlock"
        );
        assert!(
            !matches!(&forwarding, Err(DbError::Deadlock(_))),
            "serialization must not report a PostgreSQL deadlock"
        );

        match (aborted, forwarding) {
            (Ok(aborted), Ok(())) => {
                assert_eq!(aborted.stage, DeletionStage::Aborted);
                let reloaded = store.get(request.id).await.expect("reload request");
                assert_eq!(reloaded.stage, DeletionStage::Aborted);
                assert!(
                    reloaded.quiescing_started_at.is_some(),
                    "successful quiescing should persist its durable intent before abort"
                );
            }
            (Ok(aborted), Err(DbError::AccessDenied(message))) => {
                assert_eq!(aborted.stage, DeletionStage::Aborted);
                assert!(
                    message.contains("stale deletion lease"),
                    "post-lock quiescing must reject a stale aborted lease: {message}"
                );
            }
            (aborted, forwarding) => panic!(
                "unexpected abort/quiesce outcome: abort={aborted:?}, forward={forwarding:?}"
            ),
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn abort_serializes_before_fence_without_deadlock() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let mut gate = db.pool.begin().await.expect("begin lock gate");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(community_deletion_lock_key(request.community_id))
            .execute(&mut *gate)
            .await
            .expect("hold community lock");

        let abort_store = store.clone();
        let aborting = tokio::spawn(async move {
            abort_store
                .abort(request.id, "operator", "race recovery")
                .await
        });
        // Postgres grants queued advisory locks in arrival order, so abort must
        // be queued before fence is spawned for the outcome to be deterministic.
        wait_for_community_lock_waiters(&db, request.community_id, 1).await;
        assert!(
            !aborting.is_finished(),
            "abort must wait for the community lock"
        );
        let forward_store = store.clone();
        let lease = claim.lease.clone();
        let forwarding = tokio::spawn(async move { forward_store.fence(&lease).await });
        wait_for_community_lock_waiters(&db, request.community_id, 2).await;
        assert!(
            !forwarding.is_finished(),
            "fence must queue on the same lock"
        );
        gate.commit().await.expect("release lock gate");

        let aborted = tokio::time::timeout(Duration::from_secs(5), aborting)
            .await
            .expect("abort must not deadlock")
            .expect("abort task")
            .expect("abort wins lock queue");
        assert_eq!(aborted.stage, DeletionStage::Aborted);
        let forward_error = tokio::time::timeout(Duration::from_secs(5), forwarding)
            .await
            .expect("fence must not deadlock")
            .expect("fence task")
            .expect_err("post-lock lease verification rejects aborted request");
        assert!(
            !matches!(&forward_error, DbError::Deadlock(_)),
            "serialization must not report a PostgreSQL deadlock"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn abort_preserves_audit_and_allows_fresh_request() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let aborted = store
            .abort(request.id, "operator", "cancel deletion")
            .await
            .expect("abort");
        assert_eq!(aborted.stage, DeletionStage::Aborted);

        let replacement = store
            .submit(
                Some(&request.community_host),
                "second-operator",
                Some("fresh review"),
                None,
            )
            .await
            .expect("submit replacement request");
        assert_ne!(replacement.id, request.id);
        assert_eq!(replacement.stage, DeletionStage::Submitted);
        assert!(replacement.inventory_digest.is_none());
        assert_eq!(
            store.get(request.id).await.expect("preserved audit").stage,
            DeletionStage::Aborted
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn preclaim_setup_failure_is_durable_without_a_lease() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let blocked = store
            .block_preclaim_setup(
                request.id,
                "pre_claim:service_setup",
                "BUZZ_S3_ENDPOINT is required",
            )
            .await
            .expect("record setup failure");
        assert_eq!(blocked.stage, DeletionStage::Approved);
        assert_eq!(
            blocked.blocked_reason.as_deref(),
            Some("BUZZ_S3_ENDPOINT is required")
        );
        assert_eq!(
            blocked.last_error.as_deref(),
            Some("BUZZ_S3_ENDPOINT is required")
        );
        assert!(blocked.lease_owner.is_none());
        let inspection = store.inspect(request.id).await.expect("inspect failure");
        let checkpoint = inspection
            .checkpoints
            .iter()
            .find(|checkpoint| checkpoint.unit_key == "pre_claim:service_setup")
            .expect("setup failure checkpoint");
        assert_eq!(checkpoint.status, "failed");
        assert_eq!(
            checkpoint.error.as_deref(),
            Some("BUZZ_S3_ENDPOINT is required")
        );
        assert_eq!(checkpoint.attempts, 1);
        assert!(checkpoint.completed_at.is_none());

        store
            .unblock(request.id, "operator", "dependency repaired")
            .await
            .expect("unblock after first setup failure");
        let blocked_again = store
            .block_preclaim_setup(
                request.id,
                "pre_claim:service_setup",
                "BUZZ_REDIS_URL is required",
            )
            .await
            .expect("record repeated setup failure");
        assert_eq!(
            blocked_again.blocked_reason.as_deref(),
            Some("BUZZ_REDIS_URL is required")
        );
        assert_eq!(
            blocked_again.last_error.as_deref(),
            Some("BUZZ_REDIS_URL is required")
        );
        let repeated = store
            .inspect(request.id)
            .await
            .expect("inspect repeated failure");
        let checkpoint = repeated
            .checkpoints
            .iter()
            .find(|checkpoint| checkpoint.unit_key == "pre_claim:service_setup")
            .expect("repeated setup failure checkpoint");
        assert_eq!(checkpoint.status, "failed");
        assert_eq!(checkpoint.attempts, 2);
        assert_eq!(
            checkpoint.error.as_deref(),
            Some("BUZZ_REDIS_URL is required")
        );
        assert_eq!(
            checkpoint
                .detail
                .get("error")
                .and_then(|value| value.as_str()),
            Some("BUZZ_REDIS_URL is required")
        );
        assert!(checkpoint.completed_at.is_none());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn operator_unblock_preserves_approval_and_records_recovery() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("approved request is claimable");
        store
            .block(
                &claim.lease,
                DeletionStage::Approved,
                "dependency",
                "operator repair required",
            )
            .await
            .expect("block request");

        assert!(store.unblock(request.id, "", "repair").await.is_err());
        let recovered = store
            .unblock(request.id, "operator", "bucket policy repaired")
            .await
            .expect("unblock after remediation");
        assert_eq!(recovered.stage, DeletionStage::Approved);
        assert!(recovered.blocked_reason.is_none());
        assert!(recovered.last_error.is_none());
        assert_eq!(recovered.inventory_digest, request.inventory_digest);
        assert_eq!(recovered.fence_generation, request.fence_generation);
        assert!(store
            .unblock(request.id, "operator", "again")
            .await
            .is_err());
        assert!(store
            .claim_specific(request.id, "successor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim recovered request")
            .is_some());

        let inspection = store.inspect(request.id).await.expect("inspect recovery");
        assert!(inspection.checkpoints.iter().any(|checkpoint| {
            checkpoint.unit_key.starts_with("operator_unblock:")
                && checkpoint.detail["unblocked_by"] == "operator"
                && checkpoint.detail["reason"] == "bucket policy repaired"
                && checkpoint.detail["previous_block"] == "operator repair required"
        }));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn stale_claim_and_fence_generation_fail_closed() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        let mut stale = claim.lease.clone();
        stale.generation -= 1;
        assert!(
            store.fence(&stale).await.is_err(),
            "stale lease must reject"
        );
        let mut wrong_community = claim.lease.clone();
        wrong_community.community_id = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("wrong-lease-community-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("create unrelated community")
            .id;
        assert!(
            store.begin_quiescing(&wrong_community).await.is_err(),
            "a lease token must remain bound to its durable request community"
        );

        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let mut wrong_fence = claim.lease.clone();
        wrong_fence.fence_generation = Some(generation + 1);
        assert!(
            store.mark_drained(&wrong_fence).await.is_err(),
            "wrong fence generation must reject"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn compliant_writer_shared_xact_lock_blocks_deletion_exclusive_xact_lock() {
        let (db, _) = store().await;
        let community = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!(
                    "community-lock-contract-{}.example",
                    Uuid::new_v4().simple()
                ),
            )
            .await
            .expect("create community")
            .id;

        let writer = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("open writer transaction with community lock");

        let mut shared_contender = db.pool.begin().await.expect("begin shared contender");
        let shared_taken: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1, 0))")
                .bind(community_deletion_lock_key(community))
                .fetch_one(&mut *shared_contender)
                .await
                .expect("try shared deletion lock");
        assert!(
            shared_taken,
            "compliant writer must allow another shared community deletion lock holder"
        );
        shared_contender
            .rollback()
            .await
            .expect("rollback shared contender");

        let mut deleter = db.pool.begin().await.expect("begin deletion contender");
        let exclusive_taken: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(community_deletion_lock_key(community))
                .fetch_one(&mut *deleter)
                .await
                .expect("try deletion exclusive lock");
        assert!(
            !exclusive_taken,
            "compliant writer must hold shared community lock that blocks deletion exclusive lock"
        );
        deleter
            .rollback()
            .await
            .expect("rollback deletion contender");
        writer
            .rollback()
            .await
            .expect("rollback writer transaction");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn community_fence_rejects_fresh_begin_transaction_after_fence() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");

        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        store.fence(&claim.lease).await.expect("fence");

        let error = db
            .begin_event_write_transaction(crate::WriteScope::Community(request.community_id))
            .await
            .expect_err("fenced community must reject fresh write admission");
        assert!(
            matches!(
                &error,
                DbError::AccessDenied(message)
                    if message
                        == &format!("community {} is write-fenced (fenced)", request.community_id)
            ),
            "expected write-fenced access denial, got: {error:#}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn begin_quiescing_waits_for_open_admitted_writer_note_update() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");

        let pubkey = [7_u8; 32];
        let added_by = [8_u8; 32];
        assert!(
            db.add_to_allowlist(
                Scope::Home(request.community_id),
                &pubkey,
                &added_by,
                Some("before")
            )
            .await
            .expect("seed allowlist row"),
            "seeded allowlist row must insert"
        );

        let mut admitted_writer = db
            .begin_event_write_transaction(crate::WriteScope::Community(request.community_id))
            .await
            .expect("open admitted writer");
        let updated = sqlx::query(
            "UPDATE pubkey_allowlist SET note = $3 WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(request.community_id.as_uuid())
        .bind(pubkey.to_vec())
        .bind("during")
        .execute(admitted_writer.conn())
        .await
        .expect("update allowlist note")
        .rows_affected();
        assert_eq!(updated, 1, "note-only update must touch the seeded row");

        let store_for_quiesce = store.clone();
        let lease = claim.lease.clone();
        let quiescing =
            tokio::spawn(async move { store_for_quiesce.begin_quiescing(&lease).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !quiescing.is_finished(),
            "begin_quiescing must wait for an admitted writer holding the shared deletion lock"
        );

        admitted_writer
            .commit()
            .await
            .expect("release admitted writer");
        quiescing
            .await
            .expect("quiesce task")
            .expect("quiesce after writer release");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn deletion_lock_admission_rejects_pinned_snapshot_isolation() {
        let (db, store) = store().await;
        let community = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("isolation-guard-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("create community")
            .id;
        // Never acquired: under READ COMMITTED this lease is refused as stale,
        // so a stale-lease error here means the isolation check did not run.
        let lease = ServingWriteLease {
            id: Uuid::new_v4(),
            community_id: community,
            operation: "isolation-probe".to_owned(),
            owner: "isolation-probe".to_owned(),
            generation: 0,
            fence_generation: 0,
            lease_until: Utc::now(),
        };

        for isolation in ["REPEATABLE READ", "SERIALIZABLE"] {
            for path in [
                "guard_community_write",
                "guard_transaction_with_serving_lease",
            ] {
                let mut tx = db.pool.begin().await.expect("begin isolation probe");
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SET TRANSACTION ISOLATION LEVEL {isolation}"
                )))
                .execute(&mut *tx)
                .await
                .expect("set transaction isolation");
                let error = match path {
                    "guard_community_write" => guard_community_write(&mut tx, community).await,
                    _ => {
                        store
                            .guard_transaction_with_serving_lease(&mut tx, &lease)
                            .await
                    }
                }
                .expect_err("pinned snapshot isolation must be refused");
                assert!(
                    matches!(&error, DbError::AccessDenied(message) if message.contains("requires read committed")),
                    "{path} under {isolation}: {error:?}"
                );
            }
        }
    }

    /// A lease operation that outlives its client-side budget returns a timeout
    /// and its connection is never handed to a later writer.
    ///
    /// Mutation oracle: return the connection to the pool instead of detaching
    /// it → the stalled backend is checked out again → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn serving_lease_sql_timeout_discards_the_connection() {
        let (db, store) = store().await;
        let stalled_pid = std::sync::Arc::new(std::sync::Mutex::new(None::<i32>));
        let recorded = std::sync::Arc::clone(&stalled_pid);
        let started = std::time::Instant::now();
        let error = store
            .bounded_serving_lease_sql(Duration::from_millis(200), async move |connection| {
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *connection)
                    .await?;
                *recorded.lock().unwrap() = Some(pid);
                let mut tx = serving_lease_transaction(connection).await?;
                sqlx::query("SELECT pg_sleep(1)").execute(&mut *tx).await?;
                Ok(())
            })
            .await
            .expect_err("stalled lease SQL must time out");
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "client bound must fire first"
        );
        assert!(
            matches!(error.driver(), Some(sqlx::Error::Io(io)) if io.kind() == std::io::ErrorKind::TimedOut),
            "unexpected error: {error:?}"
        );
        let stalled_pid = stalled_pid.lock().unwrap().expect("operation ran");
        let mut held = Vec::new();
        for _ in 0..5 {
            let mut connection = db.pool().acquire().await.expect("acquire");
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *connection)
                .await
                .expect("pid");
            assert_ne!(
                pid, stalled_pid,
                "timed-out connection returned to the pool"
            );
            held.push(connection);
        }
    }

    /// The lease transaction's own statement bound ends a slow statement as an
    /// ordinary query cancellation, well inside the client budget.
    ///
    /// Mutation oracle: drop the `SET LOCAL statement_timeout` → the sleep
    /// runs to completion → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn serving_lease_statement_timeout_cancels_slow_statement() {
        let (_db, store) = store().await;
        let error = store
            .bounded_serving_lease_sql(Duration::from_secs(5), async |connection| {
                let mut tx = serving_lease_transaction(connection).await?;
                sqlx::query("SELECT pg_sleep(3)").execute(&mut *tx).await?;
                Ok(())
            })
            .await
            .expect_err("slow statement must be cancelled");
        assert!(
            matches!(error, DbError::Cancelled(_)),
            "unexpected error: {error:?}"
        );
    }

    /// A scratch database bootstrapped from the desired-state schema, for
    /// tests that alter shared objects (locks, session caps) and must not
    /// disturb the shared test database. Returns the admin pool and the
    /// scratch database guard, which drops the database.
    async fn scratch_desired_state_database(prefix: &str) -> (PgPool, ScratchDb) {
        let base_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string());
        let admin = PgPool::connect(&base_url)
            .await
            .expect("connect admin database");
        let probe_db = ScratchDb::create(&base_url, prefix).await;

        let schema_sql = crate::test_support::desired_state_schema_sql();
        let bootstrap = PgPool::connect(probe_db.url())
            .await
            .expect("connect probe database");
        sqlx::raw_sql(AssertSqlSafe(schema_sql))
            .execute(&bootstrap)
            .await
            .expect("apply desired-state schema");
        bootstrap.close().await;
        (admin, probe_db)
    }

    /// Run `op` while another session holds `ACCESS EXCLUSIVE` on `events`
    /// until `op` has waited on it past a 500ms writer statement cap. Under
    /// the cap the wait itself is cancelled (57014); `lock_timeout` (5s by
    /// default) is far enough away not to fire first.
    async fn run_behind_events_lock_past_cap<T>(
        db: &Db,
        admin: &PgPool,
        probe_db: &str,
        op: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut holder = db.pool.begin().await.expect("begin lock holder");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("lock events");
        let release = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let parked: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                         WHERE datname = $1 AND wait_event_type = 'Lock')",
                    )
                    .bind(probe_db)
                    .fetch_one(admin)
                    .await
                    .expect("inspect lock waiters");
                    if parked {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("deletion statement never waited on the events lock");
            // Keep it waiting past the 500ms cap before letting it through.
            tokio::time::sleep(Duration::from_millis(1_000)).await;
            holder.rollback().await.expect("release events lock");
        };
        let (result, ()) = tokio::join!(op, release);
        result
    }

    /// Community-deletion inventory and logical-verification statements
    /// outlive the always-on writer statement cap, through the production
    /// paths, and only for their own transactions. The purge does not: its
    /// batches stay under the cap, and a cancelled batch keeps the batches
    /// committed before it and leaves no tombstone. Mutation oracles: drop the
    /// `lift_statement_timeout` call in `count_tenant_rows` → inventory is
    /// cancelled (57014) → RED; lift the cap in a purge batch → the purge
    /// outlives the lock → RED; purge in one transaction → the tables before
    /// `events` keep no checkpoint → RED; drop the lift in
    /// `verify_postgres_logically_deleted` → verification is cancelled → RED;
    /// lift with session scope → `SHOW` after is not `500ms` → RED; lift to a
    /// bounded value (e.g. `'300000'`) → `SHOW` inside the lifted transaction
    /// is not `0` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn deletion_whole_tenant_stages_outlive_the_writer_statement_timeout() {
        let (admin, probe_db) = scratch_desired_state_database("buzz_deletion_cap").await;
        let db = Db::new(&DbConfig {
            database_url: probe_db.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            statement_timeout_ms: 500,
            ..DbConfig::default()
        })
        .await
        .expect("connect capped writer");
        let store = db.deletion_store();

        // Control: the writer cap is live on an ordinary statement.
        let error = sqlx::query("SELECT pg_sleep(1)")
            .execute(&db.pool)
            .await
            .expect_err("writer cap must cancel the plain sleep");
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("57014"),
            "unexpected error: {error:?}"
        );

        // The lift is unbounded, not merely longer than the cap: a bounded
        // ceiling would bring back the large-tenant purge block.
        let mut lifted = db.pool.begin().await.expect("begin lifted tx");
        lift_statement_timeout(&mut lifted).await.expect("lift");
        let inside: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *lifted)
            .await
            .expect("show lifted");
        assert_eq!(inside, "0", "the lift must disable the cap, not raise it");
        lifted.rollback().await.expect("rollback lifted tx");

        let host = format!("deletion-cap-{}.example", Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create community");
        let submitted = store
            .submit(Some(&host), "test-operator", Some("test deletion"), None)
            .await
            .expect("submit");
        let schema = run_behind_events_lock_past_cap(
            &db,
            &admin,
            probe_db.name(),
            store.inventory_schema(community.id),
        )
        .await
        .expect("inventory outlives the writer cap");
        let inventory = FrozenInventory {
            schema,
            storage: empty_storage_manifest(community.id),
        };
        let request = store
            .freeze_inventory(submitted.id, &inventory)
            .await
            .expect("freeze inventory");
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let error = run_behind_events_lock_past_cap(
            &db,
            &admin,
            probe_db.name(),
            store.purge_postgres(&token),
        )
        .await
        .expect_err("a purge batch stays under the writer cap");
        assert!(
            matches!(error, DbError::Cancelled(_)),
            "unexpected error: {error:?}"
        );
        let completed: BTreeSet<String> = sqlx::query_scalar(
            "SELECT unit_key FROM community_deletion_checkpoints \
             WHERE request_id = $1 AND status = 'completed'",
        )
        .bind(request.id)
        .fetch_all(&db.pool)
        .await
        .expect("read checkpoints")
        .into_iter()
        .collect();
        let events_at = PURGE_SCOPED_TABLES
            .iter()
            .position(|table| *table == "events")
            .expect("events is purged");
        for table in &PURGE_SCOPED_TABLES[..events_at] {
            assert!(
                completed.contains(&format!("purge:{table}")),
                "{table} committed before the cancelled events batch"
            );
        }
        assert!(!completed.contains("purge:events"));
        assert!(!completed.contains("postgres_tombstone_committed"));
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::BindingsRemoved,
            "a cancelled batch writes no tombstone"
        );
        store
            .purge_postgres(&token)
            .await
            .expect("the purge resumes once the lock is gone");
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::PostgresPurged
        );
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache purged");
        run_behind_events_lock_past_cap(
            &db,
            &admin,
            probe_db.name(),
            store.verify_postgres_logically_deleted(&token),
        )
        .await
        .expect("logical verification outlives the writer cap");

        for _ in 0..5 {
            let restored: String = sqlx::query_scalar("SHOW statement_timeout")
                .fetch_one(&db.pool)
                .await
                .expect("show restored");
            assert_eq!(restored, "500ms", "the lift is transaction-local");
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn serving_lease_acquire_waits_for_fence_lock_then_refuses() {
        let db = Db::new(&DbConfig {
            database_url: crate::test_support::database_url(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect isolated test DB");
        let community = db
            .ensure_configured_community(Scope::Fleet, "lease-fence-lock.example")
            .await
            .expect("active community")
            .id;
        let mut fence_tx = db.pool.begin().await.expect("begin fence transaction");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(community_deletion_lock_key(community))
            .execute(&mut *fence_tx)
            .await
            .expect("hold exclusive deletion lock");

        let store = db.deletion_store();
        let mut acquisition = tokio::spawn(async move {
            store
                .acquire_serving_write_lease(
                    community,
                    "fence_lock_test",
                    "test-owner",
                    DEFAULT_LEASE_DURATION,
                )
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut acquisition)
                .await
                .is_err(),
            "lease acquisition must wait for the exclusive deletion lock"
        );

        sqlx::query(
            "SELECT set_config('buzz.deletion_executor_community', $1, true), \
                    set_config('buzz.deletion_fence_generation', \
                        (SELECT deletion_fence_generation::text FROM communities WHERE id = $2), true)",
        )
        .bind(community.to_string())
        .bind(community.as_uuid())
        .execute(&mut *fence_tx)
        .await
        .expect("authorize fence transition");
        sqlx::query("UPDATE communities SET deletion_state = 'fenced' WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&mut *fence_tx)
            .await
            .expect("fence community while holding the lock");
        fence_tx.commit().await.expect("commit fence");

        let error = tokio::time::timeout(Duration::from_secs(5), acquisition)
            .await
            .expect("acquisition completes after fence commit")
            .expect("acquisition task")
            .expect_err("fenced community refuses a new lease");
        assert!(matches!(error, DbError::AccessDenied(_)), "{error:?}");
        let leases: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM community_serving_write_leases WHERE community_id = $1",
        )
        .bind(community.as_uuid())
        .fetch_one(&db.pool)
        .await
        .expect("count serving leases");
        assert_eq!(leases, 0, "refused acquisition must not persist a lease");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn quiescing_rejects_new_leases_but_renews_admitted_lease_until_release() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        let mut serving = store
            .acquire_serving_write_lease(
                request.community_id,
                "test_external",
                "test-owner",
                DEFAULT_LEASE_DURATION,
            )
            .await
            .expect("serving lease");

        store
            .begin_quiescing(&claim.lease)
            .await
            .expect("persist quiescing");
        assert!(matches!(
            store
                .acquire_serving_write_lease(
                    request.community_id,
                    "late_external",
                    "late-owner",
                    DEFAULT_LEASE_DURATION,
                )
                .await,
            Err(DbError::AccessDenied(_))
        ));
        assert!(store.verify_serving_write_lease(&serving).await.is_ok());
        let lease_until_before_renewal = serving.lease_until;
        tokio::time::sleep(Duration::from_millis(10)).await;
        store
            .renew_serving_write_lease(&mut serving, DEFAULT_LEASE_DURATION)
            .await
            .expect("admitted lease renews while quiescing");
        assert!(
            serving.lease_until > lease_until_before_renewal,
            "renewal must extend the admitted lease"
        );
        assert!(matches!(
            store.fence(&claim.lease).await,
            Err(DbError::ServingWritesNotDrained {
                active_count: 1,
                ..
            })
        ));
        assert!(store
            .release_serving_write_lease(&serving)
            .await
            .expect("release"));
        assert_eq!(store.fence(&claim.lease).await.expect("fence"), 1);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn sustained_admission_cannot_starve_fence_after_quiescing() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");

        for attempt in 0..100 {
            assert!(matches!(
                store
                    .acquire_serving_write_lease(
                        request.community_id,
                        "sustained_admission",
                        &format!("owner-{attempt}"),
                        DEFAULT_LEASE_DURATION,
                    )
                    .await,
                Err(DbError::AccessDenied(_))
            ));
        }
        assert_eq!(store.fence(&claim.lease).await.expect("fence"), 1);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn serving_lease_reaper_is_bounded_and_reports_stats() {
        let (db, store) = store().await;
        let host = format!("lease-reaper-{}.example", Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("community")
            .id;
        for owner in ["expired-a", "expired-b", "expired-c"] {
            let lease = store
                .acquire_serving_write_lease(
                    community,
                    "reaper_test",
                    owner,
                    Duration::from_secs(1),
                )
                .await
                .expect("lease");
            sqlx::query("UPDATE community_serving_write_leases SET lease_until = now() - interval '1 second' WHERE id = $1")
                .bind(lease.id)
                .execute(&db.pool)
                .await
                .expect("expire lease");
        }
        let before = store.serving_lease_stats().await.expect("stats before");
        assert!(before.expired >= 3);
        assert_eq!(store.reap_expired_serving_write_leases(2).await.unwrap(), 2);
        let after = store.serving_lease_stats().await.expect("stats after");
        assert_eq!(after.expired, before.expired - 2);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn serving_lease_reaper_remains_global_across_tombstoned_tenant() {
        let (db, store) = store().await;
        let active_a = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("lease-a-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("active A")
            .id;
        let target = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("lease-t-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("target T")
            .id;
        let active_x = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("lease-x-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("active X")
            .id;
        store
            .reap_expired_serving_write_leases(10_000)
            .await
            .expect("clear unrelated expired leases");
        for (community, owner) in [(active_a, "a"), (target, "t"), (active_x, "x")] {
            let lease = store
                .acquire_serving_write_lease(
                    community,
                    "global_reaper_test",
                    owner,
                    DEFAULT_LEASE_DURATION,
                )
                .await
                .expect("acquire lease");
            sqlx::query(
                "UPDATE community_serving_write_leases \
                 SET lease_until = now() - interval '1 second' WHERE id = $1",
            )
            .bind(lease.id)
            .execute(&db.pool)
            .await
            .expect("expire lease");
        }
        let mut lifecycle = db.pool.begin().await.expect("begin target lifecycle");
        sqlx::query(
            "SELECT set_config('buzz.deletion_executor_community', $1, true), \
                    set_config('buzz.deletion_fence_generation', '1', true)",
        )
        .bind(target.to_string())
        .execute(&mut *lifecycle)
        .await
        .expect("authorize tombstone fixture");
        sqlx::query(
            "UPDATE communities SET deletion_state = 'tombstone', \
                    deletion_fence_generation = 1, deleted_at = now() WHERE id = $1",
        )
        .bind(target.as_uuid())
        .execute(&mut *lifecycle)
        .await
        .expect("tombstone target");
        lifecycle.commit().await.expect("commit tombstone fixture");

        assert_eq!(
            store
                .reap_expired_serving_write_leases(10)
                .await
                .expect("global lease reap"),
            3
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn checkpointed_resume_is_idempotent_and_tombstone_blocks_name_reuse() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let host = request.community_host.clone();
        let read_state_d_tag = format!("read-state:{}", "a".repeat(32));
        sqlx::query(
            "INSERT INTO events \
             (community_id, id, pubkey, created_at, kind, tags, content, sig, d_tag) \
             VALUES ($1, $2, $3, now(), 30078, $4, '', $5, $6)",
        )
        .bind(request.community_id.as_uuid())
        .bind(vec![1_u8; 32])
        .bind(vec![2_u8; 32])
        .bind(serde_json::json!([
            ["d", &read_state_d_tag],
            ["t", "read-state"]
        ]))
        .bind(vec![3_u8; 64])
        .bind(&read_state_d_tag)
        .execute(&db.pool)
        .await
        .expect("insert guarded NIP-RS row");
        let media_hash = "a".repeat(64);
        db.record_media_upload(Scope::Home(request.community_id), &media_hash, &[7; 32])
            .await
            .expect("upload proof");
        db.record_media_publications(Scope::Home(request.community_id), vec![media_hash.clone()])
            .await
            .expect("publication boundary");
        // A stored channel message leaves an activity row behind.
        crate::store::activity::set_writer_enabled(true);
        let head_channel = Uuid::new_v4();
        let message = |text: &str| {
            nostr::EventBuilder::new(nostr::Kind::Custom(9), text)
                .sign_with_keys(&nostr::Keys::generate())
                .expect("sign message")
        };
        db.insert_event(
            crate::Scope::Channel(request.community_id, head_channel),
            &message("before"),
        )
        .await
        .expect("store channel message");
        crate::store::activity::flush().await;
        sqlx::query(
            "INSERT INTO thread_heads (community_id, root_id, channel_id, updated_at) \
             VALUES ($1, $2, $3, clock_timestamp())",
        )
        .bind(request.community_id.as_uuid())
        .bind(vec![4_u8; 32])
        .bind(head_channel)
        .execute(&db.pool)
        .await
        .expect("insert thread activity row");
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        // Activity rows are written only by admitted writers, refused from
        // here.
        assert!(db
            .insert_event(
                crate::Scope::Channel(request.community_id, head_channel),
                &message("after")
            )
            .await
            .is_err());
        assert!(db
            .record_media_upload(Scope::Home(request.community_id), &media_hash, &[8; 32])
            .await
            .is_err());
        assert!(db
            .record_media_publications(Scope::Home(request.community_id), vec!["b".repeat(64)])
            .await
            .is_err());
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("identical destructive manifest retry");
        let mut drifted_storage = inventory.storage.clone();
        let mut drifted_digest = KeyStreamDigest::new();
        drifted_digest
            .fold("media/drifted-after-fence")
            .expect("fold drifted key");
        let (drifted_hex, drifted_count) = drifted_digest.finish();
        drifted_storage.prefixes[0].object_count = drifted_count;
        drifted_storage.prefixes[0].keys_digest = drifted_hex;
        assert!(matches!(
            store
                .freeze_destructive_storage_manifest(&token, &drifted_storage)
                .await,
            Err(DbError::DeletionSafety(_))
        ));
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let first = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(first["media_uploaders"], 1);
        assert_eq!(first["media_publications"], 1);
        assert_eq!(first["channel_heads"], 1);
        assert_eq!(first["thread_heads"], 1);
        let pending = {
            let mut conn = db.pool.acquire().await.expect("acquire connection");
            live_pending_tables_on(&mut conn)
                .await
                .expect("live pending tables")
        };
        let expected_tables: BTreeSet<&str> = EXPECTED_SCOPED_TABLES
            .iter()
            .chain(RELAY_ADMIN_TABLES.iter().map(|(table, _)| table))
            .chain(&pending)
            .copied()
            .collect();
        assert_eq!(
            first.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            expected_tables
        );
        assert!(
            store.purge_postgres(&token).await.is_err(),
            "completed stage cannot be replayed under stale checkpoint state"
        );
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("logical postgres verify");
        store
            .mark_logically_verified(&token, serde_json::json!({"all": true}))
            .await
            .expect("mark verified");
        store
            .mark_retention_pending(&token, serde_json::json!({"shared_cas": "retained"}))
            .await
            .expect("terminal");

        let terminal = store.get(request.id).await.expect("terminal request");
        assert_eq!(terminal.stage, DeletionStage::RetentionPending);
        let recreated = db
            .create_community_with_owner(
                Scope::Fleet,
                &host,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("recreate attempt");
        assert_eq!(recreated, CreateCommunityWithOwnerResult::HostExists);
        assert!(db
            .lookup_community_by_host_for_management(Scope::Fleet, &host)
            .await
            .expect("tombstone lookup")
            .is_some());
        assert!(db
            .lookup_community_by_host(Scope::Fleet, &host)
            .await
            .expect("serving lookup")
            .is_none());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn taxonomy_sweep_uses_database_completion_order() {
        let (_, store) = store().await;
        store
            .record_taxonomy_sweep(Utc::now() + chrono::Duration::minutes(1), 1, 0, &[], 100)
            .await
            .expect("record skewed clean sweep");
        let dirty = store
            .record_taxonomy_sweep(Utc::now(), 1, 1, &["unknown".to_string()], 100)
            .await
            .expect("record later dirty sweep");

        assert_eq!(
            store
                .latest_taxonomy_sweep()
                .await
                .expect("latest sweep")
                .unwrap()
                .id,
            dirty.id
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn manifest_key_chunks_bind_freeze_execution_and_cleanup() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };

        let meta_prefix = format!("_meta/{}/", request.community_id);
        let keys = vec![
            format!("{meta_prefix}{}.json", "a".repeat(64)),
            format!("{meta_prefix}{}.json", "b".repeat(64)),
        ];
        store
            .append_manifest_key_chunk(&token, 0, &meta_prefix, &keys[..1])
            .await
            .expect("append chunk 0");
        store
            .append_manifest_key_chunk(&token, 1, &meta_prefix, &keys[1..])
            .await
            .expect("append chunk 1");

        // A manifest whose digests do not cover the chunk stream must not freeze.
        assert!(matches!(
            store
                .freeze_destructive_storage_manifest(&token, &inventory.storage)
                .await,
            Err(DbError::DeletionSafety(_))
        ));
        let mut digest = KeyStreamDigest::new();
        for key in &keys {
            digest.fold(key).expect("fold key");
        }
        let (hex_digest, count) = digest.finish();
        let mut storage = inventory.storage.clone();
        storage.prefixes[0].object_count = count;
        storage.prefixes[0].total_bytes = 2;
        storage.prefixes[0].keys_digest = hex_digest;
        store
            .freeze_destructive_storage_manifest(&token, &storage)
            .await
            .expect("freeze manifest matching chunks");

        // Application cleanup refuses frozen chunks before the terminal stage.
        assert!(store.clear_manifest_key_chunks(&token).await.is_err());
        store.mark_drained(&token).await.expect("drained");
        let first = store
            .next_pending_manifest_chunk(&token)
            .await
            .expect("pending chunk")
            .expect("chunk 0 pending");
        assert_eq!(first.chunk_no, 0);
        assert_eq!(first.keys, keys[..1]);
        store
            .mark_manifest_chunk_deleted(&token, 0, serde_json::json!({"deleted": 1}))
            .await
            .expect("stamp chunk 0");
        assert!(
            matches!(
                store
                    .mark_manifest_chunk_deleted(&token, 0, serde_json::json!({}))
                    .await,
                Err(DbError::DeletionSafety(_))
            ),
            "a chunk stamp is one-way"
        );
        let second = store
            .next_pending_manifest_chunk(&token)
            .await
            .expect("pending chunk")
            .expect("chunk 1 pending after resume");
        assert_eq!(second.chunk_no, 1);
        store
            .mark_manifest_chunk_deleted(&token, 1, serde_json::json!({"deleted": 1}))
            .await
            .expect("stamp chunk 1");
        assert!(store
            .next_pending_manifest_chunk(&token)
            .await
            .expect("pending chunk")
            .is_none());
        assert_eq!(
            store
                .manifest_chunk_progress(request.id)
                .await
                .expect("progress"),
            (2, 2)
        );

        store
            .mark_bindings_removed(&token, serde_json::json!({"deleted_keys": 2}))
            .await
            .expect("bindings removed");
        store.purge_postgres(&token).await.expect("purge postgres");
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache purged");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("verify postgres");
        store
            .mark_logically_verified(&token, serde_json::json!({"all": true}))
            .await
            .expect("logically verified");
        assert_eq!(
            store
                .manifest_chunk_progress(request.id)
                .await
                .expect("progress after terminal cleanup"),
            (0, 0)
        );
    }

    /// The whole-community purge is the only supported hard delete of channels,
    /// personal-read accounts, and users. With every FK action retired, each
    /// child must still be deleted explicitly (the quiesce barrier itself is
    /// pinned by `begin_quiescing_waits_for_open_admitted_writer_note_update`).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_removes_fk_children_explicitly_without_fk_actions() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let owner = vec![7_u8; 32];
        let agent = vec![8_u8; 32];
        let channel = Uuid::new_v4();
        let feedback_id = Uuid::new_v4();
        sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(&owner)
            .execute(&db.pool)
            .await
            .expect("seed owner");
        sqlx::query(
            "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)",
        )
        .bind(community.as_uuid())
        .bind(&agent)
        .bind(&owner)
        .execute(&db.pool)
        .await
        .expect("seed agent owned by user");
        sqlx::query(
            "INSERT INTO channels (community_id, id, name, created_by) VALUES ($1, $2, 'purge', $3)",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(&owner)
        .execute(&db.pool)
        .await
        .expect("seed channel");
        sqlx::query("INSERT INTO personal_read_accounts (community_id, actor) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(&owner)
            .execute(&db.pool)
            .await
            .expect("seed read account");
        sqlx::query(
            "INSERT INTO product_feedback \
             (id, community_id, event_id, submitter_pubkey, body, event_created_at) \
             VALUES ($1, $2, $3, $4, 'feedback survives', now())",
        )
        .bind(feedback_id)
        .bind(community.as_uuid())
        .bind(vec![9_u8; 32])
        .bind(&owner)
        .execute(&db.pool)
        .await
        .expect("seed operator feedback");

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        let mut writer = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("admit child seed");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey) VALUES ($1, $2, $3)",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(&owner)
        .execute(writer.conn())
        .await
        .expect("seed channel member");
        sqlx::query(
            "INSERT INTO personal_read_frontiers \
             (community_id, actor, channel_id, through_timestamp) VALUES ($1, $2, $3, now())",
        )
        .bind(community.as_uuid())
        .bind(&owner)
        .bind(channel)
        .execute(writer.conn())
        .await
        .expect("seed read frontier");
        writer.commit().await.expect("commit seeded children");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");

        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings removed");
        // Overlap the real purge with a real feedback replay. Park the purge
        // at the unit after the feedback one (the relay admin outbox, whose
        // batch locks its rows), after its feedback batch has cleared and
        // committed the feedback row, so the replay finishes without waiting
        // for the rest of the purge.
        let admin_action = seed_relay_admin_rows(&db, *community.as_uuid()).await[0];
        let replay_created_at: DateTime<Utc> =
            sqlx::query_scalar("SELECT event_created_at FROM product_feedback WHERE id = $1")
                .bind(feedback_id)
                .fetch_one(&db.pool)
                .await
                .expect("original feedback timestamp");
        let mut blocker = db.pool.begin().await.expect("begin purge pause");
        sqlx::query("SELECT id FROM relay_admin_outbox WHERE action_id = $1 FOR UPDATE")
            .bind(admin_action)
            .execute(&mut *blocker)
            .await
            .expect("pause purge at the next unit");
        // A second replay replaces a feedback row the purge is about to
        // change: it writes a new row version, keeps the community, and
        // commits while the purge's feedback batch waits on it. The batch
        // must clear the new version.
        let replaced_id: Uuid = sqlx::query_scalar(
            "INSERT INTO product_feedback \
             (community_id, event_id, submitter_pubkey, body, event_created_at) \
             VALUES ($1, $2, $3, 'replaced mid-batch', now()) RETURNING id",
        )
        .bind(community.as_uuid())
        .bind(vec![10_u8; 32])
        .bind(&owner)
        .fetch_one(&db.pool)
        .await
        .expect("seed feedback to replace");
        let mut replacement = db.pool.begin().await.expect("begin replacement");
        sqlx::query(
            "INSERT INTO product_feedback \
             (community_id, event_id, submitter_pubkey, body, event_created_at) \
             VALUES ($1, $2, $3, 'replaced mid-batch', now()) \
             ON CONFLICT (event_id) DO UPDATE SET event_id = EXCLUDED.event_id",
        )
        .bind(community.as_uuid())
        .bind(vec![10_u8; 32])
        .bind(&owner)
        .execute(&mut *replacement)
        .await
        .expect("replay replaces the row version");

        let purge_name = format!("feedback-purge-{}", Uuid::new_v4().simple());
        let purge_pool = crate::test_support::named_pool(&purge_name).await;
        let purge_store = Db::from_pool(purge_pool).deletion_store();
        let purge_token = token.clone();
        let purge = tokio::spawn(async move { purge_store.purge_postgres(&purge_token).await });
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;
        replacement.commit().await.expect("commit replacement");
        let provenance_of = |id: Uuid| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, Option<Uuid>>(
                    "SELECT community_id FROM product_feedback WHERE id = $1",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("feedback remains")
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while provenance_of(replaced_id).await.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the feedback batch clears the replaced row version");
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;

        let replay_name = format!("feedback-replay-{}", Uuid::new_v4().simple());
        let replay_pool = crate::test_support::named_pool(&replay_name).await;
        let replay = tokio::spawn(async move {
            let tags = serde_json::json!([]);
            crate::product_feedback::insert(
                &replay_pool,
                community,
                crate::product_feedback::NewProductFeedback {
                    event_id: &[9_u8; 32],
                    submitter_pubkey: &[7_u8; 32],
                    category: None,
                    body: "feedback survives",
                    tags: &tags,
                    event_created_at: replay_created_at,
                },
            )
            .await
        });
        let replayed = tokio::time::timeout(Duration::from_secs(4), replay)
            .await
            .expect("the replay does not wait for the parked purge")
            .expect("join replay");
        assert!(!purge.is_finished(), "the purge is still parked");
        blocker.commit().await.expect("resume purge");
        let purged = tokio::time::timeout(Duration::from_secs(15), purge)
            .await
            .expect("purge finishes")
            .expect("join purge");
        assert!(
            purged.is_ok() && replayed.is_ok(),
            "purge and permitted replay must both succeed: purge={purged:?}, replay={replayed:?}"
        );
        assert_eq!(replayed.expect("replay accepted"), feedback_id);
        let deleted = purged.expect("purge without FK actions");
        for table in [
            "channel_members",
            "personal_read_frontiers",
            "personal_read_accounts",
            "channels",
        ] {
            assert_eq!(deleted.get(table), Some(&1), "{table} explicitly removed");
        }
        assert_eq!(deleted.get("users"), Some(&2), "owner and agent removed");
        for id in [feedback_id, replaced_id] {
            assert_eq!(
                provenance_of(id).await,
                None,
                "operator feedback loses tenant provenance"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn destructive_stages_serialize_with_migrations_and_revalidate_listed_tables() {
        // The migration below renames a listed table and adds an unlisted
        // one, which every other test in the shared database would see. Run the whole
        // scenario in a dedicated database so concurrent purge/verify tests
        // never observe the drifted surface; advisory locks are also
        // per-database, so the parked migration lock cannot stall them.
        let base_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string());
        let probe_db = ScratchDb::create(&base_url, "buzz_lock_probe").await;
        let db = Db::new(&DbConfig {
            database_url: probe_db.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect probe database");
        db.migrate().await.expect("migrate probe database");
        let store = db.deletion_store();
        let (request, inventory) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");

        // Park a migration mid-run through the production lock path: the op
        // runs on the same connection that owns the exclusive session lock,
        // exactly as `run_migrations` executes migration SQL. It hides a
        // listed table and adds one no list names.
        const HIDE_LISTED: &str = "ALTER TABLE search_backfill RENAME TO search_backfill_hidden";
        const RESTORE_LISTED: &str = "ALTER TABLE search_backfill_hidden RENAME TO search_backfill";
        let probe_table = format!("deletion_probe_{}", Uuid::new_v4().simple());
        let create_probe =
            format!("CREATE TABLE {probe_table} (community_id UUID NOT NULL, payload TEXT)");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let migration_pool = db.pool.clone();
        let migration_run = tokio::spawn(async move {
            crate::migration::with_exclusive_schema_destruction_lock(
                &migration_pool,
                move |mut conn| async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    // Explicit DDL transaction: the schema change commits
                    // before the production path releases the exclusive lock.
                    let outcome: Result<()> = async {
                        let mut ddl = sqlx::Connection::begin(&mut conn).await?;
                        sqlx::query(HIDE_LISTED).execute(&mut *ddl).await?;
                        sqlx::query(AssertSqlSafe(create_probe))
                            .execute(&mut *ddl)
                            .await?;
                        ddl.commit().await?;
                        Ok(())
                    }
                    .await;
                    (conn, outcome)
                },
            )
            .await
        });
        started_rx.await.expect("parked migration holds the lock");
        let blocked =
            tokio::time::timeout(Duration::from_millis(750), store.purge_postgres(&token)).await;
        assert!(
            blocked.is_err(),
            "purge must wait for the in-flight migration instead of validating a stale surface"
        );

        // The migration commits, then finishes.
        release_tx.send(()).expect("unpark migration");
        migration_run
            .await
            .expect("join migration run")
            .expect("locked migration op");
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {probe_table} (community_id, payload) VALUES ($1, 'unlisted')"
        )))
        .bind(request.community_id.as_uuid())
        .execute(&db.pool)
        .await
        .expect("seed unlisted row");

        // Purge revalidates inside its own transaction, after the migration,
        // and fails closed on the listed table that is gone.
        let denied = store.purge_postgres(&token).await;
        sqlx::query(RESTORE_LISTED)
            .execute(&db.pool)
            .await
            .expect("restore listed table");
        assert!(
            matches!(
                &denied,
                Err(DbError::DeletionSafety(message)) if message.contains("missing=search_backfill")
            ),
            "purge must fail closed on a missing listed table: {denied:?}"
        );
        let after_denied = store.get(request.id).await.expect("request after denial");
        assert_eq!(after_denied.stage, DeletionStage::BindingsRemoved);

        // The unlisted table does not block the purge, and the purge does not
        // touch it.
        let deleted = store
            .purge_postgres(&token)
            .await
            .expect("purge skips the unlisted table");
        assert!(!deleted.contains_key(&probe_table));
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache");

        // Verification revalidates too: a listed table that is gone after the
        // purge fails the absence proof closed.
        sqlx::query(HIDE_LISTED)
            .execute(&db.pool)
            .await
            .expect("hide listed table again");
        let verify_denied = store.verify_postgres_logically_deleted(&token).await;
        sqlx::query(RESTORE_LISTED)
            .execute(&db.pool)
            .await
            .expect("restore listed table again");
        assert!(
            matches!(
                &verify_denied,
                Err(DbError::DeletionSafety(message)) if message.contains("missing=search_backfill")
            ),
            "verification must fail closed on a missing listed table: {verify_denied:?}"
        );

        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("verification skips the unlisted table");
        store
            .mark_logically_verified(&token, serde_json::json!({"all": true}))
            .await
            .expect("mark verified");
        store
            .mark_retention_pending(&token, serde_json::json!({"probe": "clean"}))
            .await
            .expect("terminal");
        let unlisted: i64 =
            sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {probe_table}")))
                .fetch_one(&db.pool)
                .await
                .expect("count unlisted rows");
        assert_eq!(unlisted, 1, "deletion does not touch an unlisted table");
    }

    /// Seed one report-backed and one direct staff action, each with an outbox
    /// row, in `community`. Returns the action ids.
    async fn seed_relay_admin_rows(db: &Db, community: Uuid) -> [Uuid; 2] {
        let report_id: Uuid = sqlx::query_scalar(
            "INSERT INTO moderation_reports \
             (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type, channel_id) \
             VALUES ($1, $2, $3, 'pubkey', $4, 'spam', '00000000-0000-0000-0000-000000000000'::uuid) RETURNING id",
        )
        .bind(community)
        .bind(Uuid::new_v4().as_bytes().repeat(2))
        .bind([2u8; 32].as_slice())
        .bind([3u8; 32].as_slice())
        .fetch_one(&db.pool)
        .await
        .expect("seed report");
        let mut ids = [Uuid::nil(); 2];
        for (slot, report) in ids.iter_mut().zip([Some(report_id), None]) {
            let action_id: Uuid = sqlx::query_scalar(
                "INSERT INTO relay_admin_actions \
                 (report_id, report_community_id, request_id, actor_pubkey, actor_role, \
                  action, state, enforcement_target_pubkey) \
                 VALUES ($1, $2, $3, $4, 'operator', 'ban', 'succeeded', $5) RETURNING id",
            )
            .bind(report)
            .bind(community)
            .bind(Uuid::new_v4())
            .bind([4u8; 32].as_slice())
            .bind([3u8; 32].as_slice())
            .fetch_one(&db.pool)
            .await
            .expect("seed relay admin action");
            sqlx::query(
                "INSERT INTO relay_admin_outbox (action_id, task_type, state) \
                 VALUES ($1, 'reporter_notice', 'delivered')",
            )
            .bind(action_id)
            .execute(&db.pool)
            .await
            .expect("seed relay admin outbox");
            *slot = action_id;
        }
        ids
    }

    async fn relay_admin_row_counts(db: &Db, community: Uuid) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM relay_admin_actions WHERE report_community_id = $1), \
                    (SELECT count(*) FROM relay_admin_outbox o JOIN relay_admin_actions a \
                       ON a.id = o.action_id WHERE a.report_community_id = $1)",
        )
        .bind(community)
        .fetch_one(&db.pool)
        .await
        .expect("count relay admin rows")
    }

    /// A deletion inventoried before a later release's expand migration and
    /// executed after it: each pending table is accepted absent and present,
    /// purged for the target community only, and proven empty, while a table
    /// the release does not know still fails closed.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pending_scoped_tables_are_optional_purged_and_verified() {
        let (_, scratch) = scratch_desired_state_database("deletion_pending").await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch database");
        let store = db.deletion_store();
        store
            .validate_catalog()
            .await
            .expect("pending tables absent");
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = *request.community_id.as_uuid();
        let bystander = *db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id
            .as_uuid();

        // The expand migration lands after the request was inventoried.
        for table in PENDING_SCOPED_TABLES {
            sqlx::query(AssertSqlSafe(format!(
                "CREATE TABLE {table} (community_id UUID NOT NULL)"
            )))
            .execute(&db.pool)
            .await
            .expect("create pending table");
            for owner in [community, bystander] {
                sqlx::query(AssertSqlSafe(format!(
                    "INSERT INTO {table} (community_id) VALUES ($1)"
                )))
                .bind(owner)
                .execute(&db.pool)
                .await
                .expect("seed pending table");
            }
        }
        store
            .validate_catalog()
            .await
            .expect("pending tables present");
        sqlx::query("CREATE TABLE deletion_unknown_scoped (community_id UUID NOT NULL)")
            .execute(&db.pool)
            .await
            .expect("create unknown table");
        let error = store
            .validate_catalog()
            .await
            .expect_err("an unknown tenant table fails closed");
        assert!(
            error
                .to_string()
                .contains("unknown=deletion_unknown_scoped"),
            "{error}"
        );
        sqlx::query("DROP TABLE deletion_unknown_scoped")
            .execute(&db.pool)
            .await
            .expect("drop unknown table");

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        for table in PENDING_SCOPED_TABLES {
            assert_eq!(deleted.get(*table), Some(&1), "{table}");
        }
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache");

        // Verification covers the pending tables too: a straggler fails it.
        for table in PENDING_SCOPED_TABLES {
            let insert = format!("INSERT INTO {table} (community_id) VALUES ($1)");
            sqlx::query(AssertSqlSafe(insert))
                .bind(community)
                .execute(&db.pool)
                .await
                .expect("seed straggler");
            let error = store
                .verify_postgres_logically_deleted(&token)
                .await
                .expect_err("a straggler in a pending table fails verification");
            assert!(error.to_string().contains(table), "{error}");
            let delete = format!("DELETE FROM {table} WHERE community_id = $1");
            sqlx::query(AssertSqlSafe(delete))
                .bind(community)
                .execute(&db.pool)
                .await
                .expect("remove straggler");
        }
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("verify");
        for table in PENDING_SCOPED_TABLES {
            let kept: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE community_id = $1"
            )))
            .bind(bystander)
            .fetch_one(&db.pool)
            .await
            .expect("count bystander rows");
            assert_eq!(kept, 1, "{table} keeps the bystander's row");
        }
    }

    /// A request the catalog check blocks at claim is logged once, after the
    /// block commits, because the drain run that blocked it prints nothing
    /// and exits 0. A block that rolls back is not logged.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn claim_logs_a_request_it_blocks() {
        let (db, store, _scratch) = scratch_store("deletion_claim_log").await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        sqlx::query("DROP TABLE search_backfill")
            .execute(&db.pool)
            .await
            .expect("drop a listed table");

        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        // Only this module's records: sqlx may warn about a slow statement
        // on a loaded runner.
        let warnings = || -> Vec<serde_json::Value> {
            logs.records()
                .into_iter()
                .filter(|record| record["target"] == "buzz_db::store::deletion")
                .collect()
        };

        // A block that fails to commit is not reported.
        sqlx::query(
            "ALTER TABLE community_deletion_requests \
             ADD CONSTRAINT test_refuse_block CHECK (blocked_at IS NULL) NOT VALID",
        )
        .execute(&db.pool)
        .await
        .expect("refuse the block update");
        store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect_err("the block update fails");
        assert!(warnings().is_empty(), "{:?}", warnings());
        sqlx::query("ALTER TABLE community_deletion_requests DROP CONSTRAINT test_refuse_block")
            .execute(&db.pool)
            .await
            .expect("allow the block update");

        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim");
        assert!(claim.is_none(), "catalog drift blocks the claim");
        let blocked = store.get(request.id).await.expect("load request");
        let reason = blocked.blocked_reason.expect("blocked reason");
        assert!(reason.contains("search_backfill"), "{reason}");

        let logged = warnings();
        assert_eq!(logged.len(), 1, "{logged:?}");
        let fields = &logged[0]["fields"];
        assert_eq!(logged[0]["level"], "WARN");
        assert_eq!(
            fields["message"],
            "community deletion request blocked at claim"
        );
        assert_eq!(fields["request_id"], request.id.to_string());
        assert_eq!(fields["community_id"], request.community_id.to_string());
        assert_eq!(fields["stage"], "approved");
        assert_eq!(fields["blocked_reason"], reason.as_str());
    }

    /// A schedule cannot be stored once its community is fenced for deletion,
    /// and the purge removes the schedules of that community and no others.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn scheduled_sends_refuse_writes_after_the_fence_and_are_purged() {
        use crate::scheduled_send::{ActiveSchedule, InstructionOutcome, ScheduleInstruction};

        async fn schedule(db: &Db, community: CommunityId) -> Result<InstructionOutcome> {
            let schedule_id = Uuid::new_v4().simple().to_string();
            let event = nostr::EventBuilder::new(
                nostr::Kind::Custom(buzz_core::kind::KIND_SCHEDULE_INSTRUCTION as u16),
                "ciphertext",
            )
            .tags([nostr::Tag::parse(["d", &schedule_id]).expect("tag")])
            .sign_with_keys(&nostr::Keys::generate())
            .expect("signed instruction");
            let instruction = ScheduleInstruction {
                event: &event,
                schedule_id: &schedule_id,
                generation: 1,
                active: Some(ActiveSchedule {
                    not_before: 1_900_000_000,
                    channel_id: Uuid::nil(),
                    owner: None,
                    owner_provenance: crate::scheduled_send::OwnerProvenance::None,
                }),
                nip_fi: None,
                disconnect_modes: &[crate::NipFiDisconnectMode::Enforce],
                max_pending: 100,
            };
            db.store_schedule_instruction(community, &instruction, 0)
                .await
        }
        async fn schedules(db: &Db, community: CommunityId) -> i64 {
            sqlx::query_scalar("SELECT count(*) FROM scheduled_sends WHERE community_id = $1")
                .bind(community.as_uuid())
                .fetch_one(&db.pool)
                .await
                .expect("count schedules")
        }

        let (_, scratch) = scratch_desired_state_database("deletion_schedules").await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch database");
        let store = db.deletion_store();
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let bystander = db
            .ensure_configured_community(
                crate::Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id;
        for owner in [community, bystander] {
            assert_eq!(
                schedule(&db, owner).await.expect("schedule"),
                InstructionOutcome::Stored
            );
        }

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        schedule(&db, community)
            .await
            .expect_err("a fenced community admits no schedule");
        assert_eq!(schedules(&db, community).await, 1);

        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("scheduled_sends"), Some(&1));
        assert_eq!(schedules(&db, community).await, 0);
        assert_eq!(schedules(&db, bystander).await, 1);
    }

    /// A fenced community cannot edit its virtual allowlist, and the purge
    /// removes its granted keys and command replay receipts.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn virtual_allowlist_refuses_writes_after_the_fence_and_is_purged() {
        let (_, scratch) = scratch_desired_state_database("deletion_virtual_grants").await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch database");
        let store = db.deletion_store();
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let scope = Scope::Home(community);
        let owner = nostr::Keys::generate().public_key();
        let relay_keys = nostr::Keys::generate();
        assert!(
            db.add_relay_member(scope.clone(), &owner.to_hex(), "owner", None, &relay_keys)
                .await
                .expect("add roster owner")
                .outcome
        );
        db.set_nip_fi_allowlist_enabled(scope.clone(), &request.community_host, true)
            .await
            .expect("enable grants")
            .expect("active community");
        let now = chrono::Utc::now().timestamp() as u64;
        db.mutate_nip_fi_allowlist(
            scope.clone(),
            owner.as_bytes(),
            owner.as_bytes(),
            &[1; 32],
            now,
            true,
        )
        .await
        .expect("seed virtual grant");

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        assert!(
            db.mutate_nip_fi_allowlist(
                scope,
                owner.as_bytes(),
                owner.as_bytes(),
                &[2; 32],
                now,
                false,
            )
            .await
            .is_err(),
            "a fenced community accepts no new command"
        );

        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("nip_fi_virtual_grants"), Some(&1));
        assert_eq!(deleted.get("nip_fi_virtual_replays"), Some(&1));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_grant_admissions_refuse_writes_after_the_fence_and_are_purged() {
        use crate::agent_grant::{GrantRole, GrantWrite, RoleGrant};
        use crate::scheduled_send::{NipFiAdmissionContext, NipFiAdmissionTime};

        let (_, scratch) = scratch_desired_state_database("deletion_grant_admissions").await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch database");
        let store = db.deletion_store();
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let (owner, agent, group) = grant_deletion_subjects(&db, community).await;
        let grant = RoleGrant {
            agent_pubkey: &agent,
            role: GrantRole::Admin,
            group_channel_id: group,
            retires: None,
            nip_fi: Some(NipFiAdmissionContext {
                issuer: "https://issuer.example.org",
                iat_secs: 1,
                iat_nanos: 0,
                admission: NipFiAdmissionTime::Exact(1, 0),
                admission_owner: None,
                grant_generation: None,
                authority_deadline: None,
            }),
        };
        let event = |created_at| {
            nostr::EventBuilder::new(nostr::Kind::Custom(30181), "")
                .tags([nostr::Tag::parse(["d", &grant.address()]).expect("d")])
                .custom_created_at(nostr::Timestamp::from(created_at))
                .sign_with_keys(&owner)
                .expect("sign grant")
        };
        let scope = crate::Scope::Home(community);
        let written = db
            .store_agent_role_grant(scope.clone(), &event(1_000), grant)
            .await
            .expect("store grant");
        assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        db.store_agent_role_grant(scope, &event(1_001), grant)
            .await
            .expect_err("a fenced community admits no grant");

        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("agent_grant_admissions"), Some(&1));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_import_tables_refuse_writes_after_the_fence_and_are_purged() {
        use crate::channel_import::{
            ChannelImportAuth, PreparedImportBatch, PreparedImportItem, StartImportSessionParams,
        };
        use buzz_core::channel::{ChannelType, ChannelVisibility};

        let (_, scratch) = scratch_desired_state_database("deletion_channel_import").await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch database");
        let store = db.deletion_store();
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let owner = nostr::Keys::generate();
        let owner_key = owner.public_key().to_bytes();
        crate::user::ensure_user(db.pool(), community, &owner_key)
            .await
            .expect("owner");
        let channel_id = Uuid::new_v4();
        crate::channel::create_channel_with_id(
            db.pool(),
            community,
            channel_id,
            "import-purge",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner_key,
            None,
            &[],
        )
        .await
        .expect("channel");
        let auth = ChannelImportAuth {
            requester_pubkey: &owner_key,
            allow_operator_override: false,
            nip_fi: None,
            nip_fi_modes: &[],
        };
        let session = db
            .start_or_resume_channel_import_session(
                crate::Scope::Channel(community, channel_id),
                &auth,
                StartImportSessionParams {
                    channel_id,
                    resume_job_id: None,
                    source_namespace: "slack".into(),
                    source_channel_id: "C1".into(),
                    source_channel_name: "general".into(),
                    total_messages: 1,
                    require_private_target: false,
                },
            )
            .await
            .expect("start import session");
        sqlx::query(
            "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
             WHERE community_id = $1 AND channel_id = $2 AND id = $3",
        )
        .bind(community.as_uuid())
        .bind(channel_id)
        .bind(session.id)
        .execute(db.pool())
        .await
        .expect("fast-forward warmup");
        let ev = nostr::EventBuilder::new(nostr::Kind::Custom(9), "hello")
            .tags([nostr::Tag::parse(["h", &channel_id.to_string()]).expect("h")])
            .custom_created_at(nostr::Timestamp::from(1_700_000_000))
            .sign_with_keys(&owner)
            .expect("sign");
        let outcome = db
            .commit_channel_import_batch(
                crate::Scope::Channel(community, channel_id),
                session.id,
                &auth,
                1,
                [7u8; 32],
                PreparedImportBatch {
                    items: vec![PreparedImportItem {
                        source_message_id: "1700000000.000100".into(),
                        event: ev,
                        thread_meta: None,
                    }],
                    media_publication_hashes: Vec::new(),
                },
            )
            .await
            .expect("commit batch");
        assert!(matches!(
            outcome,
            crate::channel_import::BatchCommitOutcome::Committed { .. }
        ));

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        db.start_or_resume_channel_import_session(
            crate::Scope::Channel(community, channel_id),
            &auth,
            StartImportSessionParams {
                channel_id,
                resume_job_id: Some(session.id),
                source_namespace: "slack".into(),
                source_channel_id: "C1".into(),
                source_channel_name: "general".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("a fenced community admits no channel import session writes");

        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("channel_import_jobs"), Some(&1));
        assert_eq!(deleted.get("channel_import_event_map"), Some(&1));
    }

    async fn grant_deletion_subjects(
        db: &Db,
        community: CommunityId,
    ) -> (nostr::Keys, [u8; 32], Uuid) {
        use buzz_core::channel::{ChannelType, ChannelVisibility};

        let owner = nostr::Keys::generate();
        let owner_key = owner.public_key().to_bytes();
        let agent = nostr::Keys::generate().public_key().to_bytes();
        crate::user::ensure_user(db.pool(), community, &owner_key)
            .await
            .expect("owner");
        crate::user::ensure_user(db.pool(), community, &agent)
            .await
            .expect("agent");
        crate::user::set_agent_owner(db.pool(), community, &agent, &owner_key)
            .await
            .expect("record owner");
        let group = Uuid::new_v4();
        crate::channel::create_channel_with_id(
            db.pool(),
            community,
            group,
            "grants",
            ChannelType::Group,
            ChannelVisibility::Private,
            None,
            &owner_key,
            None,
            &[],
        )
        .await
        .expect("create group");
        (owner, agent, group)
    }

    /// Once a community is fenced for deletion, admission refuses its writes
    /// (and so its outbox rows), claims and backfill skip it, and its rows do
    /// not count against the backfill bound; the purge
    /// removes its outbox rows and backfill progress and keeps another
    /// community's.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn search_outbox_is_fenced_and_purged() {
        let (db, store) = store().await;
        crate::search_outbox::enable(&db.pool)
            .await
            .expect("enable outbox");
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let bystander = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id;
        let keys = nostr::Keys::generate();
        let message = |content: &str| {
            nostr::EventBuilder::new(nostr::Kind::Custom(9), content)
                .sign_with_keys(&keys)
                .expect("sign")
        };
        for owner in [community, bystander] {
            db.insert_event(Scope::Home(owner), &message("queued"))
                .await
                .expect("insert");
        }
        let queued = |owner: CommunityId| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM search_outbox WHERE community_id = $1",
                )
                .bind(owner.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count outbox rows")
            }
        };

        let backfill = |owner: CommunityId| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM search_backfill WHERE community_id = $1",
                )
                .bind(owner.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count backfill rows")
            }
        };
        let others: Vec<CommunityId> =
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM communities WHERE id <> $1")
                .bind(community.as_uuid())
                .fetch_all(&db.pool)
                .await
                .expect("other communities")
                .into_iter()
                .map(CommunityId::from_uuid)
                .collect();
        crate::search_index::register_first(
            &db.pool,
            crate::search_index::GenerationNames {
                index_name: "test-messages-v1-g1".into(),
                write_alias: "test-messages-write".into(),
            },
            1,
            true,
        )
        .await
        .expect("register first generation");
        let step = crate::search_backfill::step(
            &db.pool,
            1,
            &others,
            crate::search_index::FIRST_GENERATION,
        )
        .await
        .expect("backfill step")
        .expect("the community's backfill");
        assert_eq!((step.community, step.queued), (community, 1));
        assert_eq!(queued(community).await, 2);

        let token = fence_and_drain(&store, &request, &inventory).await;
        db.insert_event(Scope::Home(community), &message("after fence"))
            .await
            .expect_err("a fenced community admits no writes");
        assert_eq!(queued(community).await, 2);
        let mut skip = others.clone();
        skip.retain(|other| *other != bystander);
        let step = crate::search_backfill::step(
            &db.pool,
            10,
            &skip,
            crate::search_index::FIRST_GENERATION,
        )
        .await
        .expect("backfill step")
        .expect("the bystander's backfill");
        assert_eq!(
            step.community, bystander,
            "backfill skips a fenced community"
        );
        assert_eq!(
            crate::search_backfill::step(
                &db.pool,
                10,
                &skip,
                crate::search_index::FIRST_GENERATION
            )
            .await
            .expect("backfill step"),
            None
        );
        assert_eq!(backfill(community).await, 1);
        let batch = crate::search_outbox::claim_batch(&db.pool, 10, &[])
            .await
            .expect("claim")
            .expect("the bystander's batch");
        assert_eq!(
            batch.community(),
            bystander,
            "claims skip a fenced community"
        );
        drop(batch);
        // The fenced community's rows cannot drain before the purge, so they
        // do not count against the backfill bound of the others.
        assert_eq!(queued(bystander).await, 2);
        assert!(crate::search_backfill::outbox_below(&db.pool, 3)
            .await
            .expect("outbox depth"));

        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("search_outbox"), Some(&2));
        assert_eq!(deleted.get("search_backfill"), Some(&1));
        assert_eq!(queued(community).await, 0);
        assert_eq!(backfill(community).await, 0);
        assert_eq!(backfill(bystander).await, 1);
    }

    /// Once a community's deletion starts, its outbox admits no new item, a
    /// claim made before the fence can no longer finish, a claim of a scope
    /// the scan found before the fence takes nothing, prune leaves its done
    /// records, and the purge removes all its rows and no one else's.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn outbox_is_fenced_and_purged() {
        use crate::outbox::{self, Finish, Finished, NewOutboxItem};
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let bystander = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id;
        let payload = serde_json::json!({});
        let item = NewOutboxItem {
            channel_id: None,
            kind: "test.fence",
            dedup_key: None,
            payload: &payload,
            max_attempts: 3,
            run_after: Duration::ZERO,
            expires_after: None,
        };
        let enqueue = |owner: CommunityId| {
            let pool = db.pool.clone();
            let item = item.clone();
            async move {
                let mut tx = crate::begin_community_write_transaction(
                    &pool,
                    owner,
                    crate::observability::WriterOperation::EventWrite,
                )
                .await?;
                outbox::enqueue_in_transaction(&mut tx, &item).await?;
                tx.commit().await
            }
        };
        let queued = |owner: CommunityId| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE community_id = $1")
                    .bind(owner.as_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("count outbox rows")
            }
        };
        let lease = Duration::from_secs(300);
        let claim = |owner: CommunityId| {
            let pool = db.pool.clone();
            async move {
                outbox::claim_due(&pool, owner, None, &["test.fence"], 10, lease)
                    .await
                    .expect("claim")
                    .items
            }
        };

        // A done record old enough to prune, a held claim, and a due item.
        enqueue(community).await.expect("enqueue the done item");
        let done = claim(community).await;
        assert_eq!(done.len(), 1);
        assert_eq!(
            outbox::finish(&db.pool, &done[0], Finish::Done { keep: true })
                .await
                .expect("finish before fence"),
            Finished::Done
        );
        enqueue(community).await.expect("enqueue the held item");
        let claimed = claim(community).await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].community, community);
        enqueue(community).await.expect("enqueue the due item");
        enqueue(bystander).await.expect("enqueue bystander");
        let found = outbox::due_scopes(&db.pool, &["test.fence"], &[], 10)
            .await
            .expect("scan before fence");
        assert!(found.contains(&Scope::Home(community)), "{found:?}");

        // The fence lands between the scan and the claim.
        let token = fence_and_drain(&store, &request, &inventory).await;
        assert!(matches!(
            enqueue(community).await,
            Err(crate::DbError::AccessDenied(_))
        ));
        assert_eq!(queued(community).await, 3);
        let fenced = outbox::claim_due(&db.pool, community, None, &["test.fence"], 10, lease)
            .await
            .expect("claim after fence");
        assert_eq!(
            fenced,
            outbox::Claim {
                refused: true,
                ..outbox::Claim::default()
            },
            "a claim of a scope the scan found before the fence is refused"
        );
        assert_eq!(
            outbox::finish(&db.pool, &claimed[0], Finish::Done { keep: false })
                .await
                .expect("finish after fence"),
            Finished::Lost
        );
        let bystander_items = claim(bystander).await;
        assert_eq!(bystander_items.len(), 1);
        assert_eq!(bystander_items[0].community, bystander);
        assert_eq!(
            outbox::prune(
                &db.pool,
                community,
                None,
                "test.fence",
                Duration::ZERO,
                Duration::ZERO,
                10
            )
            .await
            .expect("prune"),
            0,
            "a fenced community keeps its done record until the purge"
        );
        assert_eq!(queued(community).await, 3);

        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("outbox"), Some(&3));
        assert_eq!(queued(community).await, 0);
        assert_eq!(queued(bystander).await, 1);
    }

    /// Once a community's deletion starts, the per-user mentions index takes
    /// no new row from its worker, and the purge removes the community's rows
    /// and keeps another community's.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn user_mentions_are_fenced_and_purged() {
        let (db, store) = store().await;
        crate::user_mentions::activate(&db.pool)
            .await
            .expect("activate the index");
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let bystander = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id;
        let user = nostr::Keys::generate().public_key();
        // The row is written the way production writes it: an event that
        // mentions the user, its queued item, and the worker applying it.
        let post = |owner: CommunityId, text: &'static str| {
            let db = db.clone();
            async move {
                let event = nostr::EventBuilder::new(nostr::Kind::Custom(1), text)
                    .tags([nostr::Tag::parse(["p", user.to_hex().as_str()]).expect("p tag")])
                    .sign_with_keys(&nostr::Keys::generate())
                    .expect("event");
                let mut tx = crate::begin_community_event_write_transaction(
                    &db.pool,
                    crate::WriteScope::Home(owner),
                    crate::observability::WriterOperation::EventWrite,
                )
                .await
                .expect("admit");
                crate::event::insert_event_in_transaction(&mut tx, &event, None)
                    .await
                    .expect("insert event");
                crate::insert_mentions_in_transaction(&mut tx, &event, None)
                    .await
                    .expect("index mentions");
                tx.commit().await.expect("commit");
                db.outbox_store()
                    .claim_due(
                        &Scope::Home(owner),
                        &[crate::user_mentions::OUTBOX_KIND],
                        10,
                        std::time::Duration::from_secs(300),
                    )
                    .await
                    .expect("claim")
                    .items
            }
        };
        let rows = |owner: CommunityId| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM user_mentions WHERE community_id = $1",
                )
                .bind(owner.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count user mentions")
            }
        };
        let indexer = db.user_mention_indexer();
        for owner in [community, bystander] {
            for item in post(owner, "first").await {
                indexer.apply(&item).await.expect("index");
            }
        }
        let late = post(community, "second").await;
        assert_eq!(late.len(), 1);

        let token = fence_and_drain(&store, &request, &inventory).await;
        let refused = indexer
            .apply(&late[0])
            .await
            .expect_err("the user's transaction is not admitted");
        assert!(
            matches!(refused, crate::DbError::AccessDenied(_)),
            "{refused:?}"
        );
        assert_eq!(rows(community).await, 1, "a refused write changes nothing");
        assert_eq!(rows(bystander).await, 1);

        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("user_mentions"), Some(&1));
        assert_eq!(rows(community).await, 0);
        assert_eq!(rows(bystander).await, 1);
    }

    /// Once a community is fenced for deletion it takes no new grant, and
    /// the purge removes its grants and keeps another community's.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn git_grants_are_fenced_and_purged() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let bystander = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id;
        let grant = |owner: CommunityId| {
            let pool = db.pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO git_grants (community_id, grant_event_id, owner_pubkey, \
                     agent_pubkey, level, created_at) VALUES ($1, $2, $3, $4, 'push', now())",
                )
                .bind(owner.as_uuid())
                .bind(Uuid::new_v4().simple().to_string())
                .bind([1u8; 32].as_slice())
                .bind([2u8; 32].as_slice())
                .execute(&pool)
                .await
                .expect("grant")
            }
        };
        let grants = |owner: CommunityId| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM git_grants WHERE community_id = $1",
                )
                .bind(owner.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count grants")
            }
        };
        for owner in [community, bystander] {
            grant(owner).await;
        }
        let token = fence_and_drain(&store, &request, &inventory).await;
        assert!(
            db.begin_event_write_transaction(crate::WriteScope::Community(community))
                .await
                .is_err(),
            "a fenced community admits no grant command"
        );
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("git_grants"), Some(&1));
        assert_eq!(grants(community).await, 0);
        assert_eq!(grants(bystander).await, 1);
    }

    /// Approve, claim, fence, drain and remove bindings, leaving the request
    /// ready for `purge_postgres`.
    async fn fence_and_drain(
        store: &DeletionStore,
        request: &DeletionRequest,
        inventory: &FrozenInventory,
    ) -> LeaseToken {
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        token
    }

    /// `count` events for `community`, alternating between the `events_p_past`
    /// partition and the current month's.
    async fn seed_events_across_partitions(db: &Db, community: Uuid, count: i32) {
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
             SELECT $1, decode(md5($1::text || g) || md5(g || $1::text), 'hex'), \
                    decode(repeat('02', 32), 'hex'), \
                    CASE WHEN g % 2 = 0 THEN timestamptz '2025-06-01' ELSE now() END, \
                    1, '[]'::jsonb, '', decode(repeat('03', 64), 'hex') \
             FROM generate_series(1, $2) g",
        )
        .bind(community)
        .bind(count)
        .execute(&db.pool)
        .await
        .expect("seed events");
    }

    /// A tenant larger than one batch is purged across `events` partitions
    /// and relay-admin rows, another community's rows stay, and the batches
    /// clear the request's retry streak. Mutation oracles: stop a table after
    /// its first batch → rows remain → RED; skip the streak reset → RED. The
    /// change-step guards are covered by
    /// `change_picked_rows_fails_when_a_picked_row_does_not_match`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_runs_in_batches_across_event_partitions() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = *request.community_id.as_uuid();
        let bystander = *db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id
            .as_uuid();
        seed_events_across_partitions(&db, community, 7).await;
        seed_events_across_partitions(&db, bystander, 3).await;
        seed_relay_admin_rows(&db, community).await;
        let partitions: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT tableoid) FROM events WHERE community_id = $1",
        )
        .bind(community)
        .fetch_one(&db.pool)
        .await
        .expect("count partitions");
        assert_eq!(partitions, 2, "the seed spans two partitions");
        let token = fence_and_drain(&store, &request, &inventory).await;

        let deleted = store
            .purge_postgres_in_batches(&token, 2)
            .await
            .expect("batched purge");

        assert_eq!(deleted["events"], 7);
        assert_eq!(deleted["relay_admin_outbox"], 2);
        assert_eq!(deleted["relay_admin_actions"], 2);
        let events = |owner: Uuid| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events WHERE community_id = $1")
                    .bind(owner)
                    .fetch_one(&pool)
                    .await
                    .expect("count events")
            }
        };
        assert_eq!(events(community).await, 0);
        assert_eq!(events(bystander).await, 3);
        let detail: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM community_deletion_checkpoints \
             WHERE request_id = $1 AND unit_key = 'purge:events' AND status = 'completed'",
        )
        .bind(request.id)
        .fetch_one(&db.pool)
        .await
        .expect("events checkpoint");
        assert_eq!(
            detail,
            serde_json::json!({"rows": 7, "progress_generation": token.generation})
        );
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::PostgresPurged
        );
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache purged");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("no tenant rows remain");
    }

    /// A failed purge attempt that committed a batch made progress, so it
    /// does not count toward the block; the eighth attempt after it without
    /// progress blocks. Mutation oracle: ignore `progressed` in
    /// `record_retry` → the productive attempt counts 1 and the seventh
    /// progress-free attempt blocks → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_attempt_that_made_progress_does_not_count_toward_the_block() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        seed_events_across_partitions(&db, *request.community_id.as_uuid(), 3).await;
        let token = fence_and_drain(&store, &request, &inventory).await;
        let fence_generation = token.fence_generation;
        let unit = PurgeUnit {
            action: PurgeAction::Delete,
            table: "events",
            predicate: "community_id = $1".to_owned(),
            lock_rows: false,
            checkpoint: "purge:events".to_owned(),
        };
        store
            .purge_in_batches(&token, fence_generation.expect("fenced"), &[], &unit, 2)
            .await
            .expect("events batches commit");
        let fail = |lease: LeaseToken| {
            let store = store.clone();
            async move {
                store
                    .record_retry(
                        &lease,
                        DeletionStage::BindingsRemoved,
                        "purge:users",
                        "dependency unavailable",
                        Duration::ZERO,
                    )
                    .await
                    .expect("record retry");
                store.get(lease.request_id).await.expect("load retry state")
            }
        };

        let productive = fail(token).await;
        assert_eq!(productive.retry_count, 0);
        assert_eq!(productive.retry_stage, Some(DeletionStage::BindingsRemoved));
        assert!(productive.blocked_reason.is_none());

        for attempt in 1..=8 {
            let claim = store
                .claim_specific(
                    request.id,
                    &format!("executor-{attempt}"),
                    DEFAULT_LEASE_DURATION,
                )
                .await
                .expect("claim retryable request")
                .expect("request remains claimable before exhaustion");
            let observed = fail(LeaseToken {
                fence_generation,
                ..claim.lease
            })
            .await;
            assert_eq!(observed.retry_count, attempt);
            assert_eq!(observed.blocked_reason.is_some(), attempt == 8);
        }
    }

    /// Purge progress clears the retry streak even when the attempt ends
    /// without `record_retry`, and it counts only in its own stage. Seven
    /// failures, then a productive batch and a lost lease: the successor's
    /// failure records 1. Then a productive purge advances the stage, and a
    /// failure at `postgres_purged` under the same lease records 1.
    /// Mutation oracles: drop the batch's streak reset → the successor's
    /// failure records 8 and blocks → RED; match progress in any stage → the
    /// `postgres_purged` failure records 0 → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_progress_survives_a_lost_lease_and_stays_in_its_stage() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = *request.community_id.as_uuid();
        seed_events_across_partitions(&db, community, 3).await;
        sqlx::query("INSERT INTO search_backfill (community_id) VALUES ($1)")
            .bind(community)
            .execute(&db.pool)
            .await
            .expect("seed search backfill");
        let token = fence_and_drain(&store, &request, &inventory).await;
        let fence_generation = token.fence_generation;
        let fail = |lease: LeaseToken, stage: DeletionStage| {
            let store = store.clone();
            async move {
                store
                    .record_retry(
                        &lease,
                        stage,
                        "purge:users",
                        "dependency unavailable",
                        Duration::ZERO,
                    )
                    .await
                    .expect("record retry");
                store.get(lease.request_id).await.expect("load retry state")
            }
        };
        let claim = |owner: String| {
            let store = store.clone();
            async move {
                let claim = store
                    .claim_specific(request.id, &owner, DEFAULT_LEASE_DURATION)
                    .await
                    .expect("claim retryable request")
                    .expect("request remains claimable");
                LeaseToken {
                    fence_generation,
                    ..claim.lease
                }
            }
        };

        let mut lease = token;
        for attempt in 1..=7 {
            let observed = fail(lease, DeletionStage::BindingsRemoved).await;
            assert_eq!(observed.retry_count, attempt);
            lease = claim(format!("executor-{attempt}")).await;
        }
        let unit = PurgeUnit {
            action: PurgeAction::Delete,
            table: "search_backfill",
            predicate: "community_id = $1".to_owned(),
            lock_rows: true,
            checkpoint: "purge:search_backfill".to_owned(),
        };
        store
            .purge_in_batches(&lease, fence_generation.expect("fenced"), &[], &unit, 2)
            .await
            .expect("search_backfill batch commits");
        store
            .stop_executor(Some(&lease), "executor-7")
            .await
            .expect("the lease is lost before record_retry");
        let successor = claim("successor".to_owned()).await;
        let observed = fail(successor, DeletionStage::BindingsRemoved).await;
        assert_eq!(
            observed.retry_count, 1,
            "the committed batch cleared the streak"
        );
        assert!(observed.blocked_reason.is_none());

        let lease = claim("purger".to_owned()).await;
        let deleted = store
            .purge_postgres_in_batches(&lease, 2)
            .await
            .expect("batched purge");
        assert_eq!(deleted["events"], 3);
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::PostgresPurged
        );
        let observed = fail(lease, DeletionStage::PostgresPurged).await;
        assert_eq!(
            observed.retry_count, 1,
            "purge progress does not count here"
        );
        assert_eq!(observed.retry_stage, Some(DeletionStage::PostgresPurged));
    }

    /// The search indexer's reset deletes every `search_backfill` row without
    /// community admission. A purge batch that picks a row the reset holds
    /// waits for it and finishes without a shortfall. Mutation oracle: pick
    /// `search_backfill` without a row lock → the batch's DELETE finds the
    /// row gone → `InvalidData` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_waits_for_a_concurrent_search_backfill_reset() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        sqlx::query("INSERT INTO search_backfill (community_id) VALUES ($1)")
            .bind(request.community_id.as_uuid())
            .execute(&db.pool)
            .await
            .expect("seed search backfill");
        let token = fence_and_drain(&store, &request, &inventory).await;
        let mut reset = db.pool.begin().await.expect("begin reset");
        sqlx::query("DELETE FROM search_backfill")
            .execute(&mut *reset)
            .await
            .expect("reset holds the row");
        let release = async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let parked: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                         WHERE datname = current_database() AND wait_event_type = 'Lock')",
                    )
                    .fetch_one(&db.pool)
                    .await
                    .expect("inspect lock waiters");
                    if parked {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the purge never waited on the reset");
            reset.commit().await.expect("commit reset");
        };

        let (purged, ()) = tokio::join!(store.purge_postgres_in_batches(&token, 2), release);

        let deleted = purged.expect("purge finishes without a shortfall");
        assert_eq!(deleted.get("search_backfill").copied().unwrap_or(0), 0);
    }

    /// The key walk visits every tenant row once and no other community's
    /// row, across `events` partitions. It binds the production pick SQL and
    /// key discovery, and only reads. Mutation oracles: `>` becomes `>=` →
    /// a row repeats → RED; the cursor is ignored → the walk never ends → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_key_walk_visits_each_tenant_row_once() {
        let (db, _store) = store().await;
        let community = *db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("walk-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("community")
            .id
            .as_uuid();
        let bystander = *db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id
            .as_uuid();
        seed_events_across_partitions(&db, community, 7).await;
        seed_events_across_partitions(&db, bystander, 3).await;
        let keys = purge_key_columns(&db.pool, "events")
            .await
            .expect("key columns")
            .expect("events keys start with community_id");
        assert_eq!(
            keys.iter()
                .map(|(column, _)| column.as_str())
                .collect::<Vec<_>>(),
            ["created_at", "id"]
        );
        assert_eq!(
            purge_key_columns(&db.pool, "product_feedback")
                .await
                .expect("feedback keys"),
            None,
            "a key that does not start with community_id is not walked"
        );
        let predicate = "community_id = $1";
        let first = purge_pick_sql("events", predicate, Some(&keys), false, false);
        let next = purge_pick_sql("events", predicate, Some(&keys), true, false);
        let mut seen = Vec::new();
        let mut cursor: Option<serde_json::Value> = None;
        for _ in 0..10 {
            let mut query = sqlx::query_as::<_, (String, String, Option<serde_json::Value>)>(
                AssertSqlSafe(if cursor.is_some() {
                    next.clone()
                } else {
                    first.clone()
                }),
            )
            .bind(community)
            .bind(2_i64);
            if let Some(cursor) = &cursor {
                query = query.bind(cursor.clone());
            }
            let page = query.fetch_all(&db.pool).await.expect("walk page");
            let full = page.len() == 2;
            cursor = page.last().and_then(|(_, _, key)| key.clone());
            seen.extend(page.into_iter().map(|(relation, ctid, _)| (relation, ctid)));
            if !full {
                break;
            }
        }
        let mut expected: Vec<(String, String)> = sqlx::query_as(
            "SELECT tableoid::regclass::text, ctid::text FROM events WHERE community_id = $1",
        )
        .bind(community)
        .fetch_all(&db.pool)
        .await
        .expect("tenant rows");
        expected.sort();
        let walked = seen.len();
        seen.sort();
        seen.dedup();
        assert_eq!(walked, 7, "the walk visits each row once");
        assert_eq!(seen, expected);
    }

    /// The change step fails a batch when a picked `ctid` does not hold a
    /// matching row, and changes nothing outside the community. Mutation
    /// oracles: drop the predicate from the change → the bystander row is
    /// deleted → RED; drop the shortfall check → the call succeeds → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn change_picked_rows_fails_when_a_picked_row_does_not_match() {
        let (db, _store) = store().await;
        let community = *db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("change-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("community")
            .id
            .as_uuid();
        let bystander = *db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id
            .as_uuid();
        let users = |owner: Uuid| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) RETURNING ctid::text",
                )
                .bind(owner)
                .bind(Uuid::new_v4().as_bytes().repeat(2))
                .fetch_one(&pool)
                .await
                .expect("seed user")
            }
        };
        let target = users(community).await;
        let other = users(bystander).await;
        let count = |owner: Uuid| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users WHERE community_id = $1")
                    .bind(owner)
                    .fetch_one(&pool)
                    .await
                    .expect("count users")
            }
        };

        let mut tx = db.pool.begin().await.expect("begin");
        let error = change_picked_rows(
            &mut tx,
            PurgeAction::Delete,
            "users",
            "community_id = $1",
            &community,
            vec![target.clone(), other],
        )
        .await
        .expect_err("a picked row outside the community fails the batch");
        assert!(matches!(error, DbError::InvalidData(_)), "{error:?}");
        tx.rollback().await.expect("rollback");
        assert_eq!(count(bystander).await, 1);

        let mut tx = db.pool.begin().await.expect("begin");
        let changed = change_picked_rows(
            &mut tx,
            PurgeAction::Delete,
            "users",
            "community_id = $1",
            &community,
            vec![target],
        )
        .await
        .expect("matching rows change");
        tx.commit().await.expect("commit");
        assert_eq!(changed, 1);
        assert_eq!(count(community).await, 0);
        assert_eq!(count(bystander).await, 1);
    }

    /// A migration waits for one purge batch, not for the whole purge. Park
    /// the purge in its `users` batch, queue the migration lock behind it,
    /// then let the batch finish: the migration gets the lock before the
    /// purge writes its tombstone, and the purge finishes after it. Mutation
    /// oracle: purge in one transaction → the migration gets the lock only
    /// after the tombstone → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_waits_for_one_purge_batch_not_the_whole_purge() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = *request.community_id.as_uuid();
        sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
            .bind(community)
            .bind(vec![7_u8; 32])
            .execute(&db.pool)
            .await
            .expect("seed user");
        let token = fence_and_drain(&store, &request, &inventory).await;

        let mut blocker = db.pool.begin().await.expect("begin purge pause");
        sqlx::query("SELECT pubkey FROM users WHERE community_id = $1 FOR UPDATE")
            .bind(community)
            .execute(&mut *blocker)
            .await
            .expect("park the purge at the users batch");
        let purge_name = format!("batched-purge-{}", Uuid::new_v4().simple());
        let purge_store =
            Db::from_pool(crate::test_support::named_pool(&purge_name).await).deletion_store();
        let purge_token = token.clone();
        let purge = tokio::spawn(async move { purge_store.purge_postgres(&purge_token).await });
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;

        let migration_name = format!("batched-purge-migration-{}", Uuid::new_v4().simple());
        let migration_pool = crate::test_support::named_pool(&migration_name).await;
        let migration = tokio::spawn(async move {
            let mut conn = migration_pool
                .acquire()
                .await
                .expect("migration connection");
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
                .execute(&mut *conn)
                .await
                .expect("take the migration lock");
            conn
        });
        crate::test_support::wait_for_lock_wait(&db.pool, &migration_name).await;
        blocker.rollback().await.expect("resume purge");

        let mut conn = tokio::time::timeout(Duration::from_secs(5), migration)
            .await
            .expect("the migration waits for one batch only")
            .expect("join migration");
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::BindingsRemoved,
            "the migration got the lock before the tombstone"
        );
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
            .execute(&mut *conn)
            .await
            .expect("release the migration lock");
        tokio::time::timeout(Duration::from_secs(15), purge)
            .await
            .expect("purge finishes")
            .expect("join purge")
            .expect("purge after the migration");
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::PostgresPurged
        );
    }

    /// A batch whose executor lost the lease commits nothing, and the
    /// successor's counts include rows the first executor committed. Park
    /// the second `events` batch on a locked row, hand the lease to a
    /// successor, then release the row. Mutation oracles: drop the lease
    /// check before commit → the stale batch deletes events → RED; keep
    /// counts in memory → the successor reports only the remainder → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn stale_purge_batch_commits_nothing_and_resume_counts_every_attempt() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = *request.community_id.as_uuid();
        // Three rows in the 2025-06 partition, four in the current one.
        seed_events_across_partitions(&db, community, 7).await;
        let token = fence_and_drain(&store, &request, &inventory).await;
        let events = || {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events WHERE community_id = $1")
                    .bind(community)
                    .fetch_one(&pool)
                    .await
                    .expect("count events")
            }
        };

        let mut blocker = db.pool.begin().await.expect("begin purge pause");
        sqlx::query(
            "SELECT id FROM events WHERE community_id = $1 \
             AND created_at <> timestamptz '2025-06-01' FOR UPDATE",
        )
        .bind(community)
        .execute(&mut *blocker)
        .await
        .expect("park the purge in the current partition");
        let purge_name = format!("stale-purge-{}", Uuid::new_v4().simple());
        let purge_store =
            Db::from_pool(crate::test_support::named_pool(&purge_name).await).deletion_store();
        let stale_token = token.clone();
        let stale =
            tokio::spawn(
                async move { purge_store.purge_postgres_in_batches(&stale_token, 2).await },
            );
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;
        let parked = events().await;
        assert!(parked < 7, "a batch committed before the pause");

        store
            .stop_executor(Some(&token), "executor")
            .await
            .expect("release the lease");
        let successor = store
            .claim_specific(request.id, "successor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("successor won the claim");
        let successor = LeaseToken {
            fence_generation: token.fence_generation,
            ..successor.lease
        };
        blocker.rollback().await.expect("resume the stale batch");
        let error = tokio::time::timeout(Duration::from_secs(15), stale)
            .await
            .expect("stale purge returns")
            .expect("join stale purge")
            .expect_err("the stale batch must not commit");
        assert!(matches!(error, DbError::AccessDenied(_)), "{error:?}");
        assert_eq!(events().await, parked, "the stale batch rolled back");
        let checkpoint = || {
            let pool = db.pool.clone();
            async move {
                sqlx::query_as::<_, (String, i64, serde_json::Value)>(
                    "SELECT status, lease_generation, detail FROM community_deletion_checkpoints \
                     WHERE request_id = $1 AND unit_key = 'purge:events'",
                )
                .bind(request.id)
                .fetch_one(&pool)
                .await
                .expect("events checkpoint")
            }
        };
        assert_eq!(
            checkpoint().await,
            (
                "started".to_owned(),
                token.generation,
                serde_json::json!({"rows": 7 - parked, "progress_generation": token.generation})
            ),
            "only the committed batches are recorded"
        );

        let deleted = store
            .purge_postgres_in_batches(&successor, 2)
            .await
            .expect("successor purge");
        assert_eq!(deleted["events"], 7, "the total covers both attempts");
        assert_eq!(events().await, 0);
        assert_eq!(
            checkpoint().await,
            (
                "completed".to_owned(),
                successor.generation,
                serde_json::json!({"rows": 7, "progress_generation": successor.generation})
            )
        );
        let tombstone: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM community_deletion_checkpoints \
             WHERE request_id = $1 AND unit_key = 'postgres_tombstone_committed'",
        )
        .bind(request.id)
        .fetch_one(&db.pool)
        .await
        .expect("tombstone checkpoint");
        assert_eq!(tombstone["events"], 7);
    }

    /// The final provenance check runs after the community lifecycle lock,
    /// so it sees a feedback row whose writer locked the community first.
    /// The writer here does what `product_feedback::insert` does: it writes
    /// the row, then takes the community key-share lock, and commits while
    /// the tombstone transaction waits on that lock. This pins only that
    /// order. A writer that locks the community after the tombstone
    /// transaction does is not covered. Mutation oracle: scan before the
    /// lifecycle lock → the scan misses the uncommitted row and the purge
    /// tombstones the community → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn final_provenance_check_sees_feedback_that_locked_the_community_first() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let token = fence_and_drain(&store, &request, &inventory).await;

        let mut writer = db.pool.begin().await.expect("begin feedback write");
        let feedback_id: Uuid = sqlx::query_scalar(
            "INSERT INTO product_feedback \
             (community_id, event_id, submitter_pubkey, body, event_created_at) \
             VALUES ($1, $2, $3, 'late feedback', now()) RETURNING id",
        )
        .bind(community.as_uuid())
        .bind(Uuid::new_v4().as_bytes().repeat(2))
        .bind(vec![7_u8; 32])
        .fetch_one(&mut *writer)
        .await
        .expect("write feedback");
        crate::store::reference_check::require_community(&mut writer, community)
            .await
            .expect("lock the community like the feedback writer");

        let purge_name = format!("late-feedback-purge-{}", Uuid::new_v4().simple());
        let purge_store =
            Db::from_pool(crate::test_support::named_pool(&purge_name).await).deletion_store();
        let purge_token = token.clone();
        let purge = tokio::spawn(async move { purge_store.purge_postgres(&purge_token).await });
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;
        writer.commit().await.expect("commit feedback");

        let error = tokio::time::timeout(Duration::from_secs(15), purge)
            .await
            .expect("purge returns")
            .expect("join purge")
            .expect_err("the purge must see the committed feedback row");
        assert!(matches!(error, DbError::InvalidData(_)), "{error:?}");
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::BindingsRemoved
        );
        assert!(tombstone_detail(&db, request.id).await.is_none());

        store.purge_postgres(&token).await.expect("retry purge");
        let provenance: Option<Uuid> =
            sqlx::query_scalar("SELECT community_id FROM product_feedback WHERE id = $1")
                .bind(feedback_id)
                .fetch_one(&db.pool)
                .await
                .expect("feedback row");
        assert_eq!(provenance, None, "the retry cleared the late row");
    }

    /// The final transaction checks the lease again just before it advances
    /// the stage. Park it on the community lock, expire the lease at the
    /// transaction's start time, then let it go. Mutation oracle: drop that
    /// check → the stage update compares the lease with the transaction
    /// start, accepts it and writes the tombstone → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn final_purge_transaction_rolls_back_when_the_lease_expires_while_parked() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = request.community_id;
        let token = fence_and_drain(&store, &request, &inventory).await;

        let mut blocker = db.pool.begin().await.expect("begin purge pause");
        crate::store::reference_check::require_community(&mut blocker, community)
            .await
            .expect("park the tombstone on the community lock");
        let purge_name = format!("expired-final-purge-{}", Uuid::new_v4().simple());
        let purge_store =
            Db::from_pool(crate::test_support::named_pool(&purge_name).await).deletion_store();
        let purge_token = token.clone();
        let purge = tokio::spawn(async move { purge_store.purge_postgres(&purge_token).await });
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;
        let expired = sqlx::query(
            "UPDATE community_deletion_requests SET lease_until = activity.xact_start \
             FROM pg_stat_activity activity \
             WHERE id = $1 AND activity.datname = current_database() \
               AND activity.application_name = $2",
        )
        .bind(request.id)
        .bind(&purge_name)
        .execute(&db.pool)
        .await
        .expect("expire the lease")
        .rows_affected();
        assert_eq!(expired, 1);
        blocker.rollback().await.expect("resume purge");

        let error = tokio::time::timeout(Duration::from_secs(15), purge)
            .await
            .expect("purge returns")
            .expect("join purge")
            .expect_err("an expired lease must not tombstone");
        assert!(matches!(error, DbError::AccessDenied(_)), "{error:?}");
        assert_eq!(
            store.get(request.id).await.expect("request").stage,
            DeletionStage::BindingsRemoved
        );
        assert!(tombstone_detail(&db, request.id).await.is_none());
    }

    /// The tombstone summary keeps the rows an earlier attempt deleted from
    /// a table that is gone before the next attempt. The summary comes from
    /// the checkpoints, not from this attempt's units. A live pending table
    /// is the one the purge lists only when present, so dropping it between
    /// attempts makes the two differ. The first attempt purges it, then parks
    /// on `users` and loses its lease. The table is dropped, and the successor
    /// finishes. Mutation oracle: build the summary from this attempt's units
    /// → the pending table is missing → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn tombstone_summary_keeps_a_dropped_tables_earlier_rows() {
        let (db, store, scratch) = scratch_store("deletion_dropped_summary").await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = *request.community_id.as_uuid();
        let pending = PENDING_SCOPED_TABLES[0];
        for statement in [
            "INSERT INTO users (community_id, pubkey) VALUES ($1, decode(repeat('51', 32), 'hex'))"
                .to_owned(),
            format!("CREATE TABLE {pending} (community_id UUID NOT NULL)"),
            format!("INSERT INTO {pending} (community_id) VALUES ($1)"),
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .bind(community)
                .execute(&db.pool)
                .await
                .expect("seed pending table");
        }
        let token = fence_and_drain(&store, &request, &inventory).await;

        let mut blocker = db.pool.begin().await.expect("begin purge pause");
        let locked = sqlx::query("SELECT 1 FROM users WHERE community_id = $1 FOR UPDATE")
            .bind(community)
            .execute(&mut *blocker)
            .await
            .expect("park the purge after the pending table")
            .rows_affected();
        assert_eq!(locked, 1, "the purge parks on the target's user row");
        let purge_name = format!("dropped-summary-purge-{}", Uuid::new_v4().simple());
        let purge_store =
            Db::from_pool(crate::test_support::named_pool_on(scratch.url(), &purge_name).await)
                .deletion_store();
        let stale_token = token.clone();
        let stale = tokio::spawn(async move { purge_store.purge_postgres(&stale_token).await });
        crate::test_support::wait_for_lock_wait(&db.pool, &purge_name).await;
        store
            .stop_executor(Some(&token), "executor")
            .await
            .expect("release the lease");
        blocker.rollback().await.expect("resume the stale purge");
        let error = tokio::time::timeout(Duration::from_secs(15), stale)
            .await
            .expect("stale purge returns")
            .expect("join stale purge")
            .expect_err("the stale attempt stops");
        assert!(matches!(error, DbError::AccessDenied(_)), "{error:?}");

        sqlx::query(AssertSqlSafe(format!("DROP TABLE {pending}")))
            .execute(&db.pool)
            .await
            .expect("drop the pending table");
        let successor = store
            .claim_specific(request.id, "successor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("successor won the claim");
        let successor = LeaseToken {
            fence_generation: token.fence_generation,
            ..successor.lease
        };
        let deleted = store
            .purge_postgres(&successor)
            .await
            .expect("successor purge");
        assert_eq!(deleted.get(pending), Some(&1), "the first attempt's row");
        let tombstone = tombstone_detail(&db, request.id)
            .await
            .expect("tombstone checkpoint");
        assert_eq!(tombstone[pending], 1);
    }

    /// The `postgres_tombstone_committed` checkpoint's detail, if written.
    async fn tombstone_detail(db: &Db, request_id: Uuid) -> Option<serde_json::Value> {
        sqlx::query_scalar(
            "SELECT detail FROM community_deletion_checkpoints \
             WHERE request_id = $1 AND unit_key = 'postgres_tombstone_committed'",
        )
        .bind(request_id)
        .fetch_optional(&db.pool)
        .await
        .expect("tombstone checkpoint")
    }

    /// A database of its own, so tables a test adds stay out of other tests'
    /// catalogs.
    async fn scratch_store(prefix: &str) -> (Db, DeletionStore, ScratchDb) {
        let scratch = ScratchDb::create(&crate::test_support::database_url(), prefix).await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch deletion DB");
        db.migrate().await.expect("migrate scratch deletion DB");
        let store = db.deletion_store();
        (db, store, scratch)
    }

    /// A migration can add a `community_id` table before the release that
    /// lists it. Deletion runs anyway: it leaves the table out of the
    /// inventory, purges what it lists, and does not touch the table. The
    /// exact check still reports it, which is what fails CI.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn deletion_skips_a_table_no_list_names() {
        let (db, store, _scratch) = scratch_store("deletion_unlisted").await;
        sqlx::query("CREATE TABLE unlisted_tenant_rows (community_id UUID NOT NULL)")
            .execute(&db.pool)
            .await
            .expect("create unlisted table");
        let drift = store
            .validate_catalog()
            .await
            .expect_err("the exact check reports the unlisted table")
            .to_string();
        assert!(
            drift.contains("(missing=, unknown=unlisted_tenant_rows)"),
            "{drift}"
        );

        let bystander = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("bystander community")
            .id;
        sqlx::query("INSERT INTO unlisted_tenant_rows (community_id) VALUES ($1)")
            .bind(bystander.as_uuid())
            .execute(&db.pool)
            .await
            .expect("seed bystander row");
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let (request, inventory) = inventoried_request(&db, &store).await;
        assert!(!inventory
            .schema
            .scoped_tables
            .iter()
            .any(|table| table == "unlisted_tenant_rows"));
        assert!(!inventory
            .schema
            .row_counts
            .contains_key("unlisted_tenant_rows"));

        let token = fence_and_drain(&store, &request, &inventory).await;
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert!(!deleted.contains_key("unlisted_tenant_rows"));
        store
            .mark_cache_purged(&token, serde_json::json!({"test_cache": "empty"}))
            .await
            .expect("cache purged");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("verification skips the unlisted table");
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM unlisted_tenant_rows")
            .fetch_one(&db.pool)
            .await
            .expect("count unlisted rows");
        assert_eq!(remaining, 1, "the bystander row is untouched");
        store
            .inventory_request_schema(&request)
            .await
            .expect("inventory for the request");

        // Each skip names the step, the community and, once a request
        // exists, the request, so an operator can later find the deletions
        // that left rows in the table.
        let skips: Vec<serde_json::Value> = logs
            .records()
            .into_iter()
            .filter(|record| record["target"] == "buzz_db::store::deletion")
            .map(|record| record["fields"].clone())
            .filter(|fields| {
                fields["message"]
                    == "community deletion skips tenant tables this release does not list"
            })
            .collect();
        let steps: Vec<&str> = skips
            .iter()
            .map(|fields| fields["step"].as_str().expect("step"))
            .collect();
        for step in ["inventory", "claim", "purge", "verify"] {
            assert!(steps.contains(&step), "{step} not in {steps:?}");
        }
        // The purge runs many batches but checks and warns once per attempt.
        assert_eq!(
            steps.iter().filter(|step| **step == "purge").count(),
            1,
            "{steps:?}"
        );
        for fields in &skips {
            assert_eq!(fields["community_id"], request.community_id.to_string());
            assert!(
                fields["tables"]
                    .as_str()
                    .is_some_and(|tables| tables.contains("unlisted_tenant_rows")),
                "{fields}"
            );
            if fields["step"] != "inventory" {
                assert_eq!(fields["request_id"], request.id.to_string(), "{fields}");
            }
        }
        // A community-only inventory has no request to name; the
        // executor's inventory for a request does.
        let inventories: Vec<&serde_json::Value> = skips
            .iter()
            .filter(|fields| fields["step"] == "inventory")
            .map(|fields| &fields["request_id"])
            .collect();
        assert!(
            inventories.contains(&&serde_json::Value::Null),
            "{inventories:?}"
        );
        assert!(
            inventories.contains(&&serde_json::Value::String(request.id.to_string())),
            "{inventories:?}"
        );
    }

    /// A purge batch checks the catalog against the attempt's first check.
    /// An unlisted table a migration adds mid-purge fails the attempt with a
    /// retryable error, not a safety error that would block the request; the
    /// next attempt skips it and finishes.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_batch_fails_when_an_unlisted_table_appears_mid_purge() {
        let (db, store, _scratch) = scratch_store("deletion_mid_purge").await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let token = fence_and_drain(&store, &request, &inventory).await;
        let generation = require_fence_generation(&token).expect("fence generation");
        store
            .begin_purge_batch(&token, generation, &[])
            .await
            .expect("batch before the migration")
            .rollback()
            .await
            .expect("rollback");

        sqlx::query("CREATE TABLE unlisted_tenant_rows (community_id UUID NOT NULL)")
            .execute(&db.pool)
            .await
            .expect("create unlisted table");
        let Err(error) = store.begin_purge_batch(&token, generation, &[]).await else {
            panic!("a new unlisted table fails the batch");
        };
        assert!(
            matches!(&error, DbError::InvalidData(message) if message.contains("unlisted_tenant_rows")),
            "{error:?}"
        );
        store
            .begin_purge_batch(&token, generation, &["unlisted_tenant_rows".to_owned()])
            .await
            .expect("a table the attempt already skips")
            .rollback()
            .await
            .expect("rollback");
        store
            .purge_postgres(&token)
            .await
            .expect("the next attempt skips the table and finishes");
    }

    /// Log output captured from a test subscriber.
    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        /// Each captured line, parsed as a JSON log record.
        fn records(&self) -> Vec<serde_json::Value> {
            String::from_utf8_lossy(&self.0.lock().expect("log buffer"))
                .lines()
                .map(|line| serde_json::from_str(line).expect("JSON log line"))
                .collect()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Every listed table must exist: the purge and the absence proof query
    /// each one. A missing table blocks the claim with a catalog error.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn deletion_requires_every_listed_table() {
        let (db, store, _scratch) = scratch_store("deletion_missing").await;
        let (request, _) = inventoried_request(&db, &store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        sqlx::query("DROP TABLE search_backfill")
            .execute(&db.pool)
            .await
            .expect("drop a listed table");
        let error = store
            .inventory_schema(request.community_id)
            .await
            .expect_err("inventory needs every listed table")
            .to_string();
        assert!(
            error.contains("(missing=search_backfill, unknown=)"),
            "{error}"
        );
        assert!(store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .is_none());
        let blocked: Option<String> = sqlx::query_scalar(
            "SELECT blocked_reason FROM community_deletion_requests WHERE id = $1",
        )
        .bind(request.id)
        .fetch_one(&db.pool)
        .await
        .expect("read request");
        assert!(
            blocked
                .as_deref()
                .is_some_and(|reason| reason.contains("missing=search_backfill")),
            "{blocked:?}"
        );
    }

    /// Migration 20261209173346 dropped `delivery_log` and `subscriptions`, so deletion
    /// no longer lists them as tenant tables. A live table with either name is
    /// an unlisted tenant table: the exact catalog check reports it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn dropped_scoped_tables_are_unlisted_when_live() {
        let (db, store, _scratch) = scratch_store("deletion_dropped").await;
        store
            .validate_catalog()
            .await
            .expect("migrated catalog has no delivery tables");
        for table in DROPPED_SCOPED_TABLES {
            sqlx::query(AssertSqlSafe(format!(
                "CREATE TABLE {table} (community_id UUID NOT NULL)"
            )))
            .execute(&db.pool)
            .await
            .expect("recreate dropped table");
        }
        let drift = store
            .validate_catalog()
            .await
            .expect_err("the exact check reports the dropped tables")
            .to_string();
        assert!(
            drift.contains("(missing=, unknown=delivery_log,subscriptions)"),
            "{drift}"
        );
    }

    /// Report-backed staff actions FK `moderation_reports`, and outbox rows FK
    /// their action. Purge must delete the community's report-backed and direct
    /// rows in FK order and leave other communities' rows alone.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_postgres_succeeds_with_relay_admin_action_rows() {
        let (db, store) = store().await;
        let (request, inventory) = inventoried_request(&db, &store).await;
        let community = *request.community_id.as_uuid();
        seed_relay_admin_rows(&db, community).await;
        let bystander = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bystander-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .expect("create bystander community")
            .id
            .as_uuid()
            .to_owned();
        seed_relay_admin_rows(&db, bystander).await;
        // Operator workflow history is retained even when its provenance
        // community is purged; it is not a tenant-owned serving table.
        let entity = db
            .user_deletion_store()
            .submit(
                &nostr::Keys::generate().public_key().to_hex(),
                "operator",
                None,
            )
            .await
            .unwrap();
        db.entity_deletion_store()
            .approve(
                entity.id,
                "approver",
                entity.inventory_digest.as_deref().unwrap(),
            )
            .await
            .unwrap();
        let approvals_before = db
            .entity_deletion_store()
            .inspect(entity.id)
            .await
            .unwrap()
            .approvals;
        // Upgrade receipts are operator recovery evidence, intentionally retained
        // through purge so their UUID cannot be rebound to another community.
        let upgrade_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO community_auth_upgrades
            (operation_id, target_community_id, expected_host, actor_pubkey,
             expected_owner_pubkey, expected_issuer, operator_pubkey, policy_generation)
            VALUES ($1,$2,$3,'owner','owner','https://issuer.example','operator',1)",
        )
        .bind(upgrade_id)
        .bind(community)
        .bind(&request.community_host)
        .execute(&db.pool)
        .await
        .unwrap();
        let history_id: Uuid = sqlx::query_scalar(
            "INSERT INTO entity_deletion_stage_history
             (request_id, target_community_id, stage, is_current)
             VALUES ($1, $2, 'drain', false) RETURNING id",
        )
        .bind(entity.id)
        .bind(community)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let live = store
            .inventory_schema(request.community_id)
            .await
            .expect("inventory");
        assert_eq!(live.row_counts.get("relay_admin_outbox"), Some(&2));
        assert_eq!(live.row_counts.get("relay_admin_actions"), Some(&2));

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");

        let upgrade = db
            .community_auth_policy_status(Scope::Fleet, upgrade_id, "operator")
            .await
            .unwrap()
            .expect("receipt survives purge");
        assert_eq!(upgrade.acceptance.community_id, community);
        assert_eq!(upgrade.acceptance.state, "unavailable");
        let retained: Uuid = sqlx::query_scalar(
            "SELECT target_community_id FROM entity_deletion_stage_history WHERE id = $1",
        )
        .bind(history_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(retained, community);
        let approvals_after = db
            .entity_deletion_store()
            .inspect(entity.id)
            .await
            .unwrap()
            .approvals;
        assert_eq!(
            serde_json::to_value(approvals_before).unwrap(),
            serde_json::to_value(approvals_after).unwrap()
        );

        assert_eq!(deleted.get("relay_admin_outbox"), Some(&2));
        assert_eq!(deleted.get("relay_admin_actions"), Some(&2));
        assert_eq!(relay_admin_row_counts(&db, community).await, (0, 0));
        assert_eq!(relay_admin_row_counts(&db, bystander).await, (2, 2));

        // Logical verification must prove these tables empty too: a straggler
        // direct action (not write-fenced, no report FK) fails the proof.
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache");
        let straggler: Uuid = sqlx::query_scalar(
            "INSERT INTO relay_admin_actions \
             (report_community_id, request_id, actor_pubkey, actor_role, action, state, \
              enforcement_target_pubkey) \
             VALUES ($1, $2, $3, 'operator', 'ban', 'succeeded', $4) RETURNING id",
        )
        .bind(community)
        .bind(Uuid::new_v4())
        .bind([4u8; 32].as_slice())
        .bind([3u8; 32].as_slice())
        .fetch_one(&db.pool)
        .await
        .expect("seed straggler");
        let err = store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect_err("straggler relay admin action must fail verification");
        assert!(
            err.to_string().contains("relay_admin_actions"),
            "unexpected verification error: {err}"
        );
        sqlx::query("DELETE FROM relay_admin_actions WHERE id = $1")
            .bind(straggler)
            .execute(&db.pool)
            .await
            .expect("remove straggler");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("verify after straggler removed");
    }

    /// A database bootstrapped from `schema/schema.sql` (the pgschema
    /// desired-state path — no migrations) must carry the complete 0028
    /// deletion surface and run a deletion through every stage.
    ///
    /// Before the parity restoration this wedged post-fence:
    /// `freeze_destructive_storage_manifest` hit the missing
    /// `community_deletion_manifest_keys` relation only after the write fence
    /// was already up, leaving the request with no forward path. The owning
    /// application transactions now enforce chunk immutability and staging.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn desired_state_schema_bootstrap_progresses_beyond_fencing() {
        let (_, probe_db) = scratch_desired_state_database("buzz_desired_state").await;

        let db = Db::new(&DbConfig {
            database_url: probe_db.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect desired-state database");
        let store = db.deletion_store();
        let (request, inventory) = inventoried_request(&db, &store).await;

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        // The previously wedging stage: first touch of the manifest-keys
        // relation happens here, after the fence is already up.
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage on desired-state bootstrap");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        store.purge_postgres(&token).await.expect("purge postgres");
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("verify postgres");
        store
            .mark_logically_verified(&token, serde_json::json!({"all": true}))
            .await
            .expect("logically verified");
        store
            .mark_retention_pending(&token, serde_json::json!({"bootstrap": "desired-state"}))
            .await
            .expect("terminal");
        let terminal = store.get(request.id).await.expect("terminal request");
        assert_eq!(terminal.stage, DeletionStage::RetentionPending);
    }

    // ---- Checkpoint rows are keyed by (request_id, stage, unit_key) ----
    //
    // `community_deletion_checkpoints.sequence` is an identity column that no
    // writer sets and no reader may order by. A later contract migration drops
    // it and makes `(request_id, stage, unit_key)` the primary key. These tests
    // bind the production writers and `inspect` to that key: one runs on rows an
    // older build wrote (explicit `sequence` values), the other on the schema
    // after the contract migration.

    /// What the contract migration does to the table, in one transaction.
    const CHECKPOINT_CONTRACT_SQL: &str = "\
        ALTER TABLE community_deletion_checkpoints \
            DROP CONSTRAINT community_deletion_checkpoints_pkey; \
        ALTER TABLE community_deletion_checkpoints DROP COLUMN sequence; \
        ALTER TABLE community_deletion_checkpoints \
            ADD PRIMARY KEY (request_id, stage, unit_key); \
        ALTER TABLE community_deletion_checkpoints \
            DROP CONSTRAINT community_deletion_checkpoints_request_id_stage_unit_key_key";

    /// Insert one checkpoint the way an older build leaves it. With
    /// `sequence`, the identity value is set explicitly, as an older build's
    /// sequence would have assigned it; without, the table has no such column.
    async fn seed_checkpoint(
        pool: &sqlx::PgPool,
        request_id: Uuid,
        sequence: Option<i64>,
        (stage, unit_key, status): (&str, &str, &str),
        detail: serde_json::Value,
        started_at: chrono::DateTime<Utc>,
    ) {
        let sql = if sequence.is_some() {
            "INSERT INTO community_deletion_checkpoints \
             (request_id, stage, unit_key, status, lease_generation, detail, started_at, \
              completed_at, sequence) \
             OVERRIDING SYSTEM VALUE \
             VALUES ($1, $2, $3, $4::text, 1, $5, $6, CASE WHEN $4::text = 'completed' THEN $6 END, $7)"
        } else {
            "INSERT INTO community_deletion_checkpoints \
             (request_id, stage, unit_key, status, lease_generation, detail, started_at, \
              completed_at) \
             VALUES ($1, $2, $3, $4::text, 1, $5, $6, CASE WHEN $4::text = 'completed' THEN $6 END)"
        };
        let mut query = sqlx::query(sql)
            .bind(request_id)
            .bind(stage)
            .bind(unit_key)
            .bind(status)
            .bind(detail)
            .bind(started_at);
        if let Some(sequence) = sequence {
            query = query.bind(sequence);
        }
        query.execute(pool).await.expect("seed checkpoint");
    }

    /// `inspect` lists checkpoints by when each unit first started, then by
    /// stage and unit key, and never by the identity column. The seeded
    /// identity values run in a different order from the start times, so
    /// ordering by `sequence` fails this test. Mutation oracle: restore
    /// `ORDER BY sequence` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn inspect_orders_checkpoints_by_start_time_not_identity() {
        let (db, store) = store().await;
        let (request, _) = inventoried_request(&db, &store).await;
        let base = Utc::now() - chrono::Duration::hours(1);
        let at = |minutes: i64| base + chrono::Duration::minutes(minutes);
        // (identity value, stage, unit key, minutes after base)
        let rows = [
            (4_000_001, "fenced", "order:late", 3),
            (4_000_002, "fenced", "order:early", 1),
            (4_000_003, "fenced", "order:tie-b", 2),
            (4_000_004, "approved", "order:tie-z", 2),
            (4_000_005, "fenced", "order:tie-a", 2),
        ];
        for (sequence, stage, unit_key, minutes) in rows {
            seed_checkpoint(
                &db.pool,
                request.id,
                Some(sequence),
                (stage, unit_key, "started"),
                serde_json::json!({}),
                at(minutes),
            )
            .await;
        }
        let listed: Vec<(String, String)> = store
            .inspect(request.id)
            .await
            .expect("inspect")
            .checkpoints
            .into_iter()
            .filter(|checkpoint| checkpoint.unit_key.starts_with("order:"))
            .map(|checkpoint| (checkpoint.stage, checkpoint.unit_key))
            .collect();
        let expected: Vec<(String, String)> = [
            ("fenced", "order:early"),
            ("approved", "order:tie-z"),
            ("fenced", "order:tie-a"),
            ("fenced", "order:tie-b"),
            ("fenced", "order:late"),
        ]
        .into_iter()
        .map(|(stage, unit)| (stage.to_owned(), unit.to_owned()))
        .collect();
        assert_eq!(listed, expected);
    }

    /// A purge resumes over the checkpoint rows another build left, without
    /// redoing or skipping a unit. The older build had purged part of
    /// `events` (rows 3 of 7, one `started` row), finished `channel_heads`,
    /// and finished a table a migration has since dropped. The resumed purge
    /// finishes `events` on the same row, keeps the finished rows as they
    /// are, and reports every attempt's rows. With `old_sequence`, the older
    /// rows carry explicit identity values that the resume must leave alone.
    async fn assert_purge_resumes_over_older_rows(
        db: &Db,
        store: &DeletionStore,
        old_sequence: bool,
    ) {
        let (request, inventory) = inventoried_request(db, store).await;
        let community = *request.community_id.as_uuid();
        seed_events_across_partitions(db, community, 7).await;
        let token = fence_and_drain(store, &request, &inventory).await;
        sqlx::query(
            "DELETE FROM events WHERE community_id = $1 AND id IN \
             (SELECT id FROM events WHERE community_id = $1 ORDER BY id LIMIT 3)",
        )
        .bind(community)
        .execute(&db.pool)
        .await
        .expect("older build's committed batch");
        let long_ago = Utc::now() - chrono::Duration::minutes(30);
        let stage = DeletionStage::BindingsRemoved.to_string();
        let older = [
            (
                "purge:events",
                "started",
                serde_json::json!({"rows": 3, "progress_generation": token.generation}),
                9_000_001_i64,
            ),
            (
                "purge:channel_heads",
                "completed",
                serde_json::json!({"rows": 5, "progress_generation": token.generation}),
                9_000_002,
            ),
            (
                "purge:ghost_table",
                "completed",
                serde_json::json!({"rows": 4}),
                9_000_003,
            ),
        ];
        for (unit_key, status, detail, sequence) in &older {
            seed_checkpoint(
                &db.pool,
                request.id,
                old_sequence.then_some(*sequence),
                (&stage, unit_key, status),
                detail.clone(),
                long_ago,
            )
            .await;
        }

        let deleted = store
            .purge_postgres_in_batches(&token, 2)
            .await
            .expect("resumed purge");
        assert_eq!(deleted["events"], 7, "both attempts' rows are counted");
        assert_eq!(deleted["channel_heads"], 5, "a finished unit is not redone");
        assert_eq!(deleted["ghost_table"], 4, "a dropped table's rows are kept");
        let remaining: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1")
                .bind(community)
                .fetch_one(&db.pool)
                .await
                .expect("count events");
        assert_eq!(remaining, 0);

        let row = |unit_key: &'static str| {
            let pool = db.pool.clone();
            let stage = stage.clone();
            async move {
                sqlx::query_as::<_, (String, i32, serde_json::Value)>(
                    "SELECT status, attempts, detail FROM community_deletion_checkpoints \
                     WHERE request_id = $1 AND stage = $2 AND unit_key = $3",
                )
                .bind(request.id)
                .bind(stage)
                .bind(unit_key)
                .fetch_all(&pool)
                .await
                .expect("read checkpoint")
            }
        };
        assert_eq!(
            row("purge:events").await,
            vec![(
                "completed".to_owned(),
                1,
                serde_json::json!({"rows": 7, "progress_generation": token.generation})
            )],
            "one row per unit, finished in place"
        );
        assert_eq!(
            row("purge:channel_heads").await,
            vec![(
                "completed".to_owned(),
                1,
                serde_json::json!({"rows": 5, "progress_generation": token.generation})
            )]
        );
        assert_eq!(
            row("purge:ghost_table").await,
            vec![("completed".to_owned(), 1, serde_json::json!({"rows": 4}))]
        );
        if old_sequence {
            let sequences: Vec<(String, i64)> = sqlx::query_as(
                "SELECT unit_key, sequence FROM community_deletion_checkpoints \
                 WHERE request_id = $1 AND sequence >= 9000000 ORDER BY sequence",
            )
            .bind(request.id)
            .fetch_all(&db.pool)
            .await
            .expect("read identity values");
            assert_eq!(
                sequences,
                vec![
                    ("purge:events".to_owned(), 9_000_001),
                    ("purge:channel_heads".to_owned(), 9_000_002),
                    ("purge:ghost_table".to_owned(), 9_000_003),
                ],
                "the resume updates older rows in place"
            );
        }
        let inspected = store.inspect(request.id).await.expect("inspect");
        let units: Vec<&str> = inspected
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.unit_key.as_str())
            .collect();
        let unique: BTreeSet<&str> = units.iter().copied().collect();
        assert_eq!(units.len(), unique.len(), "{units:?}");
        assert!(unique.contains("postgres_tombstone_committed"));
    }

    /// Mixed fleet: an older build's rows, with identity values, resume under
    /// this build. Mutation oracle: key a writer by anything but
    /// `(request_id, stage, unit_key)` → a duplicate or a reset row → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn purge_resumes_over_checkpoint_rows_an_older_build_wrote() {
        let (db, store) = store().await;
        assert_purge_resumes_over_older_rows(&db, &store, true).await;
    }

    /// Every other writer: block, unblock, retry, pre-claim block, abort and
    /// the claim-time catalog failure. Each is driven through its public
    /// entry point, and the checkpoint units are read back through `inspect`.
    async fn assert_operator_checkpoint_writers(db: &Db, store: &DeletionStore) {
        let (request, _) = inventoried_request(db, store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store
            .block(
                &claim.lease,
                DeletionStage::Approved,
                "dependency",
                "operator repair required",
            )
            .await
            .expect("block");
        store
            .unblock(request.id, "operator", "repaired")
            .await
            .expect("unblock");
        let retry = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim again")
            .expect("won second claim");
        store
            .record_retry(
                &retry.lease,
                DeletionStage::Approved,
                "retry_unit",
                "boom",
                Duration::from_secs(0),
            )
            .await
            .expect("record retry");
        store
            .block_preclaim_setup(request.id, "pre_claim:service_setup", "setup failed")
            .await
            .expect("pre-claim block");
        store
            .unblock(request.id, "operator", "setup repaired")
            .await
            .expect("second unblock");
        store
            .abort(request.id, "operator", "no longer wanted")
            .await
            .expect("abort");

        let inspected = store.inspect(request.id).await.expect("inspect");
        let find = |prefix: &str| {
            inspected
                .checkpoints
                .iter()
                .filter(|checkpoint| checkpoint.unit_key.starts_with(prefix))
                .collect::<Vec<_>>()
        };
        assert_eq!(find("dependency").len(), 1);
        assert_eq!(find("dependency")[0].status, "failed");
        assert_eq!(find("retry_unit").len(), 1);
        assert_eq!(find("pre_claim:service_setup").len(), 1);
        assert_eq!(find("operator_unblock:").len(), 2);
        assert_eq!(find("operator_abort:").len(), 1);
        let unique: BTreeSet<(&str, &str)> = inspected
            .checkpoints
            .iter()
            .map(|checkpoint| (checkpoint.stage.as_str(), checkpoint.unit_key.as_str()))
            .collect();
        assert_eq!(unique.len(), inspected.checkpoints.len());
    }

    /// The search-index checkpoint statements (`search_index.rs`): purge
    /// progress and completion in two stages of one request, then the late
    /// re-sweep's eligibility, claim, and totals. Each runs against the
    /// current table shape, so a reference to `sequence` fails it after the
    /// contract migration. The stages reuse one unit key, so the checks compare
    /// `(stage, unit_key)` and each stage keeps its own total.
    async fn assert_search_index_checkpoints(db: &Db, store: &DeletionStore) {
        let (request, inventory) = inventoried_request(db, store).await;
        let token = fence_and_drain(store, &request, &inventory).await;
        store.purge_postgres(&token).await.expect("purge postgres");
        store
            .record_search_index_purge_progress(&token, DeletionStage::PostgresPurged, 2)
            .await
            .expect("first purge batch");
        store
            .record_search_index_purge_progress(&token, DeletionStage::PostgresPurged, 1)
            .await
            .expect("second purge batch");
        store
            .complete_search_index_purge(&token, DeletionStage::PostgresPurged)
            .await
            .expect("complete purge in postgres_purged");
        store
            .mark_cache_purged(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("cache");
        store
            .verify_postgres_logically_deleted(&token)
            .await
            .expect("verify postgres");
        store
            .mark_logically_verified(&token, serde_json::json!({"all": true}))
            .await
            .expect("logically verified");
        store
            .mark_retention_pending(&token, serde_json::json!({}))
            .await
            .expect("retention pending");

        let claim = || async {
            store
                .claim_search_index_resweep(
                    Some(request.id),
                    &[],
                    "resweep-executor",
                    DEFAULT_LEASE_DURATION,
                    Duration::from_secs(60),
                )
                .await
                .expect("claim re-sweep")
        };
        assert!(claim().await.is_none(), "not due yet");
        sqlx::query(
            "UPDATE community_deletion_requests \
             SET completed_at = now() - interval '10 minutes' WHERE id = $1",
        )
        .bind(request.id)
        .execute(&db.pool)
        .await
        .expect("age the finished request");
        let resweep = claim().await.expect("due re-sweep is claimable");
        store
            .record_search_index_purge_progress(&resweep.lease, DeletionStage::RetentionPending, 4)
            .await
            .expect("re-sweep purge batch");
        store
            .complete_search_index_purge(&resweep.lease, DeletionStage::RetentionPending)
            .await
            .expect("complete purge in retention_pending");
        assert_eq!(
            store
                .complete_search_index_resweep(&resweep.lease, true)
                .await
                .expect("complete re-sweep"),
            4,
            "the re-sweep total is its own stage's"
        );
        assert!(
            claim().await.is_none(),
            "a finished re-sweep is not claimed again"
        );

        let inspected = store.inspect(request.id).await.expect("inspect");
        let rows: BTreeMap<(&str, &str), (&str, i64)> = inspected
            .checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.unit_key.starts_with("search_index_"))
            .map(|checkpoint| {
                (
                    (checkpoint.stage.as_str(), checkpoint.unit_key.as_str()),
                    (
                        checkpoint.status.as_str(),
                        checkpoint.detail["rows"].as_i64().unwrap_or(-1),
                    ),
                )
            })
            .collect();
        assert_eq!(
            rows,
            BTreeMap::from([
                (("postgres_purged", "search_index_purge"), ("completed", 3)),
                (
                    ("retention_pending", "search_index_purge"),
                    ("completed", 4)
                ),
                (
                    ("retention_pending", "search_index_resweep"),
                    ("completed", -1)
                ),
            ])
        );
        assert!(inspected
            .checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.unit_key.starts_with("search_index_"))
            .all(|checkpoint| checkpoint.completed_at.is_some()));
    }

    /// The claim-time catalog failure writes its checkpoint with no identity.
    /// Run last: it drops a listed table.
    async fn assert_claim_catalog_failure_checkpoint(db: &Db, store: &DeletionStore) {
        let (request, _) = inventoried_request(db, store).await;
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        sqlx::query("DROP TABLE search_backfill")
            .execute(&db.pool)
            .await
            .expect("drop a listed table");
        assert!(store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .is_none());
        let inspected = store.inspect(request.id).await.expect("inspect");
        let failed = inspected
            .checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.unit_key == "claim:catalog_validation")
            .collect::<Vec<_>>();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].status, "failed");
    }

    /// The deletion executor needs no identity column: after the contract
    /// migration drops `sequence` and makes `(request_id, stage, unit_key)` the
    /// primary key, every writer and `inspect` still work, the search-index statements run, a resumed purge
    /// still finishes its rows in place, and the exact contract SQL applies to
    /// a table that already holds checkpoint rows. Mutation oracle: add
    /// `sequence` to any checkpoint query → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn checkpoint_writers_and_inspect_need_no_identity_column() {
        let (db, store, _scratch) = scratch_store("deletion_checkpoint_key").await;
        // Rows written before the migration keep working after it.
        let (older, _) = inventoried_request(&db, &store).await;
        seed_checkpoint(
            &db.pool,
            older.id,
            Some(9_100_001),
            ("approved", "before:contract", "completed"),
            serde_json::json!({"kept": true}),
            Utc::now() - chrono::Duration::minutes(5),
        )
        .await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(CHECKPOINT_CONTRACT_SQL.to_owned()))
            .execute(&db.pool)
            .await
            .expect("apply the contract migration");
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'community_deletion_checkpoints' AND column_name = 'sequence'",
        )
        .fetch_all(&db.pool)
        .await
        .expect("read columns");
        assert!(
            columns.is_empty(),
            "the contract migration dropped sequence"
        );
        let kept = store
            .inspect(older.id)
            .await
            .expect("inspect older request");
        assert!(kept
            .checkpoints
            .iter()
            .any(|checkpoint| checkpoint.unit_key == "before:contract"));

        assert_purge_resumes_over_older_rows(&db, &store, false).await;
        assert_operator_checkpoint_writers(&db, &store).await;
        assert_search_index_checkpoints(&db, &store).await;
        assert_claim_catalog_failure_checkpoint(&db, &store).await;
    }
}
