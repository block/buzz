//! A relay operator makes a person an owner of a channel.
//!
//! One transaction takes shared community admission (so a ban serializes with
//! the receiver check), then the channel locks of a membership write. It
//! checks the receiver, upserts them as owner, and records the finished
//! action, its audit row and a [`GRANT_NOTICE_KIND`] outbox item together. The
//! action row is written as succeeded, so the enforcement recovery worker
//! never claims it; only the outbox worker publishes the roster and notice.

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row as _};
use uuid::Uuid;

use crate::error::Result;
use crate::outbox::{enqueue_in_transaction, NewOutboxItem};
use crate::{CommunityId, Db, Scope};

/// Outbox kind that publishes a grant's roster and channel notice.
pub const GRANT_NOTICE_KIND: &str = "channel_owner_grant_notice";

/// Audit and action name of a grant.
const ACTION: &str = "channel_owner_grant";

/// Attempts before a notice item fails. Spread over hours by the worker's
/// backoff, so a relay outage does not lose the notice.
const NOTICE_MAX_ATTEMPTS: i32 = 100;

/// Channels a grant may target: streams and forums that are live, not
/// archived and not Solo chats. DMs, groups, workflow and system channels
/// (agent config and attention channels) never qualify.
macro_rules! grantable {
    () => {
        "c.channel_type::text IN ('stream', 'forum') \
         AND c.deleted_at IS NULL AND c.archived_at IS NULL \
         AND NOT ('buzz.solo' = ANY(c.labels))"
    };
}

/// A grantable channel that has a requested name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelCandidate {
    /// Channel id.
    pub id: Uuid,
    /// Creator pubkey.
    pub created_by: Vec<u8>,
    /// Creation time.
    pub created_at: DateTime<Utc>,
}

/// One grant request.
#[derive(Debug, Clone, Copy)]
pub struct OwnerGrantInput<'a> {
    /// Tenant.
    pub community_id: CommunityId,
    /// Client idempotency key, unique per community.
    pub request_id: Uuid,
    /// Acting operator.
    pub actor_pubkey: &'a [u8],
    /// Target channel.
    pub channel_id: Uuid,
    /// The person made owner.
    pub receiver: &'a [u8],
    /// Public reason.
    pub reason: Option<&'a str>,
}

/// What a grant did, stored with its action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerGrantReceipt {
    /// Action id.
    pub action_id: Uuid,
    /// The receiver's active role before the grant; `None` when they had no
    /// seat and were added.
    pub prior_role: Option<String>,
}

/// Why a grant was refused. Nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerGrantRefusal {
    /// No grantable channel has this id.
    ChannelNotGrantable,
    /// The receiver has no user record in the community.
    NoUserRecord,
    /// The receiver is an agent (it has a NIP-OA owner).
    Agent,
    /// The receiver, or its owner, is banned.
    Banned,
    /// The receiver already owns the channel.
    AlreadyOwner,
}

/// Outcome of [`Db::grant_channel_owner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerGrant {
    /// This call made the grant.
    Granted(OwnerGrantReceipt),
    /// The same request was already granted; its stored receipt.
    Replayed(OwnerGrantReceipt),
    /// The request id was already used for a different request.
    RequestIdReused,
    /// Refused; nothing was written.
    Refused(OwnerGrantRefusal),
}

async fn find_grant(pool: &PgPool, input: &OwnerGrantInput<'_>) -> Result<Option<OwnerGrant>> {
    let row = sqlx::query(
        "SELECT id, actor_pubkey, action, reason, enforcement_target_pubkey, \
                enforcement_channel_id, grant_prior_role \
         FROM relay_admin_actions \
         WHERE report_community_id = $1 AND request_id = $2 AND report_id IS NULL",
    )
    .bind(input.community_id.as_uuid())
    .bind(input.request_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let same = row.try_get::<Vec<u8>, _>("actor_pubkey")? == input.actor_pubkey
        && row.try_get::<String, _>("action")? == ACTION
        && row.try_get::<Option<String>, _>("reason")?.as_deref() == input.reason
        && row
            .try_get::<Option<Vec<u8>>, _>("enforcement_target_pubkey")?
            .as_deref()
            == Some(input.receiver)
        && row.try_get::<Option<Uuid>, _>("enforcement_channel_id")? == Some(input.channel_id);
    Ok(Some(if same {
        OwnerGrant::Replayed(OwnerGrantReceipt {
            action_id: row.try_get("id")?,
            prior_role: row.try_get("grant_prior_role")?,
        })
    } else {
        OwnerGrant::RequestIdReused
    }))
}

async fn grant(pool: &PgPool, input: &OwnerGrantInput<'_>) -> Result<OwnerGrant> {
    if let Some(stored) = find_grant(pool, input).await? {
        return Ok(stored);
    }
    let community = input.community_id;
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let refuse = |refusal| Ok(OwnerGrant::Refused(refusal));

    crate::store::relay_invite::lock_admission_shared(tx.conn(), community).await?;
    // The archive lock orders the check after any archive or TTL expiry
    // that committed first.
    match crate::store::channel_members::lock_channel_for_member_put(&mut tx, input.channel_id)
        .await
    {
        Err(crate::DbError::ChannelNotFound(_)) => {
            return refuse(OwnerGrantRefusal::ChannelNotGrantable)
        }
        locked => locked?,
    }
    // A concurrent attempt of the same request may have committed while this
    // one waited for the lock; its receipt wins over a fresh check.
    if let Some(stored) = find_grant(pool, input).await? {
        tx.rollback().await?;
        return Ok(stored);
    }
    let grantable: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM channels c WHERE c.community_id = $1 AND c.id = $2 AND ",
        grantable!(),
        ")"
    ))
    .bind(community.as_uuid())
    .bind(input.channel_id)
    .fetch_one(tx.conn())
    .await?;
    if !grantable {
        return refuse(OwnerGrantRefusal::ChannelNotGrantable);
    }

    let user: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2 FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(input.receiver)
    .fetch_optional(tx.conn())
    .await?;
    match user {
        None => return refuse(OwnerGrantRefusal::NoUserRecord),
        Some(Some(_)) => return refuse(OwnerGrantRefusal::Agent),
        Some(None) => {}
    }
    if crate::store::moderation::restriction_state_on(tx.conn(), community, input.receiver)
        .await?
        .banned
    {
        return refuse(OwnerGrantRefusal::Banned);
    }

    // scope-lint: roster: the prior role includes writers
    let prior_role: Option<String> = sqlx::query_scalar(
        "SELECT role::text FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND removed_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(input.channel_id)
    .bind(input.receiver)
    .fetch_optional(tx.conn())
    .await?;
    if prior_role.as_deref() == Some("owner") {
        return refuse(OwnerGrantRefusal::AlreadyOwner);
    }

    let action_id = buzz_core::new_row_id();
    let inserted = sqlx::query(
        "INSERT INTO relay_admin_actions ( \
             id, report_community_id, request_id, actor_pubkey, actor_role, action, reason, \
             state, step_marker, enforcement_target_pubkey, enforcement_channel_id, grant_prior_role \
         ) VALUES ($1, $2, $3, $4, 'operator', $5, $6, 'succeeded', 'artifacts_done', $7, $8, $9) \
         ON CONFLICT (report_community_id, request_id) WHERE report_id IS NULL DO NOTHING",
    )
    .bind(action_id)
    .bind(community.as_uuid())
    .bind(input.request_id)
    .bind(input.actor_pubkey)
    .bind(ACTION)
    .bind(input.reason)
    .bind(input.receiver)
    .bind(input.channel_id)
    .bind(prior_role.as_deref())
    .execute(tx.conn())
    .await?
    .rows_affected();
    if inserted == 0 {
        // A concurrent attempt of the same request committed first.
        tx.rollback().await?;
        return find_grant(pool, input)
            .await?
            .ok_or_else(|| sqlx::Error::RowNotFound.into());
    }

    crate::store::channel_members::upsert_member_roles(
        &mut tx,
        input.channel_id,
        &[input.receiver.to_vec()],
        &["owner"],
        None,
    )
    .await?;
    sqlx::query(
        "INSERT INTO moderation_actions ( \
             id, community_id, actor_pubkey, action, target_pubkey, channel_id, \
             public_reason, actor_authority \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'relay_operator')",
    )
    .bind(buzz_core::new_row_id())
    .bind(community.as_uuid())
    .bind(input.actor_pubkey)
    .bind(ACTION)
    .bind(input.receiver)
    .bind(input.channel_id)
    .bind(input.reason)
    .execute(tx.conn())
    .await?;
    let payload = serde_json::json!({
        "action_id": action_id,
        "actor": hex::encode(input.actor_pubkey),
        "receiver": hex::encode(input.receiver),
        "added": prior_role.is_none(),
    });
    let dedup_key = action_id.to_string();
    enqueue_in_transaction(
        &mut tx,
        &NewOutboxItem {
            channel_id: Some(input.channel_id),
            kind: GRANT_NOTICE_KIND,
            dedup_key: Some(&dedup_key),
            payload: &payload,
            max_attempts: NOTICE_MAX_ATTEMPTS,
            run_after: std::time::Duration::ZERO,
            expires_after: None,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(OwnerGrant::Granted(OwnerGrantReceipt {
        action_id,
        prior_role,
    }))
}

impl Db {
    /// Grantable channels of the community named `name`, oldest first.
    ///
    /// Scope: [`Scope::Community`].
    #[datastore_span(name = "grantable_channels_named", system = "postgresql")]
    pub async fn grantable_channels_named(
        &self,
        scope: Scope,
        name: &str,
    ) -> Result<Vec<ChannelCandidate>> {
        let community = scope.whole_community_key()?;
        let rows = sqlx::query(concat!(
            "SELECT c.id, c.created_by, c.created_at FROM channels c \
             WHERE c.community_id = $1 AND c.name = $2 AND ",
            grantable!(),
            " ORDER BY c.created_at, c.id"
        ))
        .bind(community.as_uuid())
        .bind(name)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(ChannelCandidate {
                    id: row.try_get("id")?,
                    created_by: row.try_get("created_by")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }

    /// Make `input.receiver` an owner of `input.channel_id` (see the module
    /// docs). A retry of the same request returns the stored receipt.
    ///
    /// Scope: [`Scope::Channel`], for `input.community_id` and `input.channel_id`.
    #[datastore_span(name = "grant_channel_owner", system = "postgresql")]
    pub async fn grant_channel_owner(
        &self,
        scope: Scope,
        input: &OwnerGrantInput<'_>,
    ) -> Result<OwnerGrant> {
        let (community, channel) = scope.channel_key()?;
        if community != input.community_id || channel != input.channel_id {
            return Err(crate::DbError::InvalidData(
                "grant scope does not match its input".into(),
            ));
        }
        grant(&self.pool, input).await
    }
}
