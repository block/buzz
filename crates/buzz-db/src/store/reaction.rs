//! Reaction persistence.
//!
//! One reaction per user per emoji per event. Soft-delete via removed_at.

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use nostr::Event;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::CommunityTx;
use crate::{
    error::Result,
    event::{insert_event_with_thread_metadata_tx, ThreadMetadataParams},
    Db, Scope, HOME_CHANNEL_ID,
};
use buzz_core::{CommunityId, StoredEvent};

// -- Public structs -----------------------------------------------------------

/// Result of atomically inserting a kind:7 reaction event and its reaction row.
#[derive(Debug)]
pub enum ReactionEventInsertOutcome {
    /// Target event was absent in this community, or was soft-deleted. No writes committed.
    TargetMissing,
    /// The active `(target, actor, emoji)` reaction already exists. No event was stored.
    Duplicate,
    /// Reaction row and event transaction committed.
    Inserted {
        /// Stored reaction event.
        stored_event: Box<StoredEvent>,
        /// Whether the event row itself was newly inserted.
        was_inserted: bool,
        /// Whether this write added the derived recipient's `event_mentions`
        /// row; `false` when a literal `p` tag or an earlier write had already
        /// indexed it, or the event row already existed.
        derived_recipient_inserted: bool,
    },
}

/// A grouped set of reactions for a single emoji on an event.
#[derive(Debug, Clone)]
pub struct ReactionGroup {
    /// The emoji character or shortcode used in this reaction group.
    pub emoji: String,
    /// Total number of active reactions with this emoji.
    pub count: i64,
    /// Individual users who reacted with this emoji.
    pub users: Vec<ReactionUser>,
}

/// A single user who reacted with a given emoji.
#[derive(Debug, Clone)]
pub struct ReactionUser {
    /// Compressed 33-byte public key of the reacting user.
    pub pubkey: Vec<u8>,
    /// Optional display name resolved from the users table.
    pub display_name: Option<String>,
    /// Nostr event ID of the kind:7 reaction event (raw bytes), if present.
    /// Clients use this to build signed kind:5 deletion events for reaction removal.
    pub reaction_event_id: Option<Vec<u8>>,
}

/// Bulk reaction entry for embedding in message lists.
#[derive(Debug, Clone)]
pub struct BulkReactionEntry {
    /// The event this reaction entry belongs to.
    pub event_id: Vec<u8>,
    /// Partition key timestamp for the event.
    pub event_created_at: DateTime<Utc>,
    /// Emoji + count summaries for this event.
    pub reactions: Vec<ReactionSummary>,
}

/// Emoji + count summary (no user list) for bulk fetches.
#[derive(Debug, Clone)]
pub struct ReactionSummary {
    /// The emoji character or shortcode.
    pub emoji: String,
    /// Number of active reactions with this emoji.
    pub count: i64,
}

/// Active reaction row metadata for a specific actor + emoji + target tuple.
#[derive(Debug, Clone)]
pub struct ActiveReactionRecord {
    /// Nostr event ID of the reaction event, if this row came from a real kind:7 event.
    pub reaction_event_id: Option<Vec<u8>>,
}

// -- Write operations ---------------------------------------------------------

const ADD_REACTION_SQL: &str = r#"
        INSERT INTO reactions (community_id, event_created_at, event_id, pubkey, emoji, reaction_event_id, channel_id)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT (community_id, event_created_at, event_id, pubkey, emoji) DO UPDATE SET
            created_at = NOW(),
            removed_at = NULL,
            reaction_event_id = COALESCE(EXCLUDED.reaction_event_id, reactions.reaction_event_id),
            channel_id = EXCLUDED.channel_id
        WHERE reactions.removed_at IS NOT NULL
        "#;

/// Narrowing of a reaction read by the channel stored on the row.
///
/// Rows written before the `channel_id` column existed hold NULL until a
/// backfill fills them, so every read keeps matching NULL. A row of a
/// channel-less target holds [`HOME_CHANNEL_ID`].
#[derive(Debug, Clone, Copy)]
pub struct ChannelNarrowing {
    /// Match rows of every channel.
    any: bool,
    /// The channel to match when `any` is false.
    channel: Uuid,
}

impl ChannelNarrowing {
    /// A channel scope narrows to its channel, a home scope to the home
    /// channel id. Any other community scope finds rows by event id alone.
    pub fn from_scope(scope: &Scope) -> Self {
        match scope {
            Scope::Channel(_, channel) => Self {
                any: false,
                channel: *channel,
            },
            Scope::Home(_) => Self {
                any: false,
                channel: HOME_CHANNEL_ID,
            },
            _ => Self {
                any: true,
                channel: HOME_CHANNEL_ID,
            },
        }
    }
}

/// Add (or re-activate) a reaction inside an existing transaction.
///
/// `channel_id` is the target event's channel as stored on the target row,
/// `None` when it has none; the row stores [`HOME_CHANNEL_ID`] for `None`. The
/// only caller reads it from the target inside the same transaction, so no
/// caller-supplied scope can set it.
///
/// Three cases:
/// (a) New reaction (no existing row): INSERT succeeds, `rows_affected` = 1, `true`.
/// (b) Reactivating (row exists, `removed_at IS NOT NULL`): the WHERE matches and the
///     UPDATE fires, `rows_affected` = 1, `true`. The channel is written again, so an
///     old row without one is repaired.
/// (c) Active duplicate (row exists, `removed_at IS NULL`): the WHERE fails and nothing
///     changes, `rows_affected` = 0, `false`. The caller short-circuits and does not
///     store the event.
async fn add_reaction_tx(
    tx: &mut CommunityTx,
    channel_id: Option<Uuid>,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    pubkey: &[u8],
    emoji: &str,
    reaction_event_id: Option<&[u8]>,
) -> Result<bool> {
    let community = tx.community();
    let result = sqlx::query(ADD_REACTION_SQL)
        .bind(community.as_uuid())
        .bind(event_created_at)
        .bind(event_id)
        .bind(pubkey)
        .bind(emoji)
        .bind(reaction_event_id)
        .bind(channel_id.unwrap_or(HOME_CHANNEL_ID))
        .execute(tx.conn())
        .await?;

    Ok(result.rows_affected() != 0)
}

/// Atomically insert a kind:7 reaction event and its reaction row.
///
/// Ordering is load-bearing: resolve target, upsert/reactivate the reaction row,
/// check `rows_affected`, lock the target `FOR KEY SHARE`, then insert the
/// kind:7 event. Active duplicates return before event insertion so duplicate
/// reactions never store a duplicate kind:7.
///
/// `derived_recipient` is the target's effective author. A newly stored
/// reaction is indexed in `event_mentions` under it, in the same transaction,
/// so `#p` reads find the reaction without a `p` tag. The returned event
/// carries it in `derived_recipients`.
#[allow(clippy::too_many_arguments)]
pub async fn insert_reaction_event_with_thread_metadata(
    pool: &PgPool,
    community_id: CommunityId,
    reaction_event: &Event,
    channel_id: Option<Uuid>,
    thread_meta: Option<ThreadMetadataParams<'_>>,
    target_event_id: &[u8],
    actor_pubkey: &[u8],
    emoji: &str,
    derived_recipient: &[u8],
) -> Result<ReactionEventInsertOutcome> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::channel_or_home(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let outcome = insert_reaction_event_in_transaction(
        &mut tx,
        reaction_event,
        channel_id,
        thread_meta,
        target_event_id,
        actor_pubkey,
        emoji,
        derived_recipient,
    )
    .await?;
    match outcome {
        ReactionEventInsertOutcome::Inserted { .. } => tx.commit().await?,
        ReactionEventInsertOutcome::TargetMissing | ReactionEventInsertOutcome::Duplicate => {
            tx.rollback().await?
        }
    }
    Ok(outcome)
}

/// The body of [`insert_reaction_event_with_thread_metadata`] on a caller-owned
/// transaction. The caller commits an `Inserted` outcome and rolls back the
/// others.
///
/// Lock order: the reaction row (the child) first, then the target event
/// `FOR KEY SHARE`, then the kind:7 event and its metadata. A user-deletion
/// content batch locks reaction rows before events too, so neither side holds
/// the event while it waits for a reaction row. The lock makes the batch wait
/// for this write and then see its reaction, or run first and make this
/// write report `TargetMissing`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_reaction_event_in_transaction(
    tx: &mut CommunityTx,
    reaction_event: &Event,
    channel_id: Option<Uuid>,
    thread_meta: Option<ThreadMetadataParams<'_>>,
    target_event_id: &[u8],
    actor_pubkey: &[u8],
    emoji: &str,
    derived_recipient: &[u8],
) -> Result<ReactionEventInsertOutcome> {
    let community_id = tx.community();
    let target_row = sqlx::query(
        "SELECT created_at, channel_id FROM events \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(target_event_id)
    .fetch_optional(tx.conn())
    .await?;

    let Some(target_row) = target_row else {
        return Ok(ReactionEventInsertOutcome::TargetMissing);
    };
    let target_created_at: DateTime<Utc> = target_row.get("created_at");
    // The reaction row lives in the channel of the event it reacts to.
    let target_channel: Option<Uuid> = target_row.try_get("channel_id")?;

    // New / re-activate / active-duplicate semantics: see `add_reaction_tx`.
    let reaction_inserted = add_reaction_tx(
        tx,
        target_channel,
        target_event_id,
        target_created_at,
        actor_pubkey,
        emoji,
        Some(reaction_event.id.as_bytes()),
    )
    .await?;

    if !reaction_inserted {
        return Ok(ReactionEventInsertOutcome::Duplicate);
    }

    // The target was resolved without a lock, and a content batch may have
    // erased it since. Lock it now that the reaction row is written, and
    // refuse a target that is gone.
    if !crate::store::reference_check::lock_event(
        tx.conn(),
        community_id,
        target_event_id,
        target_created_at,
        true,
    )
    .await?
    {
        return Ok(ReactionEventInsertOutcome::TargetMissing);
    }

    crate::event::acquire_canvas_event_write_lock_if_needed(tx, reaction_event, channel_id).await?;
    let (stored_event, was_inserted) =
        insert_event_with_thread_metadata_tx(tx, reaction_event, channel_id, thread_meta).await?;

    let derived_recipient_hex = hex::encode(derived_recipient);
    let mut derived_recipient_inserted = false;
    if was_inserted {
        crate::insert_mentions_in_transaction(tx, reaction_event, channel_id).await?;
        derived_recipient_inserted = insert_derived_recipient_mention(
            tx,
            reaction_event,
            channel_id,
            &derived_recipient_hex,
        )
        .await?;
    }

    Ok(ReactionEventInsertOutcome::Inserted {
        stored_event: Box::new(stored_event.with_derived_recipients(vec![derived_recipient_hex])),
        was_inserted,
        derived_recipient_inserted,
    })
}

/// Index `reaction_event` under `recipient_hex` in `event_mentions`, with the
/// arrival and thread root every mention row carries, and stage it for the
/// per-user mentions index when newly added. Returns whether a row was added;
/// a literal `p` tag naming the same pubkey already added it.
async fn insert_derived_recipient_mention(
    tx: &mut CommunityTx,
    reaction_event: &Event,
    channel_id: Option<Uuid>,
    recipient_hex: &str,
) -> Result<bool> {
    let recipient = recipient_hex.to_ascii_lowercase();
    let inserted = crate::runtime::insert_mention_rows_in_transaction(
        tx,
        reaction_event,
        channel_id,
        std::slice::from_ref(&recipient),
    )
    .await?;
    if inserted != 0 {
        crate::user_mentions::stage_add_recipients(tx, reaction_event, channel_id, [recipient])
            .await?;
    }
    Ok(inserted != 0)
}

/// The pubkeys `event_mentions` indexes reaction `reaction_event_id` under:
/// its `p` tags and its target's effective author, as `#p` reads match it.
/// Read on the writer, so a reaction another relay node just stored is found.
pub async fn get_reaction_recipients(
    pool: &PgPool,
    community: CommunityId,
    reaction_event_id: &[u8],
) -> Result<Vec<String>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    let recipients = sqlx::query_scalar(
        "SELECT pubkey_hex FROM event_mentions \
         WHERE community_id = $1 AND event_id = $2 AND event_kind = 7",
    )
    .bind(community.as_uuid())
    .bind(reaction_event_id)
    .fetch_all(&mut *connection)
    .await?;
    Ok(recipients)
}

/// Soft-delete a reaction by setting `removed_at`.
///
/// Returns `true` if a row was updated, `false` if not found or already removed.
pub async fn remove_reaction(
    pool: &PgPool,
    community: CommunityId,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    pubkey: &[u8],
    emoji: &str,
) -> Result<bool> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Community(community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE reactions
        SET removed_at = NOW()
        WHERE community_id = $1
          AND event_created_at = $2
          AND event_id = $3
          AND pubkey = $4
          AND emoji = $5
          AND removed_at IS NULL
        "#,
    )
    .bind(community.as_uuid())
    .bind(event_created_at)
    .bind(event_id)
    .bind(pubkey)
    .bind(emoji)
    .execute(tx.conn())
    .await?;

    tx.commit().await?;

    Ok(result.rows_affected() > 0)
}

/// Soft-delete a reaction by the reaction event's own ID.
///
/// Returns `true` if a row was updated, `false` if not found or already removed.
pub async fn remove_reaction_by_source_event_id(
    pool: &PgPool,
    community: CommunityId,
    reaction_event_id: &[u8],
) -> Result<bool> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Community(community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE reactions
        SET removed_at = NOW()
        WHERE community_id = $1
          AND reaction_event_id = $2
          AND removed_at IS NULL
        "#,
    )
    .bind(community.as_uuid())
    .bind(reaction_event_id)
    .execute(tx.conn())
    .await?;

    tx.commit().await?;

    Ok(result.rows_affected() > 0)
}

/// Look up the active reaction row for one actor + emoji + target tuple.
pub async fn get_active_reaction_record(
    pool: &PgPool,
    community: CommunityId,
    narrowing: ChannelNarrowing,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    pubkey: &[u8],
    emoji: &str,
) -> Result<Option<ActiveReactionRecord>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let row = sqlx::query(
        r#"
        SELECT reaction_event_id
        FROM reactions
        WHERE community_id = $1
          AND event_id = $2
          AND event_created_at = $3
          AND pubkey = $4
          AND emoji = $5
          AND removed_at IS NULL
          AND ($6 OR channel_id IS NULL OR channel_id = $7)
        LIMIT 1
        "#,
    )
    .bind(community.as_uuid())
    .bind(event_id)
    .bind(event_created_at)
    .bind(pubkey)
    .bind(emoji)
    .bind(narrowing.any)
    .bind(narrowing.channel)
    .fetch_optional(&mut *connection)
    .await?;

    row.map(|row| -> Result<ActiveReactionRecord> {
        Ok(ActiveReactionRecord {
            reaction_event_id: row.try_get("reaction_event_id")?,
        })
    })
    .transpose()
}

/// Backfill the source event ID on an active reaction row.
///
/// Called after the kind:7 event is created and stored, to link the
/// reaction row to its source event. Returns `true` if the row was updated.
pub async fn set_reaction_event_id(
    pool: &PgPool,
    community: CommunityId,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    pubkey: &[u8],
    emoji: &str,
    reaction_event_id: &[u8],
) -> Result<bool> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Community(community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE reactions
        SET reaction_event_id = $1
        WHERE community_id = $2
          AND event_created_at = $3
          AND event_id = $4
          AND pubkey = $5
          AND emoji = $6
          AND removed_at IS NULL
        "#,
    )
    .bind(reaction_event_id)
    .bind(community.as_uuid())
    .bind(event_created_at)
    .bind(event_id)
    .bind(pubkey)
    .bind(emoji)
    .execute(tx.conn())
    .await?;

    tx.commit().await?;

    Ok(result.rows_affected() > 0)
}

// -- Read operations ----------------------------------------------------------

/// Get all active reactions for an event, grouped by emoji.
///
/// Returns one [`ReactionGroup`] per emoji, each containing the list of reacting
/// user pubkeys. Display names are NOT resolved here -- callers should enrich via
/// scoped user lookups if needed.
///
/// `cursor` is reserved for future keyset pagination (currently unused).
pub async fn get_reactions(
    pool: &PgPool,
    community: CommunityId,
    narrowing: ChannelNarrowing,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    limit: u32,
    _cursor: Option<&str>,
) -> Result<Vec<ReactionGroup>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    // Two-step query: first get the limited set of distinct emoji groups,
    // then fetch all rows for those groups. This ensures `limit` applies to
    // emoji groups (the API contract), not raw rows — so one busy emoji
    // cannot consume the entire page and hide other groups.
    let rows = sqlx::query(
        r#"
        SELECT r.emoji, r.pubkey, r.reaction_event_id
        FROM reactions r
        INNER JOIN (
            SELECT DISTINCT emoji
            FROM reactions
            WHERE community_id = $1
              AND event_id = $2
              AND event_created_at = $3
              AND removed_at IS NULL
              AND ($5 OR channel_id IS NULL OR channel_id = $6)
            ORDER BY emoji
            LIMIT $4
        ) g ON g.emoji = r.emoji
        WHERE r.community_id = $1
          AND r.event_id = $2
          AND r.event_created_at = $3
          AND r.removed_at IS NULL
          AND ($5 OR r.channel_id IS NULL OR r.channel_id = $6)
        ORDER BY r.emoji, r.created_at
        "#,
    )
    .bind(community.as_uuid())
    .bind(event_id)
    .bind(event_created_at)
    .bind(limit as i64)
    .bind(narrowing.any)
    .bind(narrowing.channel)
    .fetch_all(&mut *connection)
    .await?;

    // Group individual rows by emoji in Rust.
    let mut groups: Vec<ReactionGroup> = Vec::new();
    let mut current_emoji: Option<String> = None;
    let mut current_users: Vec<ReactionUser> = Vec::new();

    for row in &rows {
        let emoji: String = row.try_get("emoji")?;
        let pubkey: Vec<u8> = row.try_get("pubkey")?;
        let reaction_event_id: Option<Vec<u8>> = row.try_get("reaction_event_id")?;

        if current_emoji.as_ref() != Some(&emoji) {
            if let Some(prev_emoji) = current_emoji.take() {
                let count = current_users.len() as i64;
                groups.push(ReactionGroup {
                    emoji: prev_emoji,
                    count,
                    users: std::mem::take(&mut current_users),
                });
            }
            current_emoji = Some(emoji);
        }

        current_users.push(ReactionUser {
            pubkey,
            display_name: None,
            reaction_event_id,
        });
    }

    // Flush the final group.
    if let Some(emoji) = current_emoji {
        let count = current_users.len() as i64;
        groups.push(ReactionGroup {
            emoji,
            count,
            users: current_users,
        });
    }

    Ok(groups)
}

/// Batch-fetch emoji counts for a set of (event_id, event_created_at) pairs.
///
/// Returns one [`BulkReactionEntry`] per input pair that has at least one
/// active reaction. Pairs with no reactions are omitted.
pub async fn get_reactions_bulk(
    pool: &PgPool,
    community: CommunityId,
    narrowing: ChannelNarrowing,
    event_ids: &[(&[u8], DateTime<Utc>)],
) -> Result<Vec<BulkReactionEntry>> {
    if event_ids.is_empty() {
        return Ok(Vec::new());
    }

    // Run one query per event. For typical message-list sizes (<=100 events)
    // this is acceptable; a single-query approach with dynamic IN clauses over
    // composite keys can be added later if needed.
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    let mut entries = Vec::new();

    for (event_id, event_created_at) in event_ids {
        let rows = sqlx::query(
            r#"
            SELECT emoji, COUNT(*) AS count
            FROM reactions
            WHERE community_id = $1
              AND event_id = $2
              AND event_created_at = $3
              AND removed_at IS NULL
              AND ($4 OR channel_id IS NULL OR channel_id = $5)
            GROUP BY emoji
            ORDER BY emoji
            "#,
        )
        .bind(community.as_uuid())
        .bind(*event_id)
        .bind(event_created_at)
        .bind(narrowing.any)
        .bind(narrowing.channel)
        .fetch_all(&mut *connection)
        .await?;

        if rows.is_empty() {
            continue;
        }

        let mut reactions = Vec::with_capacity(rows.len());
        for row in rows {
            let emoji: String = row.try_get("emoji")?;
            let count: i64 = row.try_get("count")?;
            reactions.push(ReactionSummary { emoji, count });
        }

        entries.push(BulkReactionEntry {
            event_id: event_id.to_vec(),
            event_created_at: *event_created_at,
            reactions,
        });
    }

    Ok(entries)
}

// -- Db API -------------------------------------------------------------------

impl Db {
    /// Atomically insert a kind:7 reaction event and its reaction row.
    ///
    /// Scope: [`Scope::Channel`] with the reaction event's channel, or
    /// [`Scope::Home`] when it has none. The event is written in that channel.
    /// A cross-scope read: the target event is looked up by id, and
    /// `thread_meta` names its own parent rows, in whatever channel they are.
    /// It also writes one mention row per p-tagged user ([`Scope::User`]).
    #[allow(clippy::too_many_arguments)]
    #[datastore_span(
        name = "insert_reaction_event_with_thread_metadata",
        system = "postgresql"
    )]
    pub async fn insert_reaction_event_with_thread_metadata(
        &self,
        scope: Scope,
        event: &nostr::Event,
        thread_meta: Option<ThreadMetadataParams<'_>>,
        target_event_id: &[u8],
        actor_pubkey: &[u8],
        emoji: &str,
        derived_recipient: &[u8],
    ) -> Result<ReactionEventInsertOutcome> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        crate::reaction::insert_reaction_event_with_thread_metadata(
            &self.pool,
            community_id,
            event,
            channel_id,
            thread_meta,
            target_event_id,
            actor_pubkey,
            emoji,
            derived_recipient,
        )
        .await
    }

    /// The pubkeys reaction `reaction_event_id` is indexed under for `#p`.
    #[datastore_span(name = "get_reaction_recipients", system = "postgresql")]
    pub async fn get_reaction_recipients(
        &self,
        community: CommunityId,
        reaction_event_id: &[u8],
    ) -> Result<Vec<String>> {
        crate::reaction::get_reaction_recipients(&self.pool, community, reaction_event_id).await
    }

    /// Soft-delete a reaction.
    ///
    /// Scope: any community scope (lookup by target event id, cross-scope).
    /// The row's key fixes its place, so the channel does not narrow the
    /// update. Pass the target event's [`Scope::Channel`], or [`Scope::Home`]
    /// when it has none.
    #[datastore_span(name = "remove_reaction", system = "postgresql")]
    pub async fn remove_reaction(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: DateTime<Utc>,
        pubkey: &[u8],
        emoji: &str,
    ) -> Result<bool> {
        let community = scope.community_key()?;
        crate::reaction::remove_reaction(
            &self.pool,
            community,
            event_id,
            event_created_at,
            pubkey,
            emoji,
        )
        .await
    }

    /// Soft-delete a reaction by its source event ID.
    ///
    /// Scope: any community scope (lookup by reaction event id, cross-scope).
    /// Pass the most specific scope the caller knows.
    #[datastore_span(name = "remove_reaction_by_source_event_id", system = "postgresql")]
    pub async fn remove_reaction_by_source_event_id(
        &self,
        scope: Scope,
        reaction_event_id: &[u8],
    ) -> Result<bool> {
        let community = scope.community_key()?;
        crate::reaction::remove_reaction_by_source_event_id(
            &self.pool,
            community,
            reaction_event_id,
        )
        .await
    }

    /// Look up the active reaction row for one actor + emoji + target tuple.
    ///
    /// Scope: any community scope (lookup by target event id). A
    /// [`Scope::Channel`] or [`Scope::Home`] also narrows to rows stored with
    /// that channel (or the home channel id); rows with no stored channel yet
    /// always match. Pass the target event's scope.
    #[datastore_span(name = "get_active_reaction_record", system = "postgresql")]
    pub async fn get_active_reaction_record(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: DateTime<Utc>,
        pubkey: &[u8],
        emoji: &str,
    ) -> Result<Option<crate::reaction::ActiveReactionRecord>> {
        let community = scope.community_key()?;
        crate::reaction::get_active_reaction_record(
            &self.pool,
            community,
            crate::reaction::ChannelNarrowing::from_scope(&scope),
            event_id,
            event_created_at,
            pubkey,
            emoji,
        )
        .await
    }

    /// Backfill the source event ID on an active reaction row.
    ///
    /// Scope: any community scope (lookup by target event id, cross-scope).
    /// The row's key fixes its place, so the channel does not narrow the
    /// update. Pass the target event's [`Scope::Channel`], or [`Scope::Home`]
    /// when it has none.
    #[datastore_span(name = "set_reaction_event_id", system = "postgresql")]
    pub async fn set_reaction_event_id(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: DateTime<Utc>,
        pubkey: &[u8],
        emoji: &str,
        reaction_event_id: &[u8],
    ) -> Result<bool> {
        let community = scope.community_key()?;
        crate::reaction::set_reaction_event_id(
            &self.pool,
            community,
            event_id,
            event_created_at,
            pubkey,
            emoji,
            reaction_event_id,
        )
        .await
    }

    /// Get all active reactions for an event, grouped by emoji.
    ///
    /// Scope: any community scope (lookup by target event id). A
    /// [`Scope::Channel`] or [`Scope::Home`] also narrows to rows stored with
    /// that channel (or the home channel id); rows with no stored channel yet
    /// always match. Pass the target event's scope.
    #[datastore_span(name = "get_reactions", system = "postgresql")]
    pub async fn get_reactions(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: DateTime<Utc>,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<Vec<crate::reaction::ReactionGroup>> {
        let community = scope.community_key()?;
        crate::reaction::get_reactions(
            &self.pool,
            community,
            crate::reaction::ChannelNarrowing::from_scope(&scope),
            event_id,
            event_created_at,
            limit,
            cursor,
        )
        .await
    }

    /// Batch-fetch emoji counts for a set of (event_id, event_created_at) pairs.
    ///
    /// Scope: any community scope (lookup by event ids that may span
    /// channels, cross-scope). A [`Scope::Channel`] or [`Scope::Home`] also
    /// narrows to rows stored with that channel, as in `get_reactions`; pass
    /// the whole-community scope for event ids from several channels.
    #[datastore_span(name = "get_reactions_bulk", system = "postgresql")]
    pub async fn get_reactions_bulk(
        &self,
        scope: Scope,
        event_ids: &[(&[u8], DateTime<Utc>)],
    ) -> Result<Vec<crate::reaction::BulkReactionEntry>> {
        let community = scope.community_key()?;
        crate::reaction::get_reactions_bulk(
            &self.pool,
            community,
            crate::reaction::ChannelNarrowing::from_scope(&scope),
            event_ids,
        )
        .await
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::test_support::ScratchDb;
    use crate::{
        error::DbError,
        event::{get_event_by_id, insert_event},
    };
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1

    async fn setup_pool() -> PgPool {
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_owned());

        PgPool::connect(&database_url)
            .await
            .expect("connect to test DB")
    }

    async fn make_test_community(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        let host = format!("reaction-test-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert test community");
        id
    }

    async fn make_test_channel(pool: &PgPool, community_id: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, created_by) VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(community_id)
        .bind(format!("reaction-test-channel-{}", id.simple()))
        .bind(vec![7_u8; 32])
        .execute(pool)
        .await
        .expect("insert test channel");
        id
    }

    async fn install_mention_failure_injection(pool: &PgPool) {
        sqlx::query(
            "CREATE FUNCTION reject_test_mention() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'injected mention failure'; END; \
             $$ LANGUAGE plpgsql",
        )
        .execute(pool)
        .await
        .expect("create failure function");
        sqlx::query(
            "CREATE TRIGGER reject_test_mention BEFORE INSERT ON event_mentions \
             FOR EACH ROW EXECUTE FUNCTION reject_test_mention()",
        )
        .execute(pool)
        .await
        .expect("install failure injection");
    }

    fn make_text_event(content: &str) -> nostr::Event {
        EventBuilder::new(Kind::Custom(9), content)
            .sign_with_keys(&Keys::generate())
            .expect("sign text event")
    }

    fn make_reaction_event(keys: &Keys, target_id_hex: &str, emoji: &str) -> nostr::Event {
        let nonce = Uuid::new_v4().to_string();
        EventBuilder::new(Kind::Custom(7), emoji)
            .tags(vec![
                Tag::parse(["e", target_id_hex]).expect("reaction e tag"),
                Tag::parse(["nonce", nonce.as_str()]).expect("nonce tag"),
            ])
            .sign_with_keys(keys)
            .expect("sign reaction event")
    }

    fn make_reaction_event_with_mention(
        keys: &Keys,
        target_id_hex: &str,
        emoji: &str,
        mentioned_pubkey_hex: &str,
    ) -> nostr::Event {
        let nonce = Uuid::new_v4().to_string();
        EventBuilder::new(Kind::Custom(7), emoji)
            .tags(vec![
                Tag::parse(["e", target_id_hex]).expect("reaction e tag"),
                Tag::parse(["p", mentioned_pubkey_hex]).expect("reaction p tag"),
                Tag::parse(["nonce", nonce.as_str()]).expect("nonce tag"),
            ])
            .sign_with_keys(keys)
            .expect("sign reaction event")
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_single_tx_stores_wrapped_max_shortcode() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let target = make_text_event("long custom emoji target");
        insert_event(&pool, community, &target, None)
            .await
            .expect("insert target");

        let actor = Keys::generate();
        let emoji = format!(":{}:", "a".repeat(64));
        let reaction = make_reaction_event(&actor, &target.id.to_hex(), &emoji);
        let outcome = insert_reaction_event_with_thread_metadata(
            &pool,
            community,
            &reaction,
            None,
            None,
            target.id.as_bytes(),
            &actor.public_key().to_bytes(),
            &emoji,
            &target.pubkey.to_bytes(),
        )
        .await
        .expect("store wrapped 64-character shortcode");

        assert!(matches!(
            outcome,
            ReactionEventInsertOutcome::Inserted {
                was_inserted: true,
                ..
            }
        ));
        assert_eq!(emoji.chars().count(), 66);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_single_tx_duplicate_short_circuit_stores_no_event() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let target = make_text_event("reaction target");
        insert_event(&pool, community, &target, None)
            .await
            .expect("insert target");

        let actor = Keys::generate();
        let actor_pubkey = actor.public_key().to_bytes();
        let target_hex = target.id.to_hex();
        let first = make_reaction_event(&actor, &target_hex, "👍");
        let second = make_reaction_event(&actor, &target_hex, "👍");

        let first_outcome = insert_reaction_event_with_thread_metadata(
            &pool,
            community,
            &first,
            None,
            None,
            target.id.as_bytes(),
            &actor_pubkey,
            "👍",
            &target.pubkey.to_bytes(),
        )
        .await
        .expect("first reaction insert");
        assert!(matches!(
            first_outcome,
            ReactionEventInsertOutcome::Inserted {
                was_inserted: true,
                ..
            }
        ));

        let duplicate = insert_reaction_event_with_thread_metadata(
            &pool,
            community,
            &second,
            None,
            None,
            target.id.as_bytes(),
            &actor_pubkey,
            "👍",
            &target.pubkey.to_bytes(),
        )
        .await
        .expect("duplicate reaction insert");
        assert!(matches!(duplicate, ReactionEventInsertOutcome::Duplicate));

        let duplicate_event = get_event_by_id(&pool, community, second.id.as_bytes())
            .await
            .expect("lookup duplicate reaction event");
        assert!(
            duplicate_event.is_none(),
            "active duplicate reaction must short-circuit before storing kind:7 event"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_single_tx_cross_community_target_rejected() {
        let pool = setup_pool().await;
        let community_a = CommunityId::from_uuid(make_test_community(&pool).await);
        let community_b = CommunityId::from_uuid(make_test_community(&pool).await);
        let target = make_text_event("community A target only");
        insert_event(&pool, community_a, &target, None)
            .await
            .expect("insert target in A");

        let actor = Keys::generate();
        let actor_pubkey = actor.public_key().to_bytes();
        let reaction = make_reaction_event(&actor, &target.id.to_hex(), "👍");

        let outcome = insert_reaction_event_with_thread_metadata(
            &pool,
            community_b,
            &reaction,
            None,
            None,
            target.id.as_bytes(),
            &actor_pubkey,
            "👍",
            &target.pubkey.to_bytes(),
        )
        .await
        .expect("cross-community reaction attempt");
        assert!(matches!(outcome, ReactionEventInsertOutcome::TargetMissing));

        assert!(
            get_event_by_id(&pool, community_b, reaction.id.as_bytes())
                .await
                .expect("lookup B reaction event")
                .is_none(),
            "reaction event must not store when target exists only in another community"
        );
        assert!(
            crate::reaction::get_active_reaction_record(
                &pool,
                community_b,
                crate::reaction::ChannelNarrowing::from_scope(&Scope::Community(community_b)),
                target.id.as_bytes(),
                DateTime::from_timestamp(target.created_at.as_secs() as i64, 0).unwrap(),
                &actor_pubkey,
                "👍",
            )
            .await
            .expect("lookup B reaction row")
            .is_none(),
            "reaction row must not be inserted for cross-community target miss"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_single_tx_event_insert_failure_rolls_back_reaction() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let target = make_text_event("rollback target");
        insert_event(&pool, community, &target, None)
            .await
            .expect("insert target");

        let actor = Keys::generate();
        let actor_pubkey = actor.public_key().to_bytes();
        let target_hex = target.id.to_hex();
        let bad_reaction = EventBuilder::new(Kind::Custom(20000), "👍")
            .tags(vec![
                Tag::parse(["e", target_hex.as_str()]).expect("reaction e tag")
            ])
            .sign_with_keys(&actor)
            .expect("sign ephemeral reaction-shaped event");
        let target_created_at = DateTime::from_timestamp(target.created_at.as_secs() as i64, 0)
            .expect("target timestamp");

        let err = insert_reaction_event_with_thread_metadata(
            &pool,
            community,
            &bad_reaction,
            None,
            None,
            target.id.as_bytes(),
            &actor_pubkey,
            "👍",
            &target.pubkey.to_bytes(),
        )
        .await
        .expect_err("ephemeral event insert must fail after reaction upsert attempt");
        assert!(matches!(err, DbError::EphemeralEventRejected(20000)));

        assert!(
            crate::reaction::get_active_reaction_record(
                &pool,
                community,
                crate::reaction::ChannelNarrowing::from_scope(&Scope::Community(community)),
                target.id.as_bytes(),
                target_created_at,
                &actor_pubkey,
                "👍",
            )
            .await
            .expect("lookup reaction row after rollback")
            .is_none(),
            "transaction rollback must remove the reaction row when event insert fails"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_single_tx_reactivates_soft_deleted_reaction() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let target = make_text_event("reactivation target");
        insert_event(&pool, community, &target, None)
            .await
            .expect("insert target");

        let actor = Keys::generate();
        let actor_pubkey = actor.public_key().to_bytes();
        let target_hex = target.id.to_hex();
        let target_created_at = DateTime::from_timestamp(target.created_at.as_secs() as i64, 0)
            .expect("target timestamp");
        let first = make_reaction_event(&actor, &target_hex, "👍");
        let second = make_reaction_event(&actor, &target_hex, "👍");

        assert!(matches!(
            insert_reaction_event_with_thread_metadata(
                &pool,
                community,
                &first,
                None,
                None,
                target.id.as_bytes(),
                &actor_pubkey,
                "👍",
                &target.pubkey.to_bytes(),
            )
            .await
            .expect("first reaction insert"),
            ReactionEventInsertOutcome::Inserted { .. }
        ));
        assert!(crate::reaction::remove_reaction(
            &pool,
            community,
            target.id.as_bytes(),
            target_created_at,
            &actor_pubkey,
            "👍",
        )
        .await
        .expect("soft delete reaction"));

        let outcome = insert_reaction_event_with_thread_metadata(
            &pool,
            community,
            &second,
            None,
            None,
            target.id.as_bytes(),
            &actor_pubkey,
            "👍",
            &target.pubkey.to_bytes(),
        )
        .await
        .expect("reactivate reaction");
        assert!(matches!(
            outcome,
            ReactionEventInsertOutcome::Inserted {
                was_inserted: true,
                ..
            }
        ));

        let active = crate::reaction::get_active_reaction_record(
            &pool,
            community,
            crate::reaction::ChannelNarrowing::from_scope(&Scope::Community(community)),
            target.id.as_bytes(),
            target_created_at,
            &actor_pubkey,
            "👍",
        )
        .await
        .expect("active record after reactivation")
        .expect("reaction active after reactivation");
        assert_eq!(
            active.reaction_event_id.as_deref(),
            Some(second.id.as_bytes().as_slice()),
            "reactivation through the tx path must preserve add_reaction's source-id update semantics"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_insert_with_thread_metadata_mention_failure_rolls_back_everything() {
        let (scratch_pool, _scratch) = ScratchDb::migrated(
            &crate::test_support::database_url(),
            "reaction_thread_mention_rollback",
        )
        .await;
        install_mention_failure_injection(&scratch_pool).await;

        let db = Db::from_pool(scratch_pool.clone());
        let community_uuid = make_test_community(&scratch_pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&scratch_pool, community_uuid).await;

        let target = make_text_event("reaction mention failure target");
        insert_event(&scratch_pool, community, &target, Some(channel))
            .await
            .expect("insert reaction target");

        let actor = Keys::generate();
        let mentioned = Keys::generate();
        let reaction = make_reaction_event_with_mention(
            &actor,
            &target.id.to_hex(),
            "👍",
            &mentioned.public_key().to_hex(),
        );
        let reaction_ts = DateTime::from_timestamp(reaction.created_at.as_secs() as i64, 0)
            .expect("reaction timestamp");

        let error = db
            .insert_reaction_event_with_thread_metadata(
                Scope::Channel(community, channel),
                &reaction,
                Some(ThreadMetadataParams {
                    event_id: reaction.id.as_bytes(),
                    event_created_at: reaction_ts,
                    channel_id: channel,
                    parent_event_id: None,
                    parent_event_created_at: None,
                    root_event_id: None,
                    root_event_created_at: None,
                    depth: 0,
                    broadcast: true,
                }),
                target.id.as_bytes(),
                &actor.public_key().to_bytes(),
                "👍",
                &target.pubkey.to_bytes(),
            )
            .await
            .expect_err("mention-indexing failure must fail reaction insert");
        assert!(
            error.to_string().contains("injected mention failure"),
            "unexpected error: {error}"
        );

        let reaction_row_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM reactions WHERE community_id = $1 AND reaction_event_id = $2",
        )
        .bind(community_uuid)
        .bind(reaction.id.as_bytes().as_slice())
        .fetch_one(&scratch_pool)
        .await
        .expect("count rolled-back reaction rows");
        assert_eq!(
            reaction_row_count, 0,
            "reaction row must not persist when mention indexing fails"
        );

        let event_row_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_uuid)
                .bind(reaction.id.as_bytes().as_slice())
                .fetch_one(&scratch_pool)
                .await
                .expect("count rolled-back reaction events");
        assert_eq!(
            event_row_count, 0,
            "reaction event must not persist when mention indexing fails"
        );

        let thread_meta_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM thread_metadata WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_uuid)
        .bind(reaction.id.as_bytes().as_slice())
        .fetch_one(&scratch_pool)
        .await
        .expect("count rolled-back thread metadata rows");
        assert_eq!(
            thread_meta_count, 0,
            "thread metadata must not persist when mention indexing fails"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_insert_with_thread_metadata_mention_success_commits_atomically() {
        let pool = setup_pool().await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid).await;

        let target = make_text_event("reaction mention success target");
        insert_event(&pool, community, &target, Some(channel))
            .await
            .expect("insert reaction target");

        let actor = Keys::generate();
        let actor_pubkey = actor.public_key().to_bytes();
        let mentioned = Keys::generate();
        let reaction = make_reaction_event_with_mention(
            &actor,
            &target.id.to_hex(),
            "👍",
            &mentioned.public_key().to_hex(),
        );
        let reaction_ts = DateTime::from_timestamp(reaction.created_at.as_secs() as i64, 0)
            .expect("reaction timestamp");
        let target_created_at = DateTime::from_timestamp(target.created_at.as_secs() as i64, 0)
            .expect("target timestamp");

        let outcome = db
            .insert_reaction_event_with_thread_metadata(
                Scope::Channel(community, channel),
                &reaction,
                Some(ThreadMetadataParams {
                    event_id: reaction.id.as_bytes(),
                    event_created_at: reaction_ts,
                    channel_id: channel,
                    parent_event_id: None,
                    parent_event_created_at: None,
                    root_event_id: None,
                    root_event_created_at: None,
                    depth: 0,
                    broadcast: true,
                }),
                target.id.as_bytes(),
                &actor_pubkey,
                "👍",
                &target.pubkey.to_bytes(),
            )
            .await
            .expect("insert reaction with thread metadata and mention");
        assert!(matches!(
            outcome,
            ReactionEventInsertOutcome::Inserted {
                was_inserted: true,
                ..
            }
        ));

        let reaction_row = crate::reaction::get_active_reaction_record(
            &pool,
            community,
            crate::reaction::ChannelNarrowing::from_scope(&Scope::Community(community)),
            target.id.as_bytes(),
            target_created_at,
            &actor_pubkey,
            "👍",
        )
        .await
        .expect("lookup reaction row")
        .expect("reaction row must exist");
        assert_eq!(
            reaction_row.reaction_event_id.as_deref(),
            Some(reaction.id.as_bytes().as_slice()),
            "reaction row and reaction event must commit together"
        );

        let event_row_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_uuid)
                .bind(reaction.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count reaction event rows");
        assert_eq!(event_row_count, 1, "reaction event must persist");

        let thread_meta_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM thread_metadata WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_uuid)
        .bind(reaction.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .expect("count thread metadata rows");
        assert_eq!(
            thread_meta_count, 1,
            "thread metadata must commit with reaction event"
        );

        let mut mentioned_pubkeys: Vec<String> = sqlx::query_scalar(
            "SELECT pubkey_hex FROM event_mentions WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_uuid)
        .bind(reaction.id.as_bytes().as_slice())
        .fetch_all(&pool)
        .await
        .expect("read mention rows");
        mentioned_pubkeys.sort();
        let mut expected = vec![mentioned.public_key().to_hex(), target.pubkey.to_hex()];
        expected.sort();
        assert_eq!(
            mentioned_pubkeys, expected,
            "the p tag and the target author's mention rows must commit atomically with \
             reaction, event, and thread metadata"
        );
    }

    /// BUG-5 regression: the `reactions` table is community-scoped
    /// (`PK (community_id, event_created_at, event_id, pubkey, emoji)`), so a
    /// reaction added under community A must be invisible and unremovable from
    /// community B — even for the *identical* `(event_id, pubkey, emoji)` shape.
    /// Before the fix, `add_reaction` omitted `community_id` (NOT NULL → 500) and
    /// every read/remove filtered `event_id` only (latent cross-tenant bleed).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reactions_are_scoped_to_community() {
        let pool = setup_pool().await;
        let db = Db::from_pool(pool.clone());
        let community_a = CommunityId::from_uuid(make_test_community(&pool).await);
        let community_b = CommunityId::from_uuid(make_test_community(&pool).await);
        let home_a = Scope::Home(community_a);
        let home_b = Scope::Home(community_b);

        // Identical referenced-event shape across both tenants.
        let event_id = [0xABu8; 32];
        let event_created_at = Utc::now();
        let pubkey = [7u8; 32];
        let emoji = "👍";

        // (1) Add succeeds under A (this INSERT 500'd before the fix).
        assert!(
            add_row(
                &pool,
                community_a,
                None,
                &event_id,
                event_created_at,
                &pubkey,
                emoji
            )
            .await,
            "first reaction under A must be inserted"
        );
        // Idempotent: re-adding the same active reaction is a no-op.
        assert!(
            !add_row(
                &pool,
                community_a,
                None,
                &event_id,
                event_created_at,
                &pubkey,
                emoji
            )
            .await,
            "active duplicate under A must not re-insert"
        );

        // (2) Visible on A, invisible on B (grouped read path).
        let groups_a = db
            .get_reactions(home_a.clone(), &event_id, event_created_at, 100, None)
            .await
            .expect("get reactions A");
        assert_eq!(groups_a.len(), 1, "A must see its own reaction group");
        assert_eq!(groups_a[0].emoji, emoji);
        assert_eq!(groups_a[0].count, 1);

        let groups_b = db
            .get_reactions(home_b.clone(), &event_id, event_created_at, 100, None)
            .await
            .expect("get reactions B");
        assert!(
            groups_b.is_empty(),
            "B must NOT see A's reaction for the same event shape, got {groups_b:?}"
        );

        // (3) Active-record lookup is scoped: present on A, absent on B.
        assert!(
            db.get_active_reaction_record(
                home_a.clone(),
                &event_id,
                event_created_at,
                &pubkey,
                emoji
            )
            .await
            .expect("active record A")
            .is_some(),
            "A's active reaction record must be present"
        );
        assert!(
            db.get_active_reaction_record(
                home_b.clone(),
                &event_id,
                event_created_at,
                &pubkey,
                emoji
            )
            .await
            .expect("active record B")
            .is_none(),
            "B must not find A's active reaction record"
        );

        // (4) B can add the identical shape independently (no PK collision).
        assert!(
            add_row(
                &pool,
                community_b,
                None,
                &event_id,
                event_created_at,
                &pubkey,
                emoji
            )
            .await,
            "B must be able to add the same shape as its own scoped row"
        );

        // (5) Removing from B does not touch A's row.
        assert!(
            db.remove_reaction(home_b.clone(), &event_id, event_created_at, &pubkey, emoji)
                .await
                .expect("remove under B"),
            "B remove must affect B's own row"
        );
        assert!(
            db.get_active_reaction_record(
                home_a.clone(),
                &event_id,
                event_created_at,
                &pubkey,
                emoji
            )
            .await
            .expect("active record A after B remove")
            .is_some(),
            "A's reaction must survive a B-side removal"
        );

        // (6) A remove affects only A; A's read now empty.
        assert!(
            db.remove_reaction(home_a.clone(), &event_id, event_created_at, &pubkey, emoji)
                .await
                .expect("remove under A"),
            "A remove must affect A's row"
        );
        let groups_a_after = db
            .get_reactions(home_a.clone(), &event_id, event_created_at, 100, None)
            .await
            .expect("get reactions A after remove");
        assert!(
            groups_a_after.is_empty(),
            "A's reaction must be gone after A removes it"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_insert_fails_closed_and_rolls_back_when_community_is_fenced() {
        use crate::deletion::DeletionStore;

        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);

        let target = make_text_event("fenced reaction target");
        insert_event(&pool, community, &target, None)
            .await
            .expect("insert target before fencing");

        let store = DeletionStore::new(pool.clone());
        let host: String = sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
            .bind(community_uuid)
            .fetch_one(&pool)
            .await
            .expect("load community host");
        let submitted = store
            .submit(
                Some(&host),
                "test-operator",
                Some("reaction fence regression"),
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

        let actor = Keys::generate();
        let actor_pubkey = actor.public_key().to_bytes();
        let emoji = "👍";
        let reaction = make_reaction_event(&actor, &target.id.to_hex(), emoji);

        let error = insert_reaction_event_with_thread_metadata(
            &pool,
            community,
            &reaction,
            None,
            None,
            target.id.as_bytes(),
            &actor_pubkey,
            emoji,
            &target.pubkey.to_bytes(),
        )
        .await
        .expect_err("fenced community must reject reaction inserts");
        assert!(
            matches!(&error, DbError::AccessDenied(message) if message.contains("write-fenced")),
            "expected write-fenced access denial, got: {error:#}"
        );

        let reaction_row_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM reactions WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_uuid)
        .bind(target.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .expect("count reaction rows");
        assert_eq!(
            reaction_row_count, 0,
            "fenced rejection must not leave a partially committed reaction row"
        );

        let event_row_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_uuid)
                .bind(reaction.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count reaction event rows");
        assert_eq!(
            event_row_count, 0,
            "fenced rejection must not leave a partially committed kind:7 event row"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_chokepoint_transaction_holds_shared_community_deletion_lock() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);

        let writer = crate::begin_community_event_write_transaction(
            &pool,
            crate::WriteScope::Community(community),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("open reaction chokepoint transaction");

        let mut contender = pool.begin().await.expect("begin exclusive contender");
        let exclusive_taken: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(crate::deletion::community_deletion_lock_key(
                    buzz_core::CommunityId::from_uuid(community_uuid),
                ))
                .fetch_one(&mut *contender)
                .await
                .expect("probe exclusive community-deletion lock");
        assert!(
            !exclusive_taken,
            "reaction chokepoint transaction must hold the shared community-deletion lock \
             for its full lifetime"
        );
        contender
            .rollback()
            .await
            .expect("rollback exclusive contender");

        writer
            .rollback()
            .await
            .expect("rollback chokepoint transaction");

        let mut released = pool.begin().await.expect("begin post-release contender");
        let exclusive_after_release: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(crate::deletion::community_deletion_lock_key(
                    buzz_core::CommunityId::from_uuid(community_uuid),
                ))
                .fetch_one(&mut *released)
                .await
                .expect("probe exclusive lock after release");
        assert!(
            exclusive_after_release,
            "exclusive community-deletion lock must become available once the reaction \
             chokepoint transaction releases the shared lock"
        );
        released
            .rollback()
            .await
            .expect("rollback post-release contender");
    }

    async fn stored_reaction_channel(
        pool: &PgPool,
        community: CommunityId,
        target_id: &[u8],
        pubkey: &[u8],
    ) -> Option<Uuid> {
        sqlx::query_scalar(
            "SELECT channel_id FROM reactions \
             WHERE community_id = $1 AND event_id = $2 AND pubkey = $3",
        )
        .bind(community.as_uuid())
        .bind(target_id)
        .bind(pubkey)
        .fetch_one(pool)
        .await
        .expect("read stored reaction channel")
    }

    async fn clear_reaction_channel(pool: &PgPool, community: CommunityId, target_id: &[u8]) {
        sqlx::query(
            "UPDATE reactions SET channel_id = NULL WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(target_id)
        .execute(pool)
        .await
        .expect("simulate an old row without a channel");
    }

    /// The kind:7 writer stores the channel of the event it reacts to, and the
    /// home channel id for an event with no channel, whether that event stores
    /// NULL today or the home id later.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_row_stores_the_target_channel() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid).await;
        let actor = Keys::generate();
        let actor_pubkey = actor.public_key().to_bytes();

        for (target_channel, stored_event_channel, expected) in [
            (Some(channel), Some(channel), channel),
            (None, None, HOME_CHANNEL_ID),
            (None, Some(HOME_CHANNEL_ID), HOME_CHANNEL_ID),
        ] {
            let target = make_text_event(&format!("target {}", Uuid::new_v4()));
            insert_event(&pool, community, &target, target_channel)
                .await
                .expect("insert target");
            if stored_event_channel == Some(HOME_CHANNEL_ID) {
                sqlx::query(
                    "UPDATE events SET channel_id = $3 WHERE community_id = $1 AND id = $2",
                )
                .bind(community.as_uuid())
                .bind(target.id.as_bytes().as_slice())
                .bind(HOME_CHANNEL_ID)
                .execute(&pool)
                .await
                .expect("store the home id on the target");
            }
            let reaction = make_reaction_event(&actor, &target.id.to_hex(), "👍");
            let outcome = insert_reaction_event_with_thread_metadata(
                &pool,
                community,
                &reaction,
                target_channel,
                None,
                target.id.as_bytes(),
                &actor_pubkey,
                "👍",
                &target.pubkey.to_bytes(),
            )
            .await
            .expect("insert reaction");
            assert!(matches!(
                outcome,
                ReactionEventInsertOutcome::Inserted { .. }
            ));
            assert_eq!(
                stored_reaction_channel(&pool, community, target.id.as_bytes(), &actor_pubkey)
                    .await,
                Some(expected),
                "target channel {target_channel:?}, stored event channel {stored_event_channel:?}"
            );
        }
    }

    /// Insert a reaction row without a target event, through the production
    /// insert statement. For tests of tenant scoping, where the target is not
    /// under test.
    async fn add_row(
        pool: &PgPool,
        community: CommunityId,
        channel: Option<Uuid>,
        event_id: &[u8],
        event_created_at: DateTime<Utc>,
        pubkey: &[u8],
        emoji: &str,
    ) -> bool {
        let mut tx = crate::begin_community_event_write_transaction(
            pool,
            crate::WriteScope::channel_or_home(community, channel),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin reaction transaction");
        let added = add_reaction_tx(
            &mut tx,
            channel,
            event_id,
            event_created_at,
            pubkey,
            emoji,
            None,
        )
        .await
        .expect("add reaction row");
        tx.commit().await.expect("commit reaction row");
        added
    }

    /// React to `target` through the production kind:7 writer. `caller_channel`
    /// is the channel the caller puts on the reaction event; it may be stale.
    async fn react(
        pool: &PgPool,
        community: CommunityId,
        caller_channel: Option<Uuid>,
        target: &nostr::Event,
        actor: &Keys,
    ) -> ReactionEventInsertOutcome {
        let reaction = make_reaction_event(actor, &target.id.to_hex(), "👍");
        insert_reaction_event_with_thread_metadata(
            pool,
            community,
            &reaction,
            caller_channel,
            None,
            target.id.as_bytes(),
            &actor.public_key().to_bytes(),
            "👍",
            &target.pubkey.to_bytes(),
        )
        .await
        .expect("insert reaction")
    }

    fn target_created_at(target: &nostr::Event) -> DateTime<Utc> {
        DateTime::from_timestamp(target.created_at.as_secs() as i64, 0).expect("target time")
    }

    /// Re-activating a removed row writes the channel again, so an old row
    /// without one is repaired. An active duplicate changes nothing.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reactivation_sets_the_channel_and_an_active_duplicate_does_not() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid).await;
        let db = Db::from_pool(pool.clone());
        let scope = Scope::Channel(community, channel);
        let target = make_text_event("reactivation target");
        insert_event(&pool, community, &target, Some(channel))
            .await
            .expect("insert target");
        let target_id = target.id.as_bytes().to_vec();
        let actor = Keys::generate();
        let pubkey = actor.public_key().to_bytes();

        assert!(matches!(
            react(&pool, community, Some(channel), &target, &actor).await,
            ReactionEventInsertOutcome::Inserted { .. }
        ));
        assert_eq!(
            stored_reaction_channel(&pool, community, &target_id, &pubkey).await,
            Some(channel)
        );

        // An old row has no channel. A duplicate of the active row leaves it.
        clear_reaction_channel(&pool, community, &target_id).await;
        assert!(matches!(
            react(&pool, community, Some(channel), &target, &actor).await,
            ReactionEventInsertOutcome::Duplicate
        ));
        assert_eq!(
            stored_reaction_channel(&pool, community, &target_id, &pubkey).await,
            None
        );

        // Removing and reacting again repairs it.
        assert!(db
            .remove_reaction(scope, &target_id, target_created_at(&target), &pubkey, "👍")
            .await
            .expect("remove"));
        assert!(matches!(
            react(&pool, community, Some(channel), &target, &actor).await,
            ReactionEventInsertOutcome::Inserted { .. }
        ));
        assert_eq!(
            stored_reaction_channel(&pool, community, &target_id, &pubkey).await,
            Some(channel)
        );
    }

    /// The row's channel comes from the target row, never from the caller's
    /// channel. A stale or wrong caller channel cannot store a wrong channel on
    /// a new row, overwrite the channel of an existing row when it is
    /// reactivated, or change it on an active duplicate.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_channel_comes_from_the_target_not_the_caller() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid).await;
        let stale = make_test_channel(&pool, community_uuid).await;
        let db = Db::from_pool(pool.clone());

        // A target in `channel`, reacted to with a caller channel that is
        // another channel, then with none.
        let target = make_text_event("channel target");
        insert_event(&pool, community, &target, Some(channel))
            .await
            .expect("insert channel target");
        let target_id = target.id.as_bytes().to_vec();
        for (caller, name) in [(Some(stale), "stale channel"), (None, "no channel")] {
            let actor = Keys::generate();
            let pubkey = actor.public_key().to_bytes();
            assert!(matches!(
                react(&pool, community, caller, &target, &actor).await,
                ReactionEventInsertOutcome::Inserted { .. }
            ));
            assert_eq!(
                stored_reaction_channel(&pool, community, &target_id, &pubkey).await,
                Some(channel),
                "new row, caller {name}"
            );

            // An active duplicate keeps the channel.
            assert!(matches!(
                react(&pool, community, caller, &target, &actor).await,
                ReactionEventInsertOutcome::Duplicate
            ));
            assert_eq!(
                stored_reaction_channel(&pool, community, &target_id, &pubkey).await,
                Some(channel),
                "duplicate, caller {name}"
            );

            // Reactivation keeps the target's channel.
            assert!(db
                .remove_reaction(
                    Scope::Channel(community, channel),
                    &target_id,
                    target_created_at(&target),
                    &pubkey,
                    "👍"
                )
                .await
                .expect("remove"));
            assert!(matches!(
                react(&pool, community, caller, &target, &actor).await,
                ReactionEventInsertOutcome::Inserted { .. }
            ));
            assert_eq!(
                stored_reaction_channel(&pool, community, &target_id, &pubkey).await,
                Some(channel),
                "reactivation, caller {name}"
            );
        }

        // A channel-less target reacted to with a caller channel stores the
        // home id.
        let home_target = make_text_event("home target");
        insert_event(&pool, community, &home_target, None)
            .await
            .expect("insert channel-less target");
        let actor = Keys::generate();
        assert!(matches!(
            react(&pool, community, Some(stale), &home_target, &actor).await,
            ReactionEventInsertOutcome::Inserted { .. }
        ));
        assert_eq!(
            stored_reaction_channel(
                &pool,
                community,
                home_target.id.as_bytes(),
                &actor.public_key().to_bytes()
            )
            .await,
            Some(HOME_CHANNEL_ID)
        );
    }

    /// Reads narrow by the scope's channel. A row with no stored channel (an
    /// old row), a row with the home id and a row with a channel are each
    /// visible to the scope that owns them, and a channel row is hidden from
    /// another channel. Every read path is covered.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_reads_narrow_by_the_scope_channel() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid).await;
        let other = make_test_channel(&pool, community_uuid).await;
        let db = Db::from_pool(pool.clone());
        let created_at = Utc::now();
        let pubkey = [9u8; 32];

        // The same target id and time is used for each row kind in turn.
        for (target_id, stored, owner, not_owner) in [
            (
                [0x71u8; 32],
                Some(channel),
                Scope::Channel(community, channel),
                vec![Scope::Channel(community, other), Scope::Home(community)],
            ),
            (
                [0x72u8; 32],
                Some(HOME_CHANNEL_ID),
                Scope::Home(community),
                vec![Scope::Channel(community, channel)],
            ),
            // An old row with no channel is visible to every scope.
            (
                [0x73u8; 32],
                None,
                Scope::Channel(community, channel),
                vec![],
            ),
        ] {
            sqlx::query(
                "INSERT INTO reactions \
                 (community_id, event_created_at, event_id, pubkey, emoji, channel_id) \
                 VALUES ($1, $2, $3, $4, '👍', $5)",
            )
            .bind(community.as_uuid())
            .bind(created_at)
            .bind(target_id.as_slice())
            .bind(pubkey.as_slice())
            .bind(stored)
            .execute(&pool)
            .await
            .expect("insert reaction row");

            let mut visible = vec![owner, Scope::Community(community)];
            let mut hidden = not_owner;
            if stored.is_none() {
                visible.extend([Scope::Home(community), Scope::Channel(community, other)]);
            }
            for scope in visible.drain(..) {
                assert_eq!(
                    db.get_reactions(scope.clone(), &target_id, created_at, 10, None)
                        .await
                        .expect("get_reactions")
                        .len(),
                    1,
                    "get_reactions {scope:?} stored {stored:?}"
                );
                assert!(
                    db.get_active_reaction_record(
                        scope.clone(),
                        &target_id,
                        created_at,
                        &pubkey,
                        "👍"
                    )
                    .await
                    .expect("get_active_reaction_record")
                    .is_some(),
                    "get_active_reaction_record {scope:?} stored {stored:?}"
                );
                let bulk = db
                    .get_reactions_bulk(scope.clone(), &[(target_id.as_slice(), created_at)])
                    .await
                    .expect("get_reactions_bulk");
                assert_eq!(
                    bulk.len(),
                    1,
                    "get_reactions_bulk {scope:?} stored {stored:?}"
                );
            }
            for scope in hidden.drain(..) {
                assert!(
                    db.get_reactions(scope.clone(), &target_id, created_at, 10, None)
                        .await
                        .expect("get_reactions")
                        .is_empty(),
                    "get_reactions {scope:?} stored {stored:?}"
                );
                assert!(
                    db.get_active_reaction_record(
                        scope.clone(),
                        &target_id,
                        created_at,
                        &pubkey,
                        "👍"
                    )
                    .await
                    .expect("get_active_reaction_record")
                    .is_none(),
                    "get_active_reaction_record {scope:?} stored {stored:?}"
                );
                assert!(
                    db.get_reactions_bulk(scope.clone(), &[(target_id.as_slice(), created_at)])
                        .await
                        .expect("get_reactions_bulk")
                        .is_empty(),
                    "get_reactions_bulk {scope:?} stored {stored:?}"
                );
            }
        }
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
    async fn reaction_calls_reject_the_wrong_scope_kind() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .expect("lazy pool");
        pool.close().await;
        let db = Db::from_pool(pool);
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let event_id = [1u8; 32];
        let now = Utc::now();

        let err = db
            .get_reactions(Scope::Fleet, &event_id, now, 10, None)
            .await
            .expect_err("fleet scope names no community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let user = Scope::User(community, nostr::Keys::generate().public_key());
        let err = db
            .insert_reaction_event_with_thread_metadata(
                user.clone(),
                &nostr::EventBuilder::new(nostr::Kind::Reaction, "+")
                    .sign_with_keys(&nostr::Keys::generate())
                    .expect("sign"),
                None,
                &event_id,
                &[2u8; 32],
                "+",
                &[3u8; 32],
            )
            .await
            .expect_err("user scope is not a channel or home");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let err = db
            .remove_reaction_by_source_event_id(Scope::Fleet, &event_id)
            .await
            .expect_err("fleet scope names no community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }
}
