//! Replaceable-event persistence and coordinate locking.

use buzz_core::{CommunityId, StoredEvent};
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::observability::{self, LockType, TransactionOperation};
use crate::CommunityTx;
use crate::{Db, DbError, Result, Scope};

/// Result category for a parameterized-replaceable event write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParameterizedReplaceStatus {
    /// The incoming event was inserted as the coordinate's live head.
    Inserted,
    /// The exact event was already accepted.
    Duplicate,
    /// A newer event, or lower-ID same-second event, already dominates it.
    Superseded,
    /// A requested current revision has no live coordinate head.
    RevisionMissing,
    /// The live coordinate head differs from the requested revision.
    RevisionMismatch,
    /// An exact replay was required, but the event is not the live head.
    ReplayOnlyMiss,
}

/// Structural precondition for a parameterized-replaceable write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParameterizedReplacePrecondition<'a> {
    /// Apply normal NIP-33 ordering without a revision precondition.
    Unconditional,
    /// Require the live head to match this validated event ID.
    ExpectedRevision(&'a [u8]),
    /// Accept only an exact live-head replay and perform no mutation otherwise.
    ExactReplayOnly,
}

/// Result of a transaction-bound parameterized-replaceable event write.
#[derive(Clone, Debug)]
pub struct ParameterizedReplaceResult {
    /// Stored representation of the submitted event.
    pub event: StoredEvent,
    /// Whether and why the coordinate accepted the event.
    pub status: ParameterizedReplaceStatus,
}

impl ParameterizedReplaceResult {
    fn new(
        event: &nostr::Event,
        received_at: DateTime<Utc>,
        channel_id: Option<Uuid>,
        status: ParameterizedReplaceStatus,
    ) -> Self {
        Self {
            event: StoredEvent::with_received_at(
                event.clone(),
                received_at,
                channel_id,
                status == ParameterizedReplaceStatus::Inserted,
            ),
            status,
        }
    }
}

/// Derive the transaction-scoped advisory-lock key for an event coordinate.
///
/// Hash collisions only add serialization; the SQL predicates still determine
/// which rows are read or changed.
pub(crate) fn event_replacement_lock_key(
    community_id: CommunityId,
    kind: i32,
    pubkey: &[u8],
    coordinate: Option<&[u8]>,
) -> i64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    let kind_bytes = kind.to_le_bytes();
    for bytes in [
        community_id.as_uuid().as_bytes().as_slice(),
        kind_bytes.as_slice(),
        pubkey,
    ] {
        for byte in bytes {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    if let Some(coordinate) = coordinate {
        for byte in coordinate {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash as i64
}

/// Replace a parameterized event in a caller-owned transaction.
///
/// This function acquires a transaction-scoped advisory lock but never commits
/// or rolls back the outer transaction. The typed precondition can require the
/// current live head to have an exact event ID or restrict the operation to an
/// idempotent replay.
async fn replace_parameterized_event_in_transaction_impl(
    tx: &mut CommunityTx,
    event: &nostr::Event,
    d_tag: &str,
    channel_id: Option<Uuid>,
    precondition: ParameterizedReplacePrecondition<'_>,
) -> Result<ParameterizedReplaceResult> {
    let community_id = tx.community();
    let kind_i32 = buzz_core::kind::event_kind_i32(event);
    let pubkey_bytes = event.pubkey.to_bytes();
    let created_at_secs = event.created_at.as_secs() as i64;
    let created_at = DateTime::from_timestamp(created_at_secs, 0)
        .ok_or(DbError::InvalidTimestamp(created_at_secs))?;
    let received_at = Utc::now();

    let lock_key = event_replacement_lock_key(
        community_id,
        kind_i32,
        pubkey_bytes.as_slice(),
        Some(d_tag.as_bytes()),
    );
    observability::observe_event_lock(
        LockType::Replacement,
        kind_i32,
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(tx.conn()),
    )
    .await?;

    let tags_json = serde_json::to_value(&event.tags)?;
    let is_nip_rs = crate::event::is_nip_rs_event(tx.conn(), kind_i32, d_tag, &tags_json).await?;

    let existing: Option<(DateTime<Utc>, Vec<u8>)> = sqlx::query_as(
        "SELECT created_at, id FROM events \
         WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4 AND deleted_at IS NULL \
         ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(kind_i32)
    .bind(pubkey_bytes.as_slice())
    .bind(d_tag)
    .fetch_optional(tx.conn())
    .await?;
    let watermark: Option<(DateTime<Utc>, Vec<u8>)> = if is_nip_rs {
        sqlx::query_as(
            "SELECT created_at, event_id FROM parameterized_event_watermarks \
             WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4",
        )
        .bind(community_id.as_uuid())
        .bind(kind_i32)
        .bind(pubkey_bytes.as_slice())
        .bind(d_tag)
        .fetch_optional(tx.conn())
        .await?
    } else {
        None
    };

    let incoming_id = event.id.as_bytes().as_slice();
    if existing
        .as_ref()
        .is_some_and(|(_, existing_id)| existing_id.as_slice() == incoming_id)
        || watermark
            .as_ref()
            .is_some_and(|(_, event_id)| event_id.as_slice() == incoming_id)
    {
        return Ok(ParameterizedReplaceResult::new(
            event,
            received_at,
            channel_id,
            ParameterizedReplaceStatus::Duplicate,
        ));
    }

    if precondition == ParameterizedReplacePrecondition::ExactReplayOnly {
        return Ok(ParameterizedReplaceResult::new(
            event,
            received_at,
            channel_id,
            ParameterizedReplaceStatus::ReplayOnlyMiss,
        ));
    }

    if let ParameterizedReplacePrecondition::ExpectedRevision(expected_revision) = precondition {
        let status = match existing.as_ref() {
            None => Some(ParameterizedReplaceStatus::RevisionMissing),
            Some((_, existing_id)) if existing_id.as_slice() != expected_revision => {
                Some(ParameterizedReplaceStatus::RevisionMismatch)
            }
            Some(_) => None,
        };
        if let Some(status) = status {
            return Ok(ParameterizedReplaceResult::new(
                event,
                received_at,
                channel_id,
                status,
            ));
        }
    }

    let dominated = existing
        .iter()
        .chain(watermark.iter())
        .any(|(accepted_ts, accepted_id)| {
            created_at < *accepted_ts
                || (created_at == *accepted_ts && incoming_id >= accepted_id.as_slice())
        });
    if dominated {
        return Ok(ParameterizedReplaceResult::new(
            event,
            received_at,
            channel_id,
            ParameterizedReplaceStatus::Superseded,
        ));
    }

    // Everything from the supersede through the mention index runs under one
    // savepoint on the admitted transaction. A duplicate insert or any failure
    // (including mention indexing) rolls the whole replacement back and leaves
    // the caller's transaction usable with the previous live head restored.
    sqlx::query("SAVEPOINT parameterized_replace")
        .execute(tx.conn())
        .await?;
    let written: Result<bool> = async {
        let tags_json = serde_json::to_value(&event.tags)?;
        crate::channel_members::guard_channel_roster_event(tx, kind_i32, channel_id, &tags_json)
            .await?;
        if existing.is_some() {
            // Every live version is at or before the incoming event (dominance
            // was checked above). Each is removed by its own stored shape, so
            // a retention-free head superseded by a nonconforming event is
            // still purged, and a nonconforming head keeps legacy retention.
            // Superseded versions leave with their mention rows.
            crate::event::remove_coordinate_versions_in_tx(
                tx,
                kind_i32,
                pubkey_bytes.as_slice(),
                d_tag,
                created_at,
                crate::event::CoordinateRemoval::Supersede,
            )
            .await?;
        }

        let sig_bytes = event.sig.serialize();
        let insert_result = sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag, not_before) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             ON CONFLICT DO NOTHING",
        )
        .bind(community_id.as_uuid())
        .bind(incoming_id)
        .bind(pubkey_bytes.as_slice())
        .bind(created_at)
        .bind(kind_i32)
        .bind(&tags_json)
        .bind(&event.content)
        .bind(sig_bytes.as_slice())
        .bind(received_at)
        .bind(channel_id)
        .bind(d_tag)
        .bind(crate::event::extract_not_before(event))
        .execute(tx.conn())
        .await?;

        if insert_result.rows_affected() == 0 {
            return Ok(false);
        }
        // After the replay exit: a stored id (even soft-deleted) is a
        // duplicate, not a floor rejection. Failure rolls back to the
        // savepoint, restoring the previous live head.
        crate::replica_fence::guard_event_created_at_floor(tx, created_at, channel_id).await?;

        if is_nip_rs {
            sqlx::query(
                "INSERT INTO parameterized_event_watermarks \
                     (community_id, kind, pubkey, d_tag, created_at, event_id) \
                 VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (community_id, kind, pubkey, d_tag) DO UPDATE SET \
                     created_at = EXCLUDED.created_at, event_id = EXCLUDED.event_id",
            )
            .bind(community_id.as_uuid())
            .bind(kind_i32)
            .bind(pubkey_bytes.as_slice())
            .bind(d_tag)
            .bind(created_at)
            .bind(incoming_id)
            .execute(tx.conn())
            .await?;
        }

        crate::insert_mentions_in_transaction(&mut *tx, event, channel_id).await?;
        Ok(true)
    }
    .await;

    let status = match written {
        Ok(true) => ParameterizedReplaceStatus::Inserted,
        Ok(false) => {
            sqlx::query("ROLLBACK TO SAVEPOINT parameterized_replace")
                .execute(tx.conn())
                .await?;
            ParameterizedReplaceStatus::Duplicate
        }
        Err(error) => {
            // Restore the caller's transaction; the original error is the
            // one worth reporting if the rollback itself also fails.
            if let Err(rollback_error) = sqlx::query("ROLLBACK TO SAVEPOINT parameterized_replace")
                .execute(tx.conn())
                .await
            {
                tracing::warn!(error_kind = %crate::error::sqlx_error_kind(&rollback_error), "parameterized replacement savepoint rollback failed");
            }
            return Err(error);
        }
    };
    sqlx::query("RELEASE SAVEPOINT parameterized_replace")
        .execute(tx.conn())
        .await?;
    if status == ParameterizedReplaceStatus::Inserted {
        crate::store::event_follow_up::after_admitted_insert(
            tx,
            incoming_id,
            created_at,
            kind_i32,
            channel_id,
        )
        .await?;
    }

    Ok(ParameterizedReplaceResult::new(
        event,
        received_at,
        channel_id,
        status,
    ))
}

/// Whether the relay's replacement writers delete a superseded head of
/// `kind` instead of soft-deleting it.
///
/// These are the lists the relay signs and republishes in full on every
/// change: the NIP-43 membership list (13534), the NIP-IA archived list
/// (13535), the NIP-PM pin list (30623) and NIP-29 group state
/// (39000–39002), written by the addressable path, the kind:39002 member
/// snapshot and the kind:13534 writer, which all
/// build their supersede with [`replacement_sql`] from this predicate. A
/// retired head is a full copy that no relay reader returns.
///
/// While the coordinate has a live head, a replay of a deleted id is still
/// rejected: its `created_at` does not beat the head's. With no live head (a
/// deleted channel's soft-deleted state, say), the deleted row no longer
/// makes the replay a duplicate, and kinds without a channel have no
/// created-at floor. Only the relay can submit these events: ingest requires
/// the signer to be the authenticated pubkey, kinds 13534, 13535, 30623 and
/// 39000–39003 are relay-only, and the relay's writers sign a new event on
/// every attempt.
///
/// The check is by kind, not signer, and every supersede is scoped to the
/// event's own pubkey. Channel deletion
/// (`soft_delete_discovery_events`) retires the live head and still
/// soft-deletes it.
pub(crate) const fn hard_deletes_superseded(kind: i32) -> bool {
    use buzz_core::kind::{
        KIND_CHANNEL_PINS, KIND_IA_ARCHIVED_LIST, KIND_NIP29_GROUP_ADMINS,
        KIND_NIP29_GROUP_MEMBERS, KIND_NIP29_GROUP_METADATA, KIND_NIP43_MEMBERSHIP_LIST,
    };
    kind == KIND_NIP43_MEMBERSHIP_LIST as i32
        || kind == KIND_IA_ARCHIVED_LIST as i32
        || kind == KIND_CHANNEL_PINS as i32
        || kind == KIND_NIP29_GROUP_METADATA as i32
        || kind == KIND_NIP29_GROUP_ADMINS as i32
        || kind == KIND_NIP29_GROUP_MEMBERS as i32
}

/// The `WHERE` predicate (after the keyword, which each caller spells so the
/// floor policy can see where a `SET` list ends) of one replaceable
/// coordinate's head read and supersede.
/// `in_channel` binds the channel as `$4`; `global` binds three parameters.
///
/// The channel predicate is spelled per case, never `IS NOT DISTINCT FROM $4`:
/// a btree cannot use that as an index condition, so the read would filter
/// every live row of the (kind, pubkey) across all of its channels. The relay
/// signs every channel's state events with one key, so each channel-state
/// write would scan the whole community's.
macro_rules! replacement_scope {
    (in_channel) => {
        "community_id = $1 AND kind = $2 AND pubkey = $3 \
         AND channel_id = $4 AND deleted_at IS NULL"
    };
    (global) => {
        "community_id = $1 AND kind = $2 AND pubkey = $3 \
         AND channel_id IS NULL AND deleted_at IS NULL"
    };
}

/// The newest live row of one replaceable coordinate.
macro_rules! replacement_head_sql {
    ($scope:tt) => {
        // scope-lint: manual: events WHERE community_id = $1 comes from replacement_scope!
        concat!(
            "SELECT created_at, id FROM events WHERE ",
            replacement_scope!($scope),
            " ORDER BY created_at DESC, id ASC LIMIT 1"
        )
    };
}

/// The statement that retires a coordinate's live head: `soft` sets
/// `deleted_at`, `hard` deletes the row (`hard_deletes_superseded`). Either
/// way the head's mention rows are deleted with it.
macro_rules! replacement_supersede_sql {
    (soft, $scope:tt) => {
        // scope-lint: manual: UPDATE events and event_mentions both pin community_id = $1
        superseded_with_mentions_sql!(concat!(
            "UPDATE events SET deleted_at = NOW() WHERE ",
            replacement_scope!($scope)
        ))
    };
    (hard, $scope:tt) => {
        // scope-lint: manual: DELETE events and event_mentions both pin community_id = $1
        superseded_with_mentions_sql!(concat!(
            "DELETE FROM events WHERE ",
            replacement_scope!($scope)
        ))
    };
}

/// The head read and the supersede statement of one replaceable coordinate,
/// in a channel (`$4` binds it) or global, retiring the head by delete when
/// `hard_delete` holds and by soft delete otherwise. The addressable path,
/// the kind:39002 member snapshot and the kind:13534 writer build their
/// replacement statements here, so the index-condition test covers each
/// replacement statement they run. The snapshot locks' own head reads
/// (`latest_member_event_timestamp`, `lock_group_state_snapshot`) are
/// separate SQL that the test does not check. The NIP-33 path keys on
/// `d_tag` and builds its own.
pub(crate) fn replacement_sql(in_channel: bool, hard_delete: bool) -> (&'static str, &'static str) {
    let head = if in_channel {
        replacement_head_sql!(in_channel)
    } else {
        replacement_head_sql!(global)
    };
    let supersede = match (in_channel, hard_delete) {
        (true, false) => replacement_supersede_sql!(soft, in_channel),
        (true, true) => replacement_supersede_sql!(hard, in_channel),
        (false, false) => replacement_supersede_sql!(soft, global),
        (false, true) => replacement_supersede_sql!(hard, global),
    };
    (head, supersede)
}

/// Take the replacement lock of the `(kind, pubkey, channel_id)` coordinate
/// on `tx`, serializing every writer of that coordinate until the transaction
/// ends. Key collisions only cause extra serialization; they cannot change
/// behavior. Taken once per write: it is reentrant, but each take records an
/// acquisition and a wait sample.
pub(crate) async fn take_replacement_lock(
    tx: &mut CommunityTx,
    kind: i32,
    pubkey: &[u8],
    channel_id: Option<Uuid>,
) -> Result<()> {
    let lock_key = event_replacement_lock_key(
        tx.community(),
        kind,
        pubkey,
        channel_id.as_ref().map(|id| id.as_bytes().as_slice()),
    );
    observability::observe_event_lock(
        LockType::Replacement,
        kind,
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(tx.conn()),
    )
    .await?;
    Ok(())
}

/// Replace a replaceable event on a caller-owned transaction that already
/// holds the coordinate's replacement lock ([`take_replacement_lock`]): the
/// body of [`Db::replace_addressable_event`], shared with the relay's locked
/// group-state snapshots.
///
/// Returns `(event, false)` for a stale write or a duplicate ID. The caller
/// commits only when the event was inserted and rolls back otherwise: a
/// duplicate leaves the previous event retired on the transaction.
pub(crate) async fn replace_addressable_event_under_lock(
    tx: &mut CommunityTx,
    event: &nostr::Event,
    channel_id: Option<Uuid>,
) -> Result<(StoredEvent, bool)> {
    let community_id = tx.community();
    let kind_i32 = buzz_core::kind::event_kind_i32(event);
    let pubkey_bytes = event.pubkey.to_bytes();
    let created_at_secs = event.created_at.as_secs() as i64;
    let created_at = chrono::DateTime::from_timestamp(created_at_secs, 0)
        .ok_or(DbError::InvalidTimestamp(created_at_secs))?;

    // Check for the newest existing event. ORDER BY + LIMIT 1 is defensive against
    // historical data where prior bugs may have left multiple live rows.
    let (head_sql, supersede_sql) =
        replacement_sql(channel_id.is_some(), hard_deletes_superseded(kind_i32));
    // scope-lint: manual: replacement_sql head read: events WHERE community_id = $1 (replacement_scope!)
    let mut head = sqlx::query_as(head_sql)
        .bind(community_id.as_uuid())
        .bind(kind_i32)
        .bind(pubkey_bytes.as_slice());
    if let Some(channel_id) = channel_id {
        head = head.bind(channel_id);
    }
    let existing: Option<(chrono::DateTime<chrono::Utc>, Vec<u8>)> =
        head.fetch_optional(tx.conn()).await?;

    // Stale-write protection: reject if incoming is not newer.
    // NIP-16: created_at is second-resolution. On same-second tie, lowest
    // event id (lexicographic) wins — deterministic across relays.
    let incoming_id = event.id.as_bytes().as_slice();
    if let Some((existing_ts, existing_id)) = existing {
        let dominated = created_at < existing_ts
            || (created_at == existing_ts && incoming_id >= existing_id.as_slice());
        if dominated {
            let received_at = chrono::Utc::now();
            return Ok((
                StoredEvent::with_received_at(event.clone(), received_at, channel_id, false),
                false,
            ));
        }
    }

    let tags_json = serde_json::to_value(&event.tags)?;
    crate::channel_members::guard_channel_roster_event(tx, kind_i32, channel_id, &tags_json)
        .await?;

    // Retire the old event (if any): soft-delete it, or delete a relay-owned
    // list's head (`hard_deletes_superseded`).
    // scope-lint: manual: replacement_sql supersede: events and event_mentions pin community_id = $1
    let mut supersede = sqlx::query(supersede_sql)
        .bind(community_id.as_uuid())
        .bind(kind_i32)
        .bind(pubkey_bytes.as_slice());
    if let Some(channel_id) = channel_id {
        supersede = supersede.bind(channel_id);
    }
    supersede.execute(tx.conn()).await?;

    // Insert the new event inside the same transaction.
    let sig_bytes = event.sig.serialize();
    let received_at = chrono::Utc::now();
    let d_tag = crate::event::extract_d_tag(event);

    let insert_result = sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         ON CONFLICT DO NOTHING",
    )
    .bind(community_id.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .bind(pubkey_bytes.as_slice())
    .bind(created_at)
    .bind(kind_i32)
    .bind(&tags_json)
    .bind(&event.content)
    .bind(sig_bytes.as_slice())
    .bind(received_at)
    .bind(channel_id)
    .bind(d_tag.as_deref())
    .execute(tx.conn())
    .await?;

    if insert_result.rows_affected() == 0 {
        // ON CONFLICT fired — the event ID already exists. The caller's
        // rollback restores the previous replaceable event.
        return Ok((
            StoredEvent::with_received_at(event.clone(), received_at, channel_id, false),
            false,
        ));
    }
    // After the replay exit, as in the parameterized path; the caller's
    // rollback restores the previous head on failure.
    crate::replica_fence::guard_event_created_at_floor(tx, created_at, channel_id).await?;

    crate::store::event_follow_up::after_admitted_insert(
        tx,
        event.id.as_bytes().as_slice(),
        created_at,
        kind_i32,
        channel_id,
    )
    .await?;

    // The replaceable event and its denormalized mention index are one
    // authoritative discovery write. An indexing error must roll back the
    // new event and restore the previously-live event.
    crate::insert_mentions_in_transaction(tx, event, channel_id).await?;

    Ok((
        StoredEvent::with_received_at(event.clone(), received_at, channel_id, true),
        true,
    ))
}

impl Db {
    /// Atomically replace a replaceable event: NIP-16 kinds (0, 3, 41, 10000–19999)
    /// and NIP-29 discovery state (39000–39002) written outside the relay's
    /// locked group-state snapshots, e.g. by `buzz-admin`.
    ///
    /// Keeps only the event with the highest `created_at` per (kind, pubkey, channel_id).
    /// Same-second ties are broken by lowest event `id` (NIP-16 deterministic ordering).
    /// Returns `(event, false)` for stale writes and duplicate IDs — callers should
    /// skip fan-out/dispatch when `was_inserted` is false.
    ///
    /// Scope: [`Scope::Channel`] for a channel coordinate, [`Scope::Home`] for
    /// a coordinate with no channel.
    #[datastore_span(name = "replace_addressable_event", system = "postgresql")]
    pub async fn replace_addressable_event(
        &self,
        scope: Scope,
        event: &nostr::Event,
    ) -> Result<(StoredEvent, bool)> {
        let (community, channel_id) = scope.channel_or_home_key()?;
        let mut tx = crate::begin_community_event_write_transaction_with_legacy_metrics(
            &self.pool,
            crate::WriteScope::channel_or_home(community, channel_id),
            observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        let transaction_timer = observability::TransactionTimer::start(
            observability::TransactionOperation::ReplaceAddressableEvent,
        );

        transaction_timer
            .observe(async {
                take_replacement_lock(
                    &mut tx,
                    buzz_core::kind::event_kind_i32(event),
                    &event.pubkey.to_bytes(),
                    channel_id,
                )
                .await?;
                let (stored, was_inserted) =
                    replace_addressable_event_under_lock(&mut tx, event, channel_id).await?;
                if was_inserted {
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                Ok((stored, was_inserted))
            })
            .await
    }

    /// Store a home-scoped kind 10100 and its channel-add policy in one commit.
    /// For a duplicate or stale event, confirm the requested policy is already effective.
    /// Returns the stored event, whether it was inserted, and whether it created a user.
    #[datastore_span(name = "replace_agent_profile", system = "postgresql")]
    pub async fn replace_agent_profile(
        &self,
        scope: Scope,
        event: &nostr::Event,
        policy: &str,
    ) -> Result<(StoredEvent, bool, bool)> {
        let community = scope.home_key()?;
        let kind = buzz_core::kind::event_kind_u32(event);
        if kind != buzz_core::kind::KIND_AGENT_PROFILE {
            return Err(DbError::InvalidData("expected a kind 10100 event".into()));
        }
        let pubkey = event.pubkey.to_bytes();
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Home(community))
            .await?;
        take_replacement_lock(&mut tx, kind as i32, &pubkey, None).await?;
        let (stored, inserted) = replace_addressable_event_under_lock(&mut tx, event, None).await?;
        if !inserted {
            let applied =
                crate::user::agent_channel_policy_matches(&mut tx, &pubkey, policy).await?;
            tx.rollback().await?;
            if !applied {
                return Err(DbError::InvalidData(
                    "channel add policy was superseded".into(),
                ));
            }
            return Ok((stored, false, false));
        }
        let created_user =
            crate::user::upsert_agent_channel_policy(&mut tx, &pubkey, policy).await?;
        tx.commit().await?;
        Ok((stored, true, created_user))
    }

    /// Replace a relay-built replaceable event whose `created_at` depends on
    /// the live head: `build` receives the head's `created_at` (or `None`)
    /// read behind the coordinate's replacement lock, so concurrent writers
    /// of one coordinate each see the previous writer's event and can stamp
    /// theirs strictly later. The built event must be signed by `pubkey` and
    /// have `kind`. Otherwise as [`Db::replace_addressable_event`].
    ///
    /// Scope: [`Scope::Channel`] for a channel coordinate, [`Scope::Home`] for
    /// a coordinate with no channel.
    #[datastore_span(name = "replace_addressable_event_after_head", system = "postgresql")]
    pub async fn replace_addressable_event_after_head(
        &self,
        scope: Scope,
        kind: i32,
        pubkey: &[u8],
        build: impl FnOnce(Option<u64>) -> Result<nostr::Event> + Send,
    ) -> Result<(StoredEvent, bool)> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        let mut tx = crate::begin_community_event_write_transaction_with_legacy_metrics(
            &self.pool,
            crate::WriteScope::channel_or_home(community_id, channel_id),
            observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        let transaction_timer = observability::TransactionTimer::start(
            observability::TransactionOperation::ReplaceAddressableEvent,
        );

        transaction_timer
            .observe(async {
                take_replacement_lock(&mut tx, kind, pubkey, channel_id).await?;
                let head_sql = if channel_id.is_some() {
                    replacement_head_sql!(in_channel)
                } else {
                    replacement_head_sql!(global)
                };
                // scope-lint: manual: replacement_head_sql! reads events WHERE community_id = $1
                let mut head = sqlx::query_as(head_sql)
                    .bind(community_id.as_uuid())
                    .bind(kind)
                    .bind(pubkey);
                if let Some(channel_id) = channel_id {
                    head = head.bind(channel_id);
                }
                let existing: Option<(chrono::DateTime<chrono::Utc>, Vec<u8>)> =
                    head.fetch_optional(tx.conn()).await?;
                let event = build(existing.map(|(created_at, _)| created_at.timestamp() as u64))?;
                if buzz_core::kind::event_kind_i32(&event) != kind
                    || event.pubkey.to_bytes().as_slice() != pubkey
                {
                    return Err(DbError::InvalidData(
                        "replacement does not match its locked coordinate".into(),
                    ));
                }
                let (stored, was_inserted) =
                    replace_addressable_event_under_lock(&mut tx, &event, channel_id).await?;
                if was_inserted {
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                Ok((stored, was_inserted))
            })
            .await
    }

    /// Replace a NIP-33 event inside a caller-owned transaction.
    ///
    /// The caller owns commit or rollback. Requiring [`CommunityTx`] here and
    /// in the internal state machine makes the advisory-lock contract explicit.
    ///
    /// On a duplicate or an error the replacement rolls back to its own
    /// savepoint and the caller's transaction stays usable. This future is not
    /// cancel-safe: if it is dropped before completing, drop the transaction
    /// too rather than continuing to write on it.
    ///
    /// Scope: [`Scope::Channel`] for a channel coordinate, [`Scope::Home`] for
    /// a coordinate with no channel. Its community must be the transaction's.
    /// The key spans channels, so this is a remaining cross-scope write.
    pub async fn replace_parameterized_event_in_transaction(
        &self,
        scope: Scope,
        tx: &mut CommunityTx,
        event: &nostr::Event,
        d_tag: &str,
        precondition: ParameterizedReplacePrecondition<'_>,
    ) -> Result<ParameterizedReplaceResult> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        if community_id != tx.community() {
            return Err(DbError::InvalidData(format!(
                "transaction is for another community than its scope {scope:?}"
            )));
        }
        replace_parameterized_event_in_transaction_impl(tx, event, d_tag, channel_id, precondition)
            .await
    }

    /// Atomically replace a NIP-33 parameterized replaceable event.
    ///
    /// Replacement keys on `(kind, pubkey, d_tag)` across channels. The
    /// highest timestamp wins; same-second ties use the lowest event ID.
    ///
    /// Scope: [`Scope::Channel`] for a channel event, [`Scope::Home`] for an
    /// event with no channel. The key spans channels, so this is a remaining
    /// cross-scope write.
    #[datastore_span(name = "replace_parameterized_event", system = "postgresql")]
    pub async fn replace_parameterized_event(
        &self,
        scope: Scope,
        event: &nostr::Event,
        d_tag: &str,
    ) -> Result<(StoredEvent, bool)> {
        // Reject a wrong scope kind before waiting for a connection.
        let (community, channel_id) = scope.channel_or_home_key()?;
        let mut tx = crate::begin_community_event_write_transaction_with_legacy_metrics(
            &self.pool,
            crate::WriteScope::channel_or_home(community, channel_id),
            observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        let transaction_timer =
            observability::TransactionTimer::start(TransactionOperation::ReplaceParameterizedEvent);
        transaction_timer
            .observe(async {
                let result = replace_parameterized_event_in_transaction_impl(
                    &mut tx,
                    event,
                    d_tag,
                    channel_id,
                    ParameterizedReplacePrecondition::Unconditional,
                )
                .await?;
                let was_inserted = result.status == ParameterizedReplaceStatus::Inserted;
                if was_inserted {
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                Ok((result.event, was_inserted))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::hard_deletes_superseded;

    #[test]
    fn only_relay_owned_lists_hard_delete_their_superseded_heads() {
        for kind in [13534, 13535, 39000, 39001, 39002] {
            assert!(hard_deletes_superseded(kind), "kind {kind}");
        }
        for kind in [-1, 0, 3, 10002, 13533, 13536, 30078, 38999, 39003] {
            assert!(!hard_deletes_superseded(kind), "kind {kind}");
        }
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::test_support::ScratchDb;
    use crate::Scope;
    use crate::{event, migration, replaceable};
    use sqlx::postgres::PgPoolOptions;
    use sqlx::PgPool;
    use std::time::Duration;

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1 -- local test-only credentials

    async fn setup_db() -> Db {
        let database_url =
            std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| TEST_DB_URL.into());
        let pool = PgPool::connect(&database_url)
            .await
            .expect("connect to test DB");
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() == Ok("migration") {
            migration::run_migrations(&pool)
                .await
                .expect("apply migration schema");
        }
        Db::from_pool(pool)
    }

    async fn make_community(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        let host = format!("communities-of-channels-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert community");
        id
    }

    async fn admin_url() -> String {
        std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| TEST_DB_URL.into())
    }

    /// Insert identical community + channel rows into a database so the same
    /// (community, channel) ids resolve in both writer and replica.
    async fn seed_community_channel(
        pool: &PgPool,
        community: Uuid,
        channel: Uuid,
        author: &nostr::Keys,
    ) {
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("replica-routing-{}.example", community.simple()))
            .execute(pool)
            .await
            .expect("insert community");
        crate::channel::create_channel_with_id(
            pool,
            CommunityId::from_uuid(community),
            channel,
            &format!("replica-routing-{channel}"),
            crate::channel::ChannelType::Stream,
            crate::channel::ChannelVisibility::Open,
            None,
            author.public_key().to_bytes().as_slice(),
            None,
            &[],
        )
        .await
        .expect("create channel");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_profile_policy_write_rolls_back_and_retries() {
        use nostr::{EventBuilder, Keys, Kind, Timestamp};

        let (pool, _scratch) = ScratchDb::migrated(&admin_url().await, "agent_policy").await;
        let db = Db::from_pool(pool.clone());
        let community = CommunityId::from_uuid(make_community(&pool).await);
        let scope = || Scope::Home(community);
        let keys = Keys::generate();
        let pubkey = keys.public_key().to_bytes();
        let kind = buzz_core::kind::KIND_AGENT_PROFILE;
        let now = Timestamp::now().as_secs();
        let settings = |policy: &str, seconds| {
            EventBuilder::new(
                Kind::Custom(kind as u16),
                serde_json::json!({ "channel_add_policy": policy }).to_string(),
            )
            .custom_created_at(Timestamp::from(seconds))
            .sign_with_keys(&keys)
            .expect("sign settings")
        };
        let original = settings("anyone", now - 1);
        let restricted = settings("owner_only", now);

        assert!(
            db.replace_agent_profile(scope(), &original, "anyone")
                .await
                .unwrap()
                .2
        );
        sqlx::query("ALTER TABLE users ADD CONSTRAINT test_reject_owner_only CHECK (channel_add_policy <> 'owner_only')")
            .execute(&pool)
            .await
            .expect("reject policy updates for this test");
        db.replace_agent_profile(scope(), &restricted, "owner_only")
            .await
            .expect_err("policy write failed");
        assert_eq!(
            db.get_latest_global_replaceable(scope(), kind as i32, &pubkey)
                .await
                .unwrap()
                .unwrap()
                .event
                .id,
            original.id,
        );

        sqlx::query("ALTER TABLE users DROP CONSTRAINT test_reject_owner_only")
            .execute(&pool)
            .await
            .expect("restore policy updates");
        assert!(
            db.replace_agent_profile(scope(), &restricted, "owner_only")
                .await
                .unwrap()
                .1
        );
        assert!(
            !db.replace_agent_profile(scope(), &restricted, "owner_only")
                .await
                .unwrap()
                .1
        );
        assert!(db
            .replace_agent_profile(scope(), &original, "anyone")
            .await
            .is_err());
        assert_eq!(
            db.get_agent_channel_policy(scope(), &pubkey)
                .await
                .unwrap()
                .unwrap()
                .0,
            "owner_only",
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn addressable_replacement_rolls_back_when_mention_indexing_fails() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let (pool, _scratch) = ScratchDb::migrated(&admin_url().await, "atomic_addressable").await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = Uuid::new_v4();
        let channel = Uuid::new_v4();
        let keys = Keys::generate();
        let owner_keys = Keys::generate();
        seed_community_channel(&pool, community_uuid, channel, &owner_keys).await;
        let community = CommunityId::from_uuid(community_uuid);
        let member = owner_keys.public_key().to_hex();
        let tags = || {
            vec![
                Tag::parse(["d", channel.to_string().as_str()]).expect("d tag"),
                Tag::parse(["p", member.as_str(), "", "owner"]).expect("p tag"),
            ]
        };
        let base = Timestamp::now().as_secs();
        let old = EventBuilder::new(Kind::Custom(39002), "old")
            .tags(tags())
            .custom_created_at(Timestamp::from(base))
            .sign_with_keys(&keys)
            .expect("sign old");
        db.replace_addressable_event(Scope::Channel(community, channel), &old)
            .await
            .expect("insert old roster");

        sqlx::query(
            "CREATE FUNCTION reject_test_mention() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'injected mention failure'; END; \
             $$ LANGUAGE plpgsql",
        )
        .execute(&pool)
        .await
        .expect("create failure function");
        sqlx::query(
            "CREATE TRIGGER reject_test_mention BEFORE INSERT ON event_mentions \
             FOR EACH ROW EXECUTE FUNCTION reject_test_mention()",
        )
        .execute(&pool)
        .await
        .expect("install failure injection");

        let new = EventBuilder::new(Kind::Custom(39002), "new")
            .tags(tags())
            .custom_created_at(Timestamp::from(base + 1))
            .sign_with_keys(&keys)
            .expect("sign new");
        let error = db
            .replace_addressable_event(Scope::Channel(community, channel), &new)
            .await
            .expect_err("mention failure must fail replacement");
        assert!(error.to_string().contains("injected mention failure"));

        let live_id: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND channel_id=$2 \
             AND kind=39002 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("query live roster");
        assert_eq!(live_id, old.id.as_bytes(), "old roster must remain live");
        let new_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
                .bind(community.as_uuid())
                .bind(new.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count rolled-back event");
        assert_eq!(new_rows, 0, "new roster must roll back with its index");
    }

    /// A replaceable write supersedes only its own channel's head, and a
    /// channel-less (global) write only the global head. Each case reads and
    /// supersedes through its own `channel_id` predicate, so this pins that
    /// neither spelling reaches the other's rows.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn addressable_replacement_supersedes_only_its_own_channel_scope() {
        use nostr::{EventBuilder, Keys, Kind, Timestamp};

        let (pool, _scratch) = ScratchDb::migrated(&admin_url().await, "addressable_scope").await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = Uuid::new_v4();
        let owner_keys = Keys::generate();
        let channel_a = Uuid::new_v4();
        let channel_b = Uuid::new_v4();
        seed_community_channel(&pool, community_uuid, channel_a, &owner_keys).await;
        crate::channel::create_channel_with_id(
            &pool,
            CommunityId::from_uuid(community_uuid),
            channel_b,
            &format!("replica-routing-{channel_b}"),
            crate::channel::ChannelType::Stream,
            crate::channel::ChannelVisibility::Open,
            None,
            owner_keys.public_key().to_bytes().as_slice(),
            None,
            &[],
        )
        .await
        .expect("create second channel");
        let community = CommunityId::from_uuid(community_uuid);
        let keys = Keys::generate();
        let base = Timestamp::now().as_secs();
        let version = |offset: u64, content: &str| {
            EventBuilder::new(Kind::Custom(10_050), content)
                .custom_created_at(Timestamp::from(base + offset))
                .sign_with_keys(&keys)
                .expect("sign version")
        };
        let live = |event: &nostr::Event| {
            let pool = pool.clone();
            let id = event.id.as_bytes().to_vec();
            async move {
                sqlx::query_scalar::<_, bool>(
                    "SELECT deleted_at IS NULL FROM events WHERE community_id = $1 AND id = $2",
                )
                .bind(community_uuid)
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("read head")
            }
        };

        let global = version(0, "global");
        let in_a = version(1, "a");
        let in_b = version(2, "b");
        for (event, channel) in [
            (&global, None),
            (&in_a, Some(channel_a)),
            (&in_b, Some(channel_b)),
        ] {
            assert!(
                db.replace_addressable_event(Scope::channel_or_home(community, channel), event)
                    .await
                    .expect("insert head")
                    .1,
                "each scope starts with its own head"
            );
        }
        assert!(live(&global).await && live(&in_a).await && live(&in_b).await);

        let newer_a = version(3, "a2");
        db.replace_addressable_event(Scope::Channel(community, channel_a), &newer_a)
            .await
            .expect("replace in channel a");
        assert!(!live(&in_a).await, "channel a's old head is superseded");
        assert!(live(&newer_a).await);
        assert!(live(&in_b).await, "channel b's head is untouched");
        assert!(live(&global).await, "the global head is untouched");

        // An older write is judged against its own scope's head only: channel
        // b's newest head (offset 2) must not make this channel-less write stale.
        let newer_global = version(1, "global2");
        assert!(
            db.replace_addressable_event(Scope::Home(community), &newer_global)
                .await
                .expect("replace global")
                .1,
            "a global write is ordered against the global head only"
        );
        assert!(!live(&global).await, "the old global head is superseded");
        assert!(
            live(&newer_a).await && live(&in_b).await,
            "channel heads are untouched"
        );
    }

    /// Both channel spellings of the head read and the supersede must reach a
    /// btree as an index condition. `channel_id IS NOT DISTINCT FROM $4` cannot,
    /// so a relay channel-state write would filter every live row of its kind
    /// across the community instead of seeking to one channel.
    ///
    /// The fixture is that shape: one relay key with a live head of one kind in
    /// each of many channels, plus one channel-less head, with fresh
    /// statistics. On an empty table the planner prefers the newest-first
    /// `(pubkey, kind)` index for `LIMIT 1` and filters the channel, which is
    /// exactly the walk this guards against once the rows exist. `events` is
    /// partitioned, so the check reads the JSON plan and holds every populated
    /// partition's scan to it, not just one node.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn replacement_channel_predicate_is_an_index_condition() {
        const CHANNELS: i32 = 4_000;
        let (pool, _scratch) =
            ScratchDb::migrated(&admin_url().await, "replacement_channel_seek").await;
        let community = make_community(&pool).await;
        let relay = [7_u8; 32];
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                                 channel_id) \
             SELECT $1, sha256(int4send(g)), $2, now() - make_interval(secs => g), 39000, \
                    '[]'::jsonb, '', sha256(int4send(g)) || sha256(int4send(g)), \
                    CASE WHEN g = 0 THEN NULL ELSE gen_random_uuid() END \
             FROM generate_series(0, $3) g",
        )
        .bind(community)
        .bind(relay.as_slice())
        .bind(CHANNELS)
        .execute(&pool)
        .await
        .expect("seed one head per channel");
        sqlx::query("ANALYZE events")
            .execute(&pool)
            .await
            .expect("analyze events");
        let channel: Uuid = sqlx::query_scalar(
            "SELECT channel_id FROM events WHERE community_id = $1 AND channel_id IS NOT NULL \
             LIMIT 1",
        )
        .bind(community)
        .fetch_one(&pool)
        .await
        .expect("pick a channel");
        // Seeded rows span a partition boundary only near a month's start, so
        // this is one partition or two.
        let mut populated: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT c.relname::text FROM events e \
             JOIN pg_class c ON c.oid = e.tableoid WHERE e.community_id = $1",
        )
        .bind(community)
        .fetch_all(&pool)
        .await
        .expect("populated partitions");
        populated.sort();

        // The statements production runs, for every scope and retire mode.
        let statements = [(true, false), (false, false), (true, true), (false, true)].map(
            |(in_channel, hard_delete)| {
                let (head_sql, supersede_sql) = replacement_sql(in_channel, hard_delete);
                (in_channel, head_sql, supersede_sql)
            },
        );
        for (in_channel, head_sql, supersede_sql) in statements {
            for sql in [head_sql, supersede_sql] {
                let explain = format!("EXPLAIN (FORMAT JSON) {sql}");
                let mut query =
                    sqlx::query_scalar::<_, serde_json::Value>(sqlx::AssertSqlSafe(explain))
                        .bind(community)
                        .bind(39_000_i32)
                        .bind(relay.as_slice());
                if in_channel {
                    query = query.bind(channel);
                }
                let plan = query.fetch_one(&pool).await.expect("explain");
                let mut scanned = Vec::new();
                partition_scans_seeking_channel(
                    &plan[0]["Plan"],
                    &populated,
                    &mut scanned,
                    &format!("in_channel={in_channel}"),
                );
                scanned.sort();
                assert_eq!(
                    scanned, populated,
                    "in_channel={in_channel}: every populated partition is scanned once:\n{plan:#}"
                );
            }
        }
    }

    /// Walk `node` and assert that each scan of a `populated` partition seeks
    /// by `channel_id`: an index scan's own `Index Cond`, or a bitmap heap
    /// scan's index child. Records each partition scan it checked.
    fn partition_scans_seeking_channel(
        node: &serde_json::Value,
        populated: &[String],
        scanned: &mut Vec<String>,
        context: &str,
    ) {
        fn index_cond_names_channel(node: &serde_json::Value) -> bool {
            node["Index Cond"]
                .as_str()
                .is_some_and(|cond| cond.contains("channel_id"))
                || node["Plans"]
                    .as_array()
                    .is_some_and(|plans| plans.iter().any(index_cond_names_channel))
        }

        if let Some(relation) = node["Relation Name"]
            .as_str()
            .filter(|relation| populated.iter().any(|p| p == relation))
        {
            assert!(
                index_cond_names_channel(node),
                "{context}: the {} on {relation} must seek by channel_id:\n{node:#}",
                node["Node Type"]
            );
            scanned.push(relation.to_owned());
        }
        for child in node["Plans"].as_array().into_iter().flatten() {
            partition_scans_seeking_channel(child, populated, scanned, context);
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn superseded_heads_drop_their_mention_rows() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let (pool, _scratch) = ScratchDb::migrated(&admin_url().await, "superseded_mentions").await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = Uuid::new_v4();
        let channel = Uuid::new_v4();
        // The signer must differ from every p-tagged key: the builder drops
        // self-references.
        let keys = Keys::generate();
        let owner_keys = Keys::generate();
        seed_community_channel(&pool, community_uuid, channel, &owner_keys).await;
        let community = CommunityId::from_uuid(community_uuid);
        let owner = owner_keys.public_key().to_hex();
        let mentioned: Vec<String> = (0..3)
            .map(|_| Keys::generate().public_key().to_hex())
            .collect();
        let mention_rows = |event: &nostr::Event| {
            let id = event.id.as_bytes().to_vec();
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM event_mentions WHERE community_id = $1 AND event_id = $2",
                )
                .bind(community_uuid)
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("count mention rows")
            }
        };
        let base = Timestamp::now().as_secs();

        // Every supersede path retires the old head with a soft delete, except
        // NIP-RS read state and mesh status, which the NIP-33 path hard-deletes,
        // and the relay-signed lists (`hard_deletes_superseded`), which the
        // relay's writers hard-delete. The relay roster writer is the
        // production kind:39002 path; its p tags must match the channel's
        // members. The relay-signed kind:13535 list and the channel's
        // kind:39000 metadata go through the addressable path, as does a
        // user's kind:3 contact list, which keeps the soft delete.
        enum Path {
            MemberSnapshot,
            Addressable(Option<Uuid>),
            Parameterized,
        }
        let roster_p = vec![vec![owner.as_str(), "", "owner"]];
        let people_p =
            || -> Vec<Vec<&str>> { mentioned.iter().map(|pk| vec![pk.as_str()]).collect() };
        let relay_pubkey = keys.public_key().to_bytes();
        for (case, path, kind, d_tag, extra_tags, p_tags, hard_delete) in [
            (
                "member snapshot",
                Path::MemberSnapshot,
                39002_u16,
                Some(channel.to_string()),
                vec![],
                roster_p,
                true,
            ),
            (
                "archived list",
                Path::Addressable(None),
                13535_u16,
                None,
                vec![],
                people_p(),
                true,
            ),
            (
                "group metadata",
                Path::Addressable(Some(channel)),
                39000_u16,
                Some(channel.to_string()),
                vec![],
                people_p(),
                true,
            ),
            (
                "contact list",
                Path::Addressable(None),
                3_u16,
                None,
                vec![],
                people_p(),
                false,
            ),
            (
                "parameterized",
                Path::Parameterized,
                30000_u16,
                Some("people".to_owned()),
                vec![],
                people_p(),
                false,
            ),
            (
                "NIP-RS read state",
                Path::Parameterized,
                buzz_core::kind::KIND_READ_STATE as u16,
                Some(format!("read-state:{}", "a".repeat(32))),
                vec![["t", "read-state"]],
                people_p(),
                true,
            ),
            (
                "NIP-RS unread record",
                Path::Parameterized,
                buzz_core::kind::KIND_READ_STATE as u16,
                Some(format!("read-state-unread-v2:{}", "a".repeat(32))),
                vec![["t", "read-state-unread-v2"]],
                people_p(),
                true,
            ),
            (
                "NIP-RS unread prefix with read-state tag",
                Path::Parameterized,
                buzz_core::kind::KIND_READ_STATE as u16,
                Some(format!("read-state-unread-v2:{}", "b".repeat(32))),
                vec![["t", "read-state"]],
                people_p(),
                false,
            ),
            (
                "NIP-RS thread follows",
                Path::Parameterized,
                buzz_core::kind::KIND_READ_STATE as u16,
                Some(format!("thread-follows:{}", "a".repeat(32))),
                vec![["t", "thread-follows"]],
                people_p(),
                true,
            ),
            (
                "NIP-RS thread follows with read-state tag",
                Path::Parameterized,
                buzz_core::kind::KIND_READ_STATE as u16,
                Some(format!("thread-follows:{}", "b".repeat(32))),
                vec![["t", "read-state"]],
                people_p(),
                false,
            ),
            (
                "mesh status",
                Path::Parameterized,
                buzz_core::kind::KIND_BOOKMARK_SET as u16,
                Some("buzz-mesh-member-status:owner-test".to_owned()),
                vec![["k", "buzz-mesh-status"]],
                people_p(),
                true,
            ),
        ] {
            let indexed = p_tags.len() as i64;
            let version = |offset: u64, content: &str| {
                let mut tags: Vec<Tag> = d_tag
                    .iter()
                    .map(|d| Tag::parse(["d", d.as_str()]).expect("d tag"))
                    .collect();
                tags.extend(
                    extra_tags
                        .iter()
                        .map(|t| Tag::parse(*t).expect("extra tag")),
                );
                tags.extend(p_tags.iter().map(|p| {
                    let mut parts = vec!["p"];
                    parts.extend(p.iter().copied());
                    Tag::parse(parts).expect("p tag")
                }));
                EventBuilder::new(Kind::Custom(kind), content)
                    .tags(tags)
                    .custom_created_at(Timestamp::from(base + offset))
                    .sign_with_keys(&keys)
                    .expect("sign version")
            };
            let replace = |event: nostr::Event| {
                let db = &db;
                let d_tag = d_tag.clone();
                let path = &path;
                async move {
                    let inserted = match path {
                        Path::MemberSnapshot => {
                            let mut snapshot = db
                                .lock_member_snapshot(
                                    Scope::Channel(community, channel),
                                    &relay_pubkey,
                                )
                                .await
                                .expect("lock member snapshot");
                            let inserted = snapshot
                                .replace_member_event(&event)
                                .await
                                .expect("replace roster")
                                .1;
                            snapshot.release().await.expect("commit roster");
                            inserted
                        }
                        Path::Addressable(channel_id) => {
                            db.replace_addressable_event(
                                Scope::channel_or_home(community, *channel_id),
                                &event,
                            )
                            .await
                            .expect("replace addressable")
                            .1
                        }
                        Path::Parameterized => {
                            let d_tag = d_tag.expect("parameterized d tag");
                            db.replace_parameterized_event(Scope::Home(community), &event, &d_tag)
                                .await
                                .expect("replace parameterized")
                                .1
                        }
                    };
                    assert!(inserted, "{case}: newer version must be inserted");
                }
            };

            let old = version(0, "old");
            replace(old.clone()).await;
            assert_eq!(mention_rows(&old).await, indexed, "{case}: head is indexed");

            let new = version(1, "new");
            replace(new.clone()).await;
            assert_eq!(
                mention_rows(&old).await,
                0,
                "{case}: retired head keeps no mention rows"
            );
            assert_eq!(
                mention_rows(&new).await,
                indexed,
                "{case}: new head is indexed"
            );
            let retired: Option<bool> = sqlx::query_scalar(
                "SELECT deleted_at IS NOT NULL FROM events WHERE community_id = $1 AND id = $2",
            )
            .bind(community_uuid)
            .bind(old.id.as_bytes().as_slice())
            .fetch_optional(&pool)
            .await
            .expect("read retired head");
            if hard_delete {
                assert_eq!(retired, None, "{case}: the old head is removed");
            } else {
                assert_eq!(
                    retired,
                    Some(true),
                    "{case}: the old head is soft-deleted, not removed"
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn nip_rs_replacement_hard_deletes_payload_and_watermark_rejects_replay() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let d_tag = format!("read-state:{}", "a".repeat(32));
        let tags = vec![
            Tag::parse(["d", d_tag.as_str()]).expect("d tag"),
            Tag::parse(["t", "read-state"]).expect("t tag"),
        ];
        let base = Timestamp::now().as_secs();
        let old = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16), "old")
            .tags(tags.clone())
            .custom_created_at(Timestamp::from(base))
            .sign_with_keys(&keys)
            .expect("sign old");
        let new = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16), "new")
            .tags(tags)
            .custom_created_at(Timestamp::from(base + 1))
            .sign_with_keys(&keys)
            .expect("sign new");

        assert!(
            db.replace_parameterized_event(Scope::Home(community), &old, &d_tag)
                .await
                .expect("insert old")
                .1
        );
        assert!(
            db.replace_parameterized_event(Scope::Home(community), &new, &d_tag)
                .await
                .expect("replace with new")
                .1
        );

        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id=$1 AND kind=30078 AND pubkey=$2 AND d_tag=$3",
        )
        .bind(community.as_uuid())
        .bind(keys.public_key().to_bytes())
        .bind(&d_tag)
        .fetch_one(&db.pool)
        .await
        .expect("count NIP-RS rows");
        assert_eq!(rows, 1, "superseded payload must be physically deleted");

        assert!(
            event::soft_delete_by_coordinate(
                &db.pool,
                community,
                i32::from(buzz_core::kind::KIND_READ_STATE as u16),
                &keys.public_key().to_bytes(),
                &d_tag,
                (base + 1) as i64,
            )
            .await
            .expect("NIP-09 coordinate deletion"),
            "coordinate deletion must remove the live head"
        );

        // Neither the superseded head nor an exact replay of the deleted head
        // may come back: the watermark holds the deleted head's (created_at, id).
        for (label, replay) in [("old", &old), ("deleted head", &new)] {
            assert!(
                !db.replace_parameterized_event(Scope::Home(community), replay, &d_tag)
                    .await
                    .expect("replay")
                    .1,
                "replay of {label} must be rejected"
            );
        }
        let (rows, live): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (WHERE deleted_at IS NULL) FROM events \
             WHERE community_id=$1 AND kind=30078 AND pubkey=$2 AND d_tag=$3",
        )
        .bind(community.as_uuid())
        .bind(keys.public_key().to_bytes())
        .bind(&d_tag)
        .fetch_one(&db.pool)
        .await
        .expect("count NIP-RS rows");
        assert_eq!(
            (rows, live),
            (0, 0),
            "deletion is physical and the watermark blocks resurrection"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn thread_follows_replacement_purges_and_refuses_stale_replay() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let base = Timestamp::now().as_secs();
        let rows = |d_tag: String| {
            let pool = db.pool.clone();
            let pubkey = keys.public_key().to_bytes();
            async move {
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM events WHERE community_id=$1 AND kind=30078 AND pubkey=$2 AND d_tag=$3",
                )
                .bind(community.as_uuid())
                .bind(pubkey)
                .bind(&d_tag)
                .fetch_one(&pool)
                .await
                .expect("count rows");
                count
            }
        };
        // Only the matching `t` tag makes a thread-follows record retention
        // free; a mismatched one stays an ordinary replaceable event.
        for (slot, t, conforming) in [("a", "thread-follows", true), ("b", "read-state", false)] {
            let d_tag = format!("thread-follows:{}", slot.repeat(32));
            let version = |offset: u64, content: &str| {
                EventBuilder::new(
                    Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16),
                    content,
                )
                .tags(vec![
                    Tag::parse(["d", d_tag.as_str()]).expect("d tag"),
                    Tag::parse(["t", t]).expect("t tag"),
                ])
                .custom_created_at(Timestamp::from(base + offset))
                .sign_with_keys(&keys)
                .expect("sign")
            };
            let (old, new) = (version(0, "old"), version(1, "new"));
            for ev in [&old, &new] {
                assert!(
                    db.replace_parameterized_event(Scope::Home(community), ev, &d_tag)
                        .await
                        .expect("publish")
                        .1
                );
            }
            assert_eq!(
                rows(d_tag.clone()).await,
                if conforming { 1 } else { 2 },
                "{t}: only a conforming replaced record is purged"
            );
            assert!(
                !db.replace_parameterized_event(Scope::Home(community), &old, &d_tag)
                    .await
                    .expect("stale replay")
                    .1,
                "{t}: a stale resend must be refused"
            );
            assert_eq!(rows(d_tag.clone()).await, if conforming { 1 } else { 2 });
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn replaceable_writes_fail_closed_when_community_is_fenced() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let store = db.deletion_store();
        let host: String = sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
            .bind(community.as_uuid())
            .fetch_one(&db.pool)
            .await
            .expect("load community host");
        let submitted = store
            .submit(
                Some(&host),
                "test-operator",
                Some("replaceable fence regression"),
                None,
            )
            .await
            .expect("submit deletion request");
        let empty_digest = crate::deletion::KeyStreamDigest::new().finish().0;
        let empty_storage = crate::deletion::StorageManifest {
            version: 4,
            prefixes: vec![
                crate::deletion::PrefixManifest {
                    prefix: format!("_meta/{community}/"),
                    object_count: 0,
                    total_bytes: 0,
                    keys_digest: empty_digest.clone(),
                },
                crate::deletion::PrefixManifest {
                    prefix: format!("_uploads/{community}/"),
                    object_count: 0,
                    total_bytes: 0,
                    keys_digest: empty_digest.clone(),
                },
                crate::deletion::PrefixManifest {
                    prefix: format!("repos/{community}/"),
                    object_count: 0,
                    total_bytes: 0,
                    keys_digest: empty_digest,
                },
            ],
        };
        let inventory = crate::deletion::FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("inventory schema"),
            storage: empty_storage,
        };
        let request = store
            .freeze_inventory(submitted.id, &inventory)
            .await
            .expect("freeze inventory");
        store
            .approve(request.id, "test-approver", Some("approved"))
            .await
            .expect("approve request");
        let claim = store
            .claim_specific(
                request.id,
                "test-executor",
                crate::deletion::DEFAULT_LEASE_DURATION,
            )
            .await
            .expect("claim request")
            .expect("claim winner");
        store
            .begin_quiescing(&claim.lease)
            .await
            .expect("begin quiescing");
        store.fence(&claim.lease).await.expect("fence community");

        let keys = Keys::generate();
        let base = Timestamp::now().as_secs();
        let addressable = EventBuilder::new(Kind::Custom(0), "fenced-addressable")
            .custom_created_at(Timestamp::from(base))
            .sign_with_keys(&keys)
            .expect("sign addressable event");
        let addressable_error = db
            .replace_addressable_event(Scope::Home(community), &addressable)
            .await
            .expect_err("fenced community must reject addressable replacement");
        assert!(
            matches!(&addressable_error, DbError::AccessDenied(message) if message.contains("write-fenced")),
            "expected write-fenced access denial, got: {addressable_error:#}"
        );

        let d_tag = format!("read-state:{}", "f".repeat(32));
        let parameterized = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16),
            "fenced-parameterized",
        )
        .tags(vec![Tag::parse(["d", d_tag.as_str()]).expect("d tag")])
        .custom_created_at(Timestamp::from(base + 1))
        .sign_with_keys(&keys)
        .expect("sign parameterized event");
        let parameterized_error = db
            .replace_parameterized_event(Scope::Home(community), &parameterized, &d_tag)
            .await
            .expect_err("fenced community must reject parameterized replacement");
        assert!(
            matches!(&parameterized_error, DbError::AccessDenied(message) if message.contains("write-fenced")),
            "expected write-fenced access denial, got: {parameterized_error:#}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn parameterized_replacement_in_existing_transaction_honors_revision_and_rollback() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let d_tag = format!("transactional-project-{}", Uuid::new_v4().simple());
        let base = Timestamp::now().as_secs();
        let event = |content: &str, timestamp: u64| {
            EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_PROJECT as u16), content)
                .tags(vec![Tag::parse(["d", d_tag.as_str()]).expect("d tag")])
                .custom_created_at(Timestamp::from(timestamp))
                .sign_with_keys(&keys)
                .expect("sign project")
        };
        let old = event("old", base);
        let new = event("new", base + 1);

        assert!(
            db.replace_parameterized_event(Scope::Home(community), &old, &d_tag)
                .await
                .expect("insert old head")
                .1
        );

        let mut tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin replacement tx");
        let outcome = db
            .replace_parameterized_event_in_transaction(
                Scope::Home(tx.community()),
                &mut tx,
                &new,
                &d_tag,
                replaceable::ParameterizedReplacePrecondition::ExpectedRevision(
                    old.id.as_bytes().as_slice(),
                ),
            )
            .await
            .expect("replace inside caller transaction");
        assert_eq!(
            outcome.status,
            replaceable::ParameterizedReplaceStatus::Inserted
        );
        tx.rollback().await.expect("roll back replacement tx");

        let live_id: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND kind=$2 AND pubkey=$3 \
             AND d_tag=$4 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_PROJECT as i32)
        .bind(keys.public_key().to_bytes())
        .bind(&d_tag)
        .fetch_one(&db.pool)
        .await
        .expect("load live head after rollback");
        assert_eq!(live_id, old.id.as_bytes().to_vec());

        let mut tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin stale revision tx");
        let mismatch = db
            .replace_parameterized_event_in_transaction(
                Scope::Home(tx.community()),
                &mut tx,
                &new,
                &d_tag,
                replaceable::ParameterizedReplacePrecondition::ExpectedRevision(
                    [0x42; 32].as_slice(),
                ),
            )
            .await
            .expect("evaluate stale revision");
        assert_eq!(
            mismatch.status,
            replaceable::ParameterizedReplaceStatus::RevisionMismatch
        );
        tx.rollback().await.expect("roll back stale revision tx");

        let missing_d_tag = format!("missing-project-{}", Uuid::new_v4().simple());
        let missing = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_PROJECT as u16),
            "missing",
        )
        .tags(vec![
            Tag::parse(["d", missing_d_tag.as_str()]).expect("missing d tag")
        ])
        .custom_created_at(Timestamp::from(base + 2))
        .sign_with_keys(&keys)
        .expect("sign missing project");
        let mut tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin missing revision tx");
        let missing_result = db
            .replace_parameterized_event_in_transaction(
                Scope::Home(tx.community()),
                &mut tx,
                &missing,
                &missing_d_tag,
                replaceable::ParameterizedReplacePrecondition::ExpectedRevision(
                    [0x24; 32].as_slice(),
                ),
            )
            .await
            .expect("evaluate missing revision");
        assert_eq!(
            missing_result.status,
            replaceable::ParameterizedReplaceStatus::RevisionMissing
        );
        tx.rollback().await.expect("roll back missing revision tx");
    }

    /// A transaction writes one community. A scope for another community is
    /// refused, and the transaction stays usable and unchanged.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn parameterized_replacement_rejects_a_scope_from_another_community() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let other = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let d_tag = format!("cross-community-{}", Uuid::new_v4().simple());
        let event = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_PROJECT as u16), "x")
            .tags(vec![Tag::parse(["d", d_tag.as_str()]).expect("d tag")])
            .custom_created_at(Timestamp::now())
            .sign_with_keys(&keys)
            .expect("sign project");

        let mut tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin tx");
        let err = db
            .replace_parameterized_event_in_transaction(
                Scope::Home(other),
                &mut tx,
                &event,
                &d_tag,
                replaceable::ParameterizedReplacePrecondition::Unconditional,
            )
            .await
            .expect_err("a scope for another community cannot use this transaction");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
        tx.rollback().await.expect("roll back tx");

        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE id=$1")
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(&db.pool)
            .await
            .expect("count events");
        assert_eq!(rows, 0, "a refused replacement writes nothing");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn parameterized_replacement_rolls_back_when_mention_indexing_fails() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let (pool, _scratch) =
            ScratchDb::migrated(&admin_url().await, "atomic_parameterized").await;
        let db = Db::from_pool(pool.clone());
        let community = CommunityId::from_uuid(make_community(&pool).await);
        let keys = Keys::generate();
        let mentioned = Keys::generate().public_key().to_hex();
        let d_tag = format!("mention-project-{}", Uuid::new_v4().simple());
        let tags = || {
            vec![
                Tag::parse(["d", d_tag.as_str()]).expect("d tag"),
                Tag::parse(["p", mentioned.as_str()]).expect("p tag"),
            ]
        };
        let base = Timestamp::now().as_secs();
        let old = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_PROJECT as u16), "old")
            .tags(tags())
            .custom_created_at(Timestamp::from(base))
            .sign_with_keys(&keys)
            .expect("sign old project");
        let new = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_PROJECT as u16), "new")
            .tags(tags())
            .custom_created_at(Timestamp::from(base + 1))
            .sign_with_keys(&keys)
            .expect("sign new project");

        assert!(
            db.replace_parameterized_event(Scope::Home(community), &old, &d_tag)
                .await
                .expect("insert old project")
                .1
        );
        sqlx::query(
            "CREATE FUNCTION reject_test_mention() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'injected mention failure'; END; \
             $$ LANGUAGE plpgsql",
        )
        .execute(&pool)
        .await
        .expect("create failure function");
        sqlx::query(
            "CREATE TRIGGER reject_test_mention BEFORE INSERT ON event_mentions \
             FOR EACH ROW EXECUTE FUNCTION reject_test_mention()",
        )
        .execute(&pool)
        .await
        .expect("install failure injection");

        let mut tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin caller transaction");
        let error = db
            .replace_parameterized_event_in_transaction(
                Scope::Home(tx.community()),
                &mut tx,
                &new,
                &d_tag,
                replaceable::ParameterizedReplacePrecondition::Unconditional,
            )
            .await
            .expect_err("mention failure must fail replacement");
        assert!(error.to_string().contains("injected mention failure"));

        let probe: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(tx.conn())
            .await
            .expect("inner failure must leave caller transaction usable");
        assert_eq!(probe, 1);

        let live_id: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND kind=$2 AND pubkey=$3 \
             AND d_tag=$4 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_PROJECT as i32)
        .bind(keys.public_key().to_bytes())
        .bind(&d_tag)
        .fetch_one(tx.conn())
        .await
        .expect("load live project after failed indexing");
        assert_eq!(live_id, old.id.as_bytes().to_vec());
        let new_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
                .bind(community.as_uuid())
                .bind(new.id.as_bytes().as_slice())
                .fetch_one(tx.conn())
                .await
                .expect("count rolled-back project");
        assert_eq!(new_rows, 0);
        tx.commit().await.expect("commit usable caller transaction");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn parameterized_duplicate_restores_live_head_inside_caller_transaction() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let d_tag = format!("duplicate-project-{}", Uuid::new_v4().simple());
        let base = Timestamp::now().as_secs();
        let event = |content: &str, timestamp: u64| {
            EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_PROJECT as u16), content)
                .tags(vec![Tag::parse(["d", d_tag.as_str()]).expect("d tag")])
                .custom_created_at(Timestamp::from(timestamp))
                .sign_with_keys(&keys)
                .expect("sign project")
        };
        let old = event("old-live-head", base);
        let duplicate = event("soft-deleted-duplicate", base + 1);

        assert!(
            db.replace_parameterized_event(Scope::Home(community), &duplicate, &d_tag)
                .await
                .expect("insert future duplicate")
                .1
        );
        sqlx::query("UPDATE events SET deleted_at=NOW() WHERE community_id=$1 AND id=$2")
            .bind(community.as_uuid())
            .bind(duplicate.id.as_bytes().as_slice())
            .execute(&db.pool)
            .await
            .expect("soft-delete duplicate row");

        let mut seed_tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin seed transaction");
        let (_, was_inserted) = event::insert_event_in_transaction(&mut seed_tx, &old, None)
            .await
            .expect("insert older live head");
        assert!(was_inserted);
        seed_tx.commit().await.expect("commit older live head");

        let mut tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin caller transaction");
        let result = db
            .replace_parameterized_event_in_transaction(
                Scope::Home(tx.community()),
                &mut tx,
                &duplicate,
                &d_tag,
                replaceable::ParameterizedReplacePrecondition::Unconditional,
            )
            .await
            .expect("evaluate soft-deleted duplicate");
        assert_eq!(
            result.status,
            replaceable::ParameterizedReplaceStatus::Duplicate
        );

        let live_id: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND kind=$2 AND pubkey=$3 \
             AND d_tag=$4 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_PROJECT as i32)
        .bind(keys.public_key().to_bytes())
        .bind(&d_tag)
        .fetch_one(tx.conn())
        .await
        .expect("caller transaction remains usable after duplicate");
        assert_eq!(live_id, old.id.as_bytes().to_vec());
        tx.rollback().await.expect("roll back caller transaction");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_parameterized_replacement_keeps_deterministic_head() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let d_tag = format!("concurrent-project-{}", Uuid::new_v4().simple());
        let created_at = Timestamp::now().as_secs();
        let event = |content: &str, timestamp: u64| {
            EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_PROJECT as u16), content)
                .tags(vec![Tag::parse(["d", d_tag.as_str()]).expect("d tag")])
                .custom_created_at(Timestamp::from(timestamp))
                .sign_with_keys(&keys)
                .expect("sign project")
        };
        let first = event("first", created_at);
        let second = event("second", created_at);
        let expected = if first.id.as_bytes() < second.id.as_bytes() {
            &first
        } else {
            &second
        };

        let (first_result, second_result) = tokio::join!(
            db.replace_parameterized_event(Scope::Home(community), &first, &d_tag),
            db.replace_parameterized_event(Scope::Home(community), &second, &d_tag),
        );
        let first_inserted = first_result.expect("first concurrent writer").1;
        let second_inserted = second_result.expect("second concurrent writer").1;
        assert!(
            first_inserted || second_inserted,
            "at least one concurrent writer must insert",
        );

        let live_ids: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND kind=$2 AND pubkey=$3 \
             AND d_tag=$4 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_PROJECT as i32)
        .bind(keys.public_key().to_bytes())
        .bind(&d_tag)
        .fetch_all(&db.pool)
        .await
        .expect("load concurrent live head");
        assert_eq!(live_ids, vec![expected.id.as_bytes().to_vec()]);

        assert!(
            !db.replace_parameterized_event(Scope::Home(community), expected, &d_tag)
                .await
                .expect("replay winning event")
                .1,
            "replaying the live event must be idempotent",
        );
        let stale = event("stale", created_at.saturating_sub(1));
        assert!(
            !db.replace_parameterized_event(Scope::Home(community), &stale, &d_tag)
                .await
                .expect("submit stale event")
                .1,
            "an older event must not replace the live head",
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn mesh_status_replacement_keeps_one_physical_row() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let d_tag = "buzz-mesh-member-status:owner-test";
        let tags = vec![
            Tag::parse(["d", d_tag]).expect("d tag"),
            Tag::parse(["k", "buzz-mesh-status"]).expect("k tag"),
        ];
        let base = Timestamp::now().as_secs();
        for (offset, content) in [(0, "running"), (1, "running-again"), (2, "stopped")] {
            let event = EventBuilder::new(
                Kind::Custom(buzz_core::kind::KIND_BOOKMARK_SET as u16),
                content,
            )
            .tags(tags.clone())
            .custom_created_at(Timestamp::from(base + offset))
            .sign_with_keys(&keys)
            .expect("sign mesh status");
            assert!(
                db.replace_parameterized_event(Scope::Home(community), &event, d_tag)
                    .await
                    .expect("replace mesh status")
                    .1
            );
        }

        let (rows, live): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (WHERE deleted_at IS NULL) FROM events \
             WHERE community_id=$1 AND kind=30003 AND pubkey=$2 AND d_tag=$3",
        )
        .bind(community.as_uuid())
        .bind(keys.public_key().to_bytes())
        .bind(d_tag)
        .fetch_one(&db.pool)
        .await
        .expect("count mesh status rows");
        assert_eq!((rows, live), (1, 1));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn duplicate_nip_rs_discriminator_tags_keep_legacy_retention() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let base = Timestamp::now().as_secs();

        for (case, tags) in [
            (
                "duplicate-d",
                vec![
                    Tag::parse(["d", &format!("read-state:{}", "c".repeat(32))])
                        .expect("first d tag"),
                    Tag::parse(["d", &format!("read-state:{}", "d".repeat(32))])
                        .expect("second d tag"),
                    Tag::parse(["t", "read-state"]).expect("t tag"),
                ],
            ),
            (
                "duplicate-t",
                vec![
                    Tag::parse(["d", &format!("read-state:{}", "e".repeat(32))]).expect("d tag"),
                    Tag::parse(["t", "read-state"]).expect("first t tag"),
                    Tag::parse(["t", "read-state"]).expect("second t tag"),
                ],
            ),
        ] {
            let d_tag = tags
                .iter()
                .find_map(|tag| {
                    let parts = tag.as_slice();
                    (parts.first().is_some_and(|part| part == "d") && parts.len() >= 2)
                        .then(|| parts[1].clone())
                })
                .expect("first d-tag value");
            let old = EventBuilder::new(
                Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16),
                format!("{case}-old"),
            )
            .tags(tags.clone())
            .custom_created_at(Timestamp::from(base))
            .sign_with_keys(&keys)
            .expect("sign old event");
            let new = EventBuilder::new(
                Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16),
                format!("{case}-new"),
            )
            .tags(tags)
            .custom_created_at(Timestamp::from(base + 1))
            .sign_with_keys(&keys)
            .expect("sign new event");

            assert!(
                db.replace_parameterized_event(Scope::Home(community), &old, &d_tag)
                    .await
                    .expect("insert old event")
                    .1
            );
            assert!(
                db.replace_parameterized_event(Scope::Home(community), &new, &d_tag)
                    .await
                    .expect("replace with new event")
                    .1
            );

            let (rows, live): (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(*) FILTER (WHERE deleted_at IS NULL) FROM events \
                 WHERE community_id=$1 AND kind=30078 AND pubkey=$2 AND d_tag=$3",
            )
            .bind(community.as_uuid())
            .bind(keys.public_key().to_bytes())
            .bind(&d_tag)
            .fetch_one(&db.pool)
            .await
            .expect("count retained rows");
            assert_eq!((rows, live), (2, 1), "{case} must retain legacy history");

            let watermarks: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM parameterized_event_watermarks \
                 WHERE community_id=$1 AND kind=30078 AND pubkey=$2 AND d_tag=$3",
            )
            .bind(community.as_uuid())
            .bind(keys.public_key().to_bytes())
            .bind(&d_tag)
            .fetch_one(&db.pool)
            .await
            .expect("count watermarks");
            assert_eq!(watermarks, 0, "{case} must not create a watermark");
        }
    }

    /// Replacement removes each superseded row by its own stored shape, not by
    /// the incoming event's: a conforming read-state head superseded by a
    /// nonconforming event is still purged with its mentions, and a
    /// nonconforming head superseded by a conforming event keeps legacy
    /// retention (a soft-deleted row) but, like every superseded head, loses
    /// its mention rows.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn mixed_shape_replacement_classifies_each_superseded_row() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let base = Timestamp::now().as_secs();
        let conforming = |d_tag: &str| {
            vec![
                Tag::parse(["d", d_tag]).expect("d tag"),
                Tag::parse(["t", "read-state"]).expect("t tag"),
            ]
        };
        let duplicate_t = |d_tag: &str| {
            vec![
                Tag::parse(["d", d_tag]).expect("d tag"),
                Tag::parse(["t", "read-state"]).expect("first t tag"),
                Tag::parse(["t", "read-state"]).expect("second t tag"),
            ]
        };

        for (case, old_tags, new_tags, expected_old) in [
            (
                "conforming then nonconforming",
                conforming as fn(&str) -> Vec<Tag>,
                duplicate_t as fn(&str) -> Vec<Tag>,
                (0, 0, 0),
            ),
            (
                "nonconforming then conforming",
                duplicate_t as fn(&str) -> Vec<Tag>,
                conforming as fn(&str) -> Vec<Tag>,
                (1, 0, 0),
            ),
        ] {
            let keys = Keys::generate();
            let d_tag = format!("read-state:{}", "f".repeat(32));
            let sign = |content: &str, tags: Vec<Tag>, at: u64| {
                EventBuilder::new(
                    Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16),
                    content,
                )
                .tags(tags)
                .custom_created_at(Timestamp::from(at))
                .sign_with_keys(&keys)
                .expect("sign event")
            };
            let old = sign("old", old_tags(&d_tag), base);
            let new = sign("new", new_tags(&d_tag), base + 1);

            assert!(
                db.replace_parameterized_event(Scope::Home(community), &old, &d_tag)
                    .await
                    .expect("insert old")
                    .1,
                "{case}: old head stored"
            );
            sqlx::query(
                "INSERT INTO event_mentions \
                 (community_id, pubkey_hex, event_id, event_created_at, channel_id, event_kind) \
                 SELECT community_id, $3, id, created_at, NULL, kind \
                 FROM events WHERE community_id = $1 AND id = $2",
            )
            .bind(community.as_uuid())
            .bind(old.id.as_bytes().as_slice())
            .bind("c".repeat(64))
            .execute(&db.pool)
            .await
            .expect("index mention");
            assert!(
                db.replace_parameterized_event(Scope::Home(community), &new, &d_tag)
                    .await
                    .expect("replace")
                    .1,
                "{case}: newer head replaces"
            );

            let (rows, live): (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(*) FILTER (WHERE deleted_at IS NULL) \
                 FROM events WHERE community_id=$1 AND id=$2",
            )
            .bind(community.as_uuid())
            .bind(old.id.as_bytes().as_slice())
            .fetch_one(&db.pool)
            .await
            .expect("count old rows");
            let mentions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM event_mentions WHERE community_id=$1 AND event_id=$2",
            )
            .bind(community.as_uuid())
            .bind(old.id.as_bytes().as_slice())
            .fetch_one(&db.pool)
            .await
            .expect("count old mentions");
            assert_eq!(
                (rows, live, mentions),
                expected_old,
                "{case}: superseded row classified by its own shape"
            );
            let coordinate_live: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM events WHERE community_id=$1 AND kind=30078 \
                 AND pubkey=$2 AND d_tag=$3 AND deleted_at IS NULL",
            )
            .bind(community.as_uuid())
            .bind(keys.public_key().to_bytes())
            .bind(&d_tag)
            .fetch_one(&db.pool)
            .await
            .expect("count live heads");
            assert_eq!(coordinate_live, 1, "{case}: exactly the newer head is live");
        }
    }

    /// NIP-09 deletion and replacement of a retention-free coordinate (NIP-RS
    /// read state, mesh status) are physical in application code; no database
    /// trigger takes part. Ordinary addressable events, and look-alikes that
    /// fail classification, keep the soft-delete contract. Every removal path
    /// classifies through the same SQL predicate, so one table pins all three.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn nip09_deletion_purges_retention_free_rows_and_mentions() {
        assert_nip09_deletion_purges_retention_free_rows_and_mentions(false).await;
    }

    /// The same contract on a migration-built database, where migration 0091
    /// dropped the 0009/0011/0019 purge and hard-delete fence triggers.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_nip09_deletion_purges_retention_free_rows_and_mentions() {
        assert_nip09_deletion_purges_retention_free_rows_and_mentions(true).await;
    }

    async fn assert_nip09_deletion_purges_retention_free_rows_and_mentions(migration: bool) {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        #[derive(Clone, Copy, Debug)]
        enum Delete {
            Coordinate,
            Id,
            /// Supersede through `replace_parameterized_event` with a newer
            /// event of the same shape at the same coordinate.
            Replace,
        }

        let db = setup_db().await;
        let migrated: bool =
            sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
                .fetch_one(&db.pool)
                .await
                .expect("inspect migration ledger");
        assert_eq!(
            migrated, migration,
            "schema mode must match the test variant (run through the Postgres wrapper)"
        );
        let purge_triggers: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_trigger \
             WHERE tgname IN ('trg_events_purge_soft_deleted_nip_rs', \
                              'trg_events_purge_soft_deleted_buzz_mesh_status')",
        )
        .fetch_one(&db.pool)
        .await
        .expect("inspect purge triggers");
        assert_eq!(purge_triggers, 0, "the app alone classifies and purges");
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let nip_rs = buzz_core::kind::KIND_READ_STATE as u16;
        let mesh = buzz_core::kind::KIND_BOOKMARK_SET as u16;
        let read_state_d = format!("read-state:{}", "b".repeat(32));
        let unread_d = format!("read-state-unread-v2:{}", "b".repeat(32));
        let mesh_d = "buzz-mesh-member-status:purge-test".to_string();
        let tag = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let t_read_state = tag(&["t", "read-state"]);
        let k_mesh = tag(&["k", "buzz-mesh-status"]);
        // (label, kind, column d_tag, tags, physically purged)
        type Case = (&'static str, u16, String, Vec<Vec<String>>, bool);
        let cases: Vec<Case> = vec![
            (
                "nip-rs",
                nip_rs,
                read_state_d.clone(),
                vec![tag(&["d", &read_state_d]), t_read_state.clone()],
                true,
            ),
            (
                "nip-rs unread record",
                nip_rs,
                unread_d.clone(),
                vec![tag(&["d", &unread_d]), tag(&["t", "read-state-unread-v2"])],
                true,
            ),
            (
                "nip-rs unread record with read-state tag",
                nip_rs,
                unread_d.clone(),
                vec![tag(&["d", &unread_d]), t_read_state.clone()],
                false,
            ),
            (
                "nip-rs read-state slot with unread tag",
                nip_rs,
                read_state_d.clone(),
                vec![
                    tag(&["d", &read_state_d]),
                    tag(&["t", "read-state-unread-v2"]),
                ],
                false,
            ),
            (
                "nip-rs without t tag",
                nip_rs,
                read_state_d.clone(),
                vec![tag(&["d", &read_state_d])],
                false,
            ),
            (
                "nip-rs uppercase hex slot",
                nip_rs,
                format!("read-state:{}", "B".repeat(32)),
                vec![
                    tag(&["d", &format!("read-state:{}", "B".repeat(32))]),
                    t_read_state.clone(),
                ],
                false,
            ),
            (
                "nip-rs 31-char slot",
                nip_rs,
                format!("read-state:{}", "b".repeat(31)),
                vec![
                    tag(&["d", &format!("read-state:{}", "b".repeat(31))]),
                    t_read_state.clone(),
                ],
                false,
            ),
            (
                "nip-rs duplicate d tag",
                nip_rs,
                read_state_d.clone(),
                vec![
                    tag(&["d", &read_state_d]),
                    tag(&["d", &read_state_d]),
                    t_read_state.clone(),
                ],
                false,
            ),
            (
                "nip-rs duplicate t tag",
                nip_rs,
                read_state_d.clone(),
                vec![
                    tag(&["d", &read_state_d]),
                    t_read_state.clone(),
                    t_read_state.clone(),
                ],
                false,
            ),
            (
                "nip-rs d tag differs from column",
                nip_rs,
                read_state_d.clone(),
                vec![
                    tag(&["d", &format!("read-state:{}", "c".repeat(32))]),
                    t_read_state.clone(),
                ],
                false,
            ),
            (
                "mesh-status",
                mesh,
                mesh_d.clone(),
                vec![tag(&["d", &mesh_d]), k_mesh.clone()],
                true,
            ),
            (
                // Containment semantics (`tags @>`) of the SQL predicate.
                "mesh-status k tag with extra element",
                mesh,
                mesh_d.clone(),
                vec![
                    tag(&["d", &mesh_d]),
                    tag(&["k", "buzz-mesh-status", "extra"]),
                ],
                true,
            ),
            (
                "mesh-status wrong d prefix",
                mesh,
                "buzz-mesh-member:purge-test".into(),
                vec![tag(&["d", "buzz-mesh-member:purge-test"]), k_mesh.clone()],
                false,
            ),
            (
                "mesh-status without k tag",
                mesh,
                mesh_d.clone(),
                vec![tag(&["d", &mesh_d])],
                false,
            ),
            (
                "mesh-status wrong k value",
                mesh,
                mesh_d.clone(),
                vec![tag(&["d", &mesh_d]), tag(&["k", "buzz-mesh-other"])],
                false,
            ),
            (
                "ordinary addressable",
                buzz_core::kind::KIND_PROJECT as u16,
                "retained-project".into(),
                vec![tag(&["d", "retained-project"])],
                false,
            ),
        ];

        // Store one event of this shape with one mention; return
        // (keys, id, created_at secs).
        let store = |label: &'static str, kind: u16, d_tag: String, tags: Vec<Vec<String>>| {
            let db = &db;
            async move {
                let keys = Keys::generate();
                let created_at = Timestamp::now().as_secs();
                let event = EventBuilder::new(Kind::Custom(kind), label)
                    .tags(
                        tags.iter()
                            .map(|tag| Tag::parse(tag.clone()).expect("tag"))
                            .collect::<Vec<_>>(),
                    )
                    .custom_created_at(Timestamp::from(created_at))
                    .sign_with_keys(&keys)
                    .expect("sign event");
                assert!(
                    db.replace_parameterized_event(Scope::Home(community), &event, &d_tag)
                        .await
                        .expect("store event")
                        .1,
                    "{label}: event must be stored"
                );
                let id = event.id.as_bytes().to_vec();
                sqlx::query(
                    "INSERT INTO event_mentions \
                     (community_id, pubkey_hex, event_id, event_created_at, channel_id, event_kind) \
                     SELECT community_id, $3, id, created_at, NULL, kind \
                     FROM events WHERE community_id = $1 AND id = $2",
                )
                .bind(community.as_uuid())
                .bind(&id)
                .bind("c".repeat(64))
                .execute(&db.pool)
                .await
                .expect("index mention");
                (keys, id, created_at)
            }
        };
        // (event rows, live event rows, mention rows) for one id.
        let state = |id: Vec<u8>| {
            let pool = db.pool.clone();
            async move {
                let (rows, live): (i64, i64) = sqlx::query_as(
                    "SELECT count(*), count(*) FILTER (WHERE deleted_at IS NULL) \
                     FROM events WHERE community_id=$1 AND id=$2",
                )
                .bind(community.as_uuid())
                .bind(&id)
                .fetch_one(&pool)
                .await
                .expect("count event rows");
                let mentions: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM event_mentions WHERE community_id=$1 AND event_id=$2",
                )
                .bind(community.as_uuid())
                .bind(&id)
                .fetch_one(&pool)
                .await
                .expect("count mentions");
                (rows, live, mentions)
            }
        };
        // A soft-deleted (non-purged) row keeps its mentions after a NIP-09
        // deletion, but a superseded head leaves with its mention rows.
        let expected = |purged: bool, mode: Delete| -> (i64, i64, i64) {
            match (purged, mode) {
                (true, _) => (0, 0, 0),
                (false, Delete::Replace) => (1, 0, 0),
                (false, _) => (1, 0, 1),
            }
        };

        for (label, kind, d_tag, tags, purged) in cases {
            for mode in [Delete::Coordinate, Delete::Id, Delete::Replace] {
                let (keys, id, created_at) = store(label, kind, d_tag.clone(), tags.clone()).await;
                let newer = EventBuilder::new(Kind::Custom(kind), format!("{label}-newer"))
                    .tags(
                        tags.iter()
                            .map(|tag| Tag::parse(tag.clone()).expect("tag"))
                            .collect::<Vec<_>>(),
                    )
                    .custom_created_at(Timestamp::from(created_at + 1))
                    .sign_with_keys(&keys)
                    .expect("sign newer event");
                let delete = || async {
                    match mode {
                        Delete::Replace => {
                            db.replace_parameterized_event(Scope::Home(community), &newer, &d_tag)
                                .await
                                .expect("replace")
                                .1
                        }
                        Delete::Coordinate => event::soft_delete_by_coordinate(
                            &db.pool,
                            community,
                            i32::from(kind),
                            &keys.public_key().to_bytes(),
                            &d_tag,
                            (created_at + 1) as i64,
                        )
                        .await
                        .expect("coordinate delete"),
                        Delete::Id => event::soft_delete_event_and_update_thread(
                            &db.pool, community, &id, None, None,
                        )
                        .await
                        .expect("id delete"),
                    }
                };
                assert!(
                    delete().await,
                    "{label}/{mode:?}: deletion must report success"
                );
                assert_eq!(
                    state(id.clone()).await,
                    expected(purged, mode),
                    "{label}/{mode:?}: app classification"
                );
                assert!(
                    !delete().await,
                    "{label}/{mode:?}: repeated deletion is a no-op"
                );
            }
        }

        // A mesh-status-shaped row whose `d_tag` column was never backfilled:
        // `kind = 30003 AND NULL LIKE … AND tags @> …` makes the purge
        // predicate NULL (a read-state row cannot: its tag/column EXISTS is
        // false). The id path must still
        // soft-delete it (the `COALESCE` in the generic soft delete), not
        // silently skip it. Coordinate deletes key on `d_tag`, so only the id
        // path can reach this row.
        let null_d_tag_row = || async {
            let (_, id, _) = store(
                "mesh-status with NULL d_tag column",
                mesh,
                mesh_d.clone(),
                vec![tag(&["d", &mesh_d]), k_mesh.clone()],
            )
            .await;
            sqlx::query("UPDATE events SET d_tag = NULL WHERE community_id=$1 AND id=$2")
                .bind(community.as_uuid())
                .bind(&id)
                .execute(&db.pool)
                .await
                .expect("clear d_tag column");
            id
        };
        let id = null_d_tag_row().await;
        assert!(
            event::soft_delete_event_and_update_thread(&db.pool, community, &id, None, None)
                .await
                .expect("id delete"),
            "NULL d_tag/Id: deletion must report success"
        );
        assert_eq!(
            state(id).await,
            expected(false, Delete::Id),
            "NULL d_tag/Id: app classification"
        );
    }

    /// A coordinate deletion racing a NIP-RS replacement must never leave a
    /// soft-deleted read-state row behind. The purge waits on the old head's
    /// row lock; the replacement commits a newer head that the purge's snapshot
    /// cannot see; the generic soft delete then runs on a fresh snapshot and
    /// must spare that head rather than soft-delete it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn coordinate_deletion_racing_nip_rs_replacement_never_soft_deletes_read_state() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
        use sqlx::postgres::PgConnectOptions;
        use std::str::FromStr;

        let db = setup_db().await;
        let community = CommunityId::from_uuid(make_community(&db.pool).await);
        let keys = Keys::generate();
        let d_tag = format!("read-state:{}", "d".repeat(32));
        let created_at = Timestamp::now().as_secs();
        let old_head = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_READ_STATE as u16),
            "old head",
        )
        .tags([
            Tag::parse(["d", d_tag.as_str()]).expect("d tag"),
            Tag::parse(["t", "read-state"]).expect("t tag"),
        ])
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(&keys)
        .expect("sign old head");
        assert!(
            db.replace_parameterized_event(Scope::Home(community), &old_head, &d_tag)
                .await
                .expect("store old head")
                .1
        );
        let old_id = old_head.id.as_bytes().to_vec();
        let new_id = vec![0x5a_u8; 32];

        // The replacement: insert a newer head (still at or before the
        // tombstone), hard-delete the old head, and hold the transaction open.
        let mut replacement = db.pool.begin().await.expect("begin replacement");
        sqlx::query(
            "INSERT INTO events \
             (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id, d_tag) \
             SELECT community_id, $3, pubkey, created_at + interval '1 second', kind, tags, \
                    'new head', sig, channel_id, d_tag \
             FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(&old_id)
        .bind(&new_id)
        .execute(&mut *replacement)
        .await
        .expect("insert new head");
        sqlx::query("DELETE FROM events WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(&old_id)
            .execute(&mut *replacement)
            .await
            .expect("delete old head");

        let database_url =
            std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| TEST_DB_URL.into());
        let application_name = format!("nip-rs-race-{}", Uuid::new_v4().simple());
        let deleter_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(
                PgConnectOptions::from_str(&database_url)
                    .expect("parse test database URL")
                    .application_name(&application_name),
            )
            .await
            .expect("connect deleter pool");
        let pubkey = keys.public_key().to_bytes();
        let deletion = tokio::spawn({
            let d_tag = d_tag.clone();
            async move {
                event::soft_delete_by_coordinate(
                    &deleter_pool,
                    community,
                    buzz_core::kind::KIND_READ_STATE as i32,
                    &pubkey,
                    &d_tag,
                    (created_at + 5) as i64,
                )
                .await
            }
        });

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                     WHERE datname = current_database() AND application_name = $1 \
                       AND wait_event_type = 'Lock')",
                )
                .bind(&application_name)
                .fetch_one(&db.pool)
                .await
                .expect("inspect deleter lock");
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("deletion reached the old head's row lock");

        replacement.commit().await.expect("commit replacement");
        deletion
            .await
            .expect("join deletion")
            .expect("coordinate delete");

        let rows: Vec<(Vec<u8>, bool)> = sqlx::query_as(
            "SELECT id, deleted_at IS NOT NULL FROM events \
             WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_READ_STATE as i32)
        .bind(keys.public_key().to_bytes().as_slice())
        .bind(&d_tag)
        .fetch_all(&db.pool)
        .await
        .expect("read coordinate rows");
        assert_eq!(
            rows,
            vec![(new_id, false)],
            "the racing head is spared and no soft-deleted read-state row remains"
        );
    }
}
