//! The per-user channel index, written by an outbox worker.
//!
//! `user_channels` holds one row for each (community, pubkey, channel) where
//! the user is an active member, with the role and join time. It serves
//! display lists only: the channels a user sees. Every authorization read
//! stays on the channel-keyed `channel_members` rows. It belongs to the user
//! key, not to the channel's.
//!
//! # Shard boundaries
//!
//! No transaction writes two keys.
//!
//! - A membership change (channel key, or the community key for a path that
//!   spans channels) writes `channel_members` and queues outbox items
//!   ([`stage`]) in the same transaction. It never writes `user_channels`.
//! - The worker ([`UserChannelIndexer::apply`]) reads the membership rows on
//!   their own and writes `user_channels` in transactions of its own, one user
//!   per transaction, each opened with [`WriteScope::User`]. [`write_row`],
//!   [`delete_row`] and [`delete_user_rows`] refuse a transaction of any other
//!   scope.
//! - User deletion deletes a user's rows with [`delete_user_rows`], in that
//!   user's own transactions.
//!
//! # Items
//!
//! One kind of item: *reconcile this channel for these users*. It names the
//! channel and carries the users whose membership changed, at most
//! [`USERS_PER_ITEM`] per item. A writer queues one in the transaction of the
//! change (join, role change, leave, removal, kick, user deletion), so there
//! is always an item that runs after the change.
//!
//! An item never applies a change it was told about: it reads the truth, the
//! user's current active `channel_members` row. It upserts the row of each
//! user for whom a membership exists, deletes the row of the others, and
//! reads the truth again. If it changed while the worker wrote, the item
//! returns [`Applied::Changed`] and runs again. Delivery is at least once and
//! items of one channel run in any order, even at once on two pods.
//!
//! # Channel state
//!
//! Archiving, deleting and restoring a channel change no membership, so they
//! queue nothing. Like `channel_members`, the index keeps its rows for an
//! archived or soft-deleted channel; a reader fetches the channels by key and
//! drops the ones that are deleted or missing. A community's deletion purges
//! the table with the rest of the community.
//!
//! # Erased users
//!
//! A row is not written for a user with an erasure fence
//! ([`crate::user_deletion_fences`]). The upsert first takes the shared
//! identity locks of the user, the protocol the fence installer takes
//! exclusively, then checks the fence, all in the user's transaction. A
//! reconcile that read the truth before an erasure cannot bring a row back
//! after it.
//!
//! # Rollout
//!
//! Items always queue; they are an ordinary outbox kind, so no process needs a
//! setting for the paths to queue them. The worker (`BUZZ_USER_CHANNELS_INDEX`,
//! default off) is the table's only writer. It is turned on one release after
//! the release that lists the table in the deletion executor, and a backfill
//! fills in the memberships that exist before then. Items queued meanwhile
//! wait in the outbox and are applied when the worker starts.

use std::collections::BTreeMap;
use std::sync::Arc;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::outbox::{self, ClaimedItem, NewOutboxItem};
use crate::user_deletion_fences::FenceIdentity;
use crate::user_mentions::{distinct, for_each_user, user_scope, USER_WRITE_CONCURRENCY};
use crate::{CommunityTx, DbError, Result, WriteScope};

/// The outbox kind of this index's items.
pub const OUTBOX_KIND: &str = "user_channels";

/// Users one item carries at most. Each item is a bounded amount of work for
/// one lease, and a retry repeats only that chunk.
pub const USERS_PER_ITEM: usize = 100;

/// Claims allowed before an item fails: no limit. A pruned item would leave no
/// record of which users still hold a stale row, so items retry at the
/// worker's capped backoff until they succeed, and carry no expiry.
const MAX_ATTEMPTS: i32 = i32::MAX;

/// What an item asks for: reconcile one channel for some users.
#[derive(Debug, Serialize, Deserialize)]
struct Payload {
    channel_id: Uuid,
    /// The users (lowercase hex pubkeys) to reconcile.
    users: Vec<String>,
}

/// Queue the reconcile of `channel_id` for `pubkeys`, in the transaction that
/// changes their membership, in chunks of [`USERS_PER_ITEM`]. There is no
/// dedup key: an item is idempotent, and a key held while an older item runs
/// would drop a newer one. `tx` must be allowed to queue in the channel.
pub(crate) async fn stage<K: AsRef<[u8]>>(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    pubkeys: &[K],
) -> Result<()> {
    let users = distinct(
        pubkeys
            .iter()
            .map(|key| match key.as_ref() {
                key if key.len() == 32 => Ok(hex::encode(key)),
                key => Err(DbError::InvalidData(format!(
                    "pubkey must be 32 bytes, got {}",
                    key.len()
                ))),
            })
            .collect::<Result<Vec<_>>>()?,
    );
    for chunk in users.chunks(USERS_PER_ITEM) {
        let payload = serde_json::to_value(Payload {
            channel_id,
            users: chunk.to_vec(),
        })?;
        outbox::enqueue_in_transaction(
            tx,
            &NewOutboxItem {
                channel_id: Some(channel_id),
                kind: OUTBOX_KIND,
                dedup_key: None,
                payload: &payload,
                max_attempts: MAX_ATTEMPTS,
                run_after: std::time::Duration::ZERO,
                expires_after: None,
            },
        )
        .await?;
    }
    Ok(())
}

/// A user's active membership: the truth the index mirrors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Membership {
    role: String,
    joined_at: DateTime<Utc>,
}

/// The users, among those asked about, who are active members.
pub(crate) type Truth = BTreeMap<String, Membership>;

/// Upsert one user's row for a channel. `tx` must be that user's transaction.
/// Writes nothing for a user under an erasure fence.
pub(crate) async fn write_row(
    tx: &mut CommunityTx,
    pubkey_hex: &str,
    channel_id: Uuid,
    member: &Membership,
) -> Result<()> {
    require_user_scope(tx, pubkey_hex)?;
    // The shared side of the identity-fence protocol, before the fence is
    // read: an erasure that installs a fence takes these locks exclusively, so
    // it waits for this transaction, and its count then sees the row this
    // transaction writes. Held until commit.
    let key = nostr::PublicKey::from_hex(pubkey_hex)
        .map_err(|error| DbError::InvalidData(format!("fenced pubkey: {error}")))?;
    let identities = [
        FenceIdentity::user(key),
        FenceIdentity::agent(tx.community(), key),
    ];
    crate::user_deletion_fences::lock_shared_on(tx.conn(), &identities).await?;
    sqlx::query(
        "INSERT INTO user_channels (community_id, pubkey_hex, channel_id, role, joined_at) \
         SELECT $1, $2, $3, $4, $5 \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM user_deletion_fences fence \
             WHERE fence.pubkey = $2 \
               AND (fence.scope_community_id IS NULL OR fence.scope_community_id = $1)) \
         ON CONFLICT (community_id, pubkey_hex, channel_id) DO UPDATE SET \
         role = EXCLUDED.role, joined_at = EXCLUDED.joined_at",
    )
    .bind(tx.community().as_uuid())
    .bind(pubkey_hex)
    .bind(channel_id)
    .bind(&member.role)
    .bind(member.joined_at)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Delete one user's row for a channel. `tx` must be that user's transaction.
pub(crate) async fn delete_row(
    tx: &mut CommunityTx,
    pubkey_hex: &str,
    channel_id: Uuid,
) -> Result<()> {
    require_user_scope(tx, pubkey_hex)?;
    sqlx::query(
        "DELETE FROM user_channels \
         WHERE community_id = $1 AND pubkey_hex = $2 AND channel_id = $3",
    )
    .bind(tx.community().as_uuid())
    .bind(pubkey_hex)
    .bind(channel_id)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Delete up to `limit` of one user's rows, whatever their channels. `tx` must
/// be that user's transaction. Returns the number deleted.
pub(crate) async fn delete_user_rows(
    tx: &mut CommunityTx,
    pubkey_hex: &str,
    limit: i64,
) -> Result<u64> {
    require_user_scope(tx, pubkey_hex)?;
    Ok(sqlx::query(
        "DELETE FROM user_channels \
         WHERE community_id = $1 AND pubkey_hex = $2 AND channel_id IN ( \
             SELECT channel_id FROM user_channels \
             WHERE community_id = $1 AND pubkey_hex = $2 ORDER BY channel_id LIMIT $3)",
    )
    .bind(tx.community().as_uuid())
    .bind(pubkey_hex)
    .bind(limit)
    .execute(tx.conn())
    .await?
    .rows_affected())
}

/// How many rows `pubkey_hex` holds in `community`. A plain read; user
/// deletion uses it to preview and to verify.
pub(crate) async fn count_user_rows(
    conn: &mut sqlx::PgConnection,
    community: Uuid,
    pubkey_hex: &str,
) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM user_channels WHERE community_id = $1 AND pubkey_hex = $2",
    )
    .bind(community)
    .bind(pubkey_hex)
    .fetch_one(conn)
    .await?)
}

/// Refuse a transaction that is not the transaction of `pubkey_hex`.
fn require_user_scope(tx: &CommunityTx, pubkey_hex: &str) -> Result<()> {
    match tx.scope() {
        WriteScope::User(_, key) if key.to_hex() == pubkey_hex => Ok(()),
        scope => Err(DbError::InvalidData(format!(
            "user_channels rows of {pubkey_hex} are written in that user's transaction, not {scope:?}"
        ))),
    }
}

/// How an item ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The index matches the channel's membership for the item's users.
    Done,
    /// A membership changed while the item wrote. Retry the item: the change
    /// queued an item of its own, but this write may have landed after it.
    Changed,
}

/// Applies `user_channels` outbox items. Hold one per worker.
#[derive(Clone)]
pub struct UserChannelIndexer {
    pool: PgPool,
    permits: Arc<Semaphore>,
}

impl crate::Db {
    /// An indexer for the items of [`OUTBOX_KIND`].
    pub fn user_channel_indexer(&self) -> UserChannelIndexer {
        UserChannelIndexer {
            pool: self.pool.clone(),
            permits: Arc::new(Semaphore::new(USER_WRITE_CONCURRENCY)),
        }
    }
}

impl UserChannelIndexer {
    /// Do the work of one claimed item. Safe to run twice for one item, and in
    /// any order with any other item of the same channel.
    ///
    /// A payload that cannot be read is a [`DbError::InvalidData`] that no
    /// retry will fix; any other error may succeed later.
    pub async fn apply(&self, item: &ClaimedItem) -> Result<Applied> {
        self.apply_with(item, || async {}).await
    }

    /// [`Self::apply`], running `between` after the user writes and before the
    /// second look at the truth. Tests use it to change a membership at the one
    /// point where a race can hide.
    pub(crate) async fn apply_with<F, Fut>(&self, item: &ClaimedItem, between: F) -> Result<Applied>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        if item.kind != OUTBOX_KIND {
            return Err(DbError::InvalidData(format!(
                "not a user_channels item: {}",
                item.kind
            )));
        }
        let payload: Payload = serde_json::from_value(item.payload.clone())
            .map_err(|error| DbError::InvalidData(format!("user_channels payload: {error}")))?;
        let community = item.community;
        let channel_id = payload.channel_id;
        let users = distinct(
            payload
                .users
                .into_iter()
                .map(|user| user.to_ascii_lowercase()),
        );
        for user in &users {
            user_scope(community, user)?;
        }
        let before = self.truth(community, channel_id, &users).await?;
        for_each_user(
            &self.pool,
            &self.permits,
            community,
            users.clone(),
            |mut tx, user| {
                let before = &before;
                async move {
                    match before.get(&user) {
                        Some(member) => write_row(&mut tx, &user, channel_id, member).await?,
                        None => delete_row(&mut tx, &user, channel_id).await?,
                    }
                    tx.commit().await
                }
            },
        )
        .await?;
        between().await;
        let after = self.truth(community, channel_id, &users).await?;
        Ok(if after == before {
            Applied::Done
        } else {
            Applied::Changed
        })
    }

    /// The users, among `users`, with an active membership in the channel. A
    /// plain read of the channel side.
    async fn truth(
        &self,
        community: CommunityId,
        channel_id: Uuid,
        users: &[String],
    ) -> Result<Truth> {
        // scope-lint: roster: the index mirrors every active member, writers included; a reader filters by role
        let rows: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT encode(pubkey, 'hex'), role::text, joined_at FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 \
               AND pubkey = ANY($3) AND removed_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(channel_id)
        .bind(
            users
                .iter()
                .map(hex::decode)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| DbError::InvalidData(format!("user_channels user: {error}")))?,
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(user, role, joined_at)| (user, Membership { role, joined_at }))
            .collect())
    }
}
