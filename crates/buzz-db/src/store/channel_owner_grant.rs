//! A relay operator makes a person an owner of a channel.
//!
//! In two-signer mode a direct grant is refused and the grant runs only as an
//! approved `channel_owner_grant` command, inside the command's transaction.
//! Either way the signer-mode and roster locks come first, then shared
//! community admission (so a ban serializes with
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
use buzz_core::StoredEvent;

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

/// How a request named its channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelSelector<'a> {
    /// By id.
    Id(Uuid),
    /// By name, resolved to the one grantable channel that had it.
    Name(&'a str),
}

/// One grant request, as the operator sent it. Its retry identity: a stored
/// action with the same community and request id replays only when actor,
/// receiver, reason and selector all match. A by-name request replays by its
/// name, so a retry still finds it after the channel is renamed.
#[derive(Debug, Clone, Copy)]
pub struct GrantRequest<'a> {
    /// Tenant.
    pub community_id: CommunityId,
    /// Client idempotency key, unique per community.
    pub request_id: Uuid,
    /// Acting operator.
    pub actor_pubkey: &'a [u8],
    /// The person made owner.
    pub receiver: &'a [u8],
    /// Public reason.
    pub reason: Option<&'a str>,
    /// The channel as the request named it.
    pub channel: ChannelSelector<'a>,
}

/// A request with its channel resolved.
#[derive(Debug, Clone, Copy)]
pub struct OwnerGrantInput<'a> {
    /// The request.
    pub request: GrantRequest<'a>,
    /// Target channel; for a by-id request, the same id.
    pub channel_id: Uuid,
}

/// What a grant did, stored with its action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerGrantReceipt {
    /// Action id.
    pub action_id: Uuid,
    /// The channel granted.
    pub channel_id: Uuid,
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
    /// The receiver is the acting operator, a signer of the command, or on
    /// the staff or service operator roster.
    Staff,
    /// The channel's name is not the one the command was approved for.
    ChannelNameMismatch,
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

async fn find_grant(
    conn: &mut sqlx::PgConnection,
    request: &GrantRequest<'_>,
) -> Result<Option<OwnerGrant>> {
    let row = sqlx::query(
        "SELECT id, actor_pubkey, action, reason, enforcement_target_pubkey, \
                enforcement_channel_id, grant_channel_name, grant_prior_role \
         FROM relay_admin_actions \
         WHERE report_community_id = $1 AND request_id = $2 AND report_id IS NULL",
    )
    .bind(request.community_id.as_uuid())
    .bind(request.request_id)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let channel_id: Option<Uuid> = row.try_get("enforcement_channel_id")?;
    let name: Option<String> = row.try_get("grant_channel_name")?;
    let same_channel = match request.channel {
        ChannelSelector::Id(id) => name.is_none() && channel_id == Some(id),
        ChannelSelector::Name(n) => name.as_deref() == Some(n),
    };
    let same = same_channel
        && row.try_get::<Vec<u8>, _>("actor_pubkey")? == request.actor_pubkey
        && row.try_get::<String, _>("action")? == ACTION
        && row.try_get::<Option<String>, _>("reason")?.as_deref() == request.reason
        && row
            .try_get::<Option<Vec<u8>>, _>("enforcement_target_pubkey")?
            .as_deref()
            == Some(request.receiver);
    Ok(Some(if same {
        OwnerGrant::Replayed(OwnerGrantReceipt {
            action_id: row.try_get("id")?,
            channel_id: channel_id.ok_or(sqlx::Error::RowNotFound)?,
            prior_role: row.try_get("grant_prior_role")?,
        })
    } else {
        OwnerGrant::RequestIdReused
    }))
}

/// What a grant checks beyond its request: a command's approver, who may
/// not receive either, and the channel name the command was approved for.
#[derive(Debug, Clone, Copy, Default)]
struct CommandChecks<'a> {
    approver: Option<&'a [u8]>,
    expected_name: Option<&'a str>,
}

/// A direct grant: refused in two-signer mode, then [`grant_on`] in its own
/// transaction. The mode and roster locks come before community admission,
/// the order a command completion takes them in.
async fn grant(
    pool: &PgPool,
    control_plane: &crate::ControlPlane,
    input: &OwnerGrantInput<'_>,
) -> Result<OwnerGrant> {
    let connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let mut tx = sqlx::Transaction::begin(connection, None).await?;
    crate::runtime::request_deadline::limit(&mut tx).await?;
    crate::store::operator_commands::require_single_signer(&mut tx).await?;
    control_plane.lock_roster(&mut tx).await?;
    let mut tx = crate::CommunityTx::admit(
        tx,
        &crate::deletion::DeletionStore::new(pool.clone()),
        crate::WriteScope::Community(input.request.community_id),
    )
    .await?;
    let outcome = grant_on(
        &mut tx,
        control_plane,
        input,
        true,
        CommandChecks::default(),
    )
    .await?;
    if matches!(outcome, OwnerGrant::Granted(_)) {
        tx.commit().await?;
    }
    Ok(outcome)
}

/// The grant itself, on `tx`, which already holds the roster lock and
/// community admission. A direct grant first returns its stored outcome
/// (`replay`); a command never does, since the command row already makes it
/// idempotent. Only [`OwnerGrant::Granted`] leaves writes for the caller to
/// commit; every other outcome must be rolled back.
async fn grant_on(
    tx: &mut crate::CommunityTx,
    control_plane: &crate::ControlPlane,
    input: &OwnerGrantInput<'_>,
    replay: bool,
    checks: CommandChecks<'_>,
) -> Result<OwnerGrant> {
    let request = &input.request;
    let community = request.community_id;
    let refuse = |refusal| Ok(OwnerGrant::Refused(refusal));

    crate::store::relay_invite::lock_admission_shared(tx.conn(), community).await?;
    // The archive lock orders the check after any archive or TTL expiry
    // that committed first.
    match crate::store::channel_members::lock_channel_for_member_put(tx, input.channel_id).await {
        Err(crate::DbError::ChannelNotFound(_)) => {
            return refuse(OwnerGrantRefusal::ChannelNotGrantable)
        }
        locked => locked?,
    }
    // A stored request wins over every live check, including a concurrent
    // copy that committed while this one waited for the lock.
    if replay {
        if let Some(stored) = find_grant(tx.conn(), request).await? {
            return Ok(stored);
        }
    }
    // scope-lint: manual: binds c.community_id = $1 before the grantable!() predicate
    let name: Option<String> = sqlx::query_scalar(concat!(
        "SELECT c.name FROM channels c WHERE c.community_id = $1 AND c.id = $2 AND ",
        grantable!()
    ))
    .bind(community.as_uuid())
    .bind(input.channel_id)
    .fetch_optional(tx.conn())
    .await?;
    let Some(name) = name else {
        return refuse(OwnerGrantRefusal::ChannelNotGrantable);
    };
    if checks
        .expected_name
        .is_some_and(|expected| expected != name)
    {
        return refuse(OwnerGrantRefusal::ChannelNameMismatch);
    }

    // The acting operator never receives, even one whose staff row was
    // removed after the request authenticated.
    if request.receiver == request.actor_pubkey || checks.approver == Some(request.receiver) {
        return refuse(OwnerGrantRefusal::Staff);
    }
    // Read under the roster lock the caller holds: an appointment or service
    // grant that committed first refuses the grant, and a later one waits
    // for it to commit.
    if control_plane
        .is_rostered_or_service(tx.conn(), request.receiver)
        .await?
    {
        return refuse(OwnerGrantRefusal::Staff);
    }
    let user: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2 FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(request.receiver)
    .fetch_optional(tx.conn())
    .await?;
    match user {
        None => return refuse(OwnerGrantRefusal::NoUserRecord),
        Some(Some(_)) => return refuse(OwnerGrantRefusal::Agent),
        Some(None) => {}
    }
    if crate::store::moderation::restriction_state_on(tx.conn(), community, request.receiver)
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
    .bind(request.receiver)
    .fetch_optional(tx.conn())
    .await?;
    if prior_role.as_deref() == Some("owner") {
        return refuse(OwnerGrantRefusal::AlreadyOwner);
    }

    let action_id = buzz_core::new_row_id();
    let inserted = sqlx::query(
        "INSERT INTO relay_admin_actions ( \
             id, report_community_id, request_id, actor_pubkey, actor_role, action, reason, \
             state, step_marker, enforcement_target_pubkey, enforcement_channel_id, \
             grant_channel_name, grant_prior_role \
         ) VALUES ($1, $2, $3, $4, 'operator', $5, $6, 'succeeded', 'artifacts_done', $7, $8, $9, $10) \
         ON CONFLICT (report_community_id, request_id) WHERE report_id IS NULL DO NOTHING",
    )
    .bind(action_id)
    .bind(community.as_uuid())
    .bind(request.request_id)
    .bind(request.actor_pubkey)
    .bind(ACTION)
    .bind(request.reason)
    .bind(request.receiver)
    .bind(input.channel_id)
    .bind(match request.channel {
        ChannelSelector::Id(_) => None,
        ChannelSelector::Name(name) => Some(name),
    })
    .bind(prior_role.as_deref())
    .execute(tx.conn())
    .await?
    .rows_affected();
    if inserted == 0 {
        // A direct copy is caught by the lookup under the channel lock; a
        // request id reused across channels, or a command id that an old
        // direct grant already used, lands here.
        return Ok(OwnerGrant::RequestIdReused);
    }

    crate::store::channel_members::upsert_member_roles(
        tx,
        input.channel_id,
        &[request.receiver.to_vec()],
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
    .bind(request.actor_pubkey)
    .bind(ACTION)
    .bind(request.receiver)
    .bind(input.channel_id)
    .bind(request.reason)
    .execute(tx.conn())
    .await?;
    let payload = serde_json::json!({
        "action_id": action_id,
        "actor": hex::encode(request.actor_pubkey),
        "receiver": hex::encode(request.receiver),
    });
    let dedup_key = action_id.to_string();
    enqueue_in_transaction(
        tx,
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
    Ok(OwnerGrant::Granted(OwnerGrantReceipt {
        action_id,
        channel_id: input.channel_id,
        prior_role,
    }))
}

/// The Redis publishes a grant's delivery owes, as bits of
/// `grant_pending_publishes`.
pub mod pending {
    /// The kind:39000 group metadata.
    pub const METADATA: i16 = 1;
    /// The kind:39001 group admins.
    pub const ADMINS: i16 = 2;
    /// The kind:39002 group members.
    pub const MEMBERS: i16 = 4;
    /// The kind:40099 channel notice.
    pub const CHANNEL: i16 = 8;
    /// The kind:44100 receiver notification.
    pub const RECEIVER: i16 = 16;
}

/// A grant's two notices: the kind:40099 in its channel and the kind:44100
/// to its receiver.
#[derive(Debug, Clone)]
pub struct GrantNotices {
    /// The kind:40099 channel notice.
    pub channel: StoredEvent,
    /// The kind:44100 receiver notification.
    pub receiver: StoredEvent,
    /// The [`pending`] publishes recorded with the notices.
    pub pending: i16,
}

async fn load_notices(
    pool: &PgPool,
    community: CommunityId,
    channel: Vec<u8>,
    receiver: Vec<u8>,
    pending: Option<i16>,
) -> Result<GrantNotices> {
    let load = |id: Vec<u8>| async move {
        crate::event::get_event_by_id_including_deleted(pool, community, &id)
            .await?
            .ok_or_else(|| crate::DbError::InvalidData("grant notice event missing".into()))
    };
    Ok(GrantNotices {
        channel: load(channel).await?,
        receiver: load(receiver).await?,
        pending: pending.unwrap_or(0),
    })
}

async fn recorded_notices(
    pool: &PgPool,
    community: CommunityId,
    channel_id: Uuid,
    action_id: Uuid,
) -> Result<Option<GrantNotices>> {
    let row = sqlx::query(
        "SELECT a.grant_notice_event_id, a.grant_receiver_event_id, a.grant_pending_publishes, \
                c.id IS NOT NULL AND c.deleted_at IS NULL AS live \
         FROM relay_admin_actions a \
         LEFT JOIN channels c ON c.community_id = $1 AND c.id = $3 \
         WHERE a.report_community_id = $1 AND a.id = $2 AND a.action = $4",
    )
    .bind(community.as_uuid())
    .bind(action_id)
    .bind(channel_id)
    .bind(ACTION)
    .fetch_one(pool)
    .await?;
    if !row.try_get::<Option<bool>, _>("live")?.unwrap_or(false) {
        return Err(crate::DbError::ChannelNotFound(channel_id));
    }
    match (
        row.try_get::<Option<Vec<u8>>, _>("grant_notice_event_id")?,
        row.try_get::<Option<Vec<u8>>, _>("grant_receiver_event_id")?,
    ) {
        (Some(channel), Some(receiver)) => Ok(Some(
            load_notices(
                pool,
                community,
                channel,
                receiver,
                row.try_get("grant_pending_publishes")?,
            )
            .await?,
        )),
        _ => Ok(None),
    }
}

async fn store_notices(
    pool: &PgPool,
    community: CommunityId,
    channel_id: Uuid,
    action_id: Uuid,
    channel_notice: &nostr::Event,
    receiver_notice: &nostr::Event,
    pending: i16,
) -> Result<(GrantNotices, bool)> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Community(community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let row = sqlx::query(
        "SELECT grant_notice_event_id, grant_receiver_event_id, grant_pending_publishes \
         FROM relay_admin_actions \
         WHERE report_community_id = $1 AND id = $2 AND action = $3 FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(action_id)
    .bind(ACTION)
    .fetch_one(tx.conn())
    .await?;
    let stored: (Option<Vec<u8>>, Option<Vec<u8>>) = (
        row.try_get("grant_notice_event_id")?,
        row.try_get("grant_receiver_event_id")?,
    );
    if let (Some(channel), Some(receiver)) = stored {
        let recorded = row.try_get("grant_pending_publishes")?;
        drop(tx);
        return Ok((
            load_notices(pool, community, channel, receiver, recorded).await?,
            false,
        ));
    }
    let (channel, channel_inserted) =
        crate::event::insert_event_in_transaction(&mut tx, channel_notice, Some(channel_id))
            .await?;
    let (receiver, receiver_inserted) =
        crate::event::insert_event_in_transaction(&mut tx, receiver_notice, None).await?;
    // Index the `p` tags as the normal event writer does: the receiver's
    // reconnect filter (`#p`) reads the 44100 through `event_mentions`.
    if channel_inserted {
        crate::insert_mentions_in_transaction(&mut tx, channel_notice, Some(channel_id)).await?;
    }
    if receiver_inserted {
        crate::insert_mentions_in_transaction(&mut tx, receiver_notice, None).await?;
    }
    sqlx::query(
        "UPDATE relay_admin_actions \
         SET grant_notice_event_id = $3, grant_receiver_event_id = $4, \
             grant_pending_publishes = $5, updated_at = now() \
         WHERE report_community_id = $1 AND id = $2",
    )
    .bind(community.as_uuid())
    .bind(action_id)
    .bind(channel.event.id.as_bytes().as_slice())
    .bind(receiver.event.id.as_bytes().as_slice())
    .bind(pending)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok((
        GrantNotices {
            channel,
            receiver,
            pending,
        },
        true,
    ))
}

impl Db {
    /// The stored outcome of `request`, if its request id was used: the
    /// receipt when it is the same request, else
    /// [`OwnerGrant::RequestIdReused`]. Read before any live check, so a lost
    /// response stays recoverable after the channel or receiver changes.
    ///
    /// Scope: [`Scope::Community`], for `request.community_id`.
    #[datastore_span(name = "find_channel_owner_grant", system = "postgresql")]
    pub async fn find_channel_owner_grant(
        &self,
        scope: Scope,
        request: &GrantRequest<'_>,
    ) -> Result<Option<OwnerGrant>> {
        if scope.whole_community_key()? != request.community_id {
            return Err(crate::DbError::InvalidData(
                "grant scope does not match its request".into(),
            ));
        }
        let mut conn = self.pool.acquire().await?;
        find_grant(&mut conn, request).await
    }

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
        // scope-lint: manual: binds c.community_id = $1 before the grantable!() predicate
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

    /// Make `request.receiver` an owner of `input.channel_id` (see the module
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
        if community != input.request.community_id
            || channel != input.channel_id
            || matches!(input.request.channel, ChannelSelector::Id(id) if id != channel)
        {
            return Err(crate::DbError::InvalidData(
                "grant scope does not match its input".into(),
            ));
        }
        grant(&self.pool, &self.control_plane(), input).await
    }

    /// Run an approved `channel_owner_grant` command's grant inside the
    /// completion's transaction, so it commits with the command's receipt.
    /// Its request id is the command id; `approver` may not receive, and the
    /// channel must still be named `expected_name`. Hands the completion back
    /// with the outcome; the caller finishes it only on
    /// [`OwnerGrant::Granted`] and drops it otherwise, rolling back.
    ///
    /// Scope: [`Scope::Channel`], for `input.community_id` and `input.channel_id`.
    #[datastore_span(name = "grant_channel_owner_command", system = "postgresql")]
    pub async fn grant_channel_owner_command(
        &self,
        completion: Box<crate::store::operator_commands::CommandCompletion>,
        scope: Scope,
        input: &OwnerGrantInput<'_>,
        approver: Option<&[u8]>,
        expected_name: &str,
    ) -> Result<(
        Box<crate::store::operator_commands::CommandCompletion>,
        OwnerGrant,
    )> {
        let (community, channel) = scope.channel_key()?;
        if community != input.request.community_id
            || channel != input.channel_id
            || input.request.request_id != completion.command.id
            || input.request.channel != ChannelSelector::Id(channel)
        {
            return Err(crate::DbError::InvalidData(
                "grant scope does not match its command".into(),
            ));
        }
        let crate::store::operator_commands::CommandCompletion {
            mut tx,
            command,
            signers,
        } = *completion;
        let control_plane = self.control_plane();
        // Already held since the signer re-check; taken here too so the
        // order holds for any caller.
        control_plane.lock_roster(&mut tx).await?;
        let mut tx = crate::CommunityTx::admit(
            tx,
            &crate::deletion::DeletionStore::new(self.pool.clone()),
            crate::WriteScope::Community(community),
        )
        .await?;
        let checks = CommandChecks {
            approver,
            expected_name: Some(expected_name),
        };
        let outcome = grant_on(&mut tx, &control_plane, input, false, checks).await?;
        let tx = tx.into_transaction().await?;
        Ok((
            Box::new(crate::store::operator_commands::CommandCompletion {
                tx,
                command,
                signers,
            }),
            outcome,
        ))
    }

    /// Grant `action_id`'s notices if they were stored, so a redelivery
    /// republishes them without rebuilding the channel's discovery events.
    /// [`crate::DbError::ChannelNotFound`] once the channel is deleted.
    ///
    /// Scope: [`Scope::Channel`], the grant's community and channel.
    #[datastore_span(name = "channel_owner_grant_notices", system = "postgresql")]
    pub async fn channel_owner_grant_notices(
        &self,
        scope: Scope,
        action_id: Uuid,
    ) -> Result<Option<GrantNotices>> {
        let (community, channel) = scope.channel_key()?;
        recorded_notices(&self.pool, community, channel, action_id).await
    }

    /// Store grant `action_id`'s notices once. The first call inserts
    /// `channel_notice` and `receiver_notice` and records their ids and the
    /// [`pending`] publishes on the action in one transaction, and returns
    /// `true`; a later call stores nothing and returns the recorded events
    /// and `false`, so a redelivery republishes rather than adds.
    /// Freshly signed notices clear the old-event limit on new channel events
    /// however late the first delivery is.
    ///
    /// Scope: [`Scope::Channel`], the grant's community and channel.
    #[datastore_span(name = "store_channel_owner_grant_notices", system = "postgresql")]
    pub async fn store_channel_owner_grant_notices(
        &self,
        scope: Scope,
        action_id: Uuid,
        channel_notice: &nostr::Event,
        receiver_notice: &nostr::Event,
        pending: i16,
    ) -> Result<(GrantNotices, bool)> {
        let (community, channel) = scope.channel_key()?;
        store_notices(
            &self.pool,
            community,
            channel,
            action_id,
            channel_notice,
            receiver_notice,
            pending,
        )
        .await
    }

    /// Clear the `published` bits from grant `action_id`'s [`pending`]
    /// publishes. Bits are only ever cleared, so a stale delivery cannot
    /// make a publish owed again.
    ///
    /// Scope: [`Scope::Channel`], the grant's community and channel.
    #[datastore_span(name = "clear_channel_owner_grant_published", system = "postgresql")]
    pub async fn clear_channel_owner_grant_published(
        &self,
        scope: Scope,
        action_id: Uuid,
        published: i16,
    ) -> Result<()> {
        let (community, _) = scope.channel_key()?;
        sqlx::query(
            "UPDATE relay_admin_actions \
             SET grant_pending_publishes = grant_pending_publishes & ~$3, updated_at = now() \
             WHERE report_community_id = $1 AND id = $2 AND action = $4",
        )
        .bind(community.as_uuid())
        .bind(action_id)
        .bind(published)
        .bind(ACTION)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
