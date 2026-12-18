//! Community-scoped NIP-PL lease and durable wake-outbox persistence.
//!
//! Every operation requires a server-resolved [`CommunityId`]. Client-provided
//! origins never select rows in this module.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sqlx::{PgPool, Row as _};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::error::Result;
use crate::Db;
use crate::Scope;
use buzz_datastore_tracing::datastore_span;

mod delivery;
mod read_state;
pub use delivery::due_wake_communities;
pub use read_state::{PushReadState, ReadStateProbe, ReplyPlace};

async fn acquire_operation_connection(
    pool: &PgPool,
    operation: crate::observability::WriterOperation,
) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    Ok(crate::observability::acquire_writer(pool, operation).await?)
}

/// Namespace for the per-community push-gate advisory lock. The post-commit
/// enqueue worker takes it SHARED, while lease transitions take it EXCLUSIVE.
/// The worker checks receipt-time eligibility after obtaining the lock. Legacy
/// trigger writers still hold the shared lock in their event transaction.
/// Distinct key domain from the audit and lease address/author locks.
const PUSH_GATE_LOCK_NAMESPACE: &str = "buzz_push_gate:";

/// The push-gate advisory lock key for `community`. Both sides of the lock
/// protocol build it here, so the SHARED and EXCLUSIVE keys cannot drift.
pub(crate) fn push_gate_lock_key(community: CommunityId) -> String {
    format!("{PUSH_GATE_LOCK_NAMESPACE}{}", community.as_uuid())
}

async fn acquire_push_gate_lock(tx: &mut sqlx::PgConnection, community: CommunityId) -> Result<()> {
    crate::observability::observe_advisory_lock(
        crate::observability::LockType::PushGate,
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(push_gate_lock_key(community))
            .execute(&mut *tx),
    )
    .await?;
    Ok(())
}

/// Maximum claims for a malformed matcher job before it is discarded.
pub const MAX_MATCH_ATTEMPTS: i32 = 8;

/// Wake expiry relative to the signed event timestamp. Also bounds how
/// long an exhausted matcher can hold content cleanup after a crash.
pub const EVENT_USEFUL_SECS: i64 = 3600;

/// Bound tenant admission attempts when a due community fences after the
/// candidate read. A later tick can continue beyond this page if needed.
const MATCH_CLAIM_COMMUNITY_CANDIDATES: i64 = 16;

/// Common signed-event ordering fields for a lease replacement.
#[derive(Debug, Clone, Copy)]
pub struct LeaseVersion<'a> {
    /// Signed kind:30350 event id (32 bytes).
    pub source_event_id: &'a [u8],
    /// Signed event `created_at`, in Unix seconds.
    pub source_created_at: i64,
    /// Strictly increasing installation generation.
    pub generation: i64,
    /// Public NIP-40 expiration, in Unix seconds.
    pub expires_at: i64,
}

/// Effective fields for an active APNs lease.
#[derive(Debug, Clone, Copy)]
pub struct ActiveLease<'a> {
    /// SHA-256 of the platform endpoint.
    pub endpoint_hash: &'a [u8],
    /// Opaque endpoint grant issued by the stateless gateway.
    pub endpoint_grant: &'a str,
    /// Highest delivery class this lease permits.
    pub max_class: &'a str,
    /// Validated subscription array stored for matching.
    pub subscriptions: &'a Value,
    /// Whether the installation presents a wake only from what the relay
    /// would wake it for (NIP-PL `skip_aware`), so relay-local skips may
    /// apply to it.
    pub skip_aware: bool,
}

/// Result of applying a lease replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceLeaseOutcome {
    /// The replacement became the effective lease state.
    Accepted,
    /// The signed event did not win NIP-01 addressable-event ordering.
    StaleEvent,
    /// The generation did not exceed the persisted watermark.
    StaleGeneration,
}

/// Result of an idempotent outbox enqueue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueWakeOutcome {
    /// A new durable job was inserted.
    Enqueued(Uuid),
    /// The endpoint/event dedup key already had a durable job.
    Duplicate(Uuid),
    /// No current active, unexpired lease matched the supplied generation.
    InactiveLease,
}

/// Durable wake fields not copied from the effective lease.
#[derive(Debug, Clone, Copy)]
pub struct NewWake<'a> {
    /// Generation observed by the matcher.
    pub lease_generation: i64,
    /// Accepted event id that caused the wake (32 bytes).
    pub event_id: &'a [u8],
    /// Effective wake class.
    pub class: &'a str,
    /// Delivery deadline, in Unix seconds.
    pub expires_at: i64,
}

/// One exclusively claimed wake, already revalidated against its current lease.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedWake {
    /// Server-resolved tenant that owns this wake.
    pub community: CommunityId,
    /// Durable job id; this is also the stable gateway/APNs request id.
    pub id: Uuid,
    /// Claim fencing token required by every completion operation.
    pub claim_id: Uuid,
    /// Accepted event that caused the wake.
    pub event_id: Vec<u8>,
    /// Event channel used for send-time authorization revalidation.
    pub channel_id: Option<Uuid>,
    /// Lease author whose read authorization must be rechecked by the relay.
    pub author: Vec<u8>,
    /// Installation address within the community.
    pub installation_id: String,
    /// Generation captured when the job was enqueued.
    pub lease_generation: i64,
    /// Opaque endpoint capability for the stateless gateway.
    pub endpoint_grant: String,
    /// Wake class sent to the gateway.
    pub class: String,
    /// Delivery deadline, in Unix seconds.
    pub expires_at: i64,
    /// Time this durable wake entered the relay outbox.
    pub queued_at: DateTime<Utc>,
    /// Next transport attempt. Reclaiming an abandoned job costs no retry.
    pub attempt: i32,
    /// Original kind and tags for send-time policy, without message content.
    pub source: Option<(u16, nostr::Tags)>,
    /// Whether relay-local skips may apply to the lease that queued this wake
    /// (NIP-PL `skip_aware`); the generation fence makes it the same lease.
    pub skip_aware: bool,
}

/// Outcome when a worker performs the final, load-bearing send-time check.
#[derive(Debug, Clone, PartialEq)]
pub enum RevalidateWakeOutcome {
    /// The claim and current lease still authorize delivery.
    Deliver(Box<ClaimedWake>),
    /// The claim was lost, the wake expired, its message is gone, or the
    /// lease rotated, revoked, expired, or disabled: it can never be sent.
    Suppressed,
    /// Only the worker's claim ran out: the wake is still owed and the next
    /// claim takes it, so the worker leaves it as it is.
    ClaimExpired,
}

/// Current active lease candidate for matcher evaluation.
#[derive(Debug, Clone)]
pub struct MatchLease {
    /// Lease owner's raw public key.
    pub author: Vec<u8>,
    /// Installation address within the tenant.
    pub installation_id: String,
    /// Monotonic generation captured into any resulting wake.
    pub generation: i64,
    /// Validated restricted subscription array.
    pub subscriptions: Value,
    /// Lease expiry as a Unix timestamp.
    pub expires_at: i64,
    /// Whether relay-local skips may apply to this lease (NIP-PL `skip_aware`).
    pub skip_aware: bool,
}

/// Result of atomically accepting a signed push lease and its effective state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptLeaseOutcome {
    /// The source event and effective lease committed together.
    Accepted,
    /// The incoming event lost NIP-01 addressable ordering.
    StaleEvent,
    /// The incoming generation did not exceed the durable watermark.
    StaleGeneration,
    /// Another active address already owns this endpoint tuple.
    EndpointAlreadyLeased,
    /// The author already has the configured maximum active leases.
    LeaseQuotaExceeded,
    /// The source event id is already bound to another lease address.
    SourceEventCollision,
    /// A validated lease still violated a database integrity constraint.
    ConstraintViolation,
}

/// Atomically persist one validated kind:30350 event and its effective lease.
///
/// All policy inputs must already be validated. The transaction serializes both
/// the lease address and author-wide quota/endpoint namespace before changing
/// either the public source event or effective state.
#[allow(clippy::too_many_arguments)]
pub async fn accept_lease_event(
    pool: &PgPool,
    community: CommunityId,
    event: &nostr::Event,
    installation_id: &str,
    version: LeaseVersion<'_>,
    active: Option<ActiveLease<'_>>,
    max_active_leases: i64,
) -> Result<AcceptLeaseOutcome> {
    let author = event.pubkey.as_bytes();
    let mut tx = crate::begin_community_event_write_transaction_with_legacy_metrics(
        pool,
        crate::WriteScope::Community(community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let transaction_timer = crate::observability::TransactionTimer::start(
        crate::observability::TransactionOperation::AcceptPushLeaseEvent,
    );
    transaction_timer
        .observe(async {
    let mut address_lock = Vec::with_capacity(16 + author.len() + installation_id.len());
    address_lock.extend_from_slice(community.as_uuid().as_bytes());
    address_lock.extend_from_slice(author);
    address_lock.extend_from_slice(installation_id.as_bytes());
    let address_digest = Sha256::digest(&address_lock);
    let mut address_lock_bytes = [0_u8; 8];
    address_lock_bytes.copy_from_slice(&address_digest[..8]);
    let address_lock = i64::from_le_bytes(address_lock_bytes);
    let mut author_lock = Vec::with_capacity(16 + author.len());
    author_lock.extend_from_slice(community.as_uuid().as_bytes());
    author_lock.extend_from_slice(author);
    let author_digest = Sha256::digest(&author_lock);
    let mut author_lock_bytes = [0_u8; 8];
    author_lock_bytes.copy_from_slice(&author_digest[..8]);
    let author_lock = i64::from_le_bytes(author_lock_bytes);
    crate::observability::observe_advisory_lock(
        crate::observability::LockType::PushGate,
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(address_lock)
            .execute(tx.conn()),
    )
    .await?;
    crate::observability::observe_advisory_lock(
        crate::observability::LockType::PushGate,
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(author_lock)
            .execute(tx.conn()),
    )
    .await?;
    // T1b: an activation can flip the community from "no eligible lease" to
    // "eligible", so it must serialize against the event producer's shared
    // gate lock.
    // Acquired after the address/author locks to keep one global lock order.
    if active.is_some() {
        acquire_push_gate_lock(tx.conn(), community).await?;
    }

    if let Some(row) = sqlx::query(
        "SELECT author, installation_id FROM push_leases WHERE community_id=$1 AND source_event_id=$2",
    )
    .bind(community.as_uuid())
    .bind(version.source_event_id)
    .fetch_optional(tx.conn())
    .await?
    {
        let existing_author: Vec<u8> = row.try_get("author")?;
        let existing_installation: String = row.try_get("installation_id")?;
        if existing_author.as_slice() != author || existing_installation != installation_id {
            return Ok(AcceptLeaseOutcome::SourceEventCollision);
        }
        return Ok(AcceptLeaseOutcome::StaleEvent);
    }

    if let Some(row) = sqlx::query(
        "SELECT source_event_id, source_created_at, generation FROM push_leases          WHERE community_id=$1 AND author=$2 AND installation_id=$3 FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(author)
    .bind(installation_id)
    .fetch_optional(tx.conn())
    .await?
    {
        let current_created_at: i64 = row.try_get("source_created_at")?;
        let current_event_id: Vec<u8> = row.try_get("source_event_id")?;
        let current_generation: i64 = row.try_get("generation")?;
        let wins_event = version.source_created_at > current_created_at
            || (version.source_created_at == current_created_at
                && version.source_event_id < current_event_id.as_slice());
        if !wins_event {
            return Ok(AcceptLeaseOutcome::StaleEvent);
        }
        if version.generation <= current_generation {
            return Ok(AcceptLeaseOutcome::StaleGeneration);
        }
    }

    // Expired leases are ineffective and must not consume quota or endpoint
    // uniqueness forever. The author lock makes this cleanup atomic with the
    // subsequent author-wide checks and replacement.
    sqlx::query(
        "UPDATE push_leases SET active=false, endpoint_enabled=false, \
         endpoint_hash=NULL, endpoint_grant=NULL, max_class=NULL, subscriptions=NULL, updated_at=now() \
         WHERE community_id=$1 AND author=$2 AND active \
           AND expires_at <= EXTRACT(EPOCH FROM now())::bigint",
    )
    .bind(community.as_uuid())
    .bind(author)
    .execute(tx.conn())
    .await?;

    if let Some(active) = active {
        let active_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_leases WHERE community_id=$1 AND author=$2              AND active AND installation_id<>$3",
        )
        .bind(community.as_uuid())
        .bind(author)
        .bind(installation_id)
        .fetch_one(tx.conn())
        .await?;
        if active_count >= max_active_leases {
            return Ok(AcceptLeaseOutcome::LeaseQuotaExceeded);
        }
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM push_leases WHERE community_id=$1 AND author=$2              AND installation_id<>$3 AND active AND endpoint_hash=$4)",
        )
        .bind(community.as_uuid())
        .bind(author)
        .bind(installation_id)
        .bind(active.endpoint_hash)
        .fetch_one(tx.conn())
        .await?;
        if duplicate {
            return Ok(AcceptLeaseOutcome::EndpointAlreadyLeased);
        }
    }

    sqlx::query(
        "UPDATE events SET deleted_at=now() WHERE community_id=$1 AND kind=30350          AND pubkey=$2 AND d_tag=$3 AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(author)
    .bind(installation_id)
    .execute(tx.conn())
    .await?;
    let created_at = DateTime::from_timestamp(version.source_created_at, 0)
        .ok_or(crate::DbError::InvalidTimestamp(version.source_created_at))?;
    if let Err(error) = sqlx::query(
        "INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,received_at,channel_id,d_tag)          VALUES ($1,$2,$3,$4,30350,$5,$6,$7,now(),'00000000-0000-0000-0000-000000000000'::uuid,$8)",
    )
    .bind(community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .bind(author)
    .bind(created_at)
    .bind(serde_json::to_value(&event.tags)?)
    .bind(&event.content)
    .bind(event.sig.serialize().as_slice())
    .bind(installation_id)
    .execute(tx.conn())
    .await
    {
        if let Some(outcome) = constraint_acceptance_outcome(&error) {
            return Ok(outcome);
        }
        return Err(error.into());
    }
    // The row above is always kind 30350 with no channel.
    crate::store::event_follow_up::after_admitted_insert(
        &mut tx,
        event.id.as_bytes().as_slice(),
        created_at,
        30350,
        None,
    )
    .await?;

    let skip_aware_generation = skip_aware_generation(active.as_ref(), &version);
    let (is_active, endpoint_hash, endpoint_grant, max_class, subscriptions) = active
        .map_or((false, None, None, None, None), |active| {
            (
                true,
                Some(active.endpoint_hash),
                Some(active.endpoint_grant),
                Some(active.max_class),
                Some(active.subscriptions),
            )
        });
    if let Err(error) = sqlx::query(
        r#"INSERT INTO push_leases (community_id,author,installation_id,source_event_id,
            source_created_at,generation,active,endpoint_hash,endpoint_grant,max_class,
            subscriptions,expires_at,skip_aware_generation) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
        ON CONFLICT (community_id,author,installation_id) DO UPDATE SET
            source_event_id=EXCLUDED.source_event_id, source_created_at=EXCLUDED.source_created_at,
            generation=EXCLUDED.generation, active=EXCLUDED.active, endpoint_enabled=true,
            endpoint_hash=EXCLUDED.endpoint_hash,
            endpoint_grant=EXCLUDED.endpoint_grant, max_class=EXCLUDED.max_class,
            subscriptions=EXCLUDED.subscriptions, expires_at=EXCLUDED.expires_at,
            skip_aware_generation=EXCLUDED.skip_aware_generation, updated_at=now()"#,
    )
    .bind(community.as_uuid()).bind(author).bind(installation_id)
    .bind(version.source_event_id).bind(version.source_created_at).bind(version.generation)
    .bind(is_active).bind(endpoint_hash).bind(endpoint_grant)
    .bind(max_class).bind(subscriptions).bind(version.expires_at).bind(skip_aware_generation)
    .execute(tx.conn()).await
    {
        if let Some(outcome) = constraint_acceptance_outcome(&error) {
            return Ok(outcome);
        }
        return Err(error.into());
    }
    tx.commit().await?;
    Ok(AcceptLeaseOutcome::Accepted)
        })
        .await
}

fn constraint_acceptance_outcome(error: &sqlx::Error) -> Option<AcceptLeaseOutcome> {
    let sqlx::Error::Database(error) = error else {
        return None;
    };
    match error.code().as_deref() {
        Some("23505") if error.constraint() == Some("push_leases_endpoint_unique") => {
            Some(AcceptLeaseOutcome::EndpointAlreadyLeased)
        }
        Some("23505")
            if error.constraint() == Some("push_leases_community_id_source_event_id_key") =>
        {
            Some(AcceptLeaseOutcome::SourceEventCollision)
        }
        // Every integrity violation is a protocol-invalid lease, even if a
        // future migration renames/adds a constraint that validation missed.
        Some(code) if code.starts_with("23") => Some(AcceptLeaseOutcome::ConstraintViolation),
        _ => None,
    }
}

/// Create or rotate an active lease if both ordering gates win atomically.
#[allow(clippy::too_many_arguments)]
pub async fn replace_active_lease(
    pool: &PgPool,
    community: CommunityId,
    author: &[u8],
    installation_id: &str,
    version: LeaseVersion<'_>,
    active: ActiveLease<'_>,
) -> Result<ReplaceLeaseOutcome> {
    replace_lease(
        pool,
        community,
        author,
        installation_id,
        version,
        Some(active),
    )
    .await
}

/// The generation an active lease that is skip-aware (NIP-PL `skip_aware`)
/// stores with its opt-in. The lease counts as skip-aware only while this
/// equals its current generation, so a renewal by a relay that predates the
/// column, which raises the generation without writing this, drops it.
fn skip_aware_generation(
    active: Option<&ActiveLease<'_>>,
    version: &LeaseVersion<'_>,
) -> Option<i64> {
    active
        .is_some_and(|active| active.skip_aware)
        .then_some(version.generation)
}

/// Revoke one installation with a higher-generation inactive replacement.
pub async fn revoke_lease(
    pool: &PgPool,
    community: CommunityId,
    author: &[u8],
    installation_id: &str,
    version: LeaseVersion<'_>,
) -> Result<ReplaceLeaseOutcome> {
    replace_lease(pool, community, author, installation_id, version, None).await
}

async fn replace_lease(
    pool: &PgPool,
    community: CommunityId,
    author: &[u8],
    installation_id: &str,
    version: LeaseVersion<'_>,
    active: Option<ActiveLease<'_>>,
) -> Result<ReplaceLeaseOutcome> {
    let (is_active, endpoint_hash, endpoint_grant, max_class, subscriptions) = match active {
        Some(active) => (
            true,
            Some(active.endpoint_hash),
            Some(active.endpoint_grant),
            Some(active.max_class),
            Some(active.subscriptions),
        ),
        None => (false, None, None, None, None),
    };
    let skip_aware_generation = skip_aware_generation(active.as_ref(), &version);

    // T1b: an activating replacement can flip the community from "no eligible
    // lease" to "eligible"; serialize it against the event producer's shared
    // gate lock (gate → lease row, matching accept_lease_event's global order).
    // Revocations (is_active = false) never make eligibility true and skip it.
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    if is_active {
        acquire_push_gate_lock(tx.conn(), community).await?;
    }

    // The conflict predicate is the acceptance state machine. Keeping both
    // orderings in the upsert closes the missing-row race: concurrent initial
    // publications cannot bypass a preceding SELECT/row lock.
    let accepted = sqlx::query(
        r#"
        INSERT INTO push_leases (
            community_id, author, installation_id, source_event_id,
            source_created_at, generation, active, endpoint_hash,
            endpoint_grant, max_class, subscriptions, expires_at, skip_aware_generation
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
        ON CONFLICT (community_id, author, installation_id) DO UPDATE SET
            source_event_id = EXCLUDED.source_event_id,
            source_created_at = EXCLUDED.source_created_at,
            generation = EXCLUDED.generation,
            active = EXCLUDED.active,
            endpoint_enabled = true,
            endpoint_hash = EXCLUDED.endpoint_hash,
            endpoint_grant = EXCLUDED.endpoint_grant,
            max_class = EXCLUDED.max_class,
            subscriptions = EXCLUDED.subscriptions,
            expires_at = EXCLUDED.expires_at,
            skip_aware_generation = EXCLUDED.skip_aware_generation,
            updated_at = now()
        WHERE (
                EXCLUDED.source_created_at > push_leases.source_created_at
                OR (
                    EXCLUDED.source_created_at = push_leases.source_created_at
                    AND EXCLUDED.source_event_id < push_leases.source_event_id
                )
              )
          AND EXCLUDED.generation > push_leases.generation
        RETURNING generation
        "#,
    )
    .bind(community.as_uuid())
    .bind(author)
    .bind(installation_id)
    .bind(version.source_event_id)
    .bind(version.source_created_at)
    .bind(version.generation)
    .bind(is_active)
    .bind(endpoint_hash)
    .bind(endpoint_grant)
    .bind(max_class)
    .bind(subscriptions)
    .bind(version.expires_at)
    .bind(skip_aware_generation)
    .fetch_optional(tx.conn())
    .await?;

    if accepted.is_some() {
        tx.commit().await?;
        return Ok(ReplaceLeaseOutcome::Accepted);
    }

    let current = sqlx::query(
        "SELECT source_event_id, source_created_at, generation \
         FROM push_leases \
         WHERE community_id = $1 AND author = $2 AND installation_id = $3",
    )
    .bind(community.as_uuid())
    .bind(author)
    .bind(installation_id)
    .fetch_one(tx.conn())
    .await?;
    tx.commit().await?;
    let current_created_at: i64 = current.try_get("source_created_at")?;
    let current_event_id: Vec<u8> = current.try_get("source_event_id")?;
    let wins_event_order = version.source_created_at > current_created_at
        || (version.source_created_at == current_created_at
            && version.source_event_id < current_event_id.as_slice());
    if !wins_event_order {
        Ok(ReplaceLeaseOutcome::StaleEvent)
    } else {
        Ok(ReplaceLeaseOutcome::StaleGeneration)
    }
}

/// One matcher-produced wake request inside a set-wise enqueue.
#[derive(Debug, Clone)]
pub struct WakeRequest {
    /// Lease owner's raw public key.
    pub author: Vec<u8>,
    /// Installation address within the tenant.
    pub installation_id: String,
    /// Generation observed by the matcher.
    pub lease_generation: i64,
    /// Accepted event id that caused the wake (32 bytes).
    pub event_id: Vec<u8>,
    /// Effective wake class.
    pub class: String,
    /// Delivery deadline, in Unix seconds.
    pub expires_at: i64,
}

impl WakeRequest {
    /// Fixed-size identity for retrying a partial match. The author is 32
    /// bytes and the generation is eight, so the encoding is unambiguous.
    fn target(&self) -> Vec<u8> {
        Sha256::new()
            .chain_update(&self.author)
            .chain_update(self.lease_generation.to_be_bytes())
            .chain_update(self.installation_id.as_bytes())
            .finalize()
            .to_vec()
    }
}

/// Atomically enqueue at most one job per community, endpoint, and event.
///
/// Batch-of-one shape of [`enqueue_wakes`]; see there for the protocol.
pub async fn enqueue_wake(
    pool: &PgPool,
    community: CommunityId,
    author: &[u8],
    installation_id: &str,
    wake: NewWake<'_>,
) -> Result<EnqueueWakeOutcome> {
    let outcomes = enqueue_wakes(
        pool,
        community,
        &[WakeRequest {
            author: author.to_vec(),
            installation_id: installation_id.to_string(),
            lease_generation: wake.lease_generation,
            event_id: wake.event_id.to_vec(),
            class: wake.class.to_string(),
            expires_at: wake.expires_at,
        }],
    )
    .await?;
    outcomes
        .into_iter()
        .next()
        .ok_or_else(|| crate::DbError::InvalidData("missing wake enqueue outcome".into()))
}

/// Set-wise counterpart of [`enqueue_wake`]: one transaction and a constant
/// number of statements for any number of matched (lease, event) pairs (T2b).
///
/// Endpoint identity and the endpoint grant are copied from each current
/// lease; callers cannot redirect a wake by supplying either value.
/// Revalidation locks the distinct lease rows `FOR UPDATE` in one statement,
/// ordered by (author, installation_id) so concurrent batches and
/// `replace_active_lease` (single-row lock) acquire in a consistent order. If
/// enqueue wins a lock race, a later replacement can leave a durable job
/// queued, but worker revalidation suppresses it; if replacement wins, the
/// generation comparison fails and that request reports `InactiveLease`.
///
/// Returns one outcome per request, index-aligned with `requests`.
pub async fn enqueue_wakes(
    pool: &PgPool,
    community: CommunityId,
    requests: &[WakeRequest],
) -> Result<Vec<EnqueueWakeOutcome>> {
    enqueue_group(pool, community, requests, None).await
}

async fn enqueue_group(
    pool: &PgPool,
    community: CommunityId,
    requests: &[WakeRequest],
    other_group: Option<(Uuid, &[&WakeRequest])>,
) -> Result<Vec<EnqueueWakeOutcome>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;

    // Enqueue and retire each finished message atomically. Another message
    // may still be waiting on mutes when shutdown interrupts this batch.
    // Expiry permits reclaim. Only a changed token or state revokes ownership.
    // Filter each job independently so a reclaimed neighbor cannot roll back
    // the last attempt of a job this matcher still owns.
    let mut owned = HashSet::<Vec<u8>>::new();
    if let Some((claim, other)) = other_group {
        let writing: HashSet<_> = requests.iter().map(|r| r.event_id.as_slice()).collect();
        let (events, targets): (Vec<_>, Vec<_>) = other
            .iter()
            .filter(|r| writing.contains(r.event_id.as_slice()))
            .map(|r| (r.event_id.as_slice(), r.target()))
            .unzip();
        let split: HashSet<_> = events.iter().copied().collect();
        let finished: Vec<_> = writing.difference(&split).copied().collect();
        if !finished.is_empty() {
            owned.extend(
                sqlx::query_scalar::<_, Vec<u8>>(
                    "DELETE FROM push_match_queue
                 WHERE community_id=$1 AND claim_id=$2 AND state='matching'
                   AND event_id=ANY($3) RETURNING event_id",
                )
                .bind(community.as_uuid())
                .bind(claim)
                .bind(&finished)
                .fetch_all(tx.conn())
                .await?,
            );
        }
        // Split messages retain only the other group's original generations.
        if !events.is_empty() {
            owned.extend(
                sqlx::query_scalar::<_, Vec<u8>>(
                    "UPDATE push_match_queue q SET retry_targets = t.targets
                 FROM (SELECT event_id, array_agg(target) AS targets
                       FROM unnest($3::bytea[], $4::bytea[]) AS pairs(event_id,target)
                       GROUP BY event_id) t
                 WHERE q.community_id=$1 AND q.claim_id=$2 AND q.state='matching'
                   AND q.event_id=t.event_id RETURNING q.event_id",
                )
                .bind(community.as_uuid())
                .bind(claim)
                .bind(&events)
                .bind(&targets)
                .fetch_all(tx.conn())
                .await?,
            );
        }
    }
    let requests: Vec<_> = requests
        .iter()
        .filter(|r| other_group.is_none() || owned.contains(&r.event_id))
        .collect();
    if requests.is_empty() {
        tx.commit().await?;
        return Ok(Vec::new());
    }

    // 1. Lock and read the current lease row for every distinct requested
    //    (author, installation), in deterministic order.
    let mut pairs: Vec<(&[u8], &str)> = requests
        .iter()
        .map(|r| (r.author.as_slice(), r.installation_id.as_str()))
        .collect();
    pairs.sort_unstable();
    pairs.dedup();
    let lock_authors: Vec<&[u8]> = pairs.iter().map(|(a, _)| *a).collect();
    let lock_installs: Vec<&str> = pairs.iter().map(|(_, i)| *i).collect();
    let lease_rows = sqlx::query(
        r#"
        SELECT author, installation_id, generation, endpoint_hash
        FROM push_leases
        WHERE community_id = $1
          AND (author, installation_id) IN
              (SELECT a, i FROM UNNEST($2::bytea[], $3::text[]) AS t(a, i))
          AND active
          AND endpoint_enabled
          AND expires_at > EXTRACT(EPOCH FROM now())::bigint
        ORDER BY author, installation_id
        FOR UPDATE
        "#,
    )
    .bind(community.as_uuid())
    .bind(&lock_authors)
    .bind(&lock_installs)
    .fetch_all(tx.conn())
    .await?;
    let mut leases: std::collections::HashMap<(Vec<u8>, String), (i64, Vec<u8>)> =
        std::collections::HashMap::with_capacity(lease_rows.len());
    for row in lease_rows {
        leases.insert(
            (row.try_get("author")?, row.try_get("installation_id")?),
            (row.try_get("generation")?, row.try_get("endpoint_hash")?),
        );
    }

    // 2. Resolve per-request eligibility; collect the insert arrays.
    // `None` marks InactiveLease; `Some(endpoint_hash)` carries the key half
    // that maps insert/duplicate rows back to their requests.
    let resolved: Vec<Option<Vec<u8>>> = requests
        .iter()
        .map(|r| {
            leases
                .get(&(r.author.clone(), r.installation_id.clone()))
                .filter(|(generation, _)| *generation == r.lease_generation)
                .map(|(_, endpoint_hash)| endpoint_hash.clone())
        })
        .collect();
    let mut ins_authors: Vec<&[u8]> = Vec::new();
    let mut ins_installs: Vec<&str> = Vec::new();
    let mut ins_generations: Vec<i64> = Vec::new();
    let mut ins_endpoints: Vec<&[u8]> = Vec::new();
    let mut ins_events: Vec<&[u8]> = Vec::new();
    let mut ins_classes: Vec<&str> = Vec::new();
    let mut ins_expires: Vec<i64> = Vec::new();
    for (request, endpoint_hash) in requests.iter().zip(&resolved) {
        let Some(endpoint_hash) = endpoint_hash else {
            continue;
        };
        ins_authors.push(&request.author);
        ins_installs.push(&request.installation_id);
        ins_generations.push(request.lease_generation);
        ins_endpoints.push(endpoint_hash);
        ins_events.push(&request.event_id);
        ins_classes.push(&request.class);
        ins_expires.push(request.expires_at);
    }

    // 3. One multi-row insert. ON CONFLICT covers both pre-existing jobs and
    //    dedup-key collisions between rows of this same statement.
    let mut job_ids: std::collections::HashMap<(Vec<u8>, Vec<u8>), Uuid> =
        std::collections::HashMap::new();
    let mut inserted_keys: std::collections::HashSet<(Vec<u8>, Vec<u8>)> =
        std::collections::HashSet::new();
    if !ins_events.is_empty() {
        let inserted = sqlx::query(
            r#"
            INSERT INTO push_wake_outbox (
                community_id, author, installation_id, lease_generation,
                endpoint_hash, event_id, class, expires_at
            )
            SELECT $1, a, i, g, eh, ev, c, ex
            FROM UNNEST(
                $2::bytea[], $3::text[], $4::bigint[], $5::bytea[],
                $6::bytea[], $7::text[], $8::bigint[]
            ) AS t(a, i, g, eh, ev, c, ex)
            ON CONFLICT (community_id, endpoint_hash, event_id) DO NOTHING
            RETURNING endpoint_hash, event_id, id
            "#,
        )
        .bind(community.as_uuid())
        .bind(&ins_authors)
        .bind(&ins_installs)
        .bind(&ins_generations)
        .bind(&ins_endpoints)
        .bind(&ins_events)
        .bind(&ins_classes)
        .bind(&ins_expires)
        .fetch_all(tx.conn())
        .await?;
        for row in inserted {
            let key: (Vec<u8>, Vec<u8>) = (row.try_get("endpoint_hash")?, row.try_get("event_id")?);
            job_ids.insert(key.clone(), row.try_get("id")?);
            inserted_keys.insert(key);
        }
        // 4. Set-wise duplicate lookup for eligible requests the insert
        //    skipped. A separate statement so READ COMMITTED observes a
        //    competing transaction whose unique-key insert completed while
        //    ours waited.
        if inserted_keys.len() < ins_events.len() {
            let dup_rows = sqlx::query(
                r#"
                SELECT endpoint_hash, event_id, id FROM push_wake_outbox
                WHERE community_id = $1
                  AND (endpoint_hash, event_id) IN
                      (SELECT eh, ev FROM UNNEST($2::bytea[], $3::bytea[]) AS t(eh, ev))
                "#,
            )
            .bind(community.as_uuid())
            .bind(&ins_endpoints)
            .bind(&ins_events)
            .fetch_all(tx.conn())
            .await?;
            for row in dup_rows {
                let key: (Vec<u8>, Vec<u8>) =
                    (row.try_get("endpoint_hash")?, row.try_get("event_id")?);
                job_ids.entry(key).or_insert(row.try_get("id")?);
            }
        }
    }
    tx.commit().await?;

    // First request to claim an inserted key reports Enqueued; later
    // same-key requests in this batch report Duplicate, matching what
    // sequential single-request calls would have returned.
    let mut reported: std::collections::HashSet<(Vec<u8>, Vec<u8>)> =
        std::collections::HashSet::new();
    requests
        .iter()
        .zip(&resolved)
        .map(|(request, endpoint_hash)| {
            let Some(endpoint_hash) = endpoint_hash else {
                return Ok(EnqueueWakeOutcome::InactiveLease);
            };
            let key = (endpoint_hash.clone(), request.event_id.clone());
            let id = *job_ids.get(&key).ok_or_else(|| {
                crate::error::DbError::InvalidData(
                    "wake enqueue resolved neither insert nor duplicate".into(),
                )
            })?;
            Ok(if inserted_keys.contains(&key) && reported.insert(key) {
                EnqueueWakeOutcome::Enqueued(id)
            } else {
                EnqueueWakeOutcome::Duplicate(id)
            })
        })
        .collect()
}

/// One batch of matcher jobs claimed from a single community.
#[derive(Debug, Clone)]
pub struct ClaimedMatchBatch {
    /// Tenant that owns every job in this batch.
    pub community: CommunityId,
    /// Fencing token shared by the whole batch.
    pub claim_id: Uuid,
    /// Claimed jobs whose non-deleted source events loaded successfully.
    pub jobs: Vec<BatchedMatch>,
    /// Only unfinished installation generations may match after a partial write.
    pub retry_targets: HashMap<Vec<u8>, HashSet<Vec<u8>>>,
}

impl ClaimedMatchBatch {
    /// Restrict a replay to its unfinished group, even after a grant rotation.
    pub fn still_pending(&self, request: &WakeRequest) -> bool {
        self.retry_targets
            .get(&request.event_id)
            .is_none_or(|targets| targets.contains(&request.target()))
    }
}

/// One claimed job inside a [`ClaimedMatchBatch`].
#[derive(Debug, Clone)]
pub struct BatchedMatch {
    /// Non-deleted source event loaded after the claim commits.
    pub event: buzz_core::StoredEvent,
    /// Attempt number, starting at one for the first claim.
    pub attempt: i32,
}

/// Exclusively claim up to `limit` due matcher jobs from ONE community and
/// load their non-deleted events in a single query (T2b).
///
/// The batch is community-scoped so downstream lease and membership loads are
/// each one statement. Jobs whose source event is absent or soft-deleted are
/// completed inside this call (privacy-preserving terminal outcome, identical
/// to the previous per-job path). Poison reaping is NOT performed here — it
/// lives in [`reap_exhausted_matches`], off the claim path, because the reap
/// DELETE rescans the pending set and under backlog made every claim slower.
pub async fn claim_due_match_batch(
    pool: &PgPool,
    limit: i64,
    lease_until: DateTime<Utc>,
) -> Result<Option<ClaimedMatchBatch>> {
    claim_due_match_batch_with_loader(
        pool,
        limit,
        lease_until,
        |pool, community, ids| async move {
            let refs: Vec<&[u8]> = ids.iter().map(Vec::as_slice).collect();
            crate::event::get_events_by_ids_with_operation(
                &pool,
                community,
                &refs,
                crate::observability::WriterOperation::Maintenance,
            )
            .await
        },
    )
    .await
}

async fn claim_due_match_batch_with_loader<F, Fut>(
    pool: &PgPool,
    limit: i64,
    lease_until: DateTime<Utc>,
    load: F,
) -> Result<Option<ClaimedMatchBatch>>
where
    F: FnOnce(PgPool, CommunityId, Vec<Vec<u8>>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<buzz_core::StoredEvent>>>,
{
    let claim_id = Uuid::new_v4();
    let mut refused = Vec::<Uuid>::new();
    let mut claimed = None;
    for _ in 0..MATCH_CLAIM_COMMUNITY_CANDIDATES {
        let mut connection =
            acquire_operation_connection(pool, crate::observability::WriterOperation::Maintenance)
                .await?;
        // Exclude fenced tenants so they cannot occupy the queue head.
        // scope-lint: fleet: picks the next community with due push work
        let candidate: Option<Uuid> = sqlx::query_scalar(
            "SELECT q.community_id FROM push_match_queue q \
             JOIN communities c ON c.id = q.community_id \
             WHERE q.attempts < $1 AND q.next_attempt_at <= now() \
               AND (q.state = 'pending' OR (q.state = 'matching' AND q.lease_until < now())) \
               AND c.deletion_state = 'active' AND c.deleted_at IS NULL \
               AND q.community_id <> ALL($2) \
             ORDER BY q.next_attempt_at, q.created_at LIMIT 1",
        )
        .bind(MAX_MATCH_ATTEMPTS)
        .bind(&refused)
        .fetch_optional(&mut *connection)
        .await?;
        drop(connection);
        let Some(id) = candidate else {
            break;
        };
        let community = CommunityId::from_uuid(id);
        let Some(mut tx) = crate::begin_community_sweep_transaction(
            pool,
            community,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?
        else {
            refused.push(id);
            continue;
        };
        let rows = sqlx::query(
            r#"
        WITH candidates AS (
            SELECT q.community_id, q.event_id
            FROM push_match_queue q
            WHERE q.community_id = $5 AND q.attempts < $3
              AND q.next_attempt_at <= now()
              AND (q.state = 'pending' OR (q.state = 'matching' AND q.lease_until < now()))
            ORDER BY q.next_attempt_at, q.created_at
            FOR UPDATE OF q SKIP LOCKED
            LIMIT $4
        )
        UPDATE push_match_queue q
        SET state='matching', claim_id=$1, attempts=q.attempts+1,
            -- Explicit deletion keeps the ordinary worker deadline even
            -- when the last attempt needs longer protection from sweeping.
            content_hold_until=CASE WHEN q.attempts+1 = $3 THEN $2::timestamptz END,
            -- Earlier attempts can be reclaimed. Only the last one needs
            -- protection from exhausted-job sweepers (including older pods)
            -- while the event can still produce a wake. Missing events keep
            -- the ordinary deadline. Use event time even for clock skew.
            lease_until=CASE WHEN q.attempts+1 = $3 THEN
                GREATEST($2::timestamptz, (
                    -- Bound even malformed or imported timestamps by the
                    -- relay's maximum live drift so cleanup can always retry.
                    SELECT LEAST(e.created_at, now() + interval '15 minutes')
                           + make_interval(secs => $6)
                    FROM events e WHERE e.community_id=q.community_id AND e.id=q.event_id
                    ORDER BY e.created_at DESC LIMIT 1
                ))
                ELSE $2 END
        FROM candidates c
        WHERE q.community_id=c.community_id AND q.event_id=c.event_id
        RETURNING q.community_id, q.event_id, q.attempts, q.retry_targets
        "#,
        )
        .bind(claim_id)
        .bind(lease_until)
        .bind(MAX_MATCH_ATTEMPTS)
        .bind(limit)
        .bind(community.as_uuid())
        .bind(EVENT_USEFUL_SECS as f64)
        .fetch_all(tx.conn())
        .await?;
        tx.commit().await?;
        claimed = Some((community, rows));
        break;
    }
    let Some((community, rows)) = claimed else {
        return Ok(None);
    };
    if rows.is_empty() {
        return Ok(None);
    }
    // The admitted transaction committed above, so no connection is held
    // across the loader (size-one pools must work).
    let mut retry_targets = HashMap::new();
    let mut attempts = std::collections::HashMap::with_capacity(rows.len());
    for row in &rows {
        let event_id: Vec<u8> = row.try_get("event_id")?;
        let attempt: i32 = row.try_get("attempts")?;
        if let Some(targets) = row.try_get::<Option<Vec<Vec<u8>>>, _>("retry_targets")? {
            retry_targets.insert(event_id.clone(), targets.into_iter().collect());
        }
        attempts.insert(event_id, attempt);
    }
    let ids: Vec<Vec<u8>> = attempts.keys().cloned().collect();
    let events = load(pool.clone(), community, ids).await?;
    let mut jobs = Vec::with_capacity(events.len());
    for event in events {
        let attempt = attempts
            .remove(event.event.id.as_bytes().as_slice())
            .unwrap_or(1);
        jobs.push(BatchedMatch { event, attempt });
    }
    // Whatever is left in `attempts` had no loadable source event: absence and
    // soft deletion are deliberate privacy-preserving terminal outcomes.
    // Query errors above propagate instead, leaving the fenced jobs
    // recoverable after their claim lease expires.
    let gone: Vec<Vec<u8>> = attempts.into_keys().collect();
    if !gone.is_empty() {
        let mut tx = crate::begin_community_write_transaction(
            pool,
            community,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        sqlx::query(
            "DELETE FROM push_match_queue \
             WHERE community_id=$1 AND claim_id=$2 AND state='matching' AND event_id = ANY($3)",
        )
        .bind(community.as_uuid())
        .bind(claim_id)
        .bind(&gone)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
    }
    if jobs.is_empty() {
        return Ok(None);
    }
    Ok(Some(ClaimedMatchBatch {
        retry_targets,
        community,
        claim_id,
        jobs,
    }))
}

/// Delete exhausted matcher jobs so a worker crash on the final attempt
/// cannot leave an unclaimable row pinning outbox retention forever.
///
/// Runs on a periodic sweep, never inside the claim path: the scan is not
/// served by the due partial index, so putting it in every claim made claims
/// slower exactly when a backlog needed them fastest.
pub async fn reap_exhausted_matches(pool: &PgPool) -> Result<u64> {
    let mut connection =
        acquire_operation_connection(pool, crate::observability::WriterOperation::Maintenance)
            .await?;
    // scope-lint: fleet: finds the communities to sweep; deletes run per community
    let communities: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT community_id FROM push_match_queue WHERE attempts >= $1 \
         AND (state='pending' OR (state='matching' AND lease_until < now()))",
    )
    .bind(MAX_MATCH_ATTEMPTS)
    .fetch_all(&mut *connection)
    .await?;
    drop(connection);
    let deleted = crate::sweep_admitted_communities(
        pool,
        communities,
        crate::observability::WriterOperation::Maintenance,
        "exhausted_match_reap",
        |id, mut tx| async move {
            let result = sqlx::query(
                "DELETE FROM push_match_queue WHERE community_id = $1 AND attempts >= $2 \
                 AND (state='pending' OR (state='matching' AND lease_until < now()))",
            )
            .bind(id)
            .bind(MAX_MATCH_ATTEMPTS)
            .execute(tx.conn())
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected())
        },
    )
    .await;
    Ok(deleted.into_iter().sum())
}

/// Load active endpoint-enabled leases for one tenant.
pub async fn active_match_leases(pool: &PgPool, community: CommunityId) -> Result<Vec<MatchLease>> {
    let mut connection =
        acquire_operation_connection(pool, crate::observability::WriterOperation::Maintenance)
            .await?;
    let rows = sqlx::query(
        "SELECT author, installation_id, generation, subscriptions, expires_at, \
         COALESCE(skip_aware_generation = generation, false) AS skip_aware \
         FROM push_leases WHERE community_id=$1 AND active AND endpoint_enabled \
         AND expires_at > EXTRACT(EPOCH FROM now())::bigint",
    )
    .bind(community.as_uuid())
    .fetch_all(&mut *connection)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(MatchLease {
                author: row.try_get("author")?,
                installation_id: row.try_get("installation_id")?,
                generation: row.try_get("generation")?,
                subscriptions: row.try_get("subscriptions")?,
                expires_at: row.try_get("expires_at")?,
                skip_aware: row.try_get("skip_aware")?,
            })
        })
        .collect()
}

/// Delete matcher jobs from one claimed batch while its fence is held (one
/// statement for any number of jobs). Returns how many rows were completed;
/// jobs whose fence was lost are left for their next claimant.
pub async fn complete_match_batch(
    pool: &PgPool,
    community: CommunityId,
    claim_id: Uuid,
    event_ids: &[Vec<u8>],
) -> Result<u64> {
    if event_ids.is_empty() {
        return Ok(0);
    }
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let affected = sqlx::query(
        "DELETE FROM push_match_queue \
         WHERE community_id=$1 AND claim_id=$2 AND state='matching' AND event_id = ANY($3)",
    )
    .bind(community.as_uuid())
    .bind(claim_id)
    .bind(event_ids)
    .execute(tx.conn())
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(affected)
}

/// Release fenced matcher claims from one batch for retry at the supplied
/// time (one statement for any number of jobs).
pub async fn retry_match_batch(
    pool: &PgPool,
    community: CommunityId,
    claim_id: Uuid,
    event_ids: &[Vec<u8>],
    next: DateTime<Utc>,
) -> Result<u64> {
    if event_ids.is_empty() {
        return Ok(0);
    }
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let affected = sqlx::query(
        "UPDATE push_match_queue \
         SET state='pending', claim_id=NULL, lease_until=NULL, content_hold_until=NULL, next_attempt_at=$4 \
         WHERE community_id=$1 AND claim_id=$2 AND state='matching' AND event_id = ANY($3)",
    )
    .bind(community.as_uuid())
    .bind(claim_id)
    .bind(event_ids)
    .bind(next)
    .execute(tx.conn())
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(affected)
}

/// Limit claims lost to worker expiry independently
/// of the transport budget. A crash cannot skip the check on the next claim.
pub const MAX_STALLED_CLAIMS: i32 = 8;

/// Claim due jobs for one community, recovering expired worker leases.
///
/// Claiming performs an early lease check, but callers MUST invoke
/// [`revalidate_wake_for_send`] immediately before the transport call.
pub async fn claim_due_wakes(
    pool: &PgPool,
    community: CommunityId,
    limit: i64,
    lease_until: DateTime<Utc>,
) -> Result<Vec<ClaimedWake>> {
    let claim_id = Uuid::new_v4();
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let rows = sqlx::query(
        r#"
        WITH candidates AS (
            SELECT o.id, e.channel_id,
                   o.stalled_claims + CASE WHEN o.state = 'sending' THEN 1 ELSE 0 END AS stalls
            FROM push_wake_outbox o
            JOIN push_leases l
              ON l.community_id = o.community_id
             AND l.author = o.author
             AND l.installation_id = o.installation_id
             AND l.generation = o.lease_generation
             AND l.endpoint_hash = o.endpoint_hash
            LEFT JOIN events e
              ON e.community_id = o.community_id
             AND e.id = o.event_id
             AND e.deleted_at IS NULL
            WHERE o.community_id = $1
              AND e.id IS NOT NULL
              AND o.expires_at > EXTRACT(EPOCH FROM now())::bigint
              AND o.next_attempt_at <= now()
              AND (o.state = 'pending' OR (o.state = 'sending' AND o.lease_until < now()))
              AND l.active
              AND l.endpoint_enabled
              AND l.expires_at > EXTRACT(EPOCH FROM now())::bigint
            ORDER BY o.next_attempt_at, o.created_at, o.id
            FOR UPDATE OF o SKIP LOCKED
            LIMIT $2
        ), claimed AS (
        UPDATE push_wake_outbox o
        SET stalled_claims = c.stalls,
            state = CASE WHEN c.stalls >= $5 THEN 'failed' ELSE 'sending' END,
            claim_id = CASE WHEN c.stalls < $5 THEN $3::uuid END,
            lease_until = CASE WHEN c.stalls < $5 THEN $4::timestamptz END
        FROM candidates c, push_leases l
        WHERE o.community_id = $1
          AND o.id = c.id
          AND l.community_id = o.community_id
          AND l.author = o.author
          AND l.installation_id = o.installation_id
          AND l.generation = o.lease_generation
          AND l.endpoint_hash = o.endpoint_hash
        RETURNING o.community_id, o.id AS wake_id, o.claim_id, o.event_id, c.channel_id,
                  o.author, o.installation_id, o.lease_generation,
                  l.endpoint_grant, o.class, o.expires_at, o.created_at AS queued_at,
                  o.attempts - o.unconfirmed_dispatches AS failures, COALESCE(l.skip_aware_generation = l.generation, false) AS skip_aware
        )
        SELECT * FROM claimed WHERE claim_id IS NOT NULL
        "#,
    )
    .bind(community.as_uuid())
    .bind(limit)
    .bind(claim_id)
    .bind(lease_until)
    .bind(MAX_STALLED_CLAIMS)
    .fetch_all(tx.conn())
    .await?;
    tx.commit().await?;

    rows.iter().map(row_to_claimed_wake).collect()
}

/// Revalidate a fenced claim immediately before sending it.
///
/// This exact community + generation + endpoint join is the load-bearing RF1
/// gate. Claim-time eligibility and replacement-time cancellation are only
/// optimizations; neither can replace this send-time check. A claim that
/// passes every check but has run out is [`RevalidateWakeOutcome::ClaimExpired`],
/// not suppressed: the wake is still owed, and failing it would drop it.
pub async fn revalidate_wake_for_send(
    pool: &PgPool,
    community: CommunityId,
    id: Uuid,
    claim_id: Uuid,
) -> Result<RevalidateWakeOutcome> {
    check_wake(pool, community, id, claim_id, WakeCheck::Plain).await
}

/// Extra data needed alongside the mandatory delivery fences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeCheck {
    /// Revalidate only the claim, event and lease.
    Plain,
    /// Return the already joined event to evaluate its tags.
    Inspect,
    /// Check the author's current mute state in the final snapshot.
    Mutes(tokio::time::Instant),
}

/// Dropping a SQLx future alone leaves the backend and writer slot busy.
/// Tighten the transaction-local limit before each optional statement.
async fn set_mute_timeout(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let remaining = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_millis()
        .max(1);
    sqlx::query("SELECT set_config('statement_timeout', CASE WHEN current_setting('statement_timeout')::interval = interval '0' OR current_setting('statement_timeout')::interval > $1::text::interval THEN $1 ELSE current_setting('statement_timeout') END, true)")
        .bind(format!("{remaining}ms")).execute(&mut **tx).await?;
    Ok(())
}

async fn check_wake(
    pool: &PgPool,
    community: CommunityId,
    id: Uuid,
    claim_id: Uuid,
    check: WakeCheck,
) -> Result<RevalidateWakeOutcome> {
    let mut connection =
        acquire_operation_connection(pool, crate::observability::WriterOperation::Maintenance)
            .await?;
    let (projection, joins) = match check {
        WakeCheck::Plain => ("", ""),
        WakeCheck::Inspect => (", e.kind, e.tags", ""),
        WakeCheck::Mutes(_) => (read_state::MUTE_COLUMNS, read_state::MUTE_JOINS),
    };
    // scope-lint: manual: $1 binds o.community_id and every join, including MUTE_JOINS, matches it.
    let sql = format!(
        r#"
        SELECT o.community_id, o.id AS wake_id, o.claim_id, o.event_id, e.channel_id,
               o.author, o.installation_id, o.lease_generation,
               l.endpoint_grant, o.class, o.expires_at, o.created_at AS queued_at,
               o.attempts - o.unconfirmed_dispatches AS failures, COALESCE(l.skip_aware_generation = l.generation, false) AS skip_aware,
               COALESCE(o.lease_until >= now(), false) AS claim_live {projection}
        FROM push_wake_outbox o
        JOIN push_leases l
          ON l.community_id = o.community_id
         AND l.author = o.author
         AND l.installation_id = o.installation_id
         AND l.generation = o.lease_generation
         AND l.endpoint_hash = o.endpoint_hash
        JOIN events e
          ON e.community_id = o.community_id
         AND e.id = o.event_id
         AND e.deleted_at IS NULL
        {joins}
        WHERE o.community_id = $1
          AND o.id = $2
          AND o.claim_id = $3
          AND o.state = 'sending'
          AND o.expires_at > EXTRACT(EPOCH FROM now())::bigint
          AND l.active
          AND l.endpoint_enabled
          AND l.expires_at > EXTRACT(EPOCH FROM now())::bigint
        "#,
    );
    let query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(id)
        .bind(claim_id);
    let row = if let WakeCheck::Mutes(deadline) = check {
        use sqlx::Connection as _;
        let mut tx = connection.begin().await?;
        set_mute_timeout(&mut tx, deadline).await?;
        let row = query
            .bind(crate::store::activity::HORIZON_SECONDS as f64)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row
    } else {
        query.fetch_optional(&mut *connection).await?
    };

    let Some(row) = row else {
        return Ok(RevalidateWakeOutcome::Suppressed);
    };
    if !row.try_get::<bool, _>("claim_live")? {
        return Ok(RevalidateWakeOutcome::ClaimExpired);
    }
    let mut wake = row_to_claimed_wake(&row)?;
    match check {
        WakeCheck::Inspect => {
            let (Ok(kind), Ok(tags)) = (
                u16::try_from(row.try_get::<i32, _>("kind")?),
                serde_json::from_value(row.try_get("tags")?),
            ) else {
                return Ok(RevalidateWakeOutcome::Suppressed);
            };
            wake.source = Some((kind, tags));
        }
        WakeCheck::Mutes(_) if wake.skip_aware && read_state::quiet_at_send(&row)? => {
            return Ok(RevalidateWakeOutcome::Suppressed);
        }
        _ => {}
    }
    Ok(RevalidateWakeOutcome::Deliver(Box::new(wake)))
}

/// Whether a lease author still passes the relay's connection gate: no active
/// ban on them or their recorded owner, and `admission`. Mirrors
/// `operator_listener::load_deliverable_event`.
pub async fn author_admitted(
    pool: &PgPool,
    community: CommunityId,
    author: &[u8],
    admission: crate::operator_listener::DeliveryAdmission,
) -> Result<bool> {
    let mut connection =
        acquire_operation_connection(pool, crate::observability::WriterOperation::Maintenance)
            .await?;
    author_admitted_on(&mut connection, community, author, admission).await
}

async fn author_admitted_on(
    connection: &mut sqlx::PgConnection,
    community: CommunityId,
    author: &[u8],
    admission: crate::operator_listener::DeliveryAdmission,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "WITH principals AS ( \
             SELECT $2::bytea AS pubkey \
             UNION ALL \
             SELECT agent_owner_pubkey FROM users \
             WHERE community_id = $1 AND pubkey = $2 AND agent_owner_pubkey IS NOT NULL \
         ) \
         SELECT (NOT $5 OR EXISTS ( \
                    SELECT 1 FROM pubkey_allowlist a \
                    WHERE a.community_id = $1 AND a.pubkey = $2)) \
            AND NOT EXISTS ( \
                    SELECT 1 FROM community_bans b \
                    WHERE b.community_id = $1 AND b.pubkey IN (SELECT pubkey FROM principals) \
                      AND b.banned AND (b.ban_expires_at IS NULL OR b.ban_expires_at > now())) \
            AND (NOT ($3 OR COALESCE(( \
                    SELECT require_relay_membership FROM communities WHERE id = $1), true)) \
                 OR EXISTS ( \
                    SELECT 1 FROM relay_members rm \
                    WHERE rm.community_id = $1 AND rm.pubkey IN ( \
                        SELECT encode(p.pubkey, 'hex') FROM principals p \
                        WHERE $4 OR p.pubkey = $2)))",
    )
    .bind(community.as_uuid())
    .bind(author)
    .bind(admission.require_membership)
    .bind(admission.allow_owner_membership)
    .bind(admission.require_allowlist)
    .fetch_one(connection)
    .await?)
}

/// Called after community admission, in the serving lease transaction.
/// Return whether an earlier dispatch may have reached the gateway, or
/// None if this claim can no longer send. RETURNING sees the incremented count.
pub(crate) async fn begin_push_dispatch(
    connection: &mut sqlx::PgConnection,
    wake: &ClaimedWake,
    admission: crate::operator_listener::DeliveryAdmission,
) -> Result<Option<bool>> {
    let community = wake.community;
    // A statement that waits for this lock keeps its old snapshot. Take
    // the lock separately so every authorization read sees later commits.
    let locked = sqlx::query(
        "SELECT id FROM push_wake_outbox WHERE community_id=$1 AND id=$2
             AND claim_id=$3 AND state='sending' FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(wake.id)
    .bind(wake.claim_id)
    .fetch_optional(&mut *connection)
    .await?;
    if locked.is_none()
        || !author_admitted_on(&mut *connection, community, &wake.author, admission).await?
    {
        return Ok(None);
    }
    // Older workers use attempts to distinguish a replay from a first
    // request. Discount a new dispatch until its retry is confirmed. An
    // older worker increments attempts alone, so its retries still count.
    // scope-lint: manual: $1 scopes the outbox, lease, event and channel joins.
    let sql = format!(
        r#"
            UPDATE push_wake_outbox o
               SET dispatch_claim = $3, unconfirmed_dispatches=o.unconfirmed_dispatches+1,
                   attempts=o.attempts+1
              FROM push_leases l, events e
             WHERE o.community_id=$1 AND o.id=$2 AND o.claim_id=$3 AND o.state='sending'
               AND o.lease_until > clock_timestamp() AND o.dispatch_claim IS DISTINCT FROM $3
               AND o.expires_at > EXTRACT(EPOCH FROM clock_timestamp())::bigint
               AND l.community_id=$1 AND l.author=o.author AND o.author=$4
               AND l.installation_id=o.installation_id AND l.generation=o.lease_generation
               AND l.endpoint_hash=o.endpoint_hash AND l.endpoint_grant=$5
               AND l.active AND l.endpoint_enabled
               AND l.expires_at > EXTRACT(EPOCH FROM clock_timestamp())::bigint
               AND e.community_id=$1 AND e.id=o.event_id AND e.deleted_at IS NULL
               AND (e.channel_id IS NULL OR e.channel_id=$6 OR EXISTS (
                    SELECT 1 FROM channel_members cm JOIN channels c
                      ON c.community_id=cm.community_id AND c.id=cm.channel_id
                     WHERE cm.community_id=$1 AND cm.channel_id=e.channel_id
                       AND cm.pubkey=o.author AND cm.removed_at IS NULL
                       AND cm.role::text <> 'writer' AND c.deleted_at IS NULL)
                 OR (EXISTS (SELECT 1 FROM channels WHERE community_id=$1
                             AND id=e.channel_id AND {listed})
                     AND (SELECT bool_or(tag->>3 IS DISTINCT FROM 'owner') FILTER (WHERE mentioned)
                                 OR (bool_or(mentioned) AND NOT bool_or(tag='["buzz:workflow","true"]'::jsonb))
                            FROM jsonb_array_elements(e.tags) AS tags(tag)
                            CROSS JOIN LATERAL (SELECT tag->>0='p' AND tag->>1=encode(o.author,'hex') AS mentioned) facts)))
            RETURNING o.attempts > 1
        "#,
        listed = crate::store::channel::LISTED_CHANNEL_SQL
    );
    let replay = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(wake.id)
        .bind(wake.claim_id)
        .bind(&wake.author)
        .bind(&wake.endpoint_grant)
        .bind(crate::channel_to_db(None))
        .fetch_optional(&mut *connection)
        .await?;

    Ok(replay)
}

/// Mark a fenced claim delivered. Stale workers cannot complete a newer claim.
pub async fn complete_wake(
    pool: &PgPool,
    community: CommunityId,
    id: Uuid,
    claim_id: Uuid,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let result = sqlx::query(
        "UPDATE push_wake_outbox \
         SET state = 'delivered', claim_id = NULL, lease_until = NULL \
         WHERE community_id = $1 AND id = $2 AND claim_id = $3 AND state = 'sending'",
    )
    .bind(community.as_uuid())
    .bind(id)
    .bind(claim_id)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// Why the worker is rescheduling this wake.
#[derive(Clone, Copy)]
pub enum WakeRetry {
    /// Authorization did not complete. No gateway request was made.
    Deferred,
    /// The gateway request failed transiently.
    Transport,
}

/// Return a fenced claim to the pending queue for a bounded retry.
pub async fn retry_wake(
    pool: &PgPool,
    community: CommunityId,
    id: Uuid,
    claim_id: Uuid,
    next_attempt_at: DateTime<Utc>,
    reason: WakeRetry,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let result = sqlx::query(
        "UPDATE push_wake_outbox \
         SET state = 'pending', unconfirmed_dispatches = unconfirmed_dispatches - $5, \
             next_attempt_at = $4, claim_id = NULL, lease_until = NULL \
         WHERE community_id = $1 AND id = $2 AND claim_id = $3 AND state = 'sending' AND ($5 = 0 OR dispatch_claim = $3)",
    )
    .bind(community.as_uuid())
    .bind(id)
    .bind(claim_id)
    .bind(next_attempt_at)
    .bind(i32::from(matches!(reason, WakeRetry::Transport)))
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// Permanently fail one fenced claim without affecting its lease or siblings.
pub async fn fail_wake(
    pool: &PgPool,
    community: CommunityId,
    id: Uuid,
    claim_id: Uuid,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let result = sqlx::query(
        "UPDATE push_wake_outbox \
         SET state = 'failed', claim_id = NULL, lease_until = NULL \
         WHERE community_id = $1 AND id = $2 AND claim_id = $3 AND state = 'sending'",
    )
    .bind(community.as_uuid())
    .bind(id)
    .bind(claim_id)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// Disable exactly the current endpoint generation after a permanent response.
///
/// Strict generation monotonicity is the underlying safety invariant. The
/// current-generation predicate makes stale responses clean no-ops.
pub async fn disable_endpoint_generation(
    pool: &PgPool,
    community: CommunityId,
    author: &[u8],
    installation_id: &str,
    generation: i64,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let result = sqlx::query(
        "UPDATE push_leases SET endpoint_enabled = false, updated_at = now() \
         WHERE community_id = $1 AND author = $2 AND installation_id = $3 \
           AND generation = $4 AND active AND endpoint_enabled",
    )
    .bind(community.as_uuid())
    .bind(author)
    .bind(installation_id)
    .bind(generation)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// Delete terminal/expired outbox rows older than a retention cutoff.
///
/// NIP-RS hard purge only targets kind 30078, which is not push-eligible and
/// therefore cannot have a matcher row; any other absent source is handled by
/// the matcher's fenced load-miss deletion.
pub async fn prune_wake_outbox(
    pool: &PgPool,
    community: CommunityId,
    before: DateTime<Utc>,
) -> Result<u64> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let result = sqlx::query(
        "DELETE FROM push_wake_outbox o \
         WHERE o.community_id = $1 AND o.created_at < $2 \
           AND (o.state IN ('delivered', 'failed') \
                OR o.expires_at <= EXTRACT(EPOCH FROM now())::bigint) \
           AND NOT EXISTS ( \
               SELECT 1 FROM push_match_queue q \
               WHERE q.community_id = o.community_id AND q.event_id = o.event_id \
           )",
    )
    .bind(community.as_uuid())
    .bind(before)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

fn row_to_claimed_wake(row: &sqlx::postgres::PgRow) -> Result<ClaimedWake> {
    Ok(ClaimedWake {
        community: CommunityId::from_uuid(row.try_get("community_id")?),
        id: row.try_get("wake_id")?,
        claim_id: row.try_get("claim_id")?,
        event_id: row.try_get("event_id")?,
        channel_id: crate::channel_from_db(row.try_get("channel_id")?),
        author: row.try_get("author")?,
        installation_id: row.try_get("installation_id")?,
        lease_generation: row.try_get("lease_generation")?,
        endpoint_grant: row.try_get("endpoint_grant")?,
        class: row.try_get("class")?,
        expires_at: row.try_get("expires_at")?,
        queued_at: row.try_get("queued_at")?,
        attempt: row.try_get::<i32, _>("failures")? + 1,
        source: None,
        skip_aware: row.try_get("skip_aware")?,
    })
}

impl Db {
    /// Exclusively claim a batch of due matcher jobs from one community.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "claim_due_push_match_batch", system = "postgresql")]
    pub async fn claim_due_push_match_batch(
        &self,
        scope: Scope,
        limit: i64,
        lease_until: DateTime<Utc>,
    ) -> Result<Option<crate::push::ClaimedMatchBatch>> {
        scope.fleet_key()?;
        crate::push::claim_due_match_batch(&self.pool, limit, lease_until).await
    }

    /// Load active endpoint-enabled leases eligible for push matching.
    ///
    /// Scope: [`Scope::Community`]. A cross-scope read: it reads every user's
    /// active lease rows in the community. Lease writes address those rows
    /// by [`Scope::User`], the lease author.
    #[datastore_span(name = "active_push_match_leases", system = "postgresql")]
    pub async fn active_push_match_leases(
        &self,
        scope: Scope,
    ) -> Result<Vec<crate::push::MatchLease>> {
        let community = scope.whole_community_key()?;
        crate::push::active_match_leases(&self.pool, community).await
    }

    /// Complete matcher jobs from one claimed batch while the fence holds.
    ///
    /// Scope: [`Scope::Community`]. The jobs are found by event id, and the
    /// batch's events can be in any channel.
    #[datastore_span(name = "complete_push_match_batch", system = "postgresql")]
    pub async fn complete_push_match_batch(
        &self,
        scope: Scope,
        claim_id: uuid::Uuid,
        event_ids: &[Vec<u8>],
    ) -> Result<u64> {
        let community = scope.whole_community_key()?;
        crate::push::complete_match_batch(&self.pool, community, claim_id, event_ids).await
    }

    /// Release fenced matcher claims from one batch for retry.
    ///
    /// Scope: [`Scope::Community`]. The jobs are found by event id, and the
    /// batch's events can be in any channel.
    #[datastore_span(name = "retry_push_match_batch", system = "postgresql")]
    pub async fn retry_push_match_batch(
        &self,
        scope: Scope,
        claim_id: uuid::Uuid,
        event_ids: &[Vec<u8>],
        next: DateTime<Utc>,
    ) -> Result<u64> {
        let community = scope.whole_community_key()?;
        crate::push::retry_match_batch(&self.pool, community, claim_id, event_ids, next).await
    }

    /// Delete exhausted matcher jobs (periodic sweep, off the claim path).
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "reap_exhausted_push_matches", system = "postgresql")]
    pub async fn reap_exhausted_push_matches(&self, scope: Scope) -> Result<u64> {
        scope.fleet_key()?;
        crate::push::reap_exhausted_matches(&self.pool).await
    }

    /// Idempotently enqueue a wake for a matched lease and event.
    ///
    /// Scope: [`Scope::User`], the lease author.
    #[datastore_span(name = "enqueue_push_wake", system = "postgresql")]
    pub async fn enqueue_push_wake(
        &self,
        scope: Scope,
        installation_id: &str,
        wake: crate::push::NewWake<'_>,
    ) -> Result<crate::push::EnqueueWakeOutcome> {
        let (community, author) = scope.user_key()?;
        crate::push::enqueue_wake(
            &self.pool,
            community,
            author.as_bytes(),
            installation_id,
            wake,
        )
        .await
    }

    /// Set-wise [`Self::enqueue_push_wake`]: one transaction per batch.
    /// Outcomes omit requests whose match claim has been superseded.
    ///
    /// Scope: [`Scope::Community`]. A cross-scope write: a batch can carry wakes
    /// for many authors, and it locks each author's lease row
    /// ([`Scope::User`]) to fence its wakes by lease generation.
    #[datastore_span(name = "enqueue_push_wakes", system = "postgresql")]
    pub async fn enqueue_push_wakes(
        &self,
        scope: Scope,
        requests: &[crate::push::WakeRequest],
        claim: Uuid,
        other_group: &[&WakeRequest],
    ) -> Result<Vec<crate::push::EnqueueWakeOutcome>> {
        let community = scope.whole_community_key()?;
        enqueue_group(&self.pool, community, requests, Some((claim, other_group))).await
    }

    /// Discover the next bounded page of communities with eligible delivery work.
    ///
    /// Continue after the last returned ID until empty, then start a new sweep.
    /// Discovery is advisory: claims and send-time validation remain authoritative.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "due_push_wake_communities", system = "postgresql")]
    pub async fn due_push_wake_communities(
        &self,
        scope: Scope,
        after: Option<CommunityId>,
    ) -> Result<Vec<CommunityId>> {
        scope.fleet_key()?;
        due_wake_communities(&self.pool, after).await
    }

    /// Exclusively claim due wake jobs for one community.
    ///
    /// Scope: [`Scope::Community`]. It joins each wake's source event, which
    /// can be in any channel, and returns its channel. A cross-scope read and
    /// write: it claims due wakes for every author in the community and joins
    /// each author's lease row ([`Scope::User`]).
    #[datastore_span(name = "claim_due_push_wakes", system = "postgresql")]
    pub async fn claim_due_push_wakes(
        &self,
        scope: Scope,
        limit: i64,
        lease_until: DateTime<Utc>,
    ) -> Result<Vec<crate::push::ClaimedWake>> {
        let community = scope.whole_community_key()?;
        crate::push::claim_due_wakes(&self.pool, community, limit, lease_until).await
    }

    /// Revalidate a wake's claim, source event, and current lease before send.
    ///
    /// Scope: [`Scope::Community`]. It rereads the wake's source event, which
    /// can be in any channel. A cross-scope read: it also reads the wake
    /// author's current lease row ([`Scope::User`]).
    #[datastore_span(name = "revalidate_push_wake", system = "postgresql")]
    pub async fn revalidate_push_wake(
        &self,
        scope: Scope,
        id: Uuid,
        claim_id: Uuid,
        check: WakeCheck,
    ) -> Result<crate::push::RevalidateWakeOutcome> {
        let community = scope.whole_community_key()?;
        check_wake(&self.pool, community, id, claim_id, check).await
    }

    /// Whether a lease author still passes the relay's connection gate.
    ///
    /// Scope: [`Scope::User`], the lease author. A cross-scope read: it reads
    /// the author's allowlist row, and the ban and member rows of the author
    /// and, for an agent, its owner.
    #[datastore_span(name = "push_author_admitted", system = "postgresql")]
    pub async fn push_author_admitted(
        &self,
        scope: Scope,
        admission: crate::operator_listener::DeliveryAdmission,
    ) -> Result<bool> {
        let (community, author) = scope.user_key()?;
        crate::push::author_admitted(&self.pool, community, author.as_bytes(), admission).await
    }

    /// Mark a fenced wake claim delivered.
    ///
    /// Scope: [`Scope::Community`]. A cross-scope point write: the wake is found by
    /// id and claim token, and its row belongs to the lease author's outbox
    /// ([`Scope::User`]).
    #[datastore_span(name = "complete_push_wake", system = "postgresql")]
    pub async fn complete_push_wake(&self, scope: Scope, id: Uuid, claim_id: Uuid) -> Result<bool> {
        let community = scope.whole_community_key()?;
        crate::push::complete_wake(&self.pool, community, id, claim_id).await
    }

    /// Release a fenced wake claim for retry at the supplied time.
    ///
    /// Scope: [`Scope::Community`]. A cross-scope point write: the wake is found by
    /// id and claim token, and its row belongs to the lease author's outbox
    /// ([`Scope::User`]).
    #[datastore_span(name = "retry_push_wake", system = "postgresql")]
    pub async fn retry_push_wake(
        &self,
        scope: Scope,
        id: Uuid,
        claim_id: Uuid,
        next: DateTime<Utc>,
        reason: WakeRetry,
    ) -> Result<bool> {
        let community = scope.whole_community_key()?;
        crate::push::retry_wake(&self.pool, community, id, claim_id, next, reason).await
    }

    /// Mark a fenced wake claim terminally failed.
    ///
    /// Scope: [`Scope::Community`]. A cross-scope point write: the wake is found by
    /// id and claim token, and its row belongs to the lease author's outbox
    /// ([`Scope::User`]).
    #[datastore_span(name = "fail_push_wake", system = "postgresql")]
    pub async fn fail_push_wake(&self, scope: Scope, id: Uuid, claim_id: Uuid) -> Result<bool> {
        let community = scope.whole_community_key()?;
        crate::push::fail_wake(&self.pool, community, id, claim_id).await
    }

    /// Disable an endpoint only if the specified lease generation is current.
    ///
    /// Scope: [`Scope::User`], the lease author.
    #[datastore_span(name = "disable_push_endpoint", system = "postgresql")]
    pub async fn disable_push_endpoint(
        &self,
        scope: Scope,
        installation_id: &str,
        generation: i64,
    ) -> Result<bool> {
        let (community, author) = scope.user_key()?;
        crate::push::disable_endpoint_generation(
            &self.pool,
            community,
            author.as_bytes(),
            installation_id,
            generation,
        )
        .await
    }

    /// Atomically persist a validated kind:30350 event and its effective lease.
    ///
    /// Scope: [`Scope::User`], the lease author. The author must be the
    /// event's pubkey; the lease is written under the event's author. It also
    /// replaces the author's channel-less kind:30350 event, a home row. An
    /// activating lease also takes the community-wide push-gate lock
    /// exclusively, which serializes it against the community's push enqueue
    /// worker.
    #[allow(clippy::too_many_arguments)]
    #[datastore_span(name = "accept_push_lease_event", system = "postgresql")]
    pub async fn accept_push_lease_event(
        &self,
        scope: Scope,
        event: &nostr::Event,
        installation_id: &str,
        version: crate::push::LeaseVersion<'_>,
        active: Option<crate::push::ActiveLease<'_>>,
        max_active_leases: i64,
    ) -> Result<crate::push::AcceptLeaseOutcome> {
        let (community, author) = scope.user_key()?;
        if author != event.pubkey {
            return Err(crate::error::DbError::InvalidData(
                "push lease scope user must be the event author".to_owned(),
            ));
        }
        crate::push::accept_lease_event(
            &self.pool,
            community,
            event,
            installation_id,
            version,
            active,
            max_active_leases,
        )
        .await
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::error::DbError;
    use sqlx::postgres::PgPoolOptions;

    /// A wrong scope kind is rejected before any statement runs, so a pool
    /// that never connects is enough.
    #[tokio::test]
    async fn push_calls_reject_the_wrong_scope_kind() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .expect("lazy pool");
        pool.close().await;
        let db = Db::from_pool(pool);
        let community = CommunityId::from_uuid(Uuid::new_v4());

        let err = db
            .reap_exhausted_push_matches(Scope::Home(community))
            .await
            .expect_err("a community scope is not the fleet");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let err = db
            .complete_push_wake(Scope::Fleet, Uuid::new_v4(), Uuid::new_v4())
            .await
            .expect_err("fleet scope is not the whole community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        // Cross-user wake and lease calls take the whole community, not the
        // home channel.
        let err = db
            .complete_push_wake(Scope::Home(community), Uuid::new_v4(), Uuid::new_v4())
            .await
            .expect_err("home scope is not the whole community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let err = db
            .active_push_match_leases(Scope::Home(community))
            .await
            .expect_err("home scope is not the whole community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let err = db
            .disable_push_endpoint(Scope::Home(community), "phone", 1)
            .await
            .expect_err("home scope is not a user");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }

    /// A push lease is written under its event's author, so a user scope for
    /// anyone else is refused.
    #[tokio::test]
    async fn push_lease_rejects_a_user_scope_that_is_not_the_author() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .expect("lazy pool");
        pool.close().await;
        let db = Db::from_pool(pool);
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let author = nostr::Keys::generate();
        let other = nostr::Keys::generate();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(30350), "")
            .sign_with_keys(&author)
            .expect("sign");
        let version = LeaseVersion {
            source_event_id: event.id.as_bytes(),
            source_created_at: 1,
            generation: 1,
            expires_at: 2,
        };

        let err = db
            .accept_push_lease_event(
                Scope::User(community, other.public_key()),
                &event,
                "install",
                version,
                None,
                1,
            )
            .await
            .expect_err("the scope user is not the author");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }
}

#[cfg(test)]
#[path = "push/delivery_postgres_tests.rs"]
mod delivery_postgres_tests;

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::migration;
    use crate::Scope;
    use sqlx::postgres::PgPoolOptions;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Barrier;

    async fn setup_pool() -> PgPool {
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".into()); // sadscan:disable np.postgres.1 -- local test-only credentials
        let pool = PgPool::connect(&database_url)
            .await
            .expect("connect to test DB");
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            migration::run_migrations(&pool)
                .await
                .expect("run migrations");
        }
        pool
    }

    async fn insert_push_event(
        community: CommunityId,
        event: &nostr::Event,
        channel: Option<Uuid>,
    ) -> crate::Result<(buzz_core::StoredEvent, bool)> {
        let db = crate::Db::new(&crate::DbConfig {
            database_url: std::env::var("BUZZ_TEST_DATABASE_URL").expect("isolated test database"),
            push_enabled: true,
            ..crate::DbConfig::default()
        })
        .await
        .expect("connect application writer");
        let result = db
            .insert_event(Scope::channel_or_home(community, channel), event)
            .await;
        db.push_enqueue
            .as_ref()
            .expect("enabled producer")
            .flush()
            .await;
        db.cancel_push_enqueue();
        db.join_push_enqueue().await;
        db.pool().close().await;
        result
    }

    fn lease_event(keys: &nostr::Keys, installation: &str, created_at: u64) -> nostr::Event {
        nostr::EventBuilder::new(nostr::Kind::Custom(30_350), "ciphertext")
            .tag(nostr::Tag::parse(["d", installation]).expect("d tag"))
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign lease event")
    }

    pub(super) async fn make_community(pool: &PgPool) -> CommunityId {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("push-test-{}.example", id.simple()))
            .execute(pool)
            .await
            .expect("insert community");
        CommunityId::from_uuid(id)
    }

    pub(super) fn version(event: u8, created_at: i64, generation: i64) -> LeaseVersion<'static> {
        LeaseVersion {
            source_event_id: Box::leak(Box::new([event; 32])),
            source_created_at: created_at,
            generation,
            expires_at: i64::MAX / 2,
        }
    }

    pub(super) async fn activate(
        pool: &PgPool,
        community: CommunityId,
        author: &[u8],
        installation: &str,
        endpoint: &[u8],
        generation: i64,
    ) {
        assert_eq!(
            replace_active_lease(
                pool,
                community,
                author,
                installation,
                version(generation as u8, generation * 10, generation),
                ActiveLease {
                    endpoint_hash: endpoint,
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &serde_json::json!([]),
                    skip_aware: false,
                },
            )
            .await
            .expect("activate lease"),
            ReplaceLeaseOutcome::Accepted
        );
    }

    /// A client that lost the relay's acknowledgment of its opt-out reads the
    /// lease back to learn what the relay holds: its own installation's
    /// newest event, which is the inactive replacement.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn author_reads_back_the_inactive_replacement() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let keys = nostr::Keys::generate();
        let endpoint = [42; 32];
        let subscriptions = serde_json::json!([]);
        let active = lease_event(&keys, "install", 100);
        let inactive = lease_event(&keys, "install", 200);
        for (event, generation, lease) in [
            (
                &active,
                1,
                Some(ActiveLease {
                    endpoint_hash: &endpoint,
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &subscriptions,
                    skip_aware: false,
                }),
            ),
            (&inactive, 2, None),
        ] {
            let outcome = accept_lease_event(
                &pool,
                community,
                event,
                "install",
                LeaseVersion {
                    source_event_id: event.id.as_bytes(),
                    source_created_at: event.created_at.as_secs() as i64,
                    generation,
                    expires_at: i64::MAX / 2,
                },
                lease,
                16,
            )
            .await
            .expect("accept lease event");
            assert_eq!(outcome, AcceptLeaseOutcome::Accepted);
        }

        let mut query = crate::event::EventQuery::for_community(community);
        query.kinds = Some(vec![30_350]);
        query.authors = Some(vec![keys.public_key().to_bytes().to_vec()]);
        query.d_tag = Some("install".to_string());
        query.reader = Some(keys.public_key().to_bytes().to_vec());
        query.limit = Some(1);
        let events = crate::event::query_events(&pool, &query)
            .await
            .expect("query lease");
        let ids: Vec<_> = events.iter().map(|e| e.event.id).collect();
        assert_eq!(ids, vec![inactive.id]);

        // The lease events are home rows: the writer stores the home id, not
        // NULL, and the reader above still returns them as channel-less.
        let stored: Vec<Option<Uuid>> = sqlx::query_scalar(
            "SELECT channel_id FROM events WHERE community_id = $1 AND kind = 30350",
        )
        .bind(community.as_uuid())
        .fetch_all(&pool)
        .await
        .expect("read stored lease channels");
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().all(|c| *c == Some(crate::HOME_CHANNEL_ID)));
        assert!(events.iter().all(|e| e.channel_id.is_none()));
    }

    /// Both lease writers store the generation that carried the lease's
    /// NIP-PL `skip_aware` capability, and a renewal without it clears it, so
    /// the matcher reads what the current lease says. Mutations: leave the
    /// column out of either writer's update → RED (a renewal that opts in
    /// again keeps the earlier generation and reads false); store a constant
    /// instead of the generation → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn both_lease_writers_store_the_current_skip_aware_capability() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let keys = nostr::Keys::generate();
        let endpoint = [43; 32];
        let subscriptions = serde_json::json!([]);
        let active = |skip_aware| ActiveLease {
            endpoint_hash: &endpoint,
            endpoint_grant: "opaque-grant",
            max_class: "default",
            subscriptions: &subscriptions,
            skip_aware,
        };
        let read = || async {
            active_match_leases(&pool, community)
                .await
                .expect("load leases")
                .into_iter()
                .map(|lease| (lease.generation, lease.skip_aware))
                .collect::<Vec<_>>()
        };
        let mut seen = Vec::new();
        for (generation, skip_aware) in [(1_i64, true), (2, false), (3, true)] {
            let created_at = 100 + generation as u64;
            let event = lease_event(&keys, "install", created_at);
            let outcome = accept_lease_event(
                &pool,
                community,
                &event,
                "install",
                LeaseVersion {
                    source_event_id: event.id.as_bytes(),
                    source_created_at: created_at as i64,
                    generation,
                    expires_at: i64::MAX / 2,
                },
                Some(active(skip_aware)),
                16,
            )
            .await
            .expect("accept lease");
            assert_eq!(outcome, AcceptLeaseOutcome::Accepted);
            seen.extend(read().await);
        }
        for (generation, skip_aware) in [(4_i64, false), (5, true)] {
            let outcome = replace_active_lease(
                &pool,
                community,
                keys.public_key().as_bytes(),
                "install",
                LeaseVersion {
                    source_event_id: &[generation as u8; 32],
                    source_created_at: 100 + generation,
                    generation,
                    expires_at: i64::MAX / 2,
                },
                active(skip_aware),
            )
            .await
            .expect("replace lease");
            assert_eq!(outcome, ReplaceLeaseOutcome::Accepted);
            seen.extend(read().await);
        }
        assert_eq!(
            seen,
            [(1, true), (2, false), (3, true), (4, false), (5, true)]
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn acceptance_constraint_failure_rolls_back_source_event() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let keys = nostr::Keys::generate();
        let event = lease_event(&keys, "install", 100);
        let endpoint = [42; 32];
        let subscriptions = serde_json::json!([]);

        let outcome = accept_lease_event(
            &pool,
            community,
            &event,
            "install",
            LeaseVersion {
                source_event_id: event.id.as_bytes(),
                source_created_at: 100,
                generation: 1,
                expires_at: 200,
            },
            Some(ActiveLease {
                endpoint_hash: &endpoint,
                endpoint_grant: "opaque-grant",
                max_class: "not-a-class",
                subscriptions: &subscriptions,
                skip_aware: false,
            }),
            16,
        )
        .await
        .expect("constraint maps to an acceptance outcome");
        assert_eq!(outcome, AcceptLeaseOutcome::ConstraintViolation);

        let event_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
                .bind(community.as_uuid())
                .bind(event.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count source events");
        let lease_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_leases WHERE community_id=$1 AND author=$2 AND installation_id=$3",
        )
        .bind(community.as_uuid())
        .bind(event.pubkey.as_bytes())
        .bind("install")
        .fetch_one(&pool)
        .await
        .expect("count leases");
        assert_eq!((event_count, lease_count), (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn replacing_naturally_expired_lease_replaces_old_state() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let keys = nostr::Keys::generate();
        let endpoint = [42; 32];
        let subscriptions = serde_json::json!([]);

        let expired_event = lease_event(&keys, "install", 100);
        assert_eq!(
            accept_lease_event(
                &pool,
                community,
                &expired_event,
                "install",
                LeaseVersion {
                    source_event_id: expired_event.id.as_bytes(),
                    source_created_at: 100,
                    generation: 1,
                    expires_at: 1,
                },
                Some(ActiveLease {
                    endpoint_hash: &endpoint,
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &subscriptions,
                    skip_aware: false,
                }),
                16,
            )
            .await
            .expect("insert expired lease"),
            AcceptLeaseOutcome::Accepted
        );

        let replacement_event = lease_event(&keys, "install", 200);
        let outcome = accept_lease_event(
            &pool,
            community,
            &replacement_event,
            "install",
            LeaseVersion {
                source_event_id: replacement_event.id.as_bytes(),
                source_created_at: 200,
                generation: 2,
                expires_at: i64::MAX / 2,
            },
            Some(ActiveLease {
                endpoint_hash: &[43; 32],
                endpoint_grant: "replacement-grant",
                max_class: "default",
                subscriptions: &subscriptions,
                skip_aware: false,
            }),
            16,
        )
        .await
        .expect("replace expired lease");
        assert_eq!(outcome, AcceptLeaseOutcome::Accepted);

        let persisted: (bool, Vec<u8>, i64) = sqlx::query_as(
            "SELECT active, source_event_id, generation FROM push_leases \
             WHERE community_id=$1 AND author=$2 AND installation_id=$3",
        )
        .bind(community.as_uuid())
        .bind(expired_event.pubkey.as_bytes())
        .bind("install")
        .fetch_one(&pool)
        .await
        .expect("read original lease");
        assert!(persisted.0, "replacement lease must be active");
        assert_eq!(persisted.1, replacement_event.id.as_bytes());
        assert_eq!(persisted.2, 2);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn source_event_collision_is_protocol_outcome_without_event_insert() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let keys = nostr::Keys::generate();
        let event = lease_event(&keys, "incoming", 100);
        let author = event.pubkey.to_bytes();
        let endpoint = [43; 32];
        let subscriptions = serde_json::json!([]);
        replace_active_lease(
            &pool,
            community,
            &author,
            "existing",
            LeaseVersion {
                source_event_id: event.id.as_bytes(),
                source_created_at: 90,
                generation: 1,
                expires_at: 200,
            },
            ActiveLease {
                endpoint_hash: &endpoint,
                endpoint_grant: "opaque-grant",
                max_class: "default",
                subscriptions: &subscriptions,
                skip_aware: false,
            },
        )
        .await
        .expect("seed colliding lease");

        let outcome = accept_lease_event(
            &pool,
            community,
            &event,
            "incoming",
            LeaseVersion {
                source_event_id: event.id.as_bytes(),
                source_created_at: 100,
                generation: 2,
                expires_at: 200,
            },
            None,
            16,
        )
        .await
        .expect("collision is not an internal error");
        assert_eq!(outcome, AcceptLeaseOutcome::SourceEventCollision);
        let event_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
                .bind(community.as_uuid())
                .bind(event.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count source events");
        assert_eq!(event_count, 0);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn replacement_and_revoke_are_community_scoped_and_dual_ordered() {
        let pool = setup_pool().await;
        let a = make_community(&pool).await;
        let b = make_community(&pool).await;
        let author = [7; 32];
        let endpoint = [8; 32];
        activate(&pool, a, &author, "install", &endpoint, 1).await;
        activate(&pool, b, &author, "install", &endpoint, 1).await;

        assert_eq!(
            revoke_lease(&pool, a, &author, "install", version(2, 20, 2))
                .await
                .expect("revoke A"),
            ReplaceLeaseOutcome::Accepted
        );
        assert_eq!(
            replace_active_lease(
                &pool,
                a,
                &author,
                "install",
                version(3, 15, 99),
                ActiveLease {
                    endpoint_hash: &endpoint,
                    endpoint_grant: "grant",
                    max_class: "default",
                    subscriptions: &serde_json::json!([]),
                    skip_aware: false,
                },
            )
            .await
            .expect("old event loses"),
            ReplaceLeaseOutcome::StaleEvent
        );

        let active: bool = sqlx::query_scalar(
            "SELECT active FROM push_leases \
             WHERE community_id = $1 AND author = $2 AND installation_id = $3",
        )
        .bind(b.as_uuid())
        .bind(author)
        .bind("install")
        .fetch_one(&pool)
        .await
        .expect("read B");
        assert!(active, "revoking A must not touch B");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_enqueue_is_atomic_and_community_scoped() {
        let pool = setup_pool().await;
        let a = make_community(&pool).await;
        let b = make_community(&pool).await;
        let author = [9; 32];
        let endpoint = [10; 32];
        let event = [11; 32];
        activate(&pool, a, &author, "install", &endpoint, 1).await;
        activate(&pool, b, &author, "install", &endpoint, 1).await;

        let barrier = Arc::new(Barrier::new(8));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let pool = pool.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                enqueue_wake(
                    &pool,
                    a,
                    &author,
                    "install",
                    NewWake {
                        lease_generation: 1,
                        event_id: &event,
                        class: "default",
                        expires_at: i64::MAX / 2,
                    },
                )
                .await
                .expect("enqueue")
            }));
        }
        let mut ids = Vec::new();
        for task in tasks {
            ids.push(match task.await.expect("join") {
                EnqueueWakeOutcome::Enqueued(id) | EnqueueWakeOutcome::Duplicate(id) => id,
                EnqueueWakeOutcome::InactiveLease => panic!("lease unexpectedly inactive"),
            });
        }
        assert!(ids.iter().all(|id| *id == ids[0]));
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_wake_outbox \
             WHERE community_id = $1 AND endpoint_hash = $2 AND event_id = $3",
        )
        .bind(a.as_uuid())
        .bind(endpoint)
        .bind(event)
        .fetch_one(&pool)
        .await
        .expect("count A jobs");
        assert_eq!(count, 1);

        assert!(matches!(
            enqueue_wake(
                &pool,
                b,
                &author,
                "install",
                NewWake {
                    lease_generation: 1,
                    event_id: &event,
                    class: "default",
                    expires_at: i64::MAX / 2,
                },
            )
            .await
            .expect("enqueue B"),
            EnqueueWakeOutcome::Enqueued(_)
        ));
        let total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_wake_outbox \
             WHERE endpoint_hash = $1 AND event_id = $2",
        )
        .bind(endpoint)
        .bind(event)
        .fetch_one(&pool)
        .await
        .expect("count all jobs");
        assert_eq!(total, 2, "same dedup key is independent per community");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn setwise_enqueue_maps_outcomes_per_request() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let alice = [21; 32];
        let bob = [22; 32];
        let alice_endpoint = [23; 32];
        let bob_endpoint = [24; 32];
        let event_x = [25; 32];
        let event_y = [26; 32];
        activate(&pool, community, &alice, "install", &alice_endpoint, 1).await;
        activate(&pool, community, &bob, "install", &bob_endpoint, 2).await;

        // Pre-existing durable job for (alice, event_x): the batch's matching
        // request must come back Duplicate with the same id.
        let existing = enqueue_one(&pool, community, &alice, &event_x, 1).await;
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
             VALUES ($1, $2, $3, to_timestamp(1), 9, '[]', '', $4)",
        )
        .bind(community.as_uuid())
        .bind(event_y)
        .bind([42_u8; 32])
        .bind([43_u8; 64])
        .execute(&pool)
        .await
        .expect("insert second wake source event");

        let request = |author: [u8; 32], event: [u8; 32], generation: i64| WakeRequest {
            author: author.to_vec(),
            installation_id: "install".into(),
            lease_generation: generation,
            event_id: event.to_vec(),
            class: "default".into(),
            expires_at: i64::MAX / 2,
        };
        let outcomes = enqueue_wakes(
            &pool,
            community,
            &[
                // Duplicate of the pre-existing job.
                request(alice, event_x, 1),
                // Fresh insert.
                request(alice, event_y, 1),
                // Same dedup key within this same batch.
                request(alice, event_y, 1),
                // Stale generation: lease revalidation must reject it.
                request(bob, event_x, 7),
                // Unknown lease entirely.
                request([99; 32], event_x, 1),
                // Fresh insert for the second lease.
                request(bob, event_y, 2),
            ],
        )
        .await
        .expect("set-wise enqueue");

        assert_eq!(outcomes.len(), 6, "index-aligned outcomes");
        assert_eq!(outcomes[0], EnqueueWakeOutcome::Duplicate(existing));
        let EnqueueWakeOutcome::Enqueued(alice_y) = outcomes[1] else {
            panic!(
                "expected fresh insert for (alice, event_y), got {:?}",
                outcomes[1]
            );
        };
        assert_eq!(
            outcomes[2],
            EnqueueWakeOutcome::Duplicate(alice_y),
            "same-batch dedup collision resolves to the row the batch inserted"
        );
        assert_eq!(outcomes[3], EnqueueWakeOutcome::InactiveLease);
        assert_eq!(outcomes[4], EnqueueWakeOutcome::InactiveLease);
        assert!(matches!(outcomes[5], EnqueueWakeOutcome::Enqueued(id) if id != alice_y));

        let total: i64 =
            sqlx::query_scalar("SELECT count(*) FROM push_wake_outbox WHERE community_id = $1")
                .bind(community.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count outbox rows");
        assert_eq!(total, 3, "one row per distinct (endpoint, event) key");
    }

    pub(super) async fn enqueue_one(
        pool: &PgPool,
        community: CommunityId,
        author: &[u8],
        event_id: &[u8; 32],
        generation: i64,
    ) -> Uuid {
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
             VALUES ($1, $2, $3, to_timestamp(1), 9, '[]', '', $4)",
        )
        .bind(community.as_uuid())
        .bind(event_id)
        .bind([42_u8; 32])
        .bind([43_u8; 64])
        .execute(pool)
        .await
        .expect("insert wake source event");
        match enqueue_wake(
            pool,
            community,
            author,
            "install",
            NewWake {
                lease_generation: generation,
                event_id,
                class: "default",
                expires_at: i64::MAX / 2,
            },
        )
        .await
        .expect("enqueue wake")
        {
            EnqueueWakeOutcome::Enqueued(id) => id,
            other => panic!("expected fresh enqueue, got {other:?}"),
        }
    }

    /// What each read says about the lease at `generation`: the matcher's
    /// load, then a wake queued under it (for a message of its own),
    /// claimed and revalidated.
    async fn skip_aware_reads(
        pool: &PgPool,
        community: CommunityId,
        author: &[u8],
        generation: i64,
    ) -> (Vec<(i64, bool)>, bool, bool) {
        let event = [30 + generation as u8; 32];
        let matched = active_match_leases(pool, community)
            .await
            .expect("load leases")
            .into_iter()
            .map(|lease| (lease.generation, lease.skip_aware))
            .collect::<Vec<_>>();
        let id = enqueue_one(pool, community, author, &event, generation).await;
        let claim = claim_due_wakes(
            pool,
            community,
            1,
            Utc::now() + chrono::Duration::minutes(1),
        )
        .await
        .expect("claim")
        .pop()
        .expect("claimed wake");
        let RevalidateWakeOutcome::Deliver(sent) =
            revalidate_wake_for_send(pool, community, id, claim.claim_id)
                .await
                .expect("revalidate")
        else {
            panic!("the wake is still authorized");
        };
        (matched, claim.skip_aware, sent.skip_aware)
    }

    /// A relay built before `skip_aware_generation` renews a lease with its
    /// own upsert, which raises the generation and leaves the column alone.
    /// The opt-in a newer relay stored counts only for the generation that
    /// carried it, so after that renewal the matcher's lease load, the wake
    /// claim and send-time revalidation all read the lease as not
    /// skip-aware; a later renewal that carries it again opts back in.
    /// Mutations: read the stored opt-in without its generation → RED (the
    /// older renewal still reads skip-aware); store it without the
    /// generation → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_older_relays_renewal_drops_the_skip_aware_opt_in() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let author = [21; 32];
        let subscriptions = serde_json::json!([]);
        let renew = |generation: i64| {
            replace_active_lease(
                &pool,
                community,
                &author,
                "install",
                LeaseVersion {
                    source_event_id: &[0; 32],
                    source_created_at: 100 + generation,
                    generation,
                    expires_at: i64::MAX / 2,
                },
                ActiveLease {
                    endpoint_hash: &[22; 32],
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &subscriptions,
                    skip_aware: true,
                },
            )
        };
        assert_eq!(
            renew(1).await.expect("opt in"),
            ReplaceLeaseOutcome::Accepted
        );
        let opted_in = skip_aware_reads(&pool, community, &author, 1).await;
        let older = sqlx::query(
            "UPDATE push_leases SET source_event_id = $3, source_created_at = 102, \
             generation = 2, updated_at = now() \
             WHERE community_id = $1 AND author = $2 AND installation_id = 'install'",
        )
        .bind(community.as_uuid())
        .bind(author.as_slice())
        .bind([24_u8; 32].as_slice())
        .execute(&pool)
        .await
        .expect("renew the way an older relay does");
        assert_eq!(older.rows_affected(), 1);
        let after_older = skip_aware_reads(&pool, community, &author, 2).await;
        assert_eq!(
            renew(3).await.expect("opt in again"),
            ReplaceLeaseOutcome::Accepted
        );
        let again = skip_aware_reads(&pool, community, &author, 3).await;
        assert_eq!(
            [opted_in, after_older, again],
            [
                (vec![(1, true)], true, true),
                (vec![(2, false)], false, false),
                (vec![(3, true)], true, true),
            ],
            "opted in, after an older relay's renewal, opted in again"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn send_revalidation_suppresses_rotated_claim_and_retry_preserves_id() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let author = [12; 32];
        activate(&pool, community, &author, "install", &[13; 32], 1).await;
        let id = enqueue_one(&pool, community, &author, &[14; 32], 1).await;
        let claim = claim_due_wakes(
            &pool,
            community,
            1,
            Utc::now() + chrono::Duration::minutes(1),
        )
        .await
        .expect("claim")
        .pop()
        .expect("claimed job");
        assert_eq!(claim.id, id);
        assert_eq!(claim.attempt, 1);

        activate(&pool, community, &author, "install", &[15; 32], 2).await;
        assert_eq!(
            revalidate_wake_for_send(&pool, community, id, claim.claim_id)
                .await
                .expect("revalidate after rotate"),
            RevalidateWakeOutcome::Suppressed
        );

        let event = [16; 32];
        let retry_id = enqueue_one(&pool, community, &author, &event, 2).await;
        let first = claim_due_wakes(
            &pool,
            community,
            1,
            Utc::now() + chrono::Duration::minutes(1),
        )
        .await
        .expect("first claim")
        .into_iter()
        .find(|wake| wake.id == retry_id)
        .expect("retry job claimed");
        let database_now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&pool)
            .await
            .expect("read database clock");
        // A transport result must belong to this exact dispatch.
        sqlx::query("UPDATE push_wake_outbox SET dispatch_claim=claim_id, attempts=attempts+1,
            unconfirmed_dispatches=unconfirmed_dispatches+1 WHERE community_id=$1 AND id=$2 AND claim_id=$3")
            .bind(community.as_uuid()).bind(retry_id).bind(first.claim_id).execute(&pool).await.unwrap();
        assert!(retry_wake(
            &pool,
            community,
            retry_id,
            first.claim_id,
            database_now - chrono::Duration::seconds(1),
            WakeRetry::Transport,
        )
        .await
        .expect("schedule retry"));
        let second = claim_due_wakes(
            &pool,
            community,
            10,
            Utc::now() + chrono::Duration::minutes(1),
        )
        .await
        .expect("second claim")
        .into_iter()
        .find(|wake| wake.id == retry_id)
        .expect("retry reclaimed");
        assert_eq!(second.id, first.id, "durable request id must be stable");
        assert_eq!(second.attempt, 2);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn endpoint_invalidation_is_scoped_to_community_and_generation() {
        let pool = setup_pool().await;
        let a = make_community(&pool).await;
        let b = make_community(&pool).await;
        let author = [17; 32];
        let endpoint = [18; 32];
        activate(&pool, a, &author, "install", &endpoint, 1).await;
        activate(&pool, b, &author, "install", &endpoint, 1).await;

        assert!(disable_endpoint_generation(&pool, a, &author, "install", 1)
            .await
            .expect("disable A generation 1"));
        assert!(
            !disable_endpoint_generation(&pool, a, &author, "install", 1)
                .await
                .expect("duplicate disable is a no-op")
        );
        assert!(matches!(
            enqueue_wake(
                &pool,
                a,
                &author,
                "install",
                NewWake {
                    lease_generation: 1,
                    event_id: &[19; 32],
                    class: "default",
                    expires_at: i64::MAX / 2,
                },
            )
            .await
            .expect("enqueue disabled A"),
            EnqueueWakeOutcome::InactiveLease
        ));
        assert!(matches!(
            enqueue_wake(
                &pool,
                b,
                &author,
                "install",
                NewWake {
                    lease_generation: 1,
                    event_id: &[19; 32],
                    class: "default",
                    expires_at: i64::MAX / 2,
                },
            )
            .await
            .expect("enqueue healthy B"),
            EnqueueWakeOutcome::Enqueued(_)
        ));

        activate(&pool, a, &author, "install", &[20; 32], 2).await;
        assert!(
            !disable_endpoint_generation(&pool, a, &author, "install", 1)
                .await
                .expect("stale response")
        );
        assert!(matches!(
            enqueue_wake(
                &pool,
                a,
                &author,
                "install",
                NewWake {
                    lease_generation: 2,
                    event_id: &[21; 32],
                    class: "default",
                    expires_at: i64::MAX / 2,
                },
            )
            .await
            .expect("new generation stays enabled"),
            EnqueueWakeOutcome::Enqueued(_)
        ));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn matcher_application_is_allowlisted_and_deleted_events_are_discarded() {
        let pool = setup_pool().await;
        // Global claim assertions below require a queue free of other tests'
        // leftovers.
        sqlx::query("DELETE FROM push_match_queue")
            .execute(&pool)
            .await
            .expect("drain matcher queue");
        let community = make_community(&pool).await;
        // The T1b gate only enqueues match jobs for communities with an
        // eligible lease; give this one an active lease first.
        activate(&pool, community, &[77; 32], "install", &[78; 32], 1).await;
        let keys = nostr::Keys::generate();
        let push_event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "push")
            .sign_with_keys(&keys)
            .expect("sign push event");
        let read_state = nostr::EventBuilder::new(nostr::Kind::Custom(30_078), "read")
            .sign_with_keys(&keys)
            .expect("sign read state");
        insert_push_event(community, &push_event, None)
            .await
            .expect("insert push event");
        insert_push_event(community, &read_state, None)
            .await
            .expect("insert non-push event");

        let queued: Vec<i32> = sqlx::query_scalar(
            "SELECT e.kind FROM push_match_queue q JOIN events e \
             ON e.community_id=q.community_id AND e.id=q.event_id \
             WHERE q.community_id=$1",
        )
        .bind(community.as_uuid())
        .fetch_all(&pool)
        .await
        .expect("read matcher queue");
        assert_eq!(queued, vec![9]);

        sqlx::query("UPDATE events SET deleted_at=now() WHERE community_id=$1 AND id=$2")
            .bind(community.as_uuid())
            .bind(push_event.id.as_bytes().as_slice())
            .execute(&pool)
            .await
            .expect("soft delete before matching");
        assert!(
            claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
                .await
                .expect("claim deleted event")
                .is_none()
        );
        let remaining: i64 =
            sqlx::query_scalar("SELECT count(*) FROM push_match_queue WHERE community_id=$1")
                .bind(community.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count discarded job");
        assert_eq!(remaining, 0, "deleted content must never produce a wake");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn matcher_load_error_preserves_claimed_job_for_recovery() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        // Eligible lease required for the T1b-gated application producer to enqueue.
        activate(&pool, community, &[79; 32], "install", &[80; 32], 1).await;
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "retry me")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign event");
        insert_push_event(community, &event, None)
            .await
            .expect("insert event");

        let error = claim_due_match_batch_with_loader(
            &pool,
            16,
            Utc::now() - chrono::Duration::seconds(1),
            |_pool, _community, _event_ids| async {
                Err(crate::DbError::InvalidData("injected load failure".into()))
            },
        )
        .await
        .expect_err("load error must propagate");
        assert!(error.to_string().contains("injected load failure"));
        let row: (String, i32) = sqlx::query_as(
            "SELECT state, attempts FROM push_match_queue WHERE community_id=$1 AND event_id=$2",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .expect("load failure must preserve matcher row");
        assert_eq!(row, ("matching".to_string(), 1));
        assert!(
            claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
                .await
                .expect("expired claim remains recoverable")
                .is_some()
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn final_load_failure_protects_against_sweep_but_allows_content_purge() {
        use crate::user_deletion::{content_batches::ContentBatchOptions, ExecutionMode};
        use nostr::ToBech32;
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        activate(&pool, community, &[79; 32], "install", &[80; 32], 1).await;
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "last attempt")
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        insert_push_event(community, &event, None).await.unwrap();
        sqlx::query("UPDATE push_match_queue SET attempts=$2 WHERE community_id=$1")
            .bind(community.as_uuid())
            .bind(MAX_MATCH_ATTEMPTS - 1)
            .execute(&pool)
            .await
            .unwrap();
        let error = claim_due_match_batch_with_loader(
            &pool,
            1,
            Utc::now() - chrono::Duration::seconds(1),
            |_, _, _| async { Err(crate::DbError::InvalidData("injected load failure".into())) },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("injected load failure"));
        assert_eq!(reap_exhausted_matches(&pool).await.unwrap(), 0);
        let claim: Uuid = sqlx::query_scalar(
            "SELECT claim_id FROM push_match_queue WHERE community_id=$1 AND attempts=$2
             AND content_hold_until < now() AND lease_until > now()",
        )
        .bind(community.as_uuid())
        .bind(MAX_MATCH_ATTEMPTS)
        .fetch_one(&pool)
        .await
        .unwrap();
        let options = ContentBatchOptions {
            community: *community.as_uuid(),
            pubkey: event.pubkey.to_bech32().unwrap(),
            relay_pubkey: Some(nostr::Keys::generate().public_key().to_hex()),
            batch_size: 100,
            max_items: 1000,
        };
        crate::Db::from_pool(pool.clone())
            .user_deletion_store()
            .run_message_batches(&options, ExecutionMode::Delete, None, &mut Vec::new())
            .await
            .unwrap();
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_match_queue WHERE community_id=$1 AND claim_id=$2",
        )
        .bind(community.as_uuid())
        .bind(claim)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
        let request = WakeRequest {
            author: vec![79; 32],
            installation_id: "install".into(),
            lease_generation: 1,
            event_id: event.id.as_bytes().to_vec(),
            class: "default".into(),
            expires_at: Utc::now().timestamp() + 3600,
        };
        assert!(
            enqueue_group(&pool, community, &[request], Some((claim, &[])))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn matcher_claim_and_load_support_size_one_pool() {
        let setup = setup_pool().await;
        sqlx::query("DELETE FROM push_match_queue")
            .execute(&setup)
            .await
            .expect("drain matcher queue");
        let community = make_community(&setup).await;
        activate(&setup, community, &[83; 32], "install", &[84; 32], 1).await;
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "size one")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign event");
        insert_push_event(community, &event, None)
            .await
            .expect("insert event");
        setup.close().await;

        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_millis(250))
            .connect(&crate::test_support::database_url())
            .await
            .expect("connect size-one matcher pool");
        let batch = tokio::time::timeout(
            Duration::from_secs(2),
            claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1)),
        )
        .await
        .expect("matcher must not self-starve on a size-one pool")
        .expect("claim and source load must succeed")
        .expect("seeded matcher job must be claimed");
        assert_eq!(batch.community, community);
        assert_eq!(batch.jobs.len(), 1);
        assert_eq!(batch.jobs[0].event.event.id, event.id);

        let ids = vec![event.id.as_bytes().to_vec()];
        assert_eq!(
            complete_match_batch(&pool, community, batch.claim_id, &ids)
                .await
                .expect("complete size-one matcher batch"),
            1
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn matcher_claim_is_exclusive_across_workers() {
        let pool = setup_pool().await;
        // Drain leftovers from other tests sharing this database: a racing
        // worker claiming an unrelated community's stale batch would count as
        // a second success.
        sqlx::query("DELETE FROM push_match_queue")
            .execute(&pool)
            .await
            .expect("drain matcher queue");
        let community = make_community(&pool).await;
        // Eligible lease required for the T1b-gated application producer to enqueue.
        activate(&pool, community, &[81; 32], "install", &[82; 32], 1).await;
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "one job")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign event");
        insert_push_event(community, &event, None)
            .await
            .expect("insert event");
        let barrier = Arc::new(Barrier::new(8));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
                    .await
                    .expect("claim matcher job")
            }));
        }
        let mut claimed = 0;
        for task in tasks {
            claimed += usize::from(task.await.expect("join").is_some());
        }
        assert_eq!(claimed, 1);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn delivered_wake_is_retained_while_rematch_is_queued() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let author = [22; 32];
        let event_id = [23; 32];
        activate(&pool, community, &author, "install", &[24; 32], 1).await;
        let wake_id = enqueue_one(&pool, community, &author, &event_id, 1).await;
        sqlx::query("INSERT INTO push_match_queue (community_id, event_id) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(event_id)
            .execute(&pool)
            .await
            .expect("queue a rematch independently of the delivered wake");
        sqlx::query(
            "UPDATE push_wake_outbox SET state='delivered', created_at=now()-interval '2 days' \
             WHERE community_id=$1 AND id=$2",
        )
        .bind(community.as_uuid())
        .bind(wake_id)
        .execute(&pool)
        .await
        .expect("mark old wake delivered");

        let cutoff = Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            prune_wake_outbox(&pool, community, cutoff).await.unwrap(),
            0
        );
        sqlx::query("DELETE FROM push_match_queue WHERE community_id=$1 AND event_id=$2")
            .bind(community.as_uuid())
            .bind(event_id)
            .execute(&pool)
            .await
            .expect("complete rematch");
        assert_eq!(
            prune_wake_outbox(&pool, community, cutoff).await.unwrap(),
            1
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn exhausted_match_job_is_reaped_and_cannot_pin_retention() {
        let pool = setup_pool().await;
        // Global claim assertions below require a queue free of other tests'
        // leftovers.
        sqlx::query("DELETE FROM push_match_queue")
            .execute(&pool)
            .await
            .expect("drain matcher queue");
        let community = make_community(&pool).await;
        let author = [25; 32];
        activate(&pool, community, &author, "install", &[26; 32], 1).await;
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "poison")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign event");
        insert_push_event(community, &event, None)
            .await
            .expect("insert event");
        let wake_id = match enqueue_wake(
            &pool,
            community,
            &author,
            "install",
            NewWake {
                lease_generation: 1,
                event_id: event.id.as_bytes(),
                class: "default",
                expires_at: i64::MAX / 2,
            },
        )
        .await
        .expect("enqueue wake")
        {
            EnqueueWakeOutcome::Enqueued(id) => id,
            other => panic!("expected fresh wake, got {other:?}"),
        };
        sqlx::query(
            "UPDATE push_wake_outbox SET state='delivered', created_at=now()-interval '2 days' \
             WHERE community_id=$1 AND id=$2",
        )
        .bind(community.as_uuid())
        .bind(wake_id)
        .execute(&pool)
        .await
        .expect("mark old wake delivered");
        let cutoff = Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            prune_wake_outbox(&pool, community, cutoff).await.unwrap(),
            0
        );
        sqlx::query(
            "UPDATE push_match_queue SET attempts=$3, state='matching', lease_until=now()-interval '1 second' \
             WHERE community_id=$1 AND event_id=$2",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(MAX_MATCH_ATTEMPTS)
        .execute(&pool)
        .await
        .expect("exhaust matcher job");
        // The reap lives off the claim path now (periodic sweep): a claim must
        // skip the exhausted row, and the sweep must delete it.
        assert!(
            claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
                .await
                .expect("claim skips exhausted matcher")
                .is_none()
        );
        assert_eq!(
            reap_exhausted_matches(&pool)
                .await
                .expect("reap exhausted matcher"),
            1
        );
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_match_queue WHERE community_id=$1 AND event_id=$2",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
        assert_eq!(
            prune_wake_outbox(&pool, community, cutoff).await.unwrap(),
            1,
            "reaped poison job must release delivered-wake retention"
        );
    }

    async fn seed_matcher_fixture(
        pool: &PgPool,
        community: CommunityId,
        marker: u8,
        attempts: i32,
        age_seconds: i64,
    ) {
        let event_id = vec![marker; 32];
        sqlx::query(
            "INSERT INTO events \
             (community_id, id, pubkey, created_at, kind, tags, content, sig) \
             VALUES ($1, $2, $3, to_timestamp(1), 9, '[]', '', $4)",
        )
        .bind(community.as_uuid())
        .bind(&event_id)
        .bind(vec![marker.saturating_add(20); 32])
        .bind(vec![marker.saturating_add(30); 64])
        .execute(pool)
        .await
        .expect("seed source event");
        sqlx::query(
            "INSERT INTO push_match_queue \
             (community_id, event_id, attempts, next_attempt_at) \
             VALUES ($1, $2, $3, now() - make_interval(secs => $4))",
        )
        .bind(community.as_uuid())
        .bind(event_id)
        .bind(attempts)
        .bind(age_seconds)
        .execute(pool)
        .await
        .expect("seed matcher row");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn final_match_cannot_hold_cleanup_for_an_arbitrary_future_timestamp() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        seed_matcher_fixture(&pool, community, 7, MAX_MATCH_ATTEMPTS - 1, 1).await;
        sqlx::query("UPDATE events SET created_at=now()+interval '1 year' WHERE community_id=$1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        let before: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&pool)
            .await
            .unwrap();
        let batch = claim_due_match_batch(&pool, 1, before + chrono::Duration::seconds(30))
            .await
            .unwrap()
            .unwrap();
        let bounded: bool = sqlx::query_scalar(
            "SELECT lease_until BETWEEN $3::timestamptz + interval '75 minutes'
               AND now() + interval '75 minutes'
             FROM push_match_queue WHERE community_id=$1 AND claim_id=$2",
        )
        .bind(community.as_uuid())
        .bind(batch.claim_id)
        .bind(before)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(bounded);
    }

    pub(super) async fn quiesce_test_community(pool: &PgPool, community: CommunityId) {
        let mut lifecycle = pool.begin().await.expect("begin lifecycle fixture");
        sqlx::query(
            "SELECT set_config('buzz.deletion_executor_community', $1, true), \
                    set_config('buzz.deletion_fence_generation', '0', true)",
        )
        .bind(community.to_string())
        .execute(&mut *lifecycle)
        .await
        .expect("authorize target lifecycle");
        sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&mut *lifecycle)
            .await
            .expect("quiesce target");
        lifecycle.commit().await.expect("commit target lifecycle");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn matcher_claim_skips_quiescing_tenant_while_active_bystanders_progress() {
        let pool = setup_pool().await;
        let active_a = make_community(&pool).await;
        let target = make_community(&pool).await;
        let active_x = make_community(&pool).await;
        seed_matcher_fixture(&pool, active_a, 1, 0, 30).await;
        seed_matcher_fixture(&pool, target, 2, 0, 40).await;
        seed_matcher_fixture(&pool, active_x, 3, 0, 20).await;
        quiesce_test_community(&pool, target).await;

        let batch = claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
            .await
            .expect("claim active bystander")
            .expect("active A is claimable despite older target row");
        assert_eq!(batch.community, active_a);
        let target_state: String =
            sqlx::query_scalar("SELECT state FROM push_match_queue WHERE community_id = $1")
                .bind(target.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("target row remains attributed");
        assert_eq!(target_state, "pending");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn exhausted_match_reaper_skips_quiescing_tenant_and_reaps_active_bystanders() {
        let pool = setup_pool().await;
        let active_a = make_community(&pool).await;
        let target = make_community(&pool).await;
        let active_x = make_community(&pool).await;
        seed_matcher_fixture(&pool, active_a, 4, MAX_MATCH_ATTEMPTS, 30).await;
        seed_matcher_fixture(&pool, target, 5, MAX_MATCH_ATTEMPTS, 40).await;
        seed_matcher_fixture(&pool, active_x, 6, MAX_MATCH_ATTEMPTS, 20).await;
        quiesce_test_community(&pool, target).await;

        assert_eq!(
            reap_exhausted_matches(&pool)
                .await
                .expect("reap active bystanders"),
            2
        );
        let target_remaining: i64 =
            sqlx::query_scalar("SELECT count(*) FROM push_match_queue WHERE community_id = $1")
                .bind(target.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("target exhausted row remains attributed");
        assert_eq!(target_remaining, 1);
        for active in [active_a, active_x] {
            let active_remaining: i64 =
                sqlx::query_scalar("SELECT count(*) FROM push_match_queue WHERE community_id = $1")
                    .bind(active.as_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("active bystander is drained");
            assert_eq!(active_remaining, 0);
        }
    }

    /// T2b batch contract: one claim returns jobs from exactly ONE community
    /// (so downstream lease/membership loads are single statements), the
    /// set-wise complete and retry honor the claim fence, and a retried job
    /// becomes claimable again.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn batch_claim_is_single_community_and_setwise_ops_honor_the_fence() {
        let pool = setup_pool().await;
        // The batch claim targets the globally oldest due job, so leftover
        // queue rows from other tests sharing this database would hijack the
        // target community. Start from a drained queue.
        sqlx::query("DELETE FROM push_match_queue")
            .execute(&pool)
            .await
            .expect("drain matcher queue");
        let community_a = make_community(&pool).await;
        let community_b = make_community(&pool).await;
        activate(&pool, community_a, &[83; 32], "install", &[84; 32], 1).await;
        activate(&pool, community_b, &[85; 32], "install", &[86; 32], 1).await;
        let mut a_ids = Vec::new();
        for i in 0..3 {
            let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), format!("a{i}"))
                .sign_with_keys(&nostr::Keys::generate())
                .expect("sign event");
            insert_push_event(community_a, &event, None)
                .await
                .expect("insert community-a event");
            a_ids.push(event.id.as_bytes().to_vec());
        }
        let b_event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "b0")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign event");
        insert_push_event(community_b, &b_event, None)
            .await
            .expect("insert community-b event");

        let batch = claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
            .await
            .expect("claim first batch")
            .expect("batch present");
        assert_eq!(
            batch.jobs.len(),
            3,
            "batch must take ALL due jobs from one community"
        );
        assert_eq!(batch.community, community_a, "oldest community first");
        assert!(batch.jobs.iter().all(|job| job.attempt == 1));

        let claimed_ids: Vec<Vec<u8>> = batch
            .jobs
            .iter()
            .map(|job| job.event.event.id.as_bytes().to_vec())
            .collect();
        // A stale fence must not complete or retry anything.
        assert_eq!(
            complete_match_batch(&pool, batch.community, Uuid::new_v4(), &claimed_ids)
                .await
                .expect("stale complete"),
            0
        );
        assert_eq!(
            retry_match_batch(
                &pool,
                batch.community,
                Uuid::new_v4(),
                &claimed_ids,
                Utc::now()
            )
            .await
            .expect("stale retry"),
            0
        );
        // Complete two under the real fence, retry the third immediately.
        assert_eq!(
            complete_match_batch(&pool, batch.community, batch.claim_id, &claimed_ids[..2])
                .await
                .expect("complete two"),
            2
        );
        assert_eq!(
            retry_match_batch(
                &pool,
                batch.community,
                batch.claim_id,
                &claimed_ids[2..],
                Utc::now()
            )
            .await
            .expect("retry one"),
            1
        );

        // The retried job is claimable again, but its retry time is later
        // than community B's untouched row, so B's batch comes first.
        let second = claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
            .await
            .expect("claim community-b batch")
            .expect("community-b batch present");
        assert_eq!(second.community, community_b);
        assert_eq!(second.jobs.len(), 1);
        assert_eq!(
            complete_match_batch(
                &pool,
                second.community,
                second.claim_id,
                &[second.jobs[0].event.event.id.as_bytes().to_vec()]
            )
            .await
            .expect("complete community-b job"),
            1
        );

        // Then the retried community-a job, on its second attempt.
        let third = claim_due_match_batch(&pool, 16, Utc::now() + chrono::Duration::minutes(1))
            .await
            .expect("claim retried job")
            .expect("retried job present");
        assert_eq!(third.community, community_a);
        assert_eq!(third.jobs.len(), 1);
        assert_eq!(third.jobs[0].attempt, 2);
        assert_eq!(
            complete_match_batch(
                &pool,
                third.community,
                third.claim_id,
                &[third.jobs[0].event.event.id.as_bytes().to_vec()]
            )
            .await
            .expect("complete retried job"),
            1
        );
    }

    // Lease activation must wait for an enqueue transaction holding the shared gate lock.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn gate_orders_lease_activation_after_in_flight_enqueue() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;

        let raced = nostr::EventBuilder::new(nostr::Kind::Custom(9), "raced enqueue")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign raced event");
        crate::event::insert_event(&pool, community, &raced, None)
            .await
            .expect("store event before post-commit enqueue");
        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let enqueue = {
            let pool = pool.clone();
            tokio::spawn(async move {
                crate::runtime::push_enqueue::enqueue_with_gate_barrier(
                    &pool,
                    community,
                    raced.id.as_bytes().to_vec(),
                    DateTime::from_timestamp(raced.created_at.as_secs() as i64, 0)
                        .expect("signed timestamp"),
                    (held_tx, release_rx),
                )
                .await
                .expect("real enqueue transaction succeeds");
            })
        };
        let enqueue_pid = tokio::time::timeout(Duration::from_secs(5), held_rx)
            .await
            .expect("enqueue reaches its gate")
            .expect("enqueue backend pid");

        // A concurrent activation must block on the exclusive gate lock until
        // the enqueue transaction resolves.
        let activation = {
            let pool = pool.clone();
            tokio::spawn(async move {
                replace_active_lease(
                    &pool,
                    community,
                    &[91; 32],
                    "install",
                    version(1, 10, 1),
                    ActiveLease {
                        endpoint_hash: &[92; 32],
                        endpoint_grant: "opaque-grant",
                        max_class: "default",
                        subscriptions: &serde_json::json!([]),
                        skip_aware: false,
                    },
                )
                .await
                .expect("activate racing lease")
            })
        };

        // Wait until the activation is provably parked on the advisory lock
        // (not merely unscheduled), then confirm it has not completed.
        let mut parked = false;
        for _ in 0..100 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND NOT granted \
                 AND $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(enqueue_pid)
            .fetch_one(&pool)
            .await
            .expect("inspect advisory waiters");
            if waiting > 0 {
                parked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(parked, "activation must block on the exclusive gate lock");
        assert!(!activation.is_finished());

        // Committing the enqueue releases the shared lock so activation can proceed.
        release_tx
            .send(())
            .expect("release real enqueue transaction");
        tokio::time::timeout(Duration::from_secs(5), enqueue)
            .await
            .expect("enqueue commits")
            .expect("join enqueue");
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(10), activation)
                .await
                .expect("activation completes once the gate is free")
                .expect("join activation"),
            ReplaceLeaseOutcome::Accepted
        );
        // The active lease makes subsequent messages eligible for enqueueing.
        let direct = nostr::EventBuilder::new(nostr::Kind::Custom(9), "direct enqueue")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign direct event");
        insert_push_event(community, &direct, None)
            .await
            .expect("insert post-activation event");
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_match_queue WHERE community_id=$1 AND event_id=$2",
        )
        .bind(community.as_uuid())
        .bind(direct.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .expect("count post-activation message jobs");
        assert_eq!(queued, 1);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn dispatch_sees_revocation_committed_while_waiting_for_the_wake() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let author = [21; 32];
        activate(&pool, community, &author, "install", &[23; 32], 1).await;
        let id = enqueue_one(&pool, community, &author, &[22; 32], 1).await;
        let wake = claim_due_wakes(
            &pool,
            community,
            1,
            Utc::now() + chrono::Duration::minutes(5),
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
        let admission = crate::operator_listener::DeliveryAdmission {
            require_membership: false,
            allow_owner_membership: false,
            require_allowlist: false,
        };
        let mut control = pool.begin().await.unwrap();
        assert_eq!(
            begin_push_dispatch(&mut control, &wake, admission)
                .await
                .unwrap(),
            Some(false)
        );
        control.rollback().await.unwrap();

        let mut holder = pool.begin().await.unwrap();
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid() FROM push_wake_outbox WHERE community_id=$1 AND id=$2 FOR UPDATE")
            .bind(community.as_uuid()).bind(id).fetch_one(&mut *holder).await.unwrap();
        let mut worker = pool.begin().await.unwrap();
        // Keep the lock wait observable until the test releases it. No serving
        // deadline runs in this test transaction.
        sqlx::query("SET LOCAL lock_timeout = 0")
            .execute(&mut *worker)
            .await
            .unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *worker)
            .await
            .unwrap();
        let revoke = async {
            while !sqlx::query_scalar::<_, bool>("SELECT $1=ANY(pg_blocking_pids($2))")
                .bind(blocker)
                .bind(pid)
                .fetch_one(&pool)
                .await
                .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                revoke_lease(&pool, community, &author, "install", version(2, 20, 2))
                    .await
                    .unwrap(),
                ReplaceLeaseOutcome::Accepted
            );
            holder.rollback().await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(begin_push_dispatch(&mut worker, &wake, admission), revoke)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), None);
        worker.rollback().await.unwrap();
    }

    /// Claim and send-time revalidation read the wake's event channel; a
    /// stored home id is no channel.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn wake_reads_home_event_as_no_channel() {
        let pool = setup_pool().await;
        let community = make_community(&pool).await;
        let author = [21; 32];
        let event = [22; 32];
        activate(&pool, community, &author, "install", &[23; 32], 1).await;
        let id = enqueue_one(&pool, community, &author, &event, 1).await;
        sqlx::query("UPDATE events SET channel_id = $3 WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(event.as_slice())
            .bind(crate::HOME_CHANNEL_ID)
            .execute(&pool)
            .await
            .expect("store the home id");

        let claim = claim_due_wakes(
            &pool,
            community,
            1,
            Utc::now() + chrono::Duration::minutes(1),
        )
        .await
        .expect("claim")
        .pop()
        .expect("claimed job");
        assert_eq!(claim.id, id);
        assert_eq!(claim.channel_id, None);
        match revalidate_wake_for_send(&pool, community, id, claim.claim_id)
            .await
            .expect("revalidate")
        {
            RevalidateWakeOutcome::Deliver(wake) => assert_eq!(wake.channel_id, None),
            other => panic!("expected delivery, got {other:?}"),
        }
    }
}
