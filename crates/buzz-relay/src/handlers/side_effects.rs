//! NIP-29 and NIP-25 side-effect handlers.

use buzz_db::Scope;
use std::sync::Arc;

use nostr::{Event, EventBuilder, Kind, Tag};
use tracing::{error, info, warn};
use uuid::Uuid;

use buzz_core::kind::{
    event_kind_u32, is_parameterized_replaceable, AUTHOR_ONLY_KINDS, KIND_AGENT_PROFILE,
    KIND_DM_VISIBILITY, KIND_GIT_REPO_ANNOUNCEMENT, KIND_IA_ARCHIVED, KIND_IA_ARCHIVED_LIST,
    KIND_IA_UNARCHIVED, KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION,
    KIND_NIP29_GROUP_ADMINS, KIND_NIP29_GROUP_MEMBERS, KIND_NIP29_GROUP_METADATA,
    KIND_NIP43_MEMBERSHIP_LIST, KIND_REACTION, KIND_THREAD_SUMMARY, KIND_VERIFIED_PROFILE,
};
use buzz_core::StoredEvent;
use buzz_db::channel::{group_members_tags, MemberRecord, MemberRole};

use super::channel_authz::{self, ChannelAuthzError, RemoveOtherDecision};
use super::event::dispatch_persistent_event;
use crate::protocol::RelayMessage;
use crate::state::AppState;
use buzz_core::tenant::TenantContext;
use buzz_pubsub::EventTopic;

/// Check if a kind is an admin kind (9000-9022) that needs pre-storage validation.
pub fn is_admin_kind(kind: u32) -> bool {
    matches!(kind, 9000..=9022)
}

/// Check if a kind triggers side effects after storage.
///
/// NOTE: kind:7 (reaction) is intentionally excluded — dedup and DB writes are
/// handled in `ingest_event()` before storage so we can short-circuit on
/// duplicates without storing the event at all.
pub fn is_side_effect_kind(kind: u32) -> bool {
    matches!(kind, 0 | 5 | 9000..=9022 | KIND_GIT_REPO_ANNOUNCEMENT | KIND_AGENT_PROFILE | 41001..=41003 | 40099)
}

/// Apply the three live side effects that must follow a successful admin kick:
///
/// 1. `invalidate_membership` — drops the 10 s membership-cache entry on this pod
///    AND publishes a cross-pod `CacheInvalidation::Membership` message so every
///    other relay instance also drops the entry. Subsequent REQ / fan-out
///    `is_member_cached` calls on any pod see the removal immediately.
/// 2. `evict_live_channel_subscriptions` — closes open channel subscriptions for
///    the kicked pubkey **on this pod only**. A session connected to a different
///    pod keeps its inert subscription state, but will not receive messages from
///    this channel: the cross-pod membership invalidation (step 1) ensures that
///    `filter_fanout_by_access` re-checks membership before delivery and denies
///    the removed user on every pod. The same pod-local eviction primitive is
///    used by the remove (kind 9001) and leave (kind 9022) paths; cross-pod
///    remote `CLOSED` frame delivery is not yet implemented (tracked separately).
/// 3. `disable_departed_member_workflows` — durably disables any workflows the
///    kicked user owned in this channel (SEC-006).
///
/// These are identical to what `persist_remove_user` (kind 9001 path) fires after
/// removing a member. Without them a kicked user's live WebSocket session retains
/// full channel access: the `channel_members.removed_at` write is invisible to
/// the running subscription and the membership cache until natural expiry, which
/// is exactly the "kick reported success but user still in channel" symptom.
///
/// # Return value
///
/// Returns `Ok(())` on successful convergence — both after effects committed
/// and after an intentional re-added skip (the kick is still correctly enforced;
/// the membership was legitimately restored). Returns `Err` when fence
/// acquisition, the workflow-disable UPDATE, or the transaction commit fail —
/// the caller must propagate the error rather than finalizing the action as
/// succeeded, so the `mutation_committed` marker remains recoverable for a later
/// retry.
///
/// **Fencing:** eviction and workflow-disable are gated behind a
/// `membership_removal_fence` that acquires the same `pg_advisory_xact_lock` as
/// `add_member` and holds it through both destructive effects. This prevents the
/// window where a concurrent re-add could commit between the `removed_at` check
/// and the effects: any `add_member` either serializes before the fence (the
/// fence then observes `removed_at IS NULL` and skips effects) or waits until
/// after the effects complete (the re-add then succeeds cleanly). Cache
/// invalidation fires unconditionally before the fence — stale-positive is
/// always safe to drop.
///
/// The workflow-disable UPDATE (SEC-006) runs on the fence's own connection
/// via [`buzz_db::channel_members::MembershipRemovalFence::commit_disabling_workflows`]
/// rather than acquiring a second pool connection. This prevents a self-deadlock
/// when N concurrent kicks ≥ pool size: each kick holds one connection while
/// the disable would otherwise wait for a second — a cycle the 3 s acquire
/// timeout would "resolve" by silently skipping the durable revocation.
pub(crate) async fn apply_kick_live_side_effects(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    target_pubkey: &[u8],
) -> Result<(), anyhow::Error> {
    // Cache invalidation is unconditionally safe — drops a stale positive.
    state.invalidate_membership(tenant, channel_id, target_pubkey);

    // Acquire the membership advisory lock and check that the member is still
    // removed. The fence guard keeps the lock alive through eviction and
    // workflow-disable so no concurrent add_member can commit in that window.
    let fence = state
        .db
        .membership_removal_fence(
            Scope::Channel(tenant.community(), channel_id),
            target_pubkey,
        )
        .await
        .map_err(|e| {
            warn!(
                channel = %channel_id,
                target_pubkey = %hex::encode(target_pubkey),
                error = %e,
                "kick live effects: membership_removal_fence failed; \
                 skipping eviction and workflow-disable"
            );
            e
        })?;

    if !fence.still_removed {
        // Member was re-added before this driver acquired the fence.
        // Skip eviction and workflow-disable so the re-add is not undone.
        // This is successful convergence: the kick is enforced; membership was
        // legitimately restored.
        tracing::info!(
            channel = %channel_id,
            target_pubkey = %hex::encode(target_pubkey),
            "kick live effects: member re-added before fence acquired; \
             skipping eviction and workflow-disable"
        );
        return Ok(());
    }

    // Still removed — fire effects while the lock is held.
    // Eviction first (no DB write needed), then commit the fence with the
    // workflow-disable UPDATE on the same connection so no second pool
    // connection is needed (pool-exhaustion deadlock prevention — see module doc).
    evict_live_channel_subscriptions(tenant, state, channel_id, target_pubkey).await;
    match fence
        .commit_disabling_workflows(tenant.community(), channel_id, target_pubkey)
        .await
    {
        Ok(0) => {}
        Ok(n) => {
            tracing::info!(
                channel = %channel_id,
                owner = %hex::encode(target_pubkey),
                disabled = n,
                "Disabled departed member's workflows"
            );
            state
                .workflow_engine
                .invalidate_channel_workflows(tenant.community(), channel_id);
        }
        Err(e) => {
            warn!(
                channel = %channel_id,
                owner = %hex::encode(target_pubkey),
                error = %e,
                "Failed to disable departed member's workflows; \
                 kick live effects returning error so caller can retry"
            );
            return Err(e.into());
        }
    }

    // The removal is committed: refresh the channel's discovery roster, then
    // tell the kicked member, as a kind:9001 removal does. The notice tells a
    // client to re-read that roster, so a failed refresh returns before it and
    // the moderation driver retries the action. A channel deleted since the
    // kick has no roster to refresh: that is convergence, once its discovery
    // is gone. A recovery re-drive repeats both; the refresh is replaceable
    // and a repeated notice is a harmless hint. A failed notice is logged and
    // does not undo the kick.
    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        if !matches!(
            e.downcast_ref::<buzz_db::DbError>(),
            Some(buzz_db::DbError::ChannelNotFound(_))
        ) {
            return Err(e);
        }
        state
            .db
            .soft_delete_discovery_events(
                Scope::Channel(tenant.community(), channel_id),
                state.relay_keypair.public_key().as_bytes(),
            )
            .await?;
    }
    if let Err(e) = emit_membership_notification(
        tenant,
        state,
        channel_id,
        target_pubkey,
        state.relay_keypair.public_key().as_bytes(),
        KIND_MEMBER_REMOVED_NOTIFICATION,
    )
    .await
    {
        warn!(channel = %channel_id, error = %e, "membership notification emission failed");
    }
    Ok(())
}

async fn evict_live_channel_subscriptions(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    target_pubkey: &[u8],
) {
    let conn_ids = state
        .conn_manager
        .connection_ids_for_pubkey_in_community(tenant.community(), target_pubkey);

    for conn_id in conn_ids {
        evict_conn_channel_subscriptions(tenant, state, channel_id, conn_id).await;
    }
}

/// Durably disable a departing member's workflows in the channel (SEC-006).
///
/// Used by the inline remove paths (kind 9001 / kind 9022) where the member
/// removal DB write has already committed and the caller does not hold a fence
/// connection. For the fenced kick path (`apply_kick_live_side_effects`) use
/// [`buzz_db::channel_members::MembershipRemovalFence::commit_disabling_workflows`]
/// instead, which runs the UPDATE on the fence's own connection to avoid the
/// pool-exhaustion self-deadlock.
///
/// A workflow runs with its owner's standing authority; once the owner is no
/// longer a member their workflows must stop firing on every path — event
/// triggers, the scheduler, manual triggers, and the webhook endpoint all
/// honor `enabled = FALSE`. The per-fire authority gate in `buzz-workflow` is
/// the fail-closed backstop; this makes the revocation durable and immediately
/// visible.
///
/// Failures are logged, not propagated: membership removal has already been
/// committed, and the per-fire gate still denies a removed owner even if this
/// disable write is lost.
async fn disable_departed_member_workflows(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    target_pubkey: &[u8],
) {
    match state
        .db
        .disable_workflows_for_owner_in_channel(
            Scope::Channel(tenant.community(), channel_id),
            target_pubkey,
        )
        .await
    {
        Ok(0) => {}
        Ok(n) => {
            tracing::info!(
                channel = %channel_id,
                owner = %hex::encode(target_pubkey),
                disabled = n,
                "Disabled departed member's workflows"
            );
            state
                .workflow_engine
                .invalidate_channel_workflows(tenant.community(), channel_id);
        }
        Err(e) => {
            warn!(
                channel = %channel_id,
                owner = %hex::encode(target_pubkey),
                error = %e,
                "Failed to disable departed member's workflows — per-fire authority gate still denies"
            );
        }
    }
}

/// Close every live channel-scoped subscription on `conn_id`, removing them from
/// the connection's local map and sending `CLOSED restricted` for each; a
/// holder that a pending same-ID REQ is replacing is only retired. Runs
/// under the connection's lifecycle lock so a concurrent same-ID claim is
/// either fully before (and revoked) or fully after (and untouched).
pub(crate) async fn evict_conn_channel_subscriptions(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    conn_id: uuid::Uuid,
) {
    // No map means the connection already ran its final cleanup, which
    // removed its registry entries under this same lock.
    let Some(subscriptions) = state.conn_manager.subscriptions_for(conn_id) else {
        return;
    };
    let mut conn_subscriptions = subscriptions.lock().await;
    let removed = state.sub_registry.remove_channel_subscriptions_scoped(
        tenant.community(),
        conn_id,
        channel_id,
    );
    for update in removed {
        // A newer same-ID REQ that has not claimed yet owns the ID and is
        // replacing this holder, so the client already treats the holder as
        // gone (NIP-01): retire it without touching the newer request's token
        // or sending a frame for the ID.
        let replaced = conn_subscriptions
            .get(&update.sub_id)
            .is_some_and(|held| !held.claimed);
        // A multi-channel sub keeps its other channels (and its map token).
        state
            .pubsub
            .release_topic(tenant, buzz_pubsub::EventTopic::Channel(channel_id))
            .await;
        // A sync cannot keep its other channels: its set is no longer exact,
        // so the whole sync ends with a resync (NIP-AR Sync rule 9).
        let sync = state.artifact_syncs.remove(conn_id, &update.sub_id);
        if sync && !update.removed {
            if let Some(rest) = state
                .sub_registry
                .remove_subscription(conn_id, &update.sub_id)
            {
                super::close::release_scope_topics(state, tenant, &rest.scope).await;
            }
        }
        if (update.removed || sync) && !replaced {
            conn_subscriptions.remove(&update.sub_id);
            let reason = if sync {
                "resync: channel access changed"
            } else {
                "restricted: channel access revoked"
            };
            if !state
                .conn_manager
                .send_to(conn_id, RelayMessage::closed(&update.sub_id, reason))
            {
                // Terminal frame lost — cancel so the subscription is not
                // silently orphaned on a congested connection.
                state.conn_manager.cancel_conn(conn_id);
            }
        }
    }
}

/// Revoke live channel subscriptions held by connections whose authenticated
/// pubkey is not a current member. Used when an open channel flips to private:
/// non-members could have subscribed while it was open. Fan-out now re-checks
/// membership per event as the delivery-time safety net; this eviction closes
/// subscriptions promptly so clients stop treating the channel as live.
async fn evict_non_member_channel_subscriptions(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
) -> anyhow::Result<()> {
    let members = state
        .db
        .get_members_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await?;
    let member_pubkeys: std::collections::HashSet<Vec<u8>> =
        members.into_iter().map(|m| m.pubkey).collect();

    for conn_id in state
        .sub_registry
        .channel_subscriber_conns_scoped(tenant.community(), channel_id)
    {
        let is_member = match state.conn_manager.pubkey_for_conn(conn_id) {
            Some(pubkey) => member_pubkeys.contains(&pubkey),
            None => false,
        };
        if !is_member {
            evict_conn_channel_subscriptions(tenant, state, channel_id, conn_id).await;
        }
    }
    Ok(())
}

/// Close every live subscription on a channel, for all subscribers, sending
/// `CLOSED restricted: channel access revoked` to each.
///
/// Used when a channel is archived (e.g. the ephemeral-channel reaper): the
/// channel becomes unusable for everyone, so all live subscriptions must close.
/// The `channel access revoked` reason is in the client's drop-set, so a
/// connected agent drops just that channel and keeps its socket — no reconnect
/// storm. Offline/reconnecting clients are covered by the discovery-time
/// `archived=true` skip in `discover_channels`.
pub async fn evict_all_channel_subscriptions(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
) {
    for conn_id in state
        .sub_registry
        .channel_subscriber_conns_scoped(tenant.community(), channel_id)
    {
        evict_conn_channel_subscriptions(tenant, state, channel_id, conn_id).await;
    }
}

/// Dispatch side effects for a stored event.
pub async fn handle_side_effects(
    tenant: &TenantContext,
    kind: u32,
    event: &Event,
    state: &Arc<AppState>,
    repo_reservation: Option<RepoReservation>,
    co_owner: Option<Vec<u8>>,
) -> anyhow::Result<()> {
    match kind {
        0 => handle_kind0_profile(tenant, event, state).await,
        5 => handle_standard_deletion_event(tenant, event, state).await,
        // kind:9000 belongs to the atomic put-user path in ingest, which
        // reports each person's result.
        9000 => Err(anyhow::anyhow!("kind:9000 requires persist_put_user")),
        9001 => Err(anyhow::anyhow!("kind:9001 requires persist_remove_user")),
        // kind:9002 belongs to the atomic persistence path in ingest.
        9002 => Err(anyhow::anyhow!("kind:9002 requires atomic persistence")),
        // kind:9005 belongs to the atomic deletion path in ingest.
        9005 => Err(anyhow::anyhow!("kind:9005 requires persist_deletion")),
        9007 => handle_create_group(tenant, event, state, co_owner).await,
        9008 => handle_delete_group(tenant, event, state).await,
        9009 => {
            warn!(
                kind = kind,
                "NIP-29 kind 9009 handler deferred to future phase"
            );
            Ok(())
        }
        9021 => handle_join_request(tenant, event, state).await,
        9022 => handle_leave_request(tenant, event, state).await,
        KIND_GIT_REPO_ANNOUNCEMENT => {
            let reservation = repo_reservation
                .ok_or_else(|| anyhow::anyhow!("missing committed repo announcement"))?;
            seed_repo_announcement(tenant, event, state, reservation, &Default::default()).await
        }
        KIND_AGENT_PROFILE => handle_agent_profile(tenant, event, state).await,
        // kind:7 (reaction) handled inline in ingest_event() before storage.
        _ => Ok(()),
    }
}

/// Rejection for a deletion whose sender may not delete the target. A missing
/// target gets the same text, so the error never reveals whether, or where,
/// the target exists.
pub(crate) const DELETION_TARGET_DENIED: &str = "deletion target not found or not deletable by you";

/// Kinds that no NIP-09 `kind:5` deletion request may touch, whoever sends it.
/// Denied with [`DELETION_TARGET_DENIED`] before any authority or privacy-tag
/// diagnostic so callers cannot learn whether a target exists or what kind it
/// has. NIP-OA role grants are revoked only by retirement.
fn undeletable_by_request(kind: u32) -> bool {
    matches!(
        kind,
        KIND_VERIFIED_PROFILE
            | buzz_core::kind::KIND_SCHEDULE_INSTRUCTION
            | buzz_core::kind::KIND_SCHEDULE_STATUS
            | buzz_core::kind::KIND_AGENT_ROLE_GRANT
    )
}
/// The kind 5 target `target_id`, including a soft-deleted one, when `actor`
/// is its effective author or that author's owning human; `None` when the
/// target is missing or `actor` has no authority over it.
pub(crate) async fn authorized_standard_deletion_target(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    actor: &[u8],
    target_id: &[u8],
) -> anyhow::Result<Option<StoredEvent>> {
    let Some(target) = state
        .db
        .get_event_by_id_including_deleted_for_event_write(
            Scope::Community(tenant.community()),
            target_id,
        )
        .await?
    else {
        return Ok(None);
    };
    // The profile's p tag names its subject, not an author with deletion rights;
    // NIP-09 deletion requests never reach NIP-SL schedule instructions or statuses.
    if undeletable_by_request(event_kind_u32(&target.event)) {
        return Ok(None);
    }
    let author = effective_message_author(&target.event, &state.relay_keypair.public_key());
    let authorized = author == actor
        || state
            .db
            .is_agent_owner(Scope::Home(tenant.community()), &author, actor)
            .await?;
    Ok(authorized.then_some(target))
}

/// Whether `actor` may delete `author`'s event of `target_kind` in
/// `channel_id` with kind 9005: the author while still a member or the channel
/// is open (a removed member of a private channel loses this), a channel
/// owner/admin, or the owning human of the author agent, even when that human
/// is not a channel member.
async fn may_delete_channel_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    channel_id: Uuid,
    author: &[u8],
    actor: &[u8],
    target_kind: u32,
) -> anyhow::Result<bool> {
    // An author deleting their own event re-passes the channel write gate, so a
    // removed private-channel member cannot mutate old messages after access is
    // revoked, a guest cannot delete either, and a writer may delete only its
    // chat events.
    if author_delete_can_use_self_delete_path(author, actor, event)
        && super::ingest::check_channel_membership(
            tenant.community(),
            state,
            channel_id,
            actor,
            None,
            super::ingest::ChannelWrite::for_own_target_kind(target_kind),
        )
        .await
        .is_ok()
    {
        return Ok(true);
    }
    Ok(actor_is_channel_owner_or_admin(
        &state
            .db
            .get_members(Scope::Channel(tenant.community(), channel_id))
            .await?,
        actor,
    ) || state
        .db
        .is_agent_owner(Scope::Home(tenant.community()), author, actor)
        .await?)
}

/// Validate a standard NIP-09 deletion event before it is stored.
///
/// Buzz accepts standard deletions for self-authored events, plus the owning
/// human deleting their agent's events (mirrors `validate_edit_ownership`).
/// Channel admin deletions continue to use kind 9005.
pub async fn validate_standard_deletion_event(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let actor_bytes = effective_message_author(event, &state.relay_keypair.public_key());
    let target_ids = extract_target_event_ids(event);

    if !has_e_tag(event) {
        // a-tag deletion: verify author owns the addressable event. Unlike the
        // `e` path below, this does not re-gate the channel by the target's
        // kind: no channel-scoped addressable kind is author-deletable here
        // today (workflow defs have their own path; the pins list is
        // relay-signed). A new channel-scoped addressable kind needs the same
        // `ChannelWrite::for_own_target_kind` gate, or a writer could delete
        // one it wrote as a member.
        let a_tag = event
            .tags
            .iter()
            .find(|t| t.kind().to_string() == "a")
            .and_then(|t| t.content().map(|s| s.to_string()))
            .ok_or_else(|| anyhow::anyhow!("missing e or a tag for target"))?;
        let parts: Vec<&str> = a_tag.splitn(3, ':').collect();
        if parts.len() < 2 {
            return Err(anyhow::anyhow!("invalid a-tag format"));
        }
        if let Ok(target_kind) = parts[0].parse() {
            if undeletable_by_request(target_kind) {
                anyhow::bail!(DELETION_TARGET_DENIED);
            }
            check_deletion_privacy_k_tag(event, target_kind)?;
        }
        let target_pubkey_bytes =
            hex::decode(parts[1]).map_err(|_| anyhow::anyhow!("invalid pubkey in a-tag"))?;
        if target_pubkey_bytes != actor_bytes
            && !state
                .db
                .is_agent_owner(
                    Scope::Home(tenant.community()),
                    &target_pubkey_bytes,
                    &actor_bytes,
                )
                .await?
        {
            return Err(anyhow::anyhow!(DELETION_TARGET_DENIED));
        }
        // The coordinate of a channel's member list names the channel in its
        // `d` tag. Whoever may delete the coordinate, a channel with a
        // membership authority keeps its list.
        if let Some(Ok(target_kind)) = parts.first().map(|kind| kind.parse::<u32>()) {
            let channel = parts.get(2).and_then(|d| Uuid::parse_str(d).ok());
            super::membership_authority::refuse_member_list_deletion(
                state,
                tenant.community(),
                target_kind,
                channel,
            )
            .await?;
        }
        return Ok(());
    }

    for target_id in target_ids {
        // Authority first: every later error depends on the target's kind,
        // which a sender without authority must not learn.
        let target_event =
            authorized_standard_deletion_target(tenant, state, &actor_bytes, &target_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!(DELETION_TARGET_DENIED))?;
        if matches!(target_event.event.kind.as_u16(), 45010 | 45011) {
            anyhow::bail!(
                "artifacts cannot be deleted with kind 5; use op=delete or kind 9005 redaction"
            );
        }
        // Ingest gated the channel as a chat write. A non-chat target needs the
        // authority to post it again, so a writer cannot delete a forum post
        // it wrote as a member.
        let write =
            super::ingest::ChannelWrite::for_own_target_kind(event_kind_u32(&target_event.event));
        if let (super::ingest::ChannelWrite::Post, Some(channel_id)) =
            (write, target_event.channel_id)
        {
            match super::ingest::check_channel_membership(
                tenant.community(),
                state,
                channel_id,
                &actor_bytes,
                None,
                write,
            )
            .await
            {
                Ok(()) => {}
                Err(super::ingest::IngestError::Internal(msg)) => anyhow::bail!(msg),
                Err(_) => anyhow::bail!(DELETION_TARGET_DENIED),
            }
        }
        // A deletion of a private deletion would be stored publicly and reveal
        // the private one's id and timing; NIP-09 gives it no effect anyway.
        if target_event.event.kind.as_u16() == 5
            && buzz_core::kind::is_author_only_event_kind(&target_event.event)
        {
            anyhow::bail!("cannot delete a private deletion request");
        }
        check_deletion_privacy_k_tag(event, event_kind_u32(&target_event.event))?;
        super::membership_authority::refuse_member_list_deletion(
            state,
            tenant.community(),
            event_kind_u32(&target_event.event),
            target_event.channel_id,
        )
        .await?;
    }

    Ok(())
}

/// A deletion's read privacy follows its `k` tag (see
/// `buzz_core::kind::is_author_only_event_kind`), so the tag must agree with
/// the target: required when the target is author-only, so the deletion cannot
/// leak its existence, and otherwise forbidden, so a public deletion cannot be
/// hidden from the readers who need it.
fn check_deletion_privacy_k_tag(event: &Event, target_kind: u32) -> anyhow::Result<()> {
    let target_is_author_only = AUTHOR_ONLY_KINDS.contains(&target_kind);
    let mut names_target = false;
    for k in buzz_core::kind::k_tag_kinds(event) {
        if k == target_kind {
            names_target = true;
        } else if AUTHOR_ONLY_KINDS.contains(&k) {
            anyhow::bail!("k tag {k} does not match the deletion target's kind {target_kind}");
        }
    }
    if target_is_author_only && !names_target {
        anyhow::bail!("deletion of an author-only kind {target_kind} event requires [\"k\",\"{target_kind}\"]");
    }
    Ok(())
}

/// True when `actor` may change a channel's privileged metadata: a channel
/// owner or admin, or the owning human of an active owner-role agent in the
/// channel, even when that human is not a member (this diverges from
/// kind:9001 intentionally).
async fn actor_has_channel_authority(
    state: &Arc<AppState>,
    community_id: buzz_core::CommunityId,
    channel_id: Uuid,
    actor_bytes: &[u8],
) -> anyhow::Result<bool> {
    let members = state
        .db
        .get_members(Scope::Channel(community_id, channel_id))
        .await?;
    if members
        .iter()
        .any(|m| m.pubkey == actor_bytes && (m.role == "owner" || m.role == "admin"))
    {
        return Ok(true);
    }
    actor_owns_any_owner_agent(state, community_id, &members, actor_bytes).await
}

/// Returns `true` if `actor_bytes` is the NIP-OA owner of **any** active owner-role
/// member in `members`. Used by kind:9002 and kind:9008 to authorize the owning
/// human of a channel's agent-owner(s) even when the human is not a channel member.
///
/// Checking all active owners (not just the first) is correct under co-ownership:
/// an agent may be promoted to owner later, or multiple agents may co-own a channel.
async fn actor_owns_any_owner_agent(
    state: &Arc<AppState>,
    community_id: buzz_core::CommunityId,
    members: &[buzz_db::channel::MemberRecord],
    actor_bytes: &[u8],
) -> anyhow::Result<bool> {
    for owner in members.iter().filter(|m| m.role == "owner") {
        if state
            .db
            .is_agent_owner(Scope::Home(community_id), &owner.pubkey, actor_bytes)
            .await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Why kind:9000, and kind:9001 for anyone but yourself, your own agent, or
/// (for a person) any agent, are refused on a DM.
const DM_MEMBERSHIP_REFUSAL: &str = "DM members change only through kind:41011";

/// Validate an admin kind event BEFORE storage.
pub async fn validate_admin_event(
    tenant: &TenantContext,
    kind: u32,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    // CREATE_GROUP doesn't need an existing channel — skip h-tag extraction.
    // Its initial members get the third-party add check a kind:9000 would.
    if kind == 9007 {
        let members = initial_members(event)?;
        let group = create_channel_type(event)? == buzz_db::channel::ChannelType::Group;
        // Ingest confirms a resend of a stored create without writing anything,
        // so a policy changed since then must not refuse it.
        if (members.is_empty() && !group)
            || state
                .db
                .get_event_by_id_for_event_write(
                    Scope::Community(tenant.community()),
                    event.id.as_bytes(),
                )
                .await?
                .is_some()
        {
            return Ok(());
        }
        let actor_bytes = event.pubkey.to_bytes().to_vec();
        if group {
            // The creator becomes the group's owner, so they must be a
            // person too.
            let mut people = members.clone();
            people.push(actor_bytes.clone());
            super::groups::require_people(state, tenant.community(), &people).await?;
        }
        let refusals = state
            .db
            .channel_invite_refusals(Scope::Home(tenant.community()), &members, &actor_bytes)
            .await?;
        if let Some(reason) = members.iter().find_map(|member| refusals.get(member)) {
            anyhow::bail!(reason.to_string());
        }
        return Ok(());
    }

    // Extract channel from h tag
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing or invalid h tag"))?;

    let actor_bytes = event.pubkey.to_bytes().to_vec();

    // Reject mutations on archived channels, except a member leaving by
    // themselves (still subject to the last-owner rule). kind:9002 is not
    // checked here: its atomic write decides the archive state under the
    // channel row lock, after its duplicate check, so a resend that races
    // the first commit is a duplicate and not a refusal.
    let channel = state
        .db
        .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|_| anyhow::anyhow!("channel not found"))?;
    if kind != 9002 && channel.archived_at.is_some() && !is_self_departure(event) {
        return Err(anyhow::anyhow!("channel is archived"));
    }
    // A DM is identified by its people, so people join it only through
    // kind:41011, which keeps that identity in step. Anyone may leave, an
    // owner may remove their own agent, and any person may remove an agent:
    // every removal releases the DM's identity when its people change
    // (`release_dm_identity`). That the actor is in the DM is checked below.
    if channel.channel_type == "dm" && kind == 9001 {
        let target = extract_p_tag(event).ok_or_else(|| anyhow::anyhow!("missing p tag"))?;
        if target != actor_bytes
            && !state
                .db
                .is_agent_owner(Scope::Home(tenant.community()), &target, &actor_bytes)
                .await?
            && !state
                .db
                .may_remove_agent_from_dm(
                    Scope::Channel(tenant.community(), channel_id),
                    &target,
                    &actor_bytes,
                )
                .await?
        {
            return Err(anyhow::anyhow!(DM_MEMBERSHIP_REFUSAL));
        }
    }

    match kind {
        // Ingest validates kind:9000 with `validate_put_user`, which keeps
        // each person's result for `persist_put_user`.
        9000 => Err(anyhow::anyhow!("kind:9000 requires validate_put_user")),
        9001 => {
            // REMOVE_USER: self-remove allowed unless actor is the last owner; removing others requires owner/admin
            let target_pubkey =
                extract_p_tag(event).ok_or_else(|| anyhow::anyhow!("missing p tag"))?;
            let members = state
                .db
                .get_members(Scope::Channel(tenant.community(), channel_id))
                .await?;
            if target_pubkey == actor_bytes {
                // Self-removal: must be an active member, and cannot be the last owner.
                channel_authz::decide_self_departure(&members, &actor_bytes)?;
                Ok(())
            } else {
                match channel_authz::classify_remove_other(&members, &actor_bytes, &target_pubkey) {
                    RemoveOtherDecision::Allow => Ok(()),
                    RemoveOtherDecision::CheckAgentOwner => {
                        // A DM removal was authorized above.
                        if channel.channel_type == "dm"
                            || has_agent_removal_authority(
                                state,
                                tenant.community(),
                                &target_pubkey,
                                &actor_bytes,
                            )
                            .await?
                        {
                            Ok(())
                        } else {
                            Err(ChannelAuthzError::ActorNotAuthorized.into())
                        }
                    }
                    // Only the agent's verified owner, never a delegate, may
                    // remove an agent that holds the owner role. The locked
                    // write promotes the owner first when the agent is the
                    // last owner.
                    RemoveOtherDecision::CheckOwnsOwnerAgent => {
                        if state
                            .db
                            .is_agent_owner(
                                Scope::Home(tenant.community()),
                                &target_pubkey,
                                &actor_bytes,
                            )
                            .await?
                        {
                            Ok(())
                        } else {
                            Err(ChannelAuthzError::ActorNotAuthorized.into())
                        }
                    }
                    // Agent ownership and delegation both require active
                    // membership in the destination.
                    RemoveOtherDecision::Deny => Err(ChannelAuthzError::ActorNotAuthorized.into()),
                }
            }
        }
        9002 => {
            // A channel's membership authority is named at creation and never
            // changes (NIP-MA). The tag is refused while the relay honors the
            // NIP or the channel has an authority, whoever sends it.
            if (state.config.membership_authority_enabled || channel.membership_authority.is_some())
                && event.tags.iter().any(|t| {
                    t.kind().to_string()
                        == buzz_core::membership_authority::MEMBERSHIP_AUTHORITY_TAG
                })
            {
                anyhow::bail!(super::membership_authority::AUTHORITY_IMMUTABLE);
            }
            // EDIT_METADATA: require at least one recognized metadata tag.
            let has_recognized = event
                .tags
                .iter()
                .any(|t| is_metadata_tag(&t.kind().to_string()));
            if !has_recognized {
                return Err(anyhow::anyhow!(
                    "kind:9002 must include at least one metadata tag (name, about, archived, topic, purpose, visibility, ttl, t, join_role, unlisted, admin_adds, handle, mentionable, auto_join)"
                ));
            }

            // Validate archived, unlisted and admin_adds values before
            // storage. All are partial updates, so turning one off must be
            // explicit.
            for t in event.tags.iter() {
                let name = t.kind().to_string();
                if name == "archived" || name == "unlisted" || name == "admin_adds" {
                    match t.content() {
                        Some("true") | Some("false") => {}
                        Some(v) => {
                            return Err(anyhow::anyhow!(
                                "invalid {name} value: {v} (must be \"true\" or \"false\")"
                            ));
                        }
                        None => {
                            return Err(anyhow::anyhow!("{name} tag must have a value"));
                        }
                    }
                }
            }

            // Validate channel names before storage. A name made entirely of
            // display-prefix hashes becomes empty after canonicalization, and
            // a name the column cannot hold would fail only after the command
            // is stored, skipping the rest of the update (join_role included).
            for t in event.tags.iter() {
                if t.kind().to_string() == "name" {
                    let error = match t.content() {
                        Some(v) => buzz_core::channel::channel_name_error(v),
                        None => Some("channel name is required"),
                    };
                    if let Some(error) = error {
                        return Err(anyhow::anyhow!(error));
                    }
                }
            }

            // Validate visibility values before storage.
            for t in event.tags.iter() {
                if t.kind().to_string() == "visibility" {
                    match t.content() {
                        Some("open") | Some("private") => {}
                        Some(v) => {
                            return Err(anyhow::anyhow!(
                                "invalid visibility value: {v} (must be \"open\" or \"private\")"
                            ));
                        }
                        None => {
                            return Err(anyhow::anyhow!("visibility tag must have a value"));
                        }
                    }
                }
            }

            // Validate join_role values before storage. NIP-29 9002 is a full
            // replace, but Buzz's is a partial update: an absent tag leaves the
            // setting unchanged, so going back to `member` must be explicit.
            for t in event.tags.iter() {
                if t.kind().to_string() == "join_role" {
                    match t.content() {
                        Some(v) if v.parse::<buzz_db::channel::ChannelJoinRole>().is_ok() => {}
                        Some(v) => {
                            return Err(anyhow::anyhow!(
                                "invalid join_role value: {v} (must be \"member\" or \"guest\")"
                            ));
                        }
                        None => {
                            return Err(anyhow::anyhow!("join_role tag must have a value"));
                        }
                    }
                }
            }

            // `auto_join` is a community setting, not a channel one: the
            // relay joins every new community member into the channel. So it
            // takes the actor's *relay* role (owner or admin), not a channel
            // role, and the actor need not be a channel member. Only a
            // stream channel can be a default channel; the open-and-
            // unarchived requirement (just open, for `false`) is decided in
            // the write, under the channel row lock, on the state the event
            // leaves behind.
            let mut sets_auto_join = false;
            for t in event.tags.iter() {
                if t.kind().to_string() == "auto_join" {
                    match t.content() {
                        Some("true") | Some("false") => sets_auto_join = true,
                        Some(v) => {
                            return Err(anyhow::anyhow!(
                                "invalid auto_join value: {v} (must be \"true\" or \"false\")"
                            ));
                        }
                        None => {
                            return Err(anyhow::anyhow!("auto_join tag must have a value"));
                        }
                    }
                }
            }
            if sets_auto_join {
                let relay_role = state
                    .db
                    .get_relay_member(Scope::Home(tenant.community()), &event.pubkey.to_hex())
                    .await?
                    .map(|m| m.role);
                if !matches!(relay_role.as_deref(), Some("owner" | "admin")) {
                    return Err(anyhow::anyhow!(
                        "actor not authorized: auto_join requires a relay owner or admin"
                    ));
                }
                if channel.channel_type != buzz_db::channel::ChannelType::Stream.as_str() {
                    return Err(anyhow::anyhow!(
                        "auto_join is only available on stream channels"
                    ));
                }
            }

            // Validate ttl values before storage. Empty string clears the TTL
            // (channel becomes permanent); any other value must parse as a
            // positive integer number of seconds. A bare tag with no value is
            // rejected so clearing is always explicit (`["ttl", ""]`).
            for t in event.tags.iter() {
                if t.kind().to_string() == "ttl" {
                    match t.content() {
                        Some("") => {}
                        Some(v) => match v.parse::<i32>() {
                            Ok(n) if n > 0 => {}
                            _ => {
                                return Err(anyhow::anyhow!(
                                    "invalid ttl value: {v} (must be a positive integer of seconds, or empty to clear)"
                                ));
                            }
                        },
                        None => {
                            return Err(anyhow::anyhow!(
                                "ttl tag must have a value (seconds, or empty string to clear)"
                            ));
                        }
                    }
                }
            }

            // Validate label (`t`) values before storage.
            if let Some(labels) =
                channel_labels_from_tags(event, super::groups::is_group(&channel.channel_type))
            {
                labels.map_err(|e| anyhow::anyhow!("{e}"))?;
            }

            // A group stays open, listed and permanent.
            // Its type never changes, so this needs no lock.
            if super::groups::is_group(&channel.channel_type) {
                if let Some(error) = super::groups::tag_error(event) {
                    anyhow::bail!(error);
                }
            }
            // Only a group takes `handle` and `mentionable`, and
            // `mentionable` turns on only where the relay's switch is on.
            super::groups::mention_settings(
                &channel.channel_type,
                event,
                state.config.mentionable_groups,
            )
            .map_err(|e| anyhow::anyhow!(e))?;

            // name/about/archived/visibility/ttl/labels/join_role/unlisted/
            // admin_adds/handle/mentionable require owner/admin; topic/purpose allow any member who may
            // post; auto_join was decided above by relay role, so an event
            // carrying only that tag needs neither.
            let has_member_tag = event
                .tags
                .iter()
                .any(|t| MEMBER_METADATA_TAGS.contains(&t.kind().to_string().as_str()));
            let has_privileged_tag = event
                .tags
                .iter()
                .any(|t| PRIVILEGED_METADATA_TAGS.contains(&t.kind().to_string().as_str()));
            if has_privileged_tag {
                if actor_has_channel_authority(state, tenant.community(), channel_id, &actor_bytes)
                    .await?
                {
                    return Ok(());
                }
                // A relay operator may rename a listed channel, so that
                // duplicate names can be repaired through this path
                // (scripts/maintenance/rename_duplicate_listed_channel_names.sh).
                // Every other privileged change still needs a channel owner
                // or admin. The store checks "listed" again under the row
                // lock (`ChannelMetadataEdit::operator_rename`).
                if operator_may_rename(state, event, &channel).await? {
                    return Ok(());
                }
                Err(anyhow::anyhow!(
                    "actor not authorized for name/about/archived/visibility/ttl/label/join_role/unlisted/admin_adds/handle/mentionable changes"
                ))
            } else if has_member_tag {
                // topic/purpose: any member whose role may post (never a
                // guest).
                let is_member = state
                    .is_member_cached(tenant.community(), channel_id, &actor_bytes)
                    .await?;
                if !is_member {
                    return Err(anyhow::anyhow!("not a member"));
                }
                let channel = state
                    .db
                    .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
                    .await?;
                if super::ingest::may_post(
                    state,
                    tenant.community(),
                    channel_id,
                    &actor_bytes,
                    &channel,
                    true,
                    super::ingest::ChannelWrite::Post,
                )
                .await?
                {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("only members can change topic or purpose"))
                }
            } else if sets_auto_join {
                Ok(())
            } else {
                // Every recognized tag must be authorized by one of the arms
                // above; a tag added to `is_metadata_tag` but to no rule
                // is refused rather than accepted with no authorization.
                Err(anyhow::anyhow!(
                    "kind:9002 metadata tag has no authorization rule"
                ))
            }
        }
        9005 => {
            // DELETE_EVENT: event author OR channel owner/admin.
            if let Some(action_id) = extract_tag_value(event, "action_id") {
                Uuid::parse_str(&action_id)
                    .map_err(|_| anyhow::anyhow!("invalid action_id tag"))?;
            }

            // Extract target event from e tag to check authorship.
            let target_id = event
                .tags
                .iter()
                .find_map(|tag| {
                    if tag.kind().to_string() == "e" {
                        tag.content().and_then(|v| hex::decode(v).ok())
                    } else {
                        None
                    }
                })
                .ok_or_else(|| anyhow::anyhow!("missing e tag for target event"))?;

            // Decide authority before any error that depends on the target:
            // a missing target and one the actor may not delete share one
            // rejection. Tombstoned targets read as missing.
            let denied = || anyhow::anyhow!(DELETION_TARGET_DENIED);
            let target_event = state
                .db
                .get_event_by_id_for_event_write(
                    Scope::Channel(tenant.community(), channel_id),
                    &target_id,
                )
                .await
                .map_err(|e| anyhow::anyhow!("db error looking up target: {e}"))?
                .ok_or_else(denied)?;
            // For relay-signed REST messages, the real author is in the p tag.
            let author =
                effective_message_author(&target_event.event, &state.relay_keypair.public_key());

            // A target outside the `h` channel is denied like a missing one:
            // telling where it lives would need every access gate of a second
            // channel. The `h` channel's token and archive gates already ran.
            if target_event.channel_id != Some(channel_id)
                || !may_delete_channel_event(
                    tenant,
                    state,
                    event,
                    channel_id,
                    &author,
                    &actor_bytes,
                    event_kind_u32(&target_event.event),
                )
                .await?
            {
                return Err(denied());
            }
            if target_event.event.kind.as_u16() == 45011 {
                return Err(anyhow::anyhow!(
                    "artifact removal markers cannot be deleted"
                ));
            }
            // Deleting the list would clear a channel's pins without a new
            // list for subscribers to replace their copy with.
            if event_kind_u32(&target_event.event) == buzz_core::kind::KIND_CHANNEL_PINS {
                return Err(anyhow::anyhow!("the pin list cannot be deleted"));
            }
            super::membership_authority::refuse_member_list_deletion(
                state,
                tenant.community(),
                event_kind_u32(&target_event.event),
                Some(channel_id),
            )
            .await?;
            Ok(())
        }
        9008 => {
            // DELETE_GROUP: owner only, or the owning human of the channel's agent-owner.
            let members = state
                .db
                .get_members(Scope::Channel(tenant.community(), channel_id))
                .await?;
            let actor_member = members.iter().find(|m| m.pubkey == actor_bytes);
            match actor_member {
                Some(m) if m.role == "owner" => Ok(()),
                _ => {
                    // Allow the owning human of any active owner-role agent in the
                    // channel, even when the human is not a channel member —
                    // diverges from kind:9001 intentionally.
                    if actor_owns_any_owner_agent(state, tenant.community(), &members, &actor_bytes)
                        .await?
                    {
                        return Ok(());
                    }
                    // A channel created with a membership authority has no
                    // owner until the authority's first list, so until then
                    // its creator may delete it (NIP-MA).
                    if state
                        .db
                        .creator_may_delete_authority_channel(
                            Scope::Channel(tenant.community(), channel_id),
                            &actor_bytes,
                        )
                        .await?
                    {
                        return Ok(());
                    }
                    Err(anyhow::anyhow!("only owner can delete group"))
                }
            }
        }
        9022 => {
            // LEAVE_REQUEST: must be an active member, and cannot be the last owner.
            // Identical rule to kind:9001 self-removal, including its wording.
            let members = state
                .db
                .get_members(Scope::Channel(tenant.community(), channel_id))
                .await?;
            channel_authz::decide_self_departure(&members, &actor_bytes)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Emit a system message (kind 40099) signed by the relay keypair.
///
/// `idempotency_ts` is used as the event's `created_at`. Passing a stable
/// timestamp (e.g. from the outbox row's `created_at`) makes re-tries produce
/// the same Nostr event ID — the existing `ON CONFLICT DO NOTHING` in
/// `insert_event` then provides DB-enforced delivery idempotency.
///
/// Returns `Err` if the event could not be durably inserted; fanout remains
/// best-effort.
pub async fn emit_system_message(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    content: serde_json::Value,
    idempotency_ts: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let event = sign_system_message(state, channel_id, content, idempotency_ts)?;

    // Durable insert is the completion boundary — propagate failure.
    state
        .db
        .insert_event(Scope::Channel(tenant.community(), channel_id), &event)
        .await
        .map_err(|e| anyhow::anyhow!("system message insert failed: {}", e.kind()))?;

    fan_out_system_message(tenant, state, channel_id, &event).await;
    Ok(())
}

/// Emit a kind:40099 notice that someone joined, left or was removed, unless
/// the channel is a group (`group`). A group's roster is its kind:39002, and
/// the kind:9000, 9001 and 9022 events that changed it stay readable by
/// `#h`, so a group's add and removal history is visible either way. A group
/// keeps no member notices; its history holds only the events that manage it.
pub(crate) async fn emit_member_notice(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    group: bool,
    content: serde_json::Value,
    created_at: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    if group {
        return Ok(());
    }
    emit_system_message(tenant, state, channel_id, content, created_at).await
}

/// Whether channel `channel_id` is a group, for a caller without its row.
pub(crate) async fn channel_is_group(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
) -> anyhow::Result<bool> {
    Ok(state
        .db
        .channel_type_of(Scope::Channel(tenant.community(), channel_id))
        .await?
        .is_some_and(|t| super::groups::is_group(&t)))
}

/// Sign a kind:40099 system message for `channel_id` with the relay keypair.
pub(super) fn sign_system_message(
    state: &Arc<AppState>,
    channel_id: Uuid,
    content: serde_json::Value,
    created_at: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Event> {
    let channel_tag = Tag::parse(["h", &channel_id.to_string()])?;
    let ts = nostr::Timestamp::from(created_at.timestamp() as u64);
    EventBuilder::new(Kind::Custom(40099), content.to_string())
        .tags([channel_tag])
        .custom_created_at(ts)
        .sign_with_keys(&state.relay_keypair)
        .map_err(|e| anyhow::anyhow!("failed to sign system message: {e}"))
}

/// Fan out a stored system message. Best-effort: clients can retrieve the
/// persisted event.
pub(super) async fn fan_out_system_message(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    event: &Event,
) {
    if let Err(e) = state
        .pubsub
        .publish_event(tenant, EventTopic::Channel(channel_id), event)
        .await
    {
        warn!("System message fan-out failed: {e}");
    }
}

/// Sign and fan out a fresh relay-signed `kind:39005` thread-summary overlay
/// for `root_id` after a thread mutation (reply insert or threaded delete).
///
/// Fan-out only — never stored. Channel-window pages recompute summaries from
/// `thread_metadata` on every fetch (`api/bridge.rs`), so a persisted copy
/// would only add staleness; this live emit exists purely so subscribed
/// clients can update badge counts without refetching the head window. The
/// counts are re-read from `thread_metadata` post-commit rather than
/// incremented, so the emitted summary is exact even under concurrent
/// replies/deletes (newest `created_at` wins client-side).
///
/// Coalesced per root through [`AppState::thread_summary_refresh`]: a quiet
/// thread emits at once, while a busy one emits at most once per
/// [`crate::state::THREAD_SUMMARY_REFRESH_INTERVAL`] per pod, with a trailing
/// emit that reads state committed after the last mutation in the burst.
///
/// Spawned: runs after the triggering write committed and must not add
/// latency to the ingest acknowledgement, mirroring
/// `dispatch_persistent_event`.
pub fn emit_live_thread_summary(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    root_id: Vec<u8>,
) {
    let key = (tenant.community(), root_id.clone());
    let tenant = tenant.clone();
    let task_state = Arc::clone(state);
    state.thread_summary_refresh.request(key, move || {
        publish_live_thread_summary(
            tenant.clone(),
            Arc::clone(&task_state),
            channel_id,
            root_id.clone(),
        )
    });
}

async fn publish_live_thread_summary(
    tenant: TenantContext,
    state: Arc<AppState>,
    channel_id: Uuid,
    root_id: Vec<u8>,
) {
    let summary = match state
        .db
        .get_thread_summary(Scope::Channel(tenant.community(), channel_id), &root_id)
        .await
    {
        Ok(Some(summary)) => summary,
        // Root has no thread row — nothing to summarize (e.g., the root
        // itself was just deleted).
        Ok(None) => return,
        Err(e) => {
            warn!(
                root = %hex::encode(&root_id),
                "live thread summary lookup failed: {e}"
            );
            return;
        }
    };

    let root_hex = hex::encode(&root_id);
    // Same tags/content shape as the channel-window page overlay in
    // `api/bridge.rs` — one contract, two delivery doors.
    let content = serde_json::json!({
        "reply_count": summary.reply_count,
        "descendant_count": summary.descendant_count,
        "last_reply_at": summary.last_reply_at.map(|t| t.timestamp()),
        "participants": summary.participants.iter().map(hex::encode).collect::<Vec<_>>(),
    });
    let tags = [
        Tag::parse(["e", &root_hex]),
        Tag::parse(["d", &root_hex]),
        Tag::parse(["h", &channel_id.to_string()]),
    ];
    let mut parsed = Vec::with_capacity(tags.len());
    for tag in tags {
        match tag {
            Ok(tag) => parsed.push(tag),
            Err(e) => {
                warn!(root = %root_hex, "live thread summary tag failed: {e}");
                return;
            }
        }
    }
    let event = match EventBuilder::new(
        Kind::Custom(KIND_THREAD_SUMMARY as u16),
        content.to_string(),
    )
    .tags(parsed)
    .sign_with_keys(&state.relay_keypair)
    {
        Ok(event) => event,
        Err(e) => {
            warn!(root = %root_hex, "live thread summary sign failed: {e}");
            return;
        }
    };

    // Redis before local fan-out so subscribers on other relay pods
    // receive it too, matching `dispatch_persistent_event`.
    state.mark_local_event(tenant.community(), &event.id);
    if let Err(e) = state
        .pubsub
        .publish_event(&tenant, EventTopic::Channel(channel_id), &event)
        .await
    {
        state
            .local_event_ids
            .invalidate(&(tenant.community(), event.id.to_bytes()));
        warn!(root = %root_hex, "live thread summary Redis publish failed: {e}");
    }
    let stored = StoredEvent::new(event, Some(channel_id));
    crate::handlers::event::fan_out_event_to_local_subscribers(&state, tenant.community(), &stored)
        .await;
}

/// Test-only barrier at the point a membership notice is sent: a test parks
/// the producer there, reads what a client would read on receipt, then lets
/// it continue. It can also pin the notices' clock. Keyed by recipient so
/// parallel tests do not interfere. A DM message parks at its fan-out the
/// same way, keyed by its signer, and after its hidden-member read, keyed by
/// its event id.
#[cfg(test)]
pub(crate) mod notice_barrier {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use tokio::sync::{mpsc, oneshot};

    use uuid::Uuid;

    /// A parked notice: its channel, and the handle that lets it continue.
    pub(crate) type Parked = (Uuid, oneshot::Sender<()>);
    type Waiters = Mutex<HashMap<Vec<u8>, mpsc::UnboundedSender<Parked>>>;

    fn waiters() -> &'static Waiters {
        static WAITERS: OnceLock<Waiters> = OnceLock::new();
        WAITERS.get_or_init(Default::default)
    }

    /// Parks every notice to one recipient while held; dropping it removes
    /// the recipient's waiter and clock pin.
    pub(crate) struct Barrier {
        recipient: Vec<u8>,
        parked: mpsc::UnboundedReceiver<Parked>,
    }

    impl Barrier {
        /// The next notice to reach the barrier, with its release handle.
        pub(crate) async fn next(&mut self) -> Option<Parked> {
            self.parked.recv().await
        }

        /// Sign every later notice to the recipient at `created_at`, as if all
        /// were sent in the same second.
        pub(crate) fn pin_created_at(&self, created_at: u64) {
            pins()
                .lock()
                .unwrap()
                .insert(self.recipient.clone(), created_at);
        }
    }

    impl Drop for Barrier {
        fn drop(&mut self) {
            waiters().lock().unwrap().remove(&self.recipient);
            pins().lock().unwrap().remove(&self.recipient);
        }
    }

    /// Park every notice to `recipient` until the returned barrier drops.
    pub(crate) fn install(recipient: &[u8]) -> Barrier {
        let (tx, parked) = mpsc::unbounded_channel();
        waiters().lock().unwrap().insert(recipient.to_vec(), tx);
        Barrier {
            recipient: recipient.to_vec(),
            parked,
        }
    }

    fn pins() -> &'static Mutex<HashMap<Vec<u8>, u64>> {
        static PINS: OnceLock<Mutex<HashMap<Vec<u8>, u64>>> = OnceLock::new();
        PINS.get_or_init(Default::default)
    }

    pub(super) fn pinned_created_at(recipient: &[u8]) -> Option<u64> {
        pins().lock().unwrap().get(recipient).copied()
    }

    pub(crate) async fn reached(channel_id: Uuid, recipient: &[u8]) {
        let waiter = waiters().lock().unwrap().get(recipient).cloned();
        if let Some(waiter) = waiter {
            let (release, released) = oneshot::channel();
            if waiter.send((channel_id, release)).is_ok() {
                let _ = released.await;
            }
        }
    }
}

/// Emit a relay-signed membership notification event stored globally (channel_id = None).
///
/// kind:44100 = member added, kind:44101 = member removed. Every notice
/// carries its channel's type as `["t", <channel_type>]` (NIP-CL). This is
/// the only place that reads the channel type for notices. Every read and live
/// path shows a notice only to a filter that knows its type
/// (`buzz_core::filter::notice_visible`), so a client never sees a notice
/// about a type it does not know, such as a system channel.
/// The p tag addresses the target pubkey; the h tag carries the channel UUID as metadata.
/// Stored with channel_id = None so global subscribers receive it via slow-path fan-out.
pub async fn emit_membership_notification(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    target_pubkey: &[u8],
    actor_pubkey: &[u8],
    notification_kind: u32,
) -> anyhow::Result<()> {
    emit_membership_notification_tagged(
        tenant,
        state,
        channel_id,
        target_pubkey,
        actor_pubkey,
        notification_kind,
        &[],
    )
    .await
}

/// [`emit_membership_notification`] with `extra_tags` after the standard
/// ones. A tag that differs per cause, such as a moderation source, keeps two
/// notices in the same second from sharing one event id.
pub(crate) async fn emit_membership_notification_tagged(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    target_pubkey: &[u8],
    actor_pubkey: &[u8],
    notification_kind: u32,
    extra_tags: &[Tag],
) -> anyhow::Result<()> {
    // No channel row means no type to tag. Send nothing rather than an
    // untagged notice, which every client would treat as a legacy type.
    let Some(channel_type) = state
        .db
        .channel_type_of(Scope::Channel(tenant.community(), channel_id))
        .await?
    else {
        warn!(%channel_id, "membership notice skipped: channel not found");
        return Ok(());
    };
    emit_typed_membership_notification(
        tenant,
        state,
        channel_id,
        &channel_type,
        target_pubkey,
        actor_pubkey,
        notification_kind,
        extra_tags,
    )
    .await
}

/// [`emit_membership_notification`] for a caller that already read the
/// channel's type, such as a kind:9000 notifying several people.
#[allow(clippy::too_many_arguments)]
async fn emit_typed_membership_notification(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    channel_type: &str,
    target_pubkey: &[u8],
    actor_pubkey: &[u8],
    notification_kind: u32,
    extra_tags: &[Tag],
) -> anyhow::Result<()> {
    let event = sign_typed_membership_notification(
        state,
        channel_id,
        channel_type,
        target_pubkey,
        actor_pubkey,
        notification_kind,
        extra_tags,
    )
    .await?;

    // Store with channel_id = None → globally scoped, reachable by global subscribers.
    let (stored, was_inserted) = state
        .db
        .insert_event(Scope::Home(tenant.community()), &event)
        .await
        .map_err(|e| anyhow::anyhow!("membership notification insert failed: {}", e.kind()))?;
    if !was_inserted {
        return Ok(());
    }

    publish_membership_notification(tenant, state, channel_id, target_pubkey, &stored).await;
    Ok(())
}

/// A relay-signed kind:44100 or 44101 for `target_pubkey`, unsent.
pub(crate) async fn sign_typed_membership_notification(
    state: &Arc<AppState>,
    channel_id: Uuid,
    channel_type: &str,
    target_pubkey: &[u8],
    actor_pubkey: &[u8],
    notification_kind: u32,
    extra_tags: &[Tag],
) -> anyhow::Result<Event> {
    let target_hex = hex::encode(target_pubkey);
    let actor_hex = hex::encode(actor_pubkey);
    let channel_id_str = channel_id.to_string();

    let p_tag = Tag::parse(["p", &target_hex])
        .map_err(|e| anyhow::anyhow!("failed to build p tag: {e}"))?;
    let h_tag = Tag::parse(["h", &channel_id_str])
        .map_err(|e| anyhow::anyhow!("failed to build h tag: {e}"))?;

    let event_type = match notification_kind {
        KIND_MEMBER_ADDED_NOTIFICATION => "member_added",
        KIND_MEMBER_REMOVED_NOTIFICATION => "member_removed",
        _ => {
            return Err(anyhow::anyhow!(
                "invalid notification kind: {notification_kind}"
            ))
        }
    };

    let content = serde_json::json!({
        "type": event_type,
        "channel_id": channel_id_str,
        "actor": actor_hex,
    })
    .to_string();

    let type_tag = Tag::parse([buzz_core::filter::NOTICE_CHANNEL_TYPE_TAG, channel_type])
        .map_err(|e| anyhow::anyhow!("failed to build channel type tag: {e}"))?;
    #[cfg(test)]
    notice_barrier::reached(channel_id, target_pubkey).await;

    let builder = EventBuilder::new(Kind::Custom(notification_kind as u16), content)
        .tags([p_tag, h_tag, type_tag])
        .tags(extra_tags.iter().cloned());
    #[cfg(test)]
    let builder = match notice_barrier::pinned_created_at(target_pubkey) {
        Some(at) => builder.custom_created_at(nostr::Timestamp::from(at)),
        None => builder,
    };
    builder
        .sign_with_keys(&state.relay_keypair)
        .map_err(|e| anyhow::anyhow!("failed to sign membership notification: {e}"))
}

/// Send a stored membership notification to subscribers on every pod.
pub(crate) async fn publish_membership_notification(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    target_pubkey: &[u8],
    stored: &StoredEvent,
) {
    let target_hex = hex::encode(target_pubkey);
    let notification_kind = stored.event.kind.as_u16();
    // Fan-out only — skip search indexing and workflow evaluation. Publish through
    // Redis before local fan-out so agents connected to other relay pods receive
    // the global membership notification and can subscribe to the new channel.
    // Use the nil UUID sentinel for globally-scoped events, matching
    // `dispatch_persistent_event` and `fan_out_pubsub_event`.
    state.mark_local_event(tenant.community(), &stored.event.id);
    if let Err(e) = state
        .pubsub
        .publish_event(tenant, EventTopic::Global, &stored.event)
        .await
    {
        state
            .local_event_ids
            .invalidate(&(tenant.community(), stored.event.id.to_bytes()));
        warn!(
            channel = %channel_id,
            target_pubkey = %target_hex,
            kind = notification_kind,
            "membership notification Redis publish failed: {e}"
        );
    }

    // Routed through the guarded send path for uniformity; the access gate no-ops
    // for these globally-scoped (channel_id = None) events.
    crate::handlers::event::fan_out_event_to_local_subscribers(state, tenant.community(), stored)
        .await;

    info!(
        channel = %channel_id,
        target_pubkey = %target_hex,
        kind = notification_kind,
        "membership notification emitted"
    );
}

/// kind:9002 tags that only a channel owner or admin may change.
const PRIVILEGED_METADATA_TAGS: &[&str] = &[
    "name",
    "about",
    "archived",
    "visibility",
    "ttl",
    "t",
    "join_role",
    "unlisted",
    "admin_adds",
    "handle",
    "mentionable",
];

/// kind:9002 tags that any member who may post may change.
const MEMBER_METADATA_TAGS: &[&str] = &["topic", "purpose"];

/// kind:9002 tags that a relay owner or admin may change, whatever their
/// channel role.
const RELAY_ROLE_METADATA_TAGS: &[&str] = &["auto_join"];

/// True when `kind` is a kind:9002 tag that changes channel metadata.
fn is_metadata_tag(kind: &str) -> bool {
    PRIVILEGED_METADATA_TAGS.contains(&kind)
        || MEMBER_METADATA_TAGS.contains(&kind)
        || RELAY_ROLE_METADATA_TAGS.contains(&kind)
}

/// True when a relay operator sends `event` and it only renames `channel`, a
/// listed channel: open, not unlisted, a stream or forum, and not deleted.
/// Those are the channels whose names must be unique, so this is the repair
/// path for a duplicate name and grants nothing else.
async fn operator_may_rename(
    state: &crate::state::AppState,
    event: &Event,
    channel: &buzz_db::channel::ChannelRecord,
) -> anyhow::Result<bool> {
    let listed = channel.visibility == "open"
        && !channel.unlisted
        && matches!(channel.channel_type.as_str(), "stream" | "forum")
        && channel.deleted_at.is_none();
    Ok(listed
        && is_rename_only(event)
        && actor_is_relay_operator(state, event.pubkey.to_bytes()).await?)
}

/// True when the only metadata a kind:9002 changes is the channel name.
fn is_rename_only(event: &Event) -> bool {
    let mut changes = event
        .tags
        .iter()
        .map(|t| t.kind().to_string())
        .filter(|kind| is_metadata_tag(kind));
    changes.all(|kind| kind == "name") && event.tags.iter().any(|t| t.kind().to_string() == "name")
}

/// True when `pubkey` holds the relay operator role. A roster lookup failure
/// is an error, never "not an operator".
async fn actor_is_relay_operator(
    state: &crate::state::AppState,
    pubkey: [u8; 32],
) -> anyhow::Result<bool> {
    crate::api::admin::is_relay_operator(state, pubkey)
        .await
        .map_err(|e| anyhow::anyhow!("relay staff lookup failed: {}", e.message))
}

/// Sign, store (replacing previous), and fan-out one of a channel's
/// relay-signed kind:39000/39001 events, with the tags `build_tags` makes
/// from the channel and its members.
///
/// The inputs, the timestamp and the replacement all sit behind the event's
/// replacement lock (see `LockedGroupStateSnapshot`). Read outside it, an
/// auto-join that read `auto_join` before a racing kind:9002 cleared it
/// stored its snapshot after the edit's, at the same or a later second, and
/// the stale tag stayed live.
#[allow(clippy::too_many_arguments)]
async fn emit_addressable_discovery_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    kind: u32,
    relay_pubkey_hex: &str,
    awaited: bool,
    skip_unchanged: bool,
    build_tags: impl FnOnce(
        &buzz_db::channel::ChannelRecord,
        &[MemberRecord],
    ) -> anyhow::Result<Vec<Tag>>,
) -> anyhow::Result<bool> {
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_group_state_lock(tenant.community()).await;
    let snapshot = state
        .db
        .lock_group_state_snapshot(
            Scope::Channel(tenant.community(), channel_id),
            kind as i32,
            &state.relay_keypair.public_key().to_bytes(),
        )
        .await?;
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_group_state_read(tenant.community()).await;
    let tags = build_tags(&snapshot.channel, &snapshot.members)?;
    // A live event that already carries these tags is the refresh: writing
    // it again would only churn the event (and its subscribers).
    if skip_unchanged {
        let fresh: Vec<Vec<String>> = tags.iter().map(|tag| tag.as_slice().to_vec()).collect();
        if snapshot.latest_tags.as_ref() == Some(&fresh) {
            return Ok(true);
        }
    }
    // One second past the live event, so the replacement never loses a
    // same-second tiebreak (NIP-16: lower event ID wins, which is random).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ts = snapshot
        .latest_created_at
        .map(|timestamp| timestamp + 1)
        .unwrap_or(now)
        .max(now);

    let event = EventBuilder::new(Kind::Custom(kind as u16), "")
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from(ts))
        .sign_with_keys(&state.relay_keypair)
        .map_err(|e| anyhow::anyhow!("failed to sign kind:{kind}: {e}"))?;

    let (stored, was_inserted) = snapshot
        .replace(&event)
        .await
        .map_err(|e| anyhow::anyhow!("channel state write failed: {}", e.kind()))?;
    if !was_inserted {
        return Ok(true);
    }
    let kind_u32 = event_kind_u32(&stored.event);
    Ok(dispatch_discovery_event(tenant, state, &stored, kind_u32, relay_pubkey_hex, awaited).await)
}

/// Dispatch a stored discovery event; awaited, whether Redis accepted it.
async fn dispatch_discovery_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored: &buzz_core::StoredEvent,
    kind_u32: u32,
    relay_pubkey_hex: &str,
    awaited: bool,
) -> bool {
    if awaited {
        // Boxed: inlining the awaited dispatch into the ingest future
        // overflows the stack.
        Box::pin(super::event::dispatch_persistent_event_awaited(
            tenant,
            state,
            stored,
            kind_u32,
            relay_pubkey_hex,
        ))
        .await
    } else {
        dispatch_persistent_event(tenant, state, stored, kind_u32, relay_pubkey_hex, None).await;
        true
    }
}

/// Sign and store the relay's roster (kind:39002) of the channel `member_snapshot`
/// holds, from its `channel_members` rows. With `skip_unchanged`, a live roster
/// that already carries the tags is left as it is, so a refresh that was
/// already done signs nothing again.
async fn store_group_members_event(
    state: &Arc<AppState>,
    member_snapshot: &mut buzz_db::channel::LockedMemberSnapshot,
    skip_unchanged: bool,
) -> anyhow::Result<Option<buzz_core::StoredEvent>> {
    // The relay never publishes the member list of a channel with a
    // membership authority: only the authority's own list is the roster.
    if member_snapshot.membership_authority.is_some() {
        return Ok(None);
    }
    let group_id = member_snapshot.channel_id().to_string();
    let tags = group_members_tags(
        &group_id,
        member_snapshot.identity.as_ref(),
        &member_snapshot.members,
    )?;
    if skip_unchanged {
        let fresh: Vec<Vec<String>> = tags.iter().map(|tag| tag.as_slice().to_vec()).collect();
        if member_snapshot
            .live_member_event_tags()
            .await?
            .is_some_and(|live| same_roster_tags(&fresh, &live))
        {
            return Ok(None);
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ts = member_snapshot
        .latest_member_event_timestamp()
        .await?
        .map(|timestamp| timestamp + 1)
        .unwrap_or(now)
        .max(now);
    // A relay-signed roster of a channel the relay is itself a member of (the
    // relay's moderation-DM key participates in the {relay, recipient} DM used
    // for moderation notices) MUST retain the relay's own `p` tag. nostr's
    // default `build_with_ctx` strips any `p` tag matching the signer, which
    // would drop the relay from the snapshot and fail the roster
    // fence against the canonical two-member DM. `allow_self_tagging` keeps the
    // snapshot faithful to `channel_members`.
    let event = EventBuilder::new(Kind::Custom(KIND_NIP29_GROUP_MEMBERS as u16), "")
        .tags(tags)
        .allow_self_tagging()
        .custom_created_at(nostr::Timestamp::from(ts))
        .sign_with_keys(&state.relay_keypair)
        .map_err(|error| anyhow::anyhow!("failed to sign member snapshot: {error}"))?;
    let (stored, inserted) = member_snapshot.replace_member_event(&event).await?;
    Ok(inserted.then_some(stored))
}

/// The channels among `channel_ids` whose relay-signed live kind:39002, the
/// channel's roster, no longer says what `channel_members` does: the members
/// and roles the table has differ from the live list's `p` tags, or the
/// identity tags the list carries differ from the channel's now (the
/// `group_members_tags` builder's, in whatever order). A channel whose relay
/// list is not the roster is not among them: one with a membership authority is
/// the authority's lists, which the table follows, and one with no live list
/// serves nothing.
///
/// The comparison is of digests, not rows
/// ([`buzz_db::Db::relay_roster_checks`]): three statements and a row a channel
/// however many channels and members, and it signs nothing. The members are
/// loaded in full only by the refresh of a channel that differs.
pub(crate) async fn stale_member_lists(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_ids: &[Uuid],
) -> anyhow::Result<Vec<Uuid>> {
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let found = state
        .db
        .relay_roster_checks(
            Scope::Channels(tenant.community(), channel_ids.to_vec()),
            &relay_pubkey,
        )
        .await?;
    let mut stale = Vec::new();
    for channel_id in channel_ids {
        let Some(check) = found.get(channel_id) else {
            continue;
        };
        // The tags that are not members', as the builder writes them.
        let identity: Vec<Vec<String>> =
            group_members_tags(&channel_id.to_string(), Some(&check.identity), &[])?
                .iter()
                .map(|tag| tag.as_slice().to_vec())
                .collect();
        if check.live_members != check.table_members
            || !same_roster_tags(&identity, &check.live_other_tags)
        {
            stale.push(*channel_id);
        }
    }
    Ok(stale)
}

/// Whether two rosters carry the same tags, whatever their order. Members
/// added together (a create's first members, one bulk kind:9000) share a
/// `joined_at`, so the order the table lists them in is not a fact about the
/// roster, and a roster signed in another order is the same roster. The
/// signer keeps the table's order; only the comparison ignores it.
fn same_roster_tags(fresh: &[Vec<String>], live: &[Vec<String>]) -> bool {
    let sorted = |tags: &[Vec<String>]| {
        let mut tags = tags.to_vec();
        tags.sort();
        tags
    };
    sorted(fresh) == sorted(live)
}

async fn dispatch_group_members_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored: Option<buzz_core::StoredEvent>,
    relay_pubkey_hex: &str,
    awaited: bool,
) -> bool {
    match stored {
        Some(stored) => {
            dispatch_discovery_event(
                tenant,
                state,
                &stored,
                KIND_NIP29_GROUP_MEMBERS,
                relay_pubkey_hex,
                awaited,
            )
            .await
        }
        None => true,
    }
}

/// Emit NIP-29 group discovery events (39000, 39001, 39002) signed by the relay keypair.
/// Called after group creation, metadata changes, or membership changes.
/// Events are stored channel-scoped (`channel_id = Some(...)`) so that existing
/// access control applies — private channel member lists are only visible to members.
///
/// NOTE: Channel-scoped storage means live global subscriptions (e.g. `{kinds:[39000]}`)
/// won't receive these events via fan-out. Clients discover groups via historical REQ
/// queries. Live push for open-channel discovery is a future enhancement.
pub async fn emit_group_discovery_events(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
) -> anyhow::Result<()> {
    emit_discovery(tenant, state, channel_id, false, false)
        .await
        .map(drop)
}

/// [`emit_group_discovery_events`] with each publish awaited, for a caller
/// that retries delivery. Whether Redis accepted each new event, as
/// `[metadata, admins, members]`.
pub(crate) async fn emit_group_discovery_events_awaited(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
) -> anyhow::Result<[bool; 3]> {
    emit_discovery(tenant, state, channel_id, true, false).await
}

/// [`emit_group_discovery_events`] for a repair: it leaves a kind:39000 or
/// kind:39001 as it is when the live one already carries the tags the channel
/// calls for, so it signs again only what is out of step, whatever the live
/// events' timestamps say.
pub async fn refresh_group_discovery_events(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
) -> anyhow::Result<()> {
    emit_discovery(tenant, state, channel_id, false, true)
        .await
        .map(drop)
}

async fn emit_discovery(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    awaited: bool,
    skip_unchanged: bool,
) -> anyhow::Result<[bool; 3]> {
    let relay_pubkey_hex = hex::encode(state.relay_keypair.public_key().to_bytes());
    let group_id = channel_id.to_string();

    let metadata = emit_addressable_discovery_event(
        tenant,
        state,
        channel_id,
        KIND_NIP29_GROUP_METADATA,
        &relay_pubkey_hex,
        awaited,
        skip_unchanged,
        |channel, members| {
            // A group is published as mentionable only while the relay routes
            // its mentions (the builder also leaves out archived groups).
            let channel = channel
                .clone()
                .publishing_mentionable(state.config.mentionable_groups);
            Ok(buzz_db::channel::group_metadata_tags(&channel, members)
                .into_iter()
                .map(Tag::parse)
                .collect::<Result<Vec<_>, _>>()?)
        },
    )
    .await?;

    let admins = emit_addressable_discovery_event(
        tenant,
        state,
        channel_id,
        KIND_NIP29_GROUP_ADMINS,
        &relay_pubkey_hex,
        awaited,
        skip_unchanged,
        |channel, members| {
            Ok(buzz_db::channel::group_admins_tags(
                &group_id,
                &channel.identity(),
                members,
            )?)
        },
    )
    .await?;

    // The roster takes the same fence behind the channel's membership lock,
    // which its replacement also validates against.
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let mut member_snapshot = state
        .db
        .lock_member_snapshot(
            Scope::Channel(tenant.community(), channel_id),
            &relay_pubkey,
        )
        .await?;
    let stored_members =
        store_group_members_event(state, &mut member_snapshot, skip_unchanged).await?;
    member_snapshot.release().await?;
    let members =
        dispatch_group_members_event(tenant, state, stored_members, &relay_pubkey_hex, awaited)
            .await;
    Ok([metadata, admins, members])
}

async fn handle_agent_profile(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let content: serde_json::Value = serde_json::from_str(&event.content)
        .map_err(|e| anyhow::anyhow!("kind:10100 content parse error: {e}"))?;

    let policy = content
        .get("channel_add_policy")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("kind:10100 missing channel_add_policy field"))?;

    let pubkey_bytes = event.pubkey.to_bytes().to_vec();
    if state
        .db
        .ensure_user(Scope::Home(tenant.community()), &pubkey_bytes)
        .await?
    {
        metrics::counter!(
            "buzz_users_created_total",
            "community" => tenant.host().to_owned()
        )
        .increment(1);
    }
    state
        .db
        .set_channel_add_policy(Scope::Home(tenant.community()), &pubkey_bytes, policy)
        .await?;

    info!(pubkey = %hex::encode(&pubkey_bytes), policy, "kind:10100 channel_add_policy updated");
    Ok(())
}

/// Kind:0 (NIP-01 profile metadata) side effect — sync profile fields to users table.
async fn handle_kind0_profile(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let content: serde_json::Value = serde_json::from_str(&event.content)
        .map_err(|e| anyhow::anyhow!("kind:0 content parse error: {e}"))?;

    // Kind:0 is absolute state (NIP-01 replaceable event). Fields present in the
    // event are set; fields absent are cleared. We use Some("") to clear absent
    // fields, since update_user_profile only writes Some values.
    let display_name = content
        .get("display_name")
        .or_else(|| content.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let avatar_url = content
        .get("picture")
        .or_else(|| content.get("image"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let about = content.get("about").and_then(|v| v.as_str()).unwrap_or("");

    // Validate NIP-05 handle: must be user@domain where domain matches the
    // bound tenant host. Invalid or off-domain handles are silently cleared
    // (treated as absent) rather than stored, since the event is already
    // persisted and can't be rejected.
    let nip05_owned = content
        .get("nip05")
        .and_then(|v| v.as_str())
        .and_then(|raw| crate::api::nip05::canonicalize_nip05(raw, tenant.host()).ok());
    let nip05_handle = nip05_owned.as_deref().unwrap_or("");

    let pubkey_bytes = event.pubkey.to_bytes().to_vec();

    if state
        .db
        .ensure_user(Scope::Home(tenant.community()), &pubkey_bytes)
        .await?
    {
        metrics::counter!(
            "buzz_users_created_total",
            "community" => tenant.host().to_owned()
        )
        .increment(1);
    }

    // Pass all fields as Some — empty string clears the field in the DB.
    // This ensures kind:0 is treated as absolute state, not a partial update.
    // If the NIP-05 handle collides with another user's UNIQUE constraint, retry
    // without it so display_name/about/avatar_url are still written.
    let result = state
        .db
        .update_user_profile(
            Scope::Home(tenant.community()),
            &pubkey_bytes,
            Some(display_name),
            Some(avatar_url),
            Some(about),
            Some(nip05_handle),
        )
        .await;

    if let Err(ref e) = result {
        let msg = format!("{e}");
        if msg.contains("duplicate key value") || msg.contains("23505") {
            warn!(pubkey = %hex::encode(&pubkey_bytes),
                "kind:0 NIP-05 handle contested, syncing profile without it");
            state
                .db
                .update_user_profile(
                    Scope::Home(tenant.community()),
                    &pubkey_bytes,
                    Some(display_name),
                    Some(avatar_url),
                    Some(about),
                    None, // skip contested NIP-05
                )
                .await?;
        } else {
            result?;
        }
    }

    info!(pubkey = %hex::encode(&pubkey_bytes), "kind:0 profile synced to users table");
    Ok(())
}

/// Most people one kind:9000 may name.
pub(crate) const MAX_PUT_USER_TARGETS: usize = 100;

/// One person a kind:9000 names.
struct PutUserTarget {
    pubkey: Vec<u8>,
    /// `None` asks for no role change: an active member keeps their role, and
    /// a new member gets the channel's `join_role`. Defaulting to Member made a
    /// bare self-targeted PUT_USER silently demote an owner.
    role: Option<MemberRole>,
}

/// The people a kind:9000 names, in tag order without repeats. As in NIP-29,
/// each `["p", pubkey, role]` may carry its own role; the event's `role` tag
/// is the fallback.
fn put_user_targets(event: &Event) -> anyhow::Result<Vec<PutUserTarget>> {
    let parse_role = |value: &str| {
        value
            .parse::<MemberRole>()
            .map_err(|_| anyhow::anyhow!("invalid role: {value}"))
    };
    let event_role = extract_tag_value(event, "role")
        .map(|value| parse_role(&value))
        .transpose()?;
    let mut targets: Vec<PutUserTarget> = Vec::new();
    for tag in event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == "p")
    {
        let values = tag.as_slice();
        let pubkey = values
            .get(1)
            .and_then(|value| hex::decode(value).ok())
            .filter(|bytes| bytes.len() == 32)
            .ok_or_else(|| anyhow::anyhow!("p tag must be a 32-byte hex pubkey"))?;
        let role = match values.get(2).filter(|value| !value.is_empty()) {
            Some(value) => Some(parse_role(value)?),
            None => event_role,
        };
        if !targets.iter().any(|target| target.pubkey == pubkey) {
            targets.push(PutUserTarget { pubkey, role });
        }
    }
    if targets.is_empty() {
        anyhow::bail!("missing p tag");
    }
    if targets.len() > MAX_PUT_USER_TARGETS {
        anyhow::bail!("a put-user may name at most {MAX_PUT_USER_TARGETS} people");
    }
    Ok(targets)
}

/// A validated kind:9000: each person it names, with the reason they were
/// refused, if they were. At least one was not.
pub(crate) struct PutUserPlan {
    channel_id: Uuid,
    targets: Vec<(PutUserTarget, Option<String>)>,
}

/// Validate a kind:9000 before storage, person by person, so one refused
/// person does not refuse the others. Refuses the event only when the event
/// itself is bad or nobody it names may be added.
pub(crate) async fn validate_put_user(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<PutUserPlan> {
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing or invalid h tag"))?;
    let channel = state
        .db
        .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|_| anyhow::anyhow!("channel not found"))?;
    if channel.archived_at.is_some() {
        anyhow::bail!("channel is archived");
    }
    if channel.channel_type == "dm" {
        anyhow::bail!(DM_MEMBERSHIP_REFUSAL);
    }
    let targets = put_user_targets(event)?;

    let actor_bytes = event.pubkey.to_bytes().to_vec();
    let mut members = state
        .db
        .get_members(Scope::Channel(tenant.community(), channel_id))
        .await?;
    let join_role = buzz_db::channel::ChannelJoinRole::parse_fail_closed(&channel.join_role);
    let admin_adds = channel.admin_adds;
    let group = super::groups::is_group(&channel.channel_type);

    let keys: Vec<_> = targets.iter().map(|target| target.pubkey.clone()).collect();
    let invite_refusals = state
        .db
        .channel_invite_refusals(Scope::Home(tenant.community()), &keys, &actor_bytes)
        .await?;
    let policies = if group {
        state
            .db
            .get_agent_channel_policies(Scope::Home(tenant.community()), &keys)
            .await?
    } else {
        Default::default()
    };

    // Authorization policy — visibility gate, elevated-grant gate,
    // active-member role-change gate, and last-owner demotion — lives in
    // `channel_authz`, which is pure and table-tested. People are decided in
    // tag order against a roster that each allowed person is applied to, the
    // order `put_members` writes them in: an heir named first lets the sole
    // owner step down after, and an owner who steps down can't then grant an
    // elevated role.
    let mut checked = Vec::with_capacity(targets.len());
    for target in targets {
        if group {
            let owner = policies
                .get(&target.pubkey)
                .and_then(|(_, owner)| owner.as_deref());
            if let Some(error) = super::groups::put_error(target.role, owner) {
                checked.push((target, Some(error.to_owned())));
                continue;
            }
        }
        let actor_role: Option<MemberRole> = members
            .iter()
            .find(|m| m.pubkey == actor_bytes)
            .and_then(|m| m.role.parse().ok());
        let decision = channel_authz::decide_put_user(
            &channel.visibility,
            join_role,
            admin_adds,
            actor_role,
            target.role,
            &members,
            &target.pubkey,
            &actor_bytes,
        );
        let refusal = match (decision, invite_refusals.get(&target.pubkey)) {
            (Err(denied), _) => Some(denied.to_string()),
            (Ok(_), Some(reason)) => Some((*reason).to_owned()),
            (Ok((_, role)), None) => {
                match members.iter_mut().find(|m| m.pubkey == target.pubkey) {
                    Some(member) => member.role = role.as_str().to_owned(),
                    None => members.push(MemberRecord {
                        channel_id,
                        pubkey: target.pubkey.clone(),
                        role: role.as_str().to_owned(),
                        joined_at: chrono::Utc::now(),
                        invited_by: Some(actor_bytes.clone()),
                        removed_at: None,
                    }),
                }
                None
            }
        };
        checked.push((target, refusal));
    }

    if checked.iter().all(|(_, refusal)| refusal.is_some()) {
        // One person keeps the single-add error text.
        if let [(_, Some(reason))] = checked.as_slice() {
            anyhow::bail!("{reason}");
        }
        let mut report = PutUserReport::default();
        for (target, refusal) in checked {
            report.reject(&target.pubkey, refusal.unwrap_or_default());
        }
        anyhow::bail!("{}", report.message());
    }
    Ok(PutUserPlan {
        channel_id,
        targets: checked,
    })
}

/// What a kind:9000 did for each person it named, as hex pubkeys.
#[derive(Default)]
struct PutUserReport {
    added: Vec<String>,
    /// Already active members whose role changed.
    updated: Vec<String>,
    /// Already active members at the requested role: nothing changed.
    already_member: Vec<String>,
    /// Refused people, grouped by reason in first-seen order.
    rejected: Vec<(String, Vec<String>)>,
}

impl PutUserReport {
    fn reject(&mut self, pubkey: &[u8], reason: String) {
        let pubkey = hex::encode(pubkey);
        match self.rejected.iter_mut().find(|(seen, _)| *seen == reason) {
            Some((_, pubkeys)) => pubkeys.push(pubkey),
            None => self.rejected.push((reason, vec![pubkey])),
        }
    }

    /// The OK message: `members: ` and a JSON object of the non-empty lists.
    /// Grouping refusals by reason keeps 100 people well under a client's
    /// receipt size limit.
    fn message(&self) -> String {
        let mut report = serde_json::Map::new();
        for (key, pubkeys) in [
            ("added", &self.added),
            ("updated", &self.updated),
            ("already_member", &self.already_member),
        ] {
            if !pubkeys.is_empty() {
                report.insert(key.into(), serde_json::json!(pubkeys));
            }
        }
        if !self.rejected.is_empty() {
            let rejected: Vec<_> = self
                .rejected
                .iter()
                .map(
                    |(reason, pubkeys)| serde_json::json!({ "reason": reason, "pubkeys": pubkeys }),
                )
                .collect();
            report.insert("rejected".into(), rejected.into());
        }
        format!("members: {}", serde_json::Value::Object(report))
    }
}

/// Store a validated kind:9000 and apply it, returning the stored event,
/// whether it was new, and its OK message.
///
/// One transaction stores the event and writes every allowed person. If it
/// fails, nothing is stored and the client is told, so it can resend the same
/// event. `put_members_with_event` decides every admission rule again under
/// the channel's membership lock, so a person validation allowed can still be
/// refused there; when everyone is refused, nothing is stored and the error is
/// a [`buzz_db::DbError::AccessDenied`] with the same text validation gives.
///
/// An event naming several people reports each person's result; one naming a
/// single person keeps the empty message a single add has always had. Live
/// effects (cache invalidation, notices, discovery events) run only after the
/// commit.
pub(crate) async fn persist_put_user(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
    plan: PutUserPlan,
    thread_meta: Option<buzz_db::event::ThreadMetadataParams<'_>>,
) -> anyhow::Result<(buzz_core::StoredEvent, bool, String)> {
    let channel_id = plan.channel_id;
    let batch = plan.targets.len() > 1;
    let actor_bytes = event.pubkey.to_bytes().to_vec();
    let actor_hex = hex::encode(&actor_bytes);
    let mut report = PutUserReport::default();
    let mut allowed = Vec::with_capacity(plan.targets.len());
    for (target, refusal) in plan.targets {
        match refusal {
            Some(reason) => report.reject(&target.pubkey, reason),
            None => allowed.push(target),
        }
    }
    let puts: Vec<_> = allowed
        .iter()
        .map(|target| buzz_db::channel_members::MemberPut {
            pubkey: &target.pubkey,
            requested: target.role,
        })
        .collect();
    let (stored, results) = match state
        .db
        .put_members_with_event(
            Scope::Channel(tenant.community(), channel_id),
            event,
            &puts,
            thread_meta,
        )
        .await?
    {
        buzz_db::channel_members::MemberPutEventWrite::Applied { stored, results } => {
            (stored, results)
        }
        buzz_db::channel_members::MemberPutEventWrite::Duplicate(stored) => {
            return Ok((stored, false, String::new()));
        }
        buzz_db::channel_members::MemberPutEventWrite::Refused(errors) => {
            for (target, error) in allowed.iter().zip(errors) {
                report.reject(&target.pubkey, put_refusal_reason(error));
            }
            let message = match report.rejected.as_slice() {
                // One person keeps the single-add error text.
                [(reason, _)] if !batch => reason.clone(),
                _ => report.message(),
            };
            return Err(buzz_db::DbError::AccessDenied(message).into());
        }
    };

    // Every person's notification is tagged with the channel's type: read it
    // once. No channel row means no type to tag, so no notifications.
    let channel_type = if results.iter().any(Result::is_ok) {
        match state
            .db
            .channel_type_of(Scope::Channel(tenant.community(), channel_id))
            .await
        {
            Ok(None) => {
                warn!(%channel_id, "membership notice skipped: channel not found");
                None
            }
            Ok(channel_type) => channel_type,
            Err(e) => {
                warn!(channel = %channel_id, error = %e, "membership notification emission failed");
                None
            }
        }
    } else {
        None
    };

    let mut accepted = Vec::with_capacity(allowed.len());
    for (target, result) in allowed.iter().zip(results) {
        let put = match result {
            Ok(put) => put,
            Err(error) => {
                report.reject(&target.pubkey, put_refusal_reason(error));
                continue;
            }
        };
        state.invalidate_membership(tenant, channel_id, &target.pubkey);
        // A member demoted to writer loses read authority: close this pod's
        // open subscriptions for the channel. Other pods deny delivery through
        // the membership invalidation above, as for a removal.
        if put.member.role == "writer" {
            evict_live_channel_subscriptions(tenant, state, channel_id, &target.pubkey).await;
        }
        // A workflow runs with its owner's standing authority. A member whose
        // new role cannot write the channel (a writer or a guest) must not
        // keep firing, or resume an in-flight run waiting on approval, as it
        // would not after a removal or a leave. An unknown role fails closed.
        if !put
            .member
            .role
            .parse::<buzz_db::channel::MemberRole>()
            .is_ok_and(|role| role.can_write_channel())
        {
            disable_departed_member_workflows(tenant, state, channel_id, &target.pubkey).await;
        }
        // Even an unchanged member gets a reconnect notice.
        let (bucket, joined) = match put.prior_role {
            Some(prior) if prior == put.member.role => (&mut report.already_member, false),
            Some(_) => (&mut report.updated, true),
            None => (&mut report.added, true),
        };
        bucket.push(hex::encode(&target.pubkey));
        accepted.push((target.pubkey.as_slice(), joined));
    }

    if !accepted.is_empty() {
        // Publish discovery (including kind:39002) once for the batch before
        // sending any kind:44100 notice, so a client that re-reads its channel
        // list on receipt already sees the updated roster.
        if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
            warn!(channel = %channel_id, error = %e, "NIP-29 group discovery emission failed");
        }
        if let Some(channel_type) = &channel_type {
            let group = super::groups::is_group(channel_type);
            // Let each client retry as soon as its own joined message is done.
            for (target_pubkey, joined) in accepted {
                if joined {
                    if let Err(e) = emit_member_notice(
                        tenant,
                        state,
                        channel_id,
                        group,
                        serde_json::json!({
                            "type": "member_joined",
                            "actor": actor_hex,
                            "target": hex::encode(target_pubkey),
                        }),
                        chrono::Utc::now(),
                    )
                    .await
                    {
                        warn!(channel = %channel_id, error = %e, "member_joined system message failed");
                    }
                }
                if let Err(e) = emit_typed_membership_notification(
                    tenant,
                    state,
                    channel_id,
                    channel_type,
                    target_pubkey,
                    &actor_bytes,
                    KIND_MEMBER_ADDED_NOTIFICATION,
                    &[],
                )
                .await
                {
                    warn!(channel = %channel_id, error = %e, "membership notification emission failed");
                }
            }
        }
    }

    info!(
        channel = %channel_id,
        added = report.added.len(),
        updated = report.updated.len(),
        already_member = report.already_member.len(),
        rejected = report.rejected.iter().map(|(_, pubkeys)| pubkeys.len()).sum::<usize>(),
        "NIP-29 PUT_USER processed"
    );
    let message = if batch {
        report.message()
    } else {
        String::new()
    };
    Ok((stored, true, message))
}

/// The reported reason a person was refused under the membership lock.
fn put_refusal_reason(error: buzz_db::DbError) -> String {
    match error {
        buzz_db::DbError::AccessDenied(reason) => reason,
        other => other.to_string(),
    }
}

async fn has_agent_removal_authority(
    state: &AppState,
    community: buzz_core::CommunityId,
    agent: &[u8],
    actor: &[u8],
) -> anyhow::Result<bool> {
    let scope = Scope::Home(community);
    Ok(state.db.is_agent_owner(scope.clone(), agent, actor).await?
        || state
            .db
            .is_agent_admin_delegate(scope, agent, actor)
            .await?)
}

/// Commit a kind:9001 and its removal before running live effects. A locked
/// refusal stores nothing; a duplicate runs no removal or notifications.
pub(crate) async fn persist_remove_user(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
    thread_meta: Option<buzz_db::event::ThreadMetadataParams<'_>>,
) -> anyhow::Result<(buzz_core::StoredEvent, bool)> {
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing h tag"))?;
    let target_pubkey = extract_p_tag(event).ok_or_else(|| anyhow::anyhow!("missing p tag"))?;
    let actor_bytes = event.pubkey.to_bytes().to_vec();

    let (stored, inserted) = state
        .db
        .remove_member_with_event(
            Scope::Channel(tenant.community(), channel_id),
            &target_pubkey,
            event,
            thread_meta,
        )
        .await?;
    if !inserted {
        return Ok((stored, false));
    }
    state.invalidate_membership(tenant, channel_id, &target_pubkey);
    evict_live_channel_subscriptions(tenant, state, channel_id, &target_pubkey).await;
    disable_departed_member_workflows(tenant, state, channel_id, &target_pubkey).await;

    let actor_hex = hex::encode(&actor_bytes);
    let target_hex = hex::encode(&target_pubkey);
    let msg_type = if target_pubkey == actor_bytes {
        "member_left"
    } else {
        "member_removed"
    };
    let group = channel_is_group(tenant, state, channel_id).await;
    if let Err(e) = match group {
        Ok(group) => {
            emit_member_notice(
                tenant,
                state,
                channel_id,
                group,
                serde_json::json!({
                    "type": msg_type,
                    "actor": actor_hex,
                    "target": target_hex,
                }),
                chrono::Utc::now(),
            )
            .await
        }
        Err(e) => Err(e),
    } {
        warn!(channel = %channel_id, error = %e, "removal system message failed");
    }

    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        warn!(channel = %channel_id, error = %e, "NIP-29 group discovery emission failed");
    }

    if let Err(e) = emit_membership_notification(
        tenant,
        state,
        channel_id,
        &target_pubkey,
        &actor_bytes,
        KIND_MEMBER_REMOVED_NOTIFICATION,
    )
    .await
    {
        warn!(channel = %channel_id, error = %e, "membership notification emission failed");
    }

    Ok((stored, true))
}

/// Most people one authority list announces at a time.
const AUTHORITY_NOTICE_CONCURRENCY: usize = 8;

/// Where a later list may have left a person that an authority list put in a
/// state this list's live effects act on.
#[derive(Clone, Copy)]
enum ListedStanding {
    /// Not an active member: the list removed the person.
    Removed,
    /// An active member at this role.
    Role(buzz_db::channel::MemberRole),
}

/// Close the live subscriptions of `pubkey` to the channel, which an authority
/// list put in `standing`, unless a later list has moved the key on:
/// back-to-back lists run their effects concurrently, so the first list's
/// effects can run after the second has put the key back, and acting then would
/// close the subscription the key opened after the second list.
///
/// So the check and the eviction run under the channel's membership advisory
/// lock, the one `add_member` and a list's write take, through
/// `membership_removal_fence` (a removal) or `membership_role_fence` (a role):
/// a later list either lands first, and the check sees it and skips the
/// eviction, or waits until it is done. When the fence can't be taken the
/// eviction is skipped and logged: the membership caches are already
/// invalidated and fan-out re-checks membership before delivery. A subscription
/// lives in this process, so there is nothing durable to retry. The workflows
/// of a person the list removed are not here: the list's own transaction
/// disables them.
async fn fenced_standing_eviction(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    pubkey: &[u8],
    standing: ListedStanding,
) {
    let scope = Scope::Channel(tenant.community(), channel_id);
    let fence = match standing {
        ListedStanding::Removed => state.db.membership_removal_fence(scope, pubkey).await,
        ListedStanding::Role(role) => {
            state
                .db
                .membership_role_fence(scope, pubkey, role.as_str())
                .await
        }
    };
    let fence = match fence {
        Ok(fence) => fence,
        Err(e) => {
            warn!(
                channel = %channel_id,
                error_kind = %e.kind(),
                "authority list live effects: membership fence failed; skipping eviction"
            );
            return;
        }
    };
    if !fence.still_removed {
        // A later list moved the key on: leave its new standing alone.
        return;
    }
    evict_live_channel_subscriptions(tenant, state, channel_id, pubkey).await;
    // The fence holds the membership lock until it is dropped.
    drop(fence);
}

/// Run the effects of an accepted authority list (NIP-MA) that the commit
/// does not: the same notices and live effects as the individual changes it
/// stands for, then the channel's re-signed kind:39000 and kind:39001.
///
/// An added or re-roled person gets what a kind:9000 gives (a kind:40099
/// notice, except in a group, and a kind:44100); someone the list drops gets
/// what a kind:9001 gives (the removal notice, a kind:44101, their live
/// subscriptions closed). A person demoted to `writer` loses read authority,
/// so their subscriptions close too. Caches are already invalidated, and the
/// workflows of everyone removed or left unable to write were disabled in the
/// list's own transaction. A renewal changes nothing and announces nothing.
/// Failures are logged: the list is committed and a client re-reads on the
/// kind:39001. The kind:39000 and kind:39001 refresh is retried by the outbox
/// worker, as is the relay's kind:39002 roster after an ordinary kind:9000 or
/// kind:9001; the notices and subscription closes are best effort.
pub(crate) async fn announce_authority_list(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    authority: &[u8],
    channel_type: &str,
    changes: &buzz_db::membership_authority::AuthorityListChanges,
) {
    use buzz_db::channel::MemberRole;
    use futures_util::stream::{self, StreamExt};

    if changes.is_empty() {
        return;
    }
    let group = super::groups::is_group(channel_type);
    let actor_hex = hex::encode(authority);

    // The relay re-signs kind:39000 and kind:39001, whose admins follow the
    // list, before anyone is told: a member-added or member-removed
    // notification is the cue to read the channel, and what it reads must
    // already be the new membership. It signs no kind:39002 for this channel.
    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        warn!(channel = %channel_id, error = %e, "NIP-29 group discovery emission failed");
    }

    let joined = changes
        .added
        .iter()
        .map(|(pubkey, role)| (pubkey, *role))
        .chain(
            changes
                .role_changed
                .iter()
                .map(|change| (&change.pubkey, change.to)),
        );
    stream::iter(joined)
        .for_each_concurrent(AUTHORITY_NOTICE_CONCURRENCY, |(pubkey, role)| {
            let actor_hex = actor_hex.as_str();
            async move {
                // A writer cannot read the channel; one who cannot write must
                // not keep firing workflows, as after a removal.
                // Only while the key is still at the role this list gave it: a
                // later list may have changed it since.
                if role == MemberRole::Writer {
                    fenced_standing_eviction(
                        tenant,
                        state,
                        channel_id,
                        pubkey,
                        ListedStanding::Role(role),
                    )
                    .await;
                }
                if let Err(e) = emit_member_notice(
                    tenant,
                    state,
                    channel_id,
                    group,
                    serde_json::json!({
                        "type": "member_joined",
                        "actor": actor_hex,
                        "target": hex::encode(pubkey),
                    }),
                    chrono::Utc::now(),
                )
                .await
                {
                    warn!(channel = %channel_id, error = %e, "member_joined system message failed");
                }
                if let Err(e) = emit_typed_membership_notification(
                    tenant,
                    state,
                    channel_id,
                    channel_type,
                    pubkey,
                    authority,
                    KIND_MEMBER_ADDED_NOTIFICATION,
                    &[],
                )
                .await
                {
                    warn!(channel = %channel_id, error = %e, "membership notification emission failed");
                }
            }
        })
        .await;

    stream::iter(changes.removed.iter().map(|(pubkey, _)| pubkey))
        .for_each_concurrent(AUTHORITY_NOTICE_CONCURRENCY, |pubkey| {
            let actor_hex = actor_hex.as_str();
            async move {
                // Only while the key is still removed: a later list may have
                // added it back since, and its new subscriptions stay open.
                fenced_standing_eviction(
                    tenant,
                    state,
                    channel_id,
                    pubkey,
                    ListedStanding::Removed,
                )
                .await;
                if let Err(e) = emit_member_notice(
                    tenant,
                    state,
                    channel_id,
                    group,
                    serde_json::json!({
                        "type": "member_removed",
                        "actor": actor_hex,
                        "target": hex::encode(pubkey),
                    }),
                    chrono::Utc::now(),
                )
                .await
                {
                    warn!(channel = %channel_id, error = %e, "removal system message failed");
                }
                if let Err(e) = emit_typed_membership_notification(
                    tenant,
                    state,
                    channel_id,
                    channel_type,
                    pubkey,
                    authority,
                    KIND_MEMBER_REMOVED_NOTIFICATION,
                    &[],
                )
                .await
                {
                    warn!(channel = %channel_id, error = %e, "membership notification emission failed");
                }
            }
        })
        .await;
}

/// Persist an authorized kind:9002 event and the channel changes it names.
///
/// One transaction stores the event, applies every change and stores the
/// system messages that announce them. If it fails, nothing is stored and the
/// client is told so, so it can resend the same event. Live effects (cache
/// invalidation, subscription eviction, fan-out, discovery events) run only
/// after the commit.
pub(crate) async fn persist_edit_metadata(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
    group: bool,
) -> anyhow::Result<(buzz_core::StoredEvent, bool)> {
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing h tag"))?;
    let actor_bytes = event.pubkey.to_bytes().to_vec();
    let actor_hex = hex::encode(&actor_bytes);

    // kind:9002 is a partial update: a missing tag means "no change". If a
    // tag repeats, its last value wins.
    let mut edit = buzz_db::channel::ChannelMetadataEdit::default();
    for tag in event.tags.iter() {
        let Some(val) = tag.content() else { continue };
        match tag.kind().to_string().as_str() {
            "name" => edit.columns.name = Some(val.to_string()),
            "about" => edit.columns.description = Some(val.to_string()),
            "topic" => edit.topic = Some(val.to_string()),
            "purpose" => edit.purpose = Some(val.to_string()),
            "visibility" => edit.columns.visibility = Some(val.to_string()),
            "join_role" => {
                // Validated during authorization; parse again so a bad
                // value can never reach the column.
                let join_role: buzz_db::channel::ChannelJoinRole =
                    val.parse().map_err(|e: String| anyhow::anyhow!(e))?;
                edit.columns.join_role = Some(join_role.as_str().to_string());
            }
            "auto_join" => {
                // Validated during authorization; fail closed on a resend
                // that somehow carries another value.
                edit.columns.auto_join = Some(match val {
                    "true" => true,
                    "false" => false,
                    _ => return Err(anyhow::anyhow!("invalid auto_join value: {val}")),
                });
            }
            "ttl" => {
                // Empty string clears the TTL (permanent); otherwise it is a
                // positive integer of seconds, validated during authorization.
                // Fail closed: a parse failure must reject, never silently
                // clear the TTL to permanent.
                edit.columns.ttl_seconds = Some(if val.is_empty() {
                    None
                } else {
                    Some(val.parse::<i32>().map_err(|_| {
                        anyhow::anyhow!("invalid ttl value: {val} (must be a positive integer)")
                    })?)
                });
            }
            "archived" => match val {
                "true" => edit.archived = Some(true),
                "false" => edit.archived = Some(false),
                _ => {} // refused during authorization
            },
            "unlisted" => {
                // Validated during authorization; fail closed so a bad value
                // can never reach the column.
                edit.columns.unlisted = Some(match val {
                    "true" => true,
                    "false" => false,
                    _ => return Err(anyhow::anyhow!("invalid unlisted value: {val}")),
                });
            }
            "admin_adds" => {
                // Validated during authorization; fail closed so a bad value
                // can never reach the column.
                edit.columns.admin_adds = Some(match val {
                    "true" => true,
                    "false" => false,
                    _ => return Err(anyhow::anyhow!("invalid admin_adds value: {val}")),
                });
            }
            // `handle` and `mentionable` were checked during authorization
            // (`groups::mention_settings`); parse again and fail closed.
            "handle" => {
                edit.columns.handle = Some(
                    buzz_core::channel::parse_group_handle(val).map_err(|e| anyhow::anyhow!(e))?,
                );
            }
            "mentionable" => {
                edit.columns.mentionable = Some(match val {
                    "true" => true,
                    "false" => false,
                    _ => return Err(anyhow::anyhow!("invalid mentionable value: {val}")),
                });
            }
            _ => {}
        }
    }
    // All `t` tags together form the new label set. `["t", ""]` alone clears it.
    // `group` is the channel's type as ingest already read it; a type never
    // changes, so it decides a group's echoed discovery tag without a read.
    if let Some(labels) = channel_labels_from_tags(event, group) {
        edit.columns.labels = Some(labels.map_err(|e| anyhow::anyhow!("{e}"))?);
    }
    // A relay operator may rename a listed channel, archived ones included,
    // whatever the operator's channel role, so that duplicate names can be
    // repaired. Without channel authority the rename applies only to a
    // listed channel. The store decides both under the channel row lock, so
    // an owner who makes the channel private or unlisted meanwhile is seen.
    // Channel authority is looked up only for an operator's rename.
    edit.operator_rename =
        is_rename_only(event) && actor_is_relay_operator(state, event.pubkey.to_bytes()).await?;
    edit.channel_authority = edit.operator_rename
        && actor_has_channel_authority(state, tenant.community(), channel_id, &actor_bytes).await?;

    let now = chrono::Utc::now();
    let mut notices = Vec::new();
    if let Some(topic) = &edit.topic {
        notices.push(serde_json::json!({
            "type": "topic_changed", "actor": actor_hex, "topic": topic
        }));
    }
    if let Some(purpose) = &edit.purpose {
        notices.push(serde_json::json!({
            "type": "purpose_changed", "actor": actor_hex, "purpose": purpose
        }));
    }
    if let Some(visibility) = &edit.columns.visibility {
        notices.push(serde_json::json!({
            "type": "visibility_changed", "actor": actor_hex, "visibility": visibility
        }));
    }
    if let Some(join_role) = &edit.columns.join_role {
        notices.push(serde_json::json!({
            "type": "join_role_changed", "actor": actor_hex, "join_role": join_role
        }));
    }
    if let Some(unlisted) = edit.columns.unlisted {
        notices.push(serde_json::json!({
            "type": "unlisted_changed", "actor": actor_hex, "unlisted": unlisted
        }));
    }
    if let Some(admin_adds) = edit.columns.admin_adds {
        notices.push(serde_json::json!({
            "type": "admin_adds_changed", "actor": actor_hex, "admin_adds": admin_adds
        }));
    }
    if let Some(auto_join) = edit.columns.auto_join {
        notices.push(serde_json::json!({
            "type": "auto_join_changed", "actor": actor_hex, "auto_join": auto_join
        }));
    }
    if let Some(ttl_seconds) = edit.columns.ttl_seconds {
        notices.push(serde_json::json!({
            "type": "ttl_changed", "actor": actor_hex, "ttl_seconds": ttl_seconds
        }));
    }
    match edit.archived {
        Some(true) => notices.push(serde_json::json!({
            "type": "channel_archived", "actor": actor_hex
        })),
        Some(false) => notices.push(serde_json::json!({
            "type": "channel_unarchived", "actor": actor_hex
        })),
        None => {}
    }
    let system_messages = notices
        .into_iter()
        .map(|content| sign_system_message(state, channel_id, content, now))
        .collect::<anyhow::Result<Vec<_>>>()?;

    let new_visibility = edit.columns.visibility.clone();
    let unlisted_changed = edit.columns.unlisted.is_some();
    let unarchived = edit.archived == Some(false);
    let write = state
        .db
        .apply_channel_metadata_event(
            Scope::Channel(tenant.community(), channel_id),
            event,
            edit,
            &system_messages,
        )
        .await?;
    if !write.inserted {
        return Ok((write.stored, false));
    }

    // The changes are committed. What follows only updates live state, so a
    // failure is logged; the next read sees the committed channel.
    if unlisted_changed && new_visibility.is_none() {
        // Unlisting changes which channels a read that names none can see;
        // nobody loses access, so no subscription is evicted.
        state.invalidate_all_accessible_channels(tenant);
    }
    if let Some(visibility) = new_visibility.as_deref() {
        // A visibility flip changes who can see the channel, so the
        // accessible-channels and visibility caches must be cleared
        // before any later event for this channel fans out.
        state.invalidate_all_accessible_channels(tenant);
        state.invalidate_channel_visibility(tenant, channel_id);
        // On open -> private, eagerly close non-members' live subs
        // for an immediate CLOSED on this node. The fan-out access
        // filter is the cluster-wide correctness backstop.
        if write.previous_visibility == "open" && visibility == "private" {
            if let Err(e) = evict_non_member_channel_subscriptions(tenant, state, channel_id).await
            {
                warn!(channel = %channel_id, error = %e, "non-member subscription eviction failed");
            }
        }
    }
    for message in &system_messages {
        fan_out_system_message(tenant, state, channel_id, message).await;
    }
    if unarchived {
        resubscribe_members_after_unarchive(tenant, state, channel_id, &actor_bytes).await;
    }
    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        warn!(channel = %channel_id, error = %e, "NIP-29 group discovery emission failed");
    }

    Ok((write.stored, true))
}

/// Resubscribe connected agents after restore: archiving evicts their
/// live subscriptions (CLOSED "channel access revoked") and unarchive
/// otherwise emits no signal that makes a connected agent resubscribe.
/// We reuse the member_added notification (44100) purely as a resubscribe
/// trigger — no membership actually changed here — because it flows on the
/// agent's always-live global membership subscription, the same path
/// remove/re-add uses to recover. Humans self-heal via the re-emitted
/// kind:39000 discovery, so this is intentionally agent-scoped.
///
/// Known limitation: emit_membership_notification builds a created_at=now
/// event with no nonce, and insert_event skips fan-out on a duplicate id.
/// Four sub-second toggles (archive->unarchive->archive->unarchive) on the
/// same channel by the same actor could collide ids and skip a fan-out.
/// Not reachable in practice — unarchive has a single human-driven caller;
/// the reaper only auto-archives — so we don't engineer around it.
async fn resubscribe_members_after_unarchive(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    actor_bytes: &[u8],
) {
    let members = match state
        .db
        .get_members_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await
    {
        Ok(members) => members,
        Err(e) => {
            warn!(channel = %channel_id, error = %e, "post-unarchive member read failed");
            return;
        }
    };
    for member in members {
        if let Err(e) = emit_membership_notification(
            tenant,
            state,
            channel_id,
            &member.pubkey,
            actor_bytes,
            KIND_MEMBER_ADDED_NOTIFICATION,
        )
        .await
        {
            warn!(
                channel = %channel_id,
                error = %e,
                "post-unarchive resubscribe notification failed"
            );
        }
    }
}

/// The channel label set named by an event's `["t", <label>]` tags, or
/// `None` when the event has no `t` tag. kind:9007 uses it for the initial
/// labels and kind:9002 for a replacement set. A `t` tag without a value is
/// refused.
///
/// For a group (`group`), a `mentionable` value is its discovery tag echoed
/// back by a client that reads every `t` after the type as a label, not a
/// label: it is dropped before the labels are counted, so a group at the
/// label limit can still be edited. A group never publishes such a label
/// anyway. Echoed alone, it clears the labels, like `["t", ""]`. Other
/// channel types keep it as a label.
pub(crate) fn channel_labels_from_tags(
    event: &Event,
    group: bool,
) -> Option<Result<Vec<String>, buzz_core::channel::ChannelLabelError>> {
    let mut values = Vec::new();
    let mut has_t = false;
    for tag in event.tags.iter() {
        if tag.kind() == nostr::TagKind::t() {
            has_t = true;
            match tag.content() {
                Some(buzz_core::channel::MENTIONABLE_GROUP_TAG) if group => {}
                Some(value) => values.push(value),
                None => {
                    return Some(Err(buzz_core::channel::ChannelLabelError::Invalid(
                        String::new(),
                    )))
                }
            }
        }
    }
    if !has_t {
        None
    } else if values.is_empty() {
        Some(Ok(Vec::new()))
    } else {
        Some(buzz_core::channel::parse_channel_labels(values))
    }
}

/// The channel type a kind:9007 asks for: `stream` without a `channel_type`
/// tag. Ingest, the pre-storage checks and the create all read the type
/// here, so they cannot disagree about it; a bare or repeated `channel_type`
/// tag is refused rather than read one way in one place and another way in
/// the next (a group create that one check took for a stream would skip the
/// group rules).
pub(crate) fn create_channel_type(event: &Event) -> anyhow::Result<buzz_db::channel::ChannelType> {
    let mut tags = event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == "channel_type");
    let Some(tag) = tags.next() else {
        return Ok(buzz_db::channel::ChannelType::Stream);
    };
    if tags.next().is_some() {
        anyhow::bail!("a channel create may carry only one channel_type tag");
    }
    let value = tag
        .content()
        .ok_or_else(|| anyhow::anyhow!("channel_type tag must have a value"))?;
    value
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown channel_type: {value}"))
}

/// A kind:9007 `["<name>", "true"|"false"]` setting, such as `unlisted`
/// (whether a new channel starts out of channel listings for non-members) or
/// `admin_adds` (whether only owners and admins may add people). A missing
/// tag means `false`. Any other value is refused, as kind:9002 refuses it;
/// the last tag wins, as in kind:9002.
pub(crate) fn create_flag_from_tags(event: &Event, name: &str) -> anyhow::Result<bool> {
    let mut value = false;
    for tag in event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == name)
    {
        value = match tag.content() {
            Some("true") => true,
            Some("false") => false,
            Some(v) => anyhow::bail!("invalid {name} value: {v} (must be \"true\" or \"false\")"),
            None => anyhow::bail!("{name} tag must have a value"),
        };
    }
    Ok(value)
}

/// The kind 9005 target, when it exists. Ingest has already checked authority
/// and that the target lives in the `h` channel; the channel check is repeated
/// here because the soft-delete must never cross channels.
async fn plan_group_deletion_target(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<Vec<PlannedDeletionTarget>> {
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing h tag"))?;

    // Extract target event ID from e tag
    let target_id = event
        .tags
        .iter()
        .find_map(|tag| {
            if tag.kind().to_string() == "e" {
                tag.content().and_then(|v| {
                    let bytes = hex::decode(v).ok()?;
                    if bytes.len() == 32 {
                        Some(bytes)
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow::anyhow!("missing e tag for target event"))?;

    // Verify the target event belongs to the same channel as the h-tag.
    // Without this check, an admin of channel A could delete events in channel B
    // by sending h=A, e=<event-in-B>.
    let Some(target) = state
        .db
        .get_event_by_id_including_deleted_for_event_write(
            Scope::Channel(tenant.community(), channel_id),
            &target_id,
        )
        .await
        .map_err(|e| anyhow::anyhow!("get_event_by_id failed: {e}"))?
    else {
        return Ok(Vec::new());
    };
    match target.channel_id {
        Some(target_ch) if target_ch != channel_id => {
            return Err(anyhow::anyhow!(
                "target event belongs to a different channel"
            ));
        }
        None => {
            return Err(anyhow::anyhow!("target event has no channel"));
        }
        _ => {} // Same channel — OK
    }
    Ok(vec![
        PlannedDeletionTarget::load(tenant, state, target_id, target).await?,
    ])
}

/// Post the kind 9005 `message_deleted` system message for a deleted target.
async fn emit_group_deletion_tombstone(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
    planned: &PlannedDeletionTarget,
) -> anyhow::Result<()> {
    let channel_id = planned
        .target
        .channel_id
        .ok_or_else(|| anyhow::anyhow!("target event has no channel"))?;
    let actor_hex = hex::encode(event.pubkey.to_bytes());
    let mut tombstone = serde_json::json!({
        "type": "message_deleted",
        "actor": actor_hex,
        "target_event_id": hex::encode(&planned.id),
    });
    copy_optional_string_field(event, &mut tombstone, "action_id");
    copy_optional_string_field(event, &mut tombstone, "reason_code");
    copy_optional_string_field(event, &mut tombstone, "public_reason");

    emit_system_message(tenant, state, channel_id, tombstone, chrono::Utc::now()).await?;
    Ok(())
}

/// `co_owner` is the agent creator's owner that ingest's create added beyond
/// the event's `p` tags.
async fn handle_create_group(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
    co_owner: Option<Vec<u8>>,
) -> anyhow::Result<()> {
    let name =
        extract_tag_value(event, "name").ok_or_else(|| anyhow::anyhow!("missing name tag"))?;
    let channel_type = create_channel_type(event)?;
    let visibility: buzz_db::channel::ChannelVisibility =
        match extract_tag_value(event, "visibility") {
            Some(visibility_str) => visibility_str
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid visibility: {visibility_str}"))?,
            None => channel_type.default_visibility(),
        };

    let actor_bytes = event.pubkey.to_bytes().to_vec();
    let description = extract_tag_value(event, "about");
    let ttl_seconds = super::resolve_ttl(event, state.config.ephemeral_ttl_override);
    let labels =
        channel_labels_from_tags(event, channel_type == buzz_db::channel::ChannelType::Group)
            .transpose()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .unwrap_or_default();
    let unlisted = create_flag_from_tags(event, "unlisted")?;
    let admin_adds = super::groups::create_admin_adds(
        channel_type,
        event,
        create_flag_from_tags(event, "admin_adds")?,
    )
    .map_err(|e| anyhow::anyhow!(e))?;

    // Ingest already created the channel named by the h tag, in the same
    // commit as this event. Fetch it rather than creating a duplicate.
    //
    // Double-count analysis (C5): the counter increment below does NOT
    // double-count vs. ingest.rs. Ingest increments on was_created=true and
    // this handler only reaches create_channel() on a DB lookup Err — an
    // error recovery path where ingest's channel is inaccessible, so the
    // counter correctly records a new creation.
    // `members_added`: ingest's create also added the event's `p` tags.
    let (channel, members_added) = if let Some(client_uuid) = extract_h_tag_channel(event) {
        match state
            .db
            .get_channel_for_event_write(Scope::Channel(tenant.community(), client_uuid))
            .await
        {
            Ok(ch) => (ch, true),
            Err(_) => {
                // Channel not found — shouldn't happen (ingest_event pre-created it),
                // but fall back to creation to stay resilient. This path
                // cannot store `admin_adds`, and a channel created without it
                // would admit people the creator meant to keep out. The same
                // goes for a membership authority: such a channel must never
                // exist without its authority recorded.
                if admin_adds
                    || super::membership_authority::create_authority(
                        event,
                        state.config.membership_authority_enabled,
                        channel_type,
                    )
                    .map_err(|e| anyhow::anyhow!(e))?
                    .is_some()
                {
                    anyhow::bail!("channel not found");
                }
                let ch = state
                    .db
                    .create_labeled_channel(
                        Scope::Home(tenant.community()),
                        &name,
                        channel_type,
                        visibility,
                        description.as_deref(),
                        &actor_bytes,
                        ttl_seconds,
                        &labels,
                        unlisted,
                    )
                    .await?;
                metrics::counter!(
                    "buzz_channels_created_total",
                    "community" => tenant.host().to_owned(),
                    "type" => channel_type.to_string()
                )
                .increment(1);
                (ch, false)
            }
        }
    } else {
        // Ingest refuses a kind:9007 without an `h` tag before storing it.
        anyhow::bail!("missing or invalid h tag");
    };

    // Creator becomes owner — evict any stale negative membership lookup.
    state.invalidate_membership(tenant, channel.id, &actor_bytes);
    // The authority a channel names reads its kind:39000 without being a
    // member (NIP-MA): drop what its cached metadata grants say.
    if let Some(authority) = channel.membership_authority.as_deref() {
        state.invalidate_metadata_grants(tenant, channel.id, authority);
    }
    // Open channels appear in everyone's accessible set; a private channel only
    // affects its initial members, whose entries the invalidations here drop.
    if visibility == buzz_db::channel::ChannelVisibility::Open {
        state.invalidate_all_accessible_channels(tenant);
    }

    let actor_hex = hex::encode(&actor_bytes);
    emit_system_message(
        tenant,
        state,
        channel.id,
        serde_json::json!({
            "type": "channel_created", "actor": actor_hex
        }),
        chrono::Utc::now(),
    )
    .await?;

    if let Err(e) = emit_group_discovery_events(tenant, state, channel.id).await {
        warn!(channel = %channel.id, error = %e, "NIP-29 group discovery emission failed");
    }

    // A channel with a membership authority starts with no members, the
    // creator included, so there is nobody to tell they were added.
    let sealed = channel.membership_authority.is_some();
    if !sealed {
        if let Err(e) = emit_membership_notification(
            tenant,
            state,
            channel.id,
            &actor_bytes,
            &actor_bytes, // creator is both actor and target
            KIND_MEMBER_ADDED_NOTIFICATION,
        )
        .await
        {
            warn!(channel = %channel.id, error = %e, "membership notification emission failed");
        }
    }

    // Ingest added these in the create's transaction; announce them as a
    // kind:9000 would. A failed announcement for one member must not cost the
    // rest theirs: a resend writes nothing, so nothing would retry them.
    let members = if members_added {
        let mut members = initial_members(event)?;
        members.extend(co_owner);
        members
    } else {
        Vec::new()
    };
    let group = channel_type == buzz_core::channel::ChannelType::Group;
    for member in members {
        state.invalidate_membership(tenant, channel.id, &member);
        if let Err(e) = emit_member_notice(
            tenant,
            state,
            channel.id,
            group,
            serde_json::json!({
                "type": "member_joined",
                "actor": actor_hex,
                "target": hex::encode(&member),
            }),
            chrono::Utc::now(),
        )
        .await
        {
            error!(channel = %channel.id, error = %e, "member_joined system message failed");
        }
        if let Err(e) = emit_membership_notification(
            tenant,
            state,
            channel.id,
            &member,
            &actor_bytes,
            KIND_MEMBER_ADDED_NOTIFICATION,
        )
        .await
        {
            warn!(channel = %channel.id, error = %e, "membership notification emission failed");
        }
    }

    info!(channel_id = %channel.id, name = %name, "NIP-29 CREATE_GROUP processed");
    Ok(())
}

/// Concurrent 44101 notices a channel delete sends to its members.
const DELETE_NOTICE_CONCURRENCY: usize = 8;

async fn handle_delete_group(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing h tag"))?;
    let actor_bytes = event.pubkey.to_bytes().to_vec();

    // Soft-delete the channel, capturing its members under the same lock so a
    // concurrent join is either included or refused (and cancelling any pending
    // NIP-SL scheduled sends for this channel).
    let deleted = state
        .db
        .soft_delete_channel_capturing_members(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|e| anyhow::anyhow!("soft_delete_channel failed: {e}"))?;

    if deleted.is_none() {
        warn!(channel = %channel_id, "channel already deleted or not found");
    }

    // Clean up NIP-29 discovery events for the deleted group.
    if let Err(e) = state
        .db
        .soft_delete_discovery_events(
            Scope::Channel(tenant.community(), channel_id),
            state.relay_keypair.public_key().as_bytes(),
        )
        .await
    {
        warn!(channel = %channel_id, error = %e, "failed to clean up NIP-29 discovery events");
    }

    // Deleted channel: clear both membership and accessible-channels caches.
    // Stale is_member=true entries would bypass the DB's deleted_at guard.
    state.invalidate_channel_deleted(tenant);
    if deleted.is_some() {
        state.notify_scheduled_send_wake();
    }

    // Notify every member only after the delete and discovery cleanup, so a
    // client that re-reads on the notice no longer sees the channel. The
    // notices run off the request path, bounded like `handle_req`'s filter
    // reads, so a large channel neither holds the OK nor depends on the
    // system message below.
    if let Some(deleted) = deleted {
        let (tenant, state, actor_bytes) = (tenant.clone(), state.clone(), actor_bytes.clone());
        tokio::spawn(async move {
            use futures_util::stream::{self, StreamExt};
            stream::iter(&deleted.members)
                .for_each_concurrent(DELETE_NOTICE_CONCURRENCY, |member| async {
                    if let Err(e) = emit_typed_membership_notification(
                        &tenant,
                        &state,
                        channel_id,
                        &deleted.channel_type,
                        member,
                        &actor_bytes,
                        KIND_MEMBER_REMOVED_NOTIFICATION,
                        &[],
                    )
                    .await
                    {
                        warn!(channel = %channel_id, error = %e, "membership notification emission failed");
                    }
                })
                .await;
        });
    }

    let actor_hex = hex::encode(&actor_bytes);
    emit_system_message(
        tenant,
        state,
        channel_id,
        serde_json::json!({
            "type": "channel_deleted", "actor": actor_hex
        }),
        chrono::Utc::now(),
    )
    .await?;

    info!(channel = %channel_id, "NIP-29 DELETE_GROUP processed");
    Ok(())
}

/// What [`join_channel_as_self`] did for the member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelfJoinOutcome {
    /// The member was added and every join side effect was emitted.
    Joined,
    /// The member was already active in the channel; nothing changed.
    AlreadyMember,
}

/// Join `pubkey` to an open, unarchived channel as a self-join: no inviter,
/// the channel's `join_role`, and the kind:40099 (not in a group),
/// 39000/39002 and 44100 side effects of a kind:9021. Shared by the kind:9021 handler and the
/// default-channel auto-join on new community memberships.
pub(crate) async fn join_channel_as_self(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    pubkey: &[u8],
) -> anyhow::Result<SelfJoinOutcome> {
    // Only open channels allow self-join via kind:9021.
    let channel = state
        .db
        .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|_| anyhow::anyhow!("channel not found"))?;
    if channel.visibility != "open" {
        return Err(anyhow::anyhow!(
            "channel is private — request an invitation"
        ));
    }
    if channel.archived_at.is_some() {
        return Err(anyhow::anyhow!("channel is archived"));
    }

    // Skip if already an active member — prevents duplicate join notifications.
    // Fail closed on DB errors rather than falling through to add_member.
    // This runs before the `admin_adds` refusal, so an active member's join
    // changes nothing and succeeds whatever the setting.
    if state
        .is_member_cached(tenant.community(), channel_id, pubkey)
        .await?
    {
        return Ok(SelfJoinOutcome::AlreadyMember);
    }
    // A writer is not a reader, so the check above is false for it, but it
    // already holds an active row: joining would only repeat the join notice,
    // group state and membership notification, and `put_member` keeps its role.
    if state
        .db
        .get_member_role(Scope::Channel(tenant.community(), channel_id), pubkey)
        .await?
        .as_deref()
        == Some(buzz_db::channel::MemberRole::Writer.as_str())
    {
        return Ok(SelfJoinOutcome::AlreadyMember);
    }
    if channel.admin_adds {
        return Err(anyhow::anyhow!(
            "only owners and admins can add people to this channel"
        ));
    }

    // A self-join gets the channel's `join_role`, read by `put_member` under
    // the membership lock: member in a normal channel, guest in an announce
    // channel, where a member must then make them a member. `put_member`
    // also decides visibility and archive state again under its locks, so a
    // channel made private or archived since the checks above is refused
    // here, with no side effects.
    state
        .db
        .put_member(
            Scope::Channel(tenant.community(), channel_id),
            pubkey,
            None,
            None,
        )
        .await?;
    let group = super::groups::is_group(&channel.channel_type);
    announce_self_join(tenant, state, channel_id, pubkey, group).await?;
    Ok(SelfJoinOutcome::Joined)
}

/// The side effects of a committed self-join: the membership cache, the
/// `member_joined` kind:40099 (none in a group, `group`), kind:39000/39002
/// and kind:44100. Only the system message is fatal, as for kind:9021.
async fn announce_self_join(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    pubkey: &[u8],
    group: bool,
) -> anyhow::Result<()> {
    state.invalidate_membership(tenant, channel_id, pubkey);

    let actor_hex = hex::encode(pubkey);
    emit_member_notice(
        tenant,
        state,
        channel_id,
        group,
        serde_json::json!({
            "type": "member_joined",
            "actor": actor_hex,
            "target": actor_hex,
        }),
        chrono::Utc::now(),
    )
    .await?;

    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        warn!(channel = %channel_id, error = %e, "NIP-29 group discovery emission failed");
    }

    if let Err(e) = emit_membership_notification(
        tenant,
        state,
        channel_id,
        pubkey,
        pubkey,
        buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION,
    )
    .await
    {
        warn!("membership notification for join failed: {e}");
    }

    Ok(())
}

/// Process the durable default-channel work of this roster admission.
/// Failed reads or writes retain the token for a later claim or admission.
/// Leaves made during this admission are preserved.
pub(crate) async fn auto_join_default_channels(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    pubkey_hex: &str,
    gate: Option<&Arc<crate::nip_fi_gate::SessionAdmissionGate>>,
) {
    if let Err(e) = finish_default_channel_joins(tenant, state, pubkey_hex, gate).await {
        warn!(member = %pubkey_hex, error = %e, "default-channel joins remain pending");
        metrics::counter!("buzz_auto_join_failures_total").increment(1);
    }
}

async fn finish_default_channel_joins(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    pubkey_hex: &str,
    gate: Option<&Arc<crate::nip_fi_gate::SessionAdmissionGate>>,
) -> anyhow::Result<()> {
    // A socket's AUTH retry runs on every admission, so it reads the replica
    // and keeps the writer pool free. A roster write (no gate) reads the
    // writer, where it has just committed the token.
    let pending = match gate {
        Some(_) => {
            state
                .db
                .pending_default_channel_join_routed(Scope::Home(tenant.community()), pubkey_hex)
                .await?
        }
        None => {
            state
                .db
                .pending_default_channel_join(Scope::Home(tenant.community()), pubkey_hex)
                .await?
        }
    };
    let Some(admission) = pending else {
        return Ok(());
    };
    let pubkey = hex::decode(pubkey_hex)?;
    // Use the persisted original actor even when a retry comes from the member.
    let actor = admission
        .added_by
        .as_deref()
        .filter(|actor| *actor != "invite")
        .map(hex::decode)
        .transpose()?;
    if let Some(actor) = actor.as_deref().filter(|actor| *actor != pubkey.as_slice()) {
        if let Some((policy, owner)) = state
            .db
            .get_agent_channel_policy(Scope::Home(tenant.community()), &pubkey)
            .await?
        {
            if let Err(denied) =
                channel_authz::decide_channel_add_policy(&policy, owner.as_deref(), actor)
            {
                info!(member = %pubkey_hex, error = %denied, "default-channel add refused by member policy");
                state
                    .db
                    .finish_default_channel_join(
                        Scope::Home(tenant.community()),
                        pubkey_hex,
                        admission.token,
                    )
                    .await?;
                return Ok(());
            }
        }
    }
    let channels = state
        .db
        .list_auto_join_channels(Scope::Home(tenant.community()))
        .await?;
    let mut failure = None;
    for channel in channels {
        #[cfg(test)]
        if gate.is_some() {
            crate::nip_fi_test_hooks::before_auto_join_channel(tenant.community()).await;
        }
        let _permit = match gate {
            Some(gate) => match gate.acquire_effect().await {
                Ok(permit) => Some(permit),
                Err(_) => return Ok(()), // Pending work belongs to the next admission.
            },
            None => None,
        };
        if let Err(error) =
            finish_default_channel_join(tenant, state, channel.id, &pubkey, &admission).await
        {
            warn!(channel = %channel.id, member = %pubkey_hex, error = %error,
                "default-channel join remains pending; continuing other channels");
            failure = Some(error);
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    state
        .db
        .finish_default_channel_join(Scope::Home(tenant.community()), pubkey_hex, admission.token)
        .await?;
    Ok(())
}

async fn finish_default_channel_join(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel: Uuid,
    pubkey: &[u8],
    admission: &buzz_db::relay_members::PendingDefaultChannelJoin,
) -> anyhow::Result<()> {
    match state
        .db
        .put_pending_default_member(
            Scope::Channel(tenant.community(), channel),
            pubkey,
            admission.token,
        )
        .await
    {
        Ok(Some(_)) => {
            // Membership is durable now. Announcements keep their existing
            // failure handling; retries must not replay them for active members.
            // Default channels are streams, never groups.
            if let Err(error) = announce_self_join(tenant, state, channel, pubkey, false).await {
                warn!(channel = %channel, error = %error, "default-channel announcement failed");
                metrics::counter!("buzz_auto_join_failures_total").increment(1);
            }
            metrics::counter!("buzz_auto_join_channels_total").increment(1);
        }
        Ok(None) => {}
        Err(buzz_db::DbError::ChannelNotFound(_)) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Join a person admitted to a community that keeps no membership roster
/// (`require_relay_membership = false`) to every effective `auto_join`
/// channel they have never been a member of, as kind:9021 self-joins.
///
/// Runs after every human WebSocket admission there, because such a
/// community has no roster insert to run [`auto_join_default_channels`] at.
/// "Never a member" is the channel's own membership history: a kind:9022
/// leave or a kind:9001 removal keeps a removed row, so the person is not
/// joined back, and a channel flagged later is joined on their next
/// admission.
///
/// Each channel's write and announcement hold an effect permit from the
/// admitting socket's `gate`, as every other session effect does, so nothing
/// is written once the session has expired or the socket is cancelled; the
/// task stops at the first refusal. A channel it stops before, or whose
/// membership write fails, has no row, so the next admission tries it again.
/// Failures are logged and counted (`buzz_auto_join_failures_total`).
pub(crate) async fn auto_join_never_joined_channels(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    pubkey: &[u8],
    gate: &Arc<crate::nip_fi_gate::SessionAdmissionGate>,
) {
    join_never_joined_channels(tenant, state, pubkey, gate).await;
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_auto_join(tenant.community()).await;
}

async fn join_never_joined_channels(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    pubkey: &[u8],
    gate: &Arc<crate::nip_fi_gate::SessionAdmissionGate>,
) {
    let member = hex::encode(pubkey);
    let channels = match async {
        state
            .db
            .list_never_joined_auto_join_channels(crate::state::user_scope(
                tenant.community(),
                pubkey,
            )?)
            .await
    }
    .await
    {
        Ok(channels) => channels,
        Err(e) => {
            warn!(%member, error = %e, "auto-join skipped: listing default channels failed");
            metrics::counter!("buzz_auto_join_failures_total").increment(1);
            return;
        }
    };
    for channel_id in channels {
        #[cfg(test)]
        crate::nip_fi_test_hooks::before_auto_join_channel(tenant.community()).await;
        let Ok(_permit) = gate.acquire_effect().await else {
            info!(channel = %channel_id, %member, "auto-join stopped: the session ended");
            return;
        };
        let joined = match state
            .db
            .put_first_member(Scope::Channel(tenant.community(), channel_id), pubkey)
            .await
        {
            Ok(None) => continue,
            // Auto-join channels are streams, never groups.
            Ok(Some(_)) => announce_self_join(tenant, state, channel_id, pubkey, false).await,
            Err(e) => Err(e.into()),
        };
        match joined {
            Ok(()) => {
                metrics::counter!("buzz_auto_join_channels_total").increment(1);
                info!(channel = %channel_id, %member, "auto-joined default channel on admission");
            }
            Err(e) => {
                metrics::counter!("buzz_auto_join_failures_total").increment(1);
                warn!(channel = %channel_id, %member, error = %e, "auto-join of default channel on admission failed");
            }
        }
    }
}

async fn handle_join_request(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing h tag"))?;
    match join_channel_as_self(tenant, state, channel_id, &event.pubkey.to_bytes()).await? {
        SelfJoinOutcome::AlreadyMember => {
            info!(channel = %channel_id, "kind:9021 join — already a member, skipping");
        }
        SelfJoinOutcome::Joined => {
            info!(channel = %channel_id, "kind:9021 join processed");
        }
    }
    Ok(())
}

async fn handle_leave_request(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    // Kind 9022: functionally identical to self-remove via kind 9001
    let channel_id =
        extract_h_tag_channel(event).ok_or_else(|| anyhow::anyhow!("missing h tag"))?;
    let actor_bytes = event.pubkey.to_bytes().to_vec();

    // Guard: prevent last-owner orphaning on leave.
    let members = state
        .db
        .get_members_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await?;
    if channel_authz::is_sole_owner(&members, &actor_bytes) {
        return Err(ChannelAuthzError::LastOwnerRemovalTransferFirst.into());
    }

    state
        .db
        .remove_member(
            Scope::Channel(tenant.community(), channel_id),
            &actor_bytes,
            &actor_bytes,
        )
        .await?;
    state.invalidate_membership(tenant, channel_id, &actor_bytes);
    evict_live_channel_subscriptions(tenant, state, channel_id, &actor_bytes).await;
    disable_departed_member_workflows(tenant, state, channel_id, &actor_bytes).await;

    let actor_hex = hex::encode(&actor_bytes);
    let group = channel_is_group(tenant, state, channel_id).await?;
    emit_member_notice(
        tenant,
        state,
        channel_id,
        group,
        serde_json::json!({
            "type": "member_left",
            "actor": actor_hex,
        }),
        chrono::Utc::now(),
    )
    .await?;

    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        warn!(channel = %channel_id, error = %e, "NIP-29 group discovery emission failed");
    }

    if let Err(e) = emit_membership_notification(
        tenant,
        state,
        channel_id,
        &actor_bytes,
        &actor_bytes, // self-leave: actor == target
        KIND_MEMBER_REMOVED_NOTIFICATION,
    )
    .await
    {
        warn!(channel = %channel_id, error = %e, "membership notification emission failed");
    }

    Ok(())
}

// handle_reaction() removed — kind:7 reaction dedup and DB writes are now
// handled inline in ingest_event() before storage (see ingest.rs step 20a).

/// Whether the standard deletion handler will process a workflow coordinate.
pub(crate) fn is_workflow_deletion(event: &Event) -> bool {
    // Match authorization and dispatch: e-tags take precedence, otherwise only
    // the first a-tag is authorized and processed.
    event.kind == Kind::EventDeletion
        && !has_e_tag(event)
        && event
            .tags
            .iter()
            .find(|tag| tag.kind().to_string() == "a")
            .and_then(|tag| tag.content())
            .is_some_and(|value| {
                value
                    .split(':')
                    .next()
                    .and_then(|kind| kind.parse::<u32>().ok())
                    == Some(buzz_core::kind::KIND_WORKFLOW_DEF)
            })
}

/// Persist an already-authorized workflow deletion and its domain changes atomically.
pub(crate) async fn persist_workflow_deletion(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<(buzz_core::StoredEvent, bool)> {
    let coordinate = event
        .tags
        .iter()
        .find(|tag| tag.kind().to_string() == "a")
        .and_then(|tag| tag.content())
        .ok_or_else(|| anyhow::anyhow!("missing workflow coordinate"))?;
    let mut parts = coordinate.splitn(3, ':');
    let _kind = parts.next();
    let owner = hex::decode(parts.next().unwrap_or_default())
        .map_err(|_| anyhow::anyhow!("invalid workflow coordinate"))?;
    let d_tag = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("invalid workflow coordinate"))?;
    let (stored, dispatch, channel_id) = state
        .db
        .insert_workflow_deletion(Scope::Community(tenant.community()), event, &owner, d_tag)
        .await
        .map_err(|e| {
            // The write carries the whole event: log only a fixed kind.
            anyhow::anyhow!("workflow deletion write failed: {}", e.kind())
        })?;
    if let Some(channel_id) = channel_id {
        state
            .workflow_engine
            .invalidate_channel_workflows(tenant.community(), channel_id);
    }
    Ok((stored, dispatch))
}

/// Handle NIP-09 deletion via `a` tag (addressable/parameterized-replaceable events).
/// Parses "kind:pubkey:d-tag" and deletes the corresponding DB record.
async fn handle_a_tag_deletion(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let a_value = event
        .tags
        .iter()
        .find(|t| t.kind().to_string() == "a")
        .and_then(|t| t.content().map(|s| s.to_string()))
        .ok_or_else(|| anyhow::anyhow!("missing a tag for addressable deletion"))?;

    let parts: Vec<&str> = a_value.splitn(3, ':').collect();
    if parts.len() < 3 {
        return Err(anyhow::anyhow!("invalid a-tag format: {a_value}"));
    }
    let kind_num: u32 = parts[0]
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid kind in a-tag"))?;
    let pubkey_hex = parts[1];
    let d_tag = parts[2];

    match kind_num {
        // kind:30350 revocation is exclusively a higher-generation inactive replacement.
        super::push_lease::KIND_PUSH_LEASE => {
            tracing::debug!(d_tag, "NIP-09 deletion ignored for push lease");
        }
        // NIP-SL: kind:5 never deletes or modifies schedule instructions or statuses.
        buzz_core::kind::KIND_SCHEDULE_INSTRUCTION | buzz_core::kind::KIND_SCHEDULE_STATUS => {
            tracing::debug!(d_tag, kind = kind_num, "NIP-09 deletion ignored for NIP-SL");
        }
        buzz_core::kind::KIND_WORKFLOW_DEF => {
            // Workflow deletion belongs to the atomic persistence path in ingest.
            return Err(anyhow::anyhow!(
                "workflow deletion requires atomic persistence"
            ));
        }
        // Other NIP-33 events have no executable workflow projection.
        k if is_parameterized_replaceable(k) => {
            let pubkey_bytes = match hex::decode(pubkey_hex) {
                Ok(b) => b,
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "invalid pubkey hex in a-tag {pubkey_hex}: {e}"
                    ));
                }
            };
            // Safe cast: NIP-33 kinds are 30000–39999, well within i32.
            let kind_i32 = k as i32;
            // NIP-09 scopes an a-tag deletion to versions at or before the
            // deletion's own created_at, so a stale/replayed tombstone can never
            // erase a newer replacement head.
            let deleted = state
                .db
                .soft_delete_by_coordinate(
                    Scope::Community(tenant.community()),
                    kind_i32,
                    &pubkey_bytes,
                    d_tag,
                    event.created_at.as_secs() as i64,
                )
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "failed to soft-delete by coordinate {kind_i32}:{pubkey_hex}:{d_tag}: {e}"
                    )
                })?;
            if deleted {
                tracing::info!(
                    kind = k,
                    d_tag = d_tag,
                    "NIP-09 a-tag deletion: soft-deleted addressable event by coordinate"
                );
            } else {
                tracing::debug!(
                    kind = k,
                    d_tag = d_tag,
                    "NIP-09 a-tag deletion: no live row matched coordinate"
                );
            }
        }
        _ => {
            tracing::debug!(
                kind = kind_num,
                d_tag = d_tag,
                "NIP-09 a-tag deletion for non-NIP-33 kind — no side effect"
            );
        }
    }

    Ok(())
}

/// Kind 5 with no `e` tag: the NIP-09 `a`-coordinate path. A kind 5 that names
/// `e` targets is persisted atomically by [`persist_deletion`] instead.
async fn handle_standard_deletion_event(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    if has_e_tag(event) {
        // Keyed on the presence of *any* e tag (not just valid e-ids): a
        // malformed e + a must not route to the a path and silently
        // soft-delete the coordinate.
        anyhow::bail!("kind:5 with e tags requires persist_deletion");
    }
    handle_a_tag_deletion(tenant, event, state).await
}

/// A target a deletion soft-deletes inside its own insert transaction.
struct PlannedDeletionTarget {
    id: Vec<u8>,
    target: StoredEvent,
    parent_id: Option<Vec<u8>>,
    root_id: Option<Vec<u8>>,
}

impl PlannedDeletionTarget {
    async fn load(
        tenant: &TenantContext,
        state: &Arc<AppState>,
        id: Vec<u8>,
        target: StoredEvent,
    ) -> anyhow::Result<Self> {
        let meta = state
            .db
            .get_thread_metadata_by_event(
                Scope::channel_or_home(tenant.community(), target.channel_id),
                &id,
            )
            .await?;
        Ok(Self {
            parent_id: meta.as_ref().and_then(|m| m.parent_event_id.clone()),
            root_id: meta.and_then(|m| m.root_event_id),
            id,
            target,
        })
    }
}

/// Whether `event` is a deletion whose targets are soft-deleted in the same
/// transaction that stores it ([`persist_deletion`]): every kind 9005, and a
/// kind 5 that names `e` targets. A kind 5 naming only an `a` coordinate stays
/// a side effect.
pub(crate) fn is_atomic_deletion(kind: u32, event: &Event) -> bool {
    kind == 9005 || (kind == 5 && has_e_tag(event))
}

/// Store a kind 5 / 9005 deletion and soft-delete its targets in one commit.
///
/// A failure stores nothing, so the client is told and can resend. A resend of
/// a stored deletion soft-deletes any target still live and then reports
/// itself as inserted, like a workflow deletion that repairs its target. That
/// repair reaches only a deletion still inside the ingest timestamp window:
/// rows torn by the earlier, non-atomic write stay torn until an operator
/// removes their targets. The channel window still returns the deletion of a
/// live row, but not the deletion of a live reaction or edit.
///
/// Projections of a deleted target (live thread counts, the reaction table and
/// the 9005 system message) run after the commit and stay best-effort.
pub(crate) async fn persist_deletion(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
    channel_id: Option<Uuid>,
    thread_meta: Option<buzz_db::event::ThreadMetadataParams<'_>>,
) -> anyhow::Result<(StoredEvent, bool)> {
    let is_group_deletion = event_kind_u32(event) == 9005;
    let planned = if is_group_deletion {
        plan_group_deletion_target(tenant, event, state).await?
    } else {
        plan_standard_deletion_targets(tenant, event, state).await?
    };
    let targets: Vec<buzz_db::DeletionTarget<'_>> = planned
        .iter()
        .map(|p| {
            Ok(buzz_db::DeletionTarget {
                event_id: &p.id,
                created_at: chrono::DateTime::from_timestamp(
                    p.target.event.created_at.as_secs() as i64,
                    0,
                )
                .ok_or_else(|| anyhow::anyhow!("invalid deletion target timestamp"))?,
                parent_event_id: p.parent_id.as_deref(),
                root_event_id: p.root_id.as_deref(),
            })
        })
        .collect::<anyhow::Result<_>>()?;
    let (stored, inserted, deleted, pin_lists) = state
        .db
        .insert_deletion_event(
            Scope::channel_or_home(tenant.community(), channel_id),
            event,
            thread_meta,
            &targets,
            &state.relay_keypair,
        )
        .await?;
    for list in &pin_lists {
        super::pins::dispatch_list(tenant, state, list).await;
    }

    let mut repaired = false;
    for (planned, deleted) in planned.iter().zip(deleted) {
        if !deleted {
            continue;
        }
        repaired = true;
        // Thread counters were decremented in the same transaction — push a
        // fresh relay-signed 39005 so live badge counts also count *down*.
        if let (Some(root_id), Some(channel_id)) = (&planned.root_id, planned.target.channel_id) {
            emit_live_thread_summary(tenant, state, channel_id, root_id.clone());
        }
        if is_group_deletion {
            if let Err(e) = emit_group_deletion_tombstone(tenant, event, state, planned).await {
                error!(target_event = %hex::encode(&planned.id), "NIP-29 DELETE_EVENT tombstone failed: {e}");
            }
            info!(target_event = %hex::encode(&planned.id), "NIP-29 DELETE_EVENT processed");
        } else if u32::from(planned.target.event.kind.as_u16()) == KIND_REACTION {
            remove_deleted_reaction(tenant, state, &planned.id, &planned.target).await;
        }
    }
    Ok((stored, inserted || repaired))
}

/// The kind 5 `e` targets that exist. Ingest has already checked authority over
/// every one of them.
async fn plan_standard_deletion_targets(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
) -> anyhow::Result<Vec<PlannedDeletionTarget>> {
    let mut planned = Vec::new();
    for target_id in extract_target_event_ids(event) {
        let Some(target) = state
            .db
            .get_event_by_id_including_deleted_for_event_write(
                Scope::Community(tenant.community()),
                &target_id,
            )
            .await?
        else {
            continue;
        };
        let target_kind = u32::from(target.event.kind.as_u16());
        if target_kind == super::push_lease::KIND_PUSH_LEASE || undeletable_by_request(target_kind)
        {
            tracing::debug!(
                target_id = %hex::encode(&target_id),
                kind = target_kind,
                "NIP-09 deletion ignored for protected kind"
            );
            continue;
        }
        planned.push(PlannedDeletionTarget::load(tenant, state, target_id, target).await?);
    }
    Ok(planned)
}

/// The scope of a reaction row: the event's channel, or the home when it has none.
fn reaction_scope(tenant: &TenantContext, channel_id: Option<Uuid>) -> buzz_db::Scope {
    channel_id.map_or_else(
        || buzz_db::Scope::Home(tenant.community()),
        |channel| buzz_db::Scope::Channel(tenant.community(), channel),
    )
}

/// Drop a deleted reaction from the reaction table.
async fn remove_deleted_reaction(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_id: &[u8],
    target_event: &StoredEvent,
) {
    // Try by reaction_event_id first; fall back to tuple-based removal
    // if the backfill was missed (set_reaction_event_id is best-effort).
    let removed = state
        .db
        .remove_reaction_by_source_event_id(
            reaction_scope(tenant, target_event.channel_id),
            target_id,
        )
        .await
        .unwrap_or(false);
    if removed {
        return;
    }
    // Derive (target, actor, emoji) from the reaction event itself.
    // Use effective_message_author to handle legacy relay-signed
    // reactions where event.pubkey is the relay key, not the user.
    let actor = super::ingest::effective_message_author(
        &target_event.event,
        &state.relay_keypair.public_key(),
    );
    let emoji = if target_event.event.content.is_empty() {
        "+"
    } else {
        &target_event.event.content
    };
    let Some(react_target_hex) = target_event.event.tags.iter().rev().find_map(|t| {
        if t.kind().to_string() == "e" {
            t.content().and_then(|v| {
                if v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()) {
                    Some(v.to_string())
                } else {
                    None
                }
            })
        } else {
            None
        }
    }) else {
        return;
    };
    let Ok(react_target_id) = hex::decode(&react_target_hex) else {
        return;
    };
    if let Ok(Some(react_target_event)) = state
        .db
        .get_event_by_id_for_event_write(Scope::Community(tenant.community()), &react_target_id)
        .await
    {
        let react_target_ts = chrono::DateTime::from_timestamp(
            react_target_event.event.created_at.as_secs() as i64,
            0,
        )
        .unwrap_or_else(chrono::Utc::now);
        if let Err(e) = state
            .db
            .remove_reaction(
                reaction_scope(tenant, react_target_event.channel_id),
                &react_target_id,
                react_target_ts,
                &actor,
                emoji,
            )
            .await
        {
            tracing::warn!(
                error = %e,
                "failed to remove reaction from DB during NIP-09 deletion"
            );
        }
    }
}

/// Most members a kind:9007 may add besides its creator.
pub(crate) const MAX_INITIAL_MEMBERS: usize = 32;

/// The members a kind:9007 adds besides its creator: its `p` tags, deduplicated.
/// They need the client-chosen channel UUID (`h`), so a retry of the same
/// create names the same channel.
pub(crate) fn initial_members(event: &Event) -> anyhow::Result<Vec<Vec<u8>>> {
    let creator = event.pubkey.to_bytes();
    let mut members: Vec<Vec<u8>> = Vec::new();
    for tag in event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == "p")
    {
        let member = tag
            .content()
            .and_then(|value| hex::decode(value).ok())
            .filter(|bytes| bytes.len() == 32)
            .ok_or_else(|| anyhow::anyhow!("p tag must be a 32-byte hex pubkey"))?;
        if member != creator && !members.contains(&member) {
            members.push(member);
        }
    }
    if members.len() > MAX_INITIAL_MEMBERS {
        anyhow::bail!("a channel may start with at most {MAX_INITIAL_MEMBERS} members");
    }
    if !members.is_empty() && extract_h_tag_channel(event).is_none() {
        anyhow::bail!("initial members need an h tag");
    }
    Ok(members)
}

/// Extract channel UUID from `h` tag (NIP-29 group ID).
fn extract_h_tag_channel(event: &Event) -> Option<Uuid> {
    for tag in event.tags.iter() {
        if tag.kind().to_string() == "h" {
            if let Some(val) = tag.content() {
                if let Ok(id) = val.parse::<Uuid>() {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// Extract target pubkey from first `p` tag.
/// A member leaving a channel by themselves: kind:9022, or kind:9001 naming
/// its own author. An archived channel still allows this, so nobody is held
/// in a channel they cannot write in. The last-owner rule still applies.
pub(crate) fn is_self_departure(event: &Event) -> bool {
    match event.kind.as_u16() {
        9022 => true,
        9001 => extract_p_tag(event).is_some_and(|p| p == event.pubkey.to_bytes()),
        _ => false,
    }
}

fn extract_p_tag(event: &Event) -> Option<Vec<u8>> {
    for tag in event.tags.iter() {
        if tag.kind().to_string() == "p" {
            if let Some(val) = tag.content() {
                if let Ok(bytes) = hex::decode(val) {
                    if bytes.len() == 32 {
                        return Some(bytes);
                    }
                }
            }
        }
    }
    None
}

/// Extract the effective message author from a stored event.
///
/// REST-created messages are signed by the relay keypair and attribute the real
/// sender via a `p` tag. For user-signed events (WebSocket), `event.pubkey` is
/// the author. Returns the correct author bytes in both cases.
fn effective_message_author(event: &Event, relay_pubkey: &nostr::PublicKey) -> Vec<u8> {
    if event.pubkey == *relay_pubkey {
        if let Some(actor_hex) = extract_tag_value(event, "actor") {
            if let Ok(bytes) = hex::decode(actor_hex) {
                if bytes.len() == 32 {
                    return bytes;
                }
            }
        }
        for tag in event.tags.iter() {
            if tag.kind().to_string() == "p" {
                if let Some(hex) = tag.content() {
                    if let Ok(bytes) = hex::decode(hex) {
                        if bytes.len() == 32 {
                            return bytes;
                        }
                    }
                }
            }
        }
    }
    event.pubkey.to_bytes().to_vec()
}

/// True if the event carries any `e` tag at all, regardless of whether its
/// value decodes to a valid 32-byte id. NIP-09 treats `e`/`a` as target
/// classes: a malformed `e` makes the deletion ambiguous, not addressable-only.
/// Routing keys on this rather than on decoded-target count so a malformed `e`
/// alongside an `a` never silently soft-deletes a coordinate.
fn has_e_tag(event: &Event) -> bool {
    event.tags.iter().any(|t| t.kind().to_string() == "e")
}

pub(crate) fn extract_target_event_ids(event: &Event) -> Vec<Vec<u8>> {
    event
        .tags
        .iter()
        .filter_map(|tag| {
            if tag.kind().to_string() != "e" {
                return None;
            }

            tag.content().and_then(|value| {
                if value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()) {
                    hex::decode(value).ok().filter(|bytes| bytes.len() == 32)
                } else {
                    None
                }
            })
        })
        .collect()
}

/// Extract value of a named tag.
fn extract_tag_value(event: &Event, tag_name: &str) -> Option<String> {
    for tag in event.tags.iter() {
        if tag.kind().to_string() == tag_name {
            return tag.content().map(|s| s.to_string());
        }
    }
    None
}

fn copy_optional_string_field(event: &Event, object: &mut serde_json::Value, tag_name: &str) {
    let Some(value) = extract_tag_value(event, tag_name) else {
        return;
    };
    copy_optional_string_value(object, tag_name, value);
}

fn copy_optional_string_value(object: &mut serde_json::Value, field_name: &str, value: String) {
    if let Some(map) = object.as_object_mut() {
        map.insert(field_name.to_string(), serde_json::Value::String(value));
    }
}

fn has_moderation_delete_metadata(event: &Event) -> bool {
    ["action_id", "reason_code", "public_reason"]
        .iter()
        .any(|tag_name| extract_tag_value(event, tag_name).is_some())
}

fn author_delete_can_use_self_delete_path(author: &[u8], actor: &[u8], event: &Event) -> bool {
    author == actor && !has_moderation_delete_metadata(event)
}

fn actor_is_channel_owner_or_admin(members: &[MemberRecord], actor: &[u8]) -> bool {
    members
        .iter()
        .any(|m| m.pubkey == actor && (m.role == "owner" || m.role == "admin"))
}

#[cfg(test)]
fn delete_tombstone_content(
    actor_hex: String,
    target_event_id: String,
    action_id: Option<String>,
    reason_code: Option<String>,
    public_reason: Option<String>,
) -> serde_json::Value {
    let mut tombstone = serde_json::json!({
        "type": "message_deleted",
        "actor": actor_hex,
        "target_event_id": target_event_id,
    });
    if let Some(action_id) = action_id {
        copy_optional_string_value(&mut tombstone, "action_id", action_id);
    }
    if let Some(reason_code) = reason_code {
        copy_optional_string_value(&mut tombstone, "reason_code", reason_code);
    }
    if let Some(public_reason) = public_reason {
        copy_optional_string_value(&mut tombstone, "public_reason", public_reason);
    }
    tombstone
}

/// Validate a git repo identifier (d-tag value from kind:30617).
///
/// Rules: `[a-zA-Z0-9._-]{1,64}`, no leading dots, no `..`, no `.git` suffix:
/// the Git routes strip one `.git`, so a name ending in it could never be
/// reached as itself.
pub(super) fn validate_repo_id(repo_id: &str) -> bool {
    !repo_id.is_empty()
        && repo_id.len() <= 64
        && !repo_id.starts_with('.')
        && !repo_id.contains("..")
        && !repo_id.ends_with(".git")
        && repo_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

#[derive(Default)]
pub(crate) struct GitRepoAnnouncementHooks {
    #[cfg(test)]
    pub(crate) post_lease_gate: Option<Arc<GitRepoAnnouncementGate>>,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct GitRepoAnnouncementGate {
    pub(crate) reached: tokio::sync::Notify,
    pub(crate) resume: tokio::sync::Notify,
}

/// What a committed kind:30617 reserved: whether it took the name, and the
/// empty kind:30618 that committed with the reservation.
pub struct RepoReservation {
    reserved: bool,
    ref_state: Option<buzz_core::StoredEvent>,
}

impl From<&buzz_db::git_repo::Announced> for RepoReservation {
    fn from(announced: &buzz_db::git_repo::Announced) -> Self {
        Self {
            reserved: announced.reserved,
            ref_state: announced.ref_state.clone(),
        }
    }
}

/// The kind:30618 a reservation of `repo_id` commits: the empty ref state,
/// relay-signed, crediting the announcer, at the `created_at` it is given.
pub(crate) fn initial_ref_state<'a>(
    state: &'a AppState,
    tenant: &'a TenantContext,
    owner: &'a nostr::PublicKey,
    repo_id: &'a str,
) -> impl Fn(u64) -> Result<Event, String> + 'a {
    move |at| {
        use crate::api::git::manifest_event::{build_ref_state_event, RefStateInputs};
        #[cfg(not(test))]
        let _ = tenant;
        #[cfg(test)]
        if crate::api::git::manifest_event::notice_hooks::failing(tenant.community()) {
            return Err("injected kind:30618 insert failure".into());
        }
        build_ref_state_event(
            &RefStateInputs {
                repo_id,
                head: DEFAULT_HEAD,
                refs: &Default::default(),
                actor_pubkey_hex: &owner.to_hex(),
                published_at: Some(at),
            },
            &state.relay_keypair,
        )
        .map_err(|e| format!("build kind:30618: {e}"))
    }
}

pub(crate) async fn seed_repo_announcement(
    tenant: &TenantContext,
    event: &Event,
    state: &Arc<AppState>,
    reservation: RepoReservation,
    hooks: &GitRepoAnnouncementHooks,
) -> anyhow::Result<()> {
    let reserved_by_this_attempt = reservation.reserved;
    #[cfg(not(test))]
    let _ = hooks;
    let repo_id = buzz_db::event::extract_d_tag(event).unwrap_or_default();
    let owner_hex = hex::encode(event.pubkey.to_bytes());
    let community = tenant.community();

    // The event row and name registry are ordinary database state: if deletion
    // quiescing wins before they commit, the DB write fence rejects them; if
    // they committed first, the destructive DB stage purges them. The manifest
    // and pointer below are external S3 effects, so acquire the durable
    // serving-write lease immediately before that sequence. Once acquired,
    // deletion must drain this lease before it can freeze the final object list.
    let serving_write = buzz_deletion::acquire_serving_write(
        &state.db,
        tenant.community(),
        "git_repo_announcement",
    )
    .await
    .map_err(|e| anyhow::anyhow!("repo announcement rejected by community deletion fence: {e}"))?;

    #[cfg(test)]
    if let Some(gate) = &hooks.post_lease_gate {
        gate.reached.notify_one();
        gate.resume.notified().await;
    }

    if let Err(error) = serving_write.verify().await {
        return Err(anyhow::anyhow!(
            "repo announcement lost community serving lease: {error}"
        ));
    }

    // Establish/confirm the manifest pointer, keeping the invariant
    // "repo announced ⟺ pointer exists" so the read path can rely on
    // pointer-absent meaning never-announced (keeping `info_refs`'s fail-closed
    // `Ok(None) → 404` unambiguous). Two distinct cases:
    //
    // - Fresh `Reserved` claim → `seed_manifest_pointer` (strict). This creates
    //   the empty pointer, and correctly *fails* if a non-empty pointer already
    //   exists for a name we just reserved — that would be a suspicious stale
    //   pointer from a prior repo lifecycle, not a legitimate re-announce.
    // - Same-owner `AlreadyOwned` (re-announce) → `ensure_manifest_pointer`
    //   (tolerant). A non-empty pointer is the *normal* post-push state, so
    //   re-announce must accept it untouched; only an absent pointer is
    //   repaired by seeding. Using the strict seed here would wrongly reject
    //   every re-announce after the first push.
    let pointer_operation = async {
        if reserved_by_this_attempt {
            seed_manifest_pointer(state, tenant, &owner_hex, &repo_id).await
        } else {
            ensure_manifest_pointer(state, tenant, &owner_hex, &repo_id).await
        }
    };
    let pointer_result = match serving_write.protect(pointer_operation).await {
        Ok(result) => result,
        Err(error) => Err(error),
    };
    if let Err(pointer_err) = pointer_result {
        // A reserved name without a clone-able pointer is exactly the broken
        // state this step exists to prevent — but ONLY roll back the
        // reservation if this attempt is the one that freshly created it. A
        // genuine failure from a fresh `Reserved` attempt means the pointer
        // truly could not be established, so releasing our own just-inserted
        // row is safe and correct (all-or-nothing). For an `AlreadyOwned`
        // attempt we release nothing: the row belongs to another attempt that
        // may have seeded (or pushed) successfully.
        if reserved_by_this_attempt {
            if let Err(release_err) = state
                .db
                .release_repo_name(Scope::Home(community), &repo_id, &owner_hex)
                .await
            {
                warn!(
                    repo_id = %repo_id,
                    error = %release_err,
                    "failed to release repo name reservation after seed failure"
                );
            }
        }
        return Err(anyhow::anyhow!(
            "failed to ensure manifest pointer: {pointer_err}"
        ));
    }

    info!(
        repo_id = %repo_id,
        owner = %owner_hex,
        reserved = reserved_by_this_attempt,
        "kind:30617 repo announced (name reserved, manifest pointer ensured)"
    );

    // The reservation committed the empty kind:30618 with the name, so a
    // first push that lands before this point always sorts after it. Announce
    // it live once the pointer exists to clone.
    #[cfg(test)]
    crate::api::git::manifest_event::notice_hooks::after_seed(community).await;
    if let Some(ref_state) = &reservation.ref_state {
        crate::handlers::event::deliver_relay_event(state, tenant, ref_state).await;
    }

    serving_write.finish().await.map_err(|e| {
        anyhow::anyhow!("repo announcement lost community serving lease on release: {e}")
    })?;
    Ok(())
}

/// Default symbolic HEAD for a freshly-announced (empty) repo. Matches
/// `init.defaultBranch=main` (git ≥ 2.28) and the seed used by
/// `live_hydrate_empty_repo`. Pinned in one place so the seeded manifest
/// and the initial kind:30618 emission can't drift.
///
/// The first push's `cas_publish` overwrites this with the real symbolic
/// HEAD observed in the receive-pack workspace via standard CAS, so the
/// default is a stand-in, not a permanent commitment.
const DEFAULT_HEAD: &str = crate::api::git::manifest::SEED_HEAD;

/// Seed the manifest-pointer for a newly-announced repo with an empty manifest.
///
/// Idempotent: a `CasOutcome::LostRace` is treated as success **only if** the
/// existing pointer names the same empty manifest digest. Any other pre-existing
/// pointer body (e.g. a non-empty manifest from a previous announce/push pair
/// for the same `(owner, repo)`) surfaces as an error rather than silently
/// succeeding — that would mask a real misconfiguration.
async fn seed_manifest_pointer(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    owner_hex: &str,
    repo_id: &str,
) -> anyhow::Result<()> {
    use crate::api::git::manifest::{pointer_key, Manifest};
    use crate::api::git::store::{CasOutcome, Precond};

    // The empty manifest. All empty manifests across all repos share canonical
    // bytes — by design — so `put_manifest` is idempotent at the store level
    // too.
    let empty = Manifest::seed();
    empty
        .validate()
        .map_err(|e| anyhow::anyhow!("empty manifest failed validation: {e}"))?;
    let bytes = empty
        .canonical_bytes()
        .map_err(|e| anyhow::anyhow!("empty manifest serialize: {e}"))?;
    let manifest_key = state
        .git_store
        .put_manifest(&bytes)
        .await
        .map_err(|e| anyhow::anyhow!("put_manifest: {e}"))?;
    let digest = manifest_key
        .strip_prefix("manifests/")
        .ok_or_else(|| anyhow::anyhow!("put_manifest returned non-standard key: {manifest_key}"))?;

    let pkey = pointer_key(tenant.community(), owner_hex, repo_id);
    let outcome = state
        .git_store
        .put_pointer(&pkey, digest.as_bytes(), Precond::IfNoneMatchStar)
        .await
        .map_err(|e| anyhow::anyhow!("put_pointer: {e}"))?;
    match outcome {
        CasOutcome::Won(_) => Ok(()),
        CasOutcome::LostRace => {
            // Pointer already exists. Idempotency check: only treat as success
            // if it names the same empty manifest digest. Any other value is
            // either a stale pointer from a prior repo lifecycle for the same
            // (owner, repo) or a real misconfiguration — surface, don't swallow.
            let (_etag, body) = state
                .git_store
                .get_pointer(&pkey)
                .await
                .map_err(|e| anyhow::anyhow!("re-read pointer after LostRace: {e}"))?
                .ok_or_else(|| anyhow::anyhow!("pointer vanished after LostRace race"))?;
            let existing = std::str::from_utf8(&body)
                .map_err(|e| anyhow::anyhow!("pointer body not utf-8: {e}"))?
                .trim();
            if existing != digest {
                return Err(anyhow::anyhow!(
                    "repo '{repo_id}' for owner {owner_hex} already has a non-empty pointer \
                     ({existing}); refusing to overwrite via announce"
                ));
            }
            Ok(())
        }
    }
}

/// Ensure a manifest pointer exists for an already-owned repo (same-owner
/// re-announce path). Unlike [`seed_manifest_pointer`], which is strict for
/// *creation* (it refuses when a non-empty pointer already exists, since a
/// freshly-reserved name with a populated pointer is suspicious), this is the
/// tolerant *idempotent* path for a name this owner already holds:
///
/// - **pointer present** (empty *or* non-empty) → success, left untouched. A
///   non-empty pointer is the normal state after the owner has pushed; a
///   re-announce must not fail just because the repo has commits, and must
///   never overwrite real ref state.
/// - **pointer absent** → seed the empty pointer (repair the "row exists but
///   pointer missing" window, e.g. a prior announce whose seed failed after
///   the row was inserted by a sibling attempt). This restores the
///   "announced ⟺ pointer exists" invariant.
///
/// The read-then-conditional-seed is race-safe: the repair uses
/// `seed_manifest_pointer`'s create-only `put_pointer(IfNoneMatchStar)`, so a
/// concurrent seeder that wins is resolved by that function's `LostRace`
/// handling (same empty digest → Ok), and a concurrent *pusher* that populates
/// the pointer between our read and our seed loses the create race and is
/// likewise treated as an already-present pointer, not an overwrite.
async fn ensure_manifest_pointer(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    owner_hex: &str,
    repo_id: &str,
) -> anyhow::Result<()> {
    use crate::api::git::manifest::pointer_key;

    let pkey = pointer_key(tenant.community(), owner_hex, repo_id);
    let existing = state
        .git_store
        .get_pointer(&pkey)
        .await
        .map_err(|e| anyhow::anyhow!("get_pointer: {e}"))?;
    match existing {
        // Any existing pointer (empty or non-empty) is valid for a same-owner
        // re-announce — leave it exactly as-is.
        Some(_) => Ok(()),
        // No pointer yet: repair by seeding the empty pointer. `LostRace` to a
        // concurrent seeder/pusher is handled by `seed_manifest_pointer`.
        None => seed_manifest_pointer(state, tenant, owner_hex, repo_id).await,
    }
}

/// Per-item counts from one snapshot reconciliation sweep.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReconcileSummary {
    /// Snapshots rebuilt and republished.
    pub repaired: usize,
    /// Items whose reconciliation failed; each was logged and counted.
    pub failed: usize,
}

/// Fan a committed NIP-43 membership list (kind:13534) out to live subscribers.
///
/// Membership mutations write the list in their own transaction (see
/// `buzz_db::relay_members::MembershipWrite`), so this only delivers it; a
/// missed delivery delays live updates and the next fetch is still correct.
pub async fn fan_out_nip43_membership_list(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    snapshot: Option<buzz_core::StoredEvent>,
) {
    let Some(stored) = snapshot else {
        return;
    };
    let relay_pubkey_hex = state.relay_keypair.public_key().to_hex();
    dispatch_persistent_event(
        tenant,
        state,
        &stored,
        KIND_NIP43_MEMBERSHIP_LIST,
        &relay_pubkey_hex,
        None,
    )
    .await;
}

/// Shared helper: publish a NIP-43 membership delta event (kind 8000 or 8001).
///
/// Signs a relay event with `["-"]` (NIP-70) + `["p", target]` tags, stores it
/// globally, and fans out to matching subscribers.
async fn publish_nip43_delta(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    kind: u16,
    target_pubkey_hex: &str,
    label: &str,
) -> anyhow::Result<()> {
    let relay_pubkey_hex = state.relay_keypair.public_key().to_hex();

    let tags = vec![
        Tag::parse(["-"]).map_err(|e| anyhow::anyhow!("failed to build '-' tag: {e}"))?,
        Tag::parse(["p", target_pubkey_hex])
            .map_err(|e| anyhow::anyhow!("failed to build p tag: {e}"))?,
    ];

    let event = EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .sign_with_keys(&state.relay_keypair)
        .map_err(|e| anyhow::anyhow!("failed to sign kind:{kind}: {e}"))?;

    let (stored, was_inserted) = state
        .db
        .insert_event(Scope::Home(tenant.community()), &event)
        .await?;
    if !was_inserted {
        return Ok(());
    }

    // Routed through the guarded send path for uniformity; the access gate
    // no-ops for this globally-scoped (channel_id = None) NIP-43 event.
    crate::handlers::event::fan_out_event_to_local_subscribers(state, tenant.community(), &stored)
        .await;

    info!(
        target_pubkey = %target_pubkey_hex,
        relay = %relay_pubkey_hex,
        "NIP-43 {label} event published"
    );
    Ok(())
}

/// Publish a kind:8000 relay member-added announcement event (NIP-43).
pub async fn publish_nip43_member_added(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_pubkey_hex: &str,
) -> anyhow::Result<()> {
    publish_nip43_delta(tenant, state, 8000, target_pubkey_hex, "member-added").await
}

/// Publish a kind:8001 relay member-removed announcement event (NIP-43).
pub async fn publish_nip43_member_removed(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_pubkey_hex: &str,
) -> anyhow::Result<()> {
    publish_nip43_delta(tenant, state, 8001, target_pubkey_hex, "member-removed").await
}

/// Repair legacy kind:39002 snapshots truncated by the former 1,000-member
/// database cap.
///
/// The scan is deliberately limited to canonical rosters above that boundary,
/// so normal-sized channels and already-correct large snapshots incur no
/// rewrites. Community identity travels with every candidate; a shared relay
/// never resolves a channel against a neighboring tenant.
pub async fn reconcile_large_channel_member_snapshots(
    state: &Arc<AppState>,
) -> anyhow::Result<ReconcileSummary> {
    const LEGACY_ROSTER_LIMIT: i64 = 1_000;

    let relay_pubkey = state.relay_keypair.public_key();
    let candidates = state
        .db
        .list_large_channel_rosters_needing_reconciliation(
            Scope::Fleet,
            LEGACY_ROSTER_LIMIT,
            &relay_pubkey.to_bytes(),
        )
        .await?;
    let relay_pubkey_hex = relay_pubkey.to_hex();
    let mut reconciled = 0usize;
    let mut failed = 0usize;

    for candidate in candidates {
        let result = async {
            let channel_id = candidate.channel_id;
            // Hold the membership-writer lock from roster capture through
            // replacement. Otherwise a rolling deployment can publish stale
            // roster A after another relay commits and publishes roster B.
            let mut member_snapshot = state
                .db
                .lock_member_snapshot(
                    Scope::Channel(candidate.community_id, channel_id),
                    &relay_pubkey.to_bytes(),
                )
                .await?;
            let tenant = TenantContext::resolved(candidate.community_id, candidate.host.clone());
            let stored_members =
                store_group_members_event(state, &mut member_snapshot, false).await?;
            member_snapshot.release().await?;
            dispatch_group_members_event(&tenant, state, stored_members, &relay_pubkey_hex, false)
                .await;
            Ok::<bool, anyhow::Error>(true)
        }
        .await;

        match result {
            Ok(true) => reconciled += 1,
            Ok(false) => {}
            Err(error) => {
                failed += 1;
                metrics::counter!("buzz_channel_roster_reconciliation_failures_total").increment(1);
                warn!(
                    community_id = %candidate.community_id,
                    host = %candidate.host,
                    channel_id = %candidate.channel_id,
                    %error,
                    "large channel roster reconciliation failed"
                );
            }
        }
    }

    metrics::counter!("buzz_channel_roster_reconciliations_total").increment(reconciled as u64);
    Ok(ReconcileSummary {
        repaired: reconciled,
        failed,
    })
}

/// Reconcile channels that exist in the DB but lack any of their
/// relay-signed discovery events (kinds 39000, 39001 and 39002).
///
/// This handles the case where channels were created via direct SQL inserts
/// (e.g. test seed scripts) rather than through the Nostr event pipeline.
/// Production relays repair recent channels with
/// [`super::discovery_repair::reconcile_missing_channel_discovery`] instead.
///
/// Idempotent: checks for the live discovery events before emitting.
pub async fn reconcile_channel_events(
    tenant: &TenantContext,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let channels = state
        .db
        .list_channels_for_bootstrap(Scope::Home(tenant.community()), None)
        .await?;
    if channels.is_empty() {
        return Ok(());
    }

    let mut reconciled = 0u32;
    for channel in &channels {
        match super::discovery_repair::republish_missing_discovery(
            tenant,
            state,
            channel.id,
            "bootstrap",
        )
        .await
        {
            Ok(true) => reconciled += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    channel_id = %channel.id,
                    error = %e,
                    "reconcile: failed to repair discovery events"
                );
            }
        }
    }

    if reconciled > 0 {
        tracing::info!(count = reconciled, "reconciled channel discovery events");
    }
    Ok(())
}

/// Test-only barrier hooks for [`publish_nipia_archival_list`]. Lets a test
/// hold one publisher after it has read canonical archive state and before it
/// replaces the head, making the stale-read/late-write race deterministic.
/// Compiled only under `cfg(test)`; the production call site is `#[cfg(test)]`.
///
/// The gate is scoped to a `CommunityId`: only a publisher whose tenant matches
/// the armed community is held. Publishers from other tenants — the rapid
/// archive/unarchive or owner-archive regressions running in parallel under the
/// Rust test runner — pass straight through and never consume the gate armed
/// for the concurrent-publisher test's unique tenant.
#[cfg(test)]
pub(crate) mod publish_test_hooks {
    use buzz_core::tenant::CommunityId;
    use std::sync::{Arc, Mutex};
    use tokio::sync::{oneshot, Notify};

    struct Gate {
        community: CommunityId,
        arrived: oneshot::Sender<()>,
        release: Arc<Notify>,
    }

    /// One armed gate per community, so tests running in parallel never
    /// replace each other's gate.
    static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

    /// Arm a one-shot barrier for `community`. Await the returned receiver to
    /// learn when the held publisher has reached the hook (i.e. has read
    /// canonical state); call `notify_one` on the returned handle to let it
    /// proceed. Only the first publisher of the matching community to reach the
    /// hook after arming is held; every other publisher passes.
    pub(crate) fn arm(community: CommunityId) -> (oneshot::Receiver<()>, Arc<Notify>) {
        let (tx, rx) = oneshot::channel();
        let release = Arc::new(Notify::new());
        let mut gates = GATES.lock().unwrap();
        gates.retain(|gate| gate.community != community);
        gates.push(Gate {
            community,
            arrived: tx,
            release: release.clone(),
        });
        (rx, release)
    }

    pub(super) async fn after_list_archived(community: CommunityId) {
        let gate = {
            let mut gates = GATES.lock().unwrap();
            gates
                .iter()
                .position(|gate| gate.community == community)
                .map(|index| gates.swap_remove(index))
        };
        if let Some(gate) = gate {
            let _ = gate.arrived.send(());
            gate.release.notified().await;
        }
    }
}

/// Republish the kind:13535 list when its newest event does not match the
/// archive (NIP-IA).
///
/// An archive change commits before its list is published, so a failed
/// publish leaves the list behind. A repeat request changes nothing; this lets
/// it repair the list, and publishes nothing when the list is current.
pub async fn repair_nipia_archival_list(
    tenant: &TenantContext,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    let listed = |pubkey: &str, replacement: Option<&str>| {
        (pubkey.to_string(), replacement.map(str::to_string))
    };
    // Read the list before the archive: a change that commits in between
    // publishes its own list, so a difference here means the list is behind.
    let head = state
        .db
        .get_latest_global_replaceable(
            Scope::Home(tenant.community()),
            KIND_IA_ARCHIVED_LIST as i32,
            &state.relay_keypair.public_key().to_bytes(),
        )
        .await?;
    let mut archived: Vec<_> = state
        .db
        .list_archived(Scope::Home(tenant.community()))
        .await?
        .iter()
        .map(|identity| listed(&identity.pubkey, identity.replaced_by.as_deref()))
        .collect();
    archived.sort();
    if let Some(head) = head {
        let mut published: Vec<_> = head
            .event
            .tags
            .iter()
            .filter_map(|tag| match tag.as_slice() {
                [name, pubkey] if name == "p" => Some(listed(pubkey, None)),
                [name, pubkey, replacement] if name == "p" => {
                    Some(listed(pubkey, Some(replacement)))
                }
                _ => None,
            })
            .collect();
        published.sort();
        if published == archived {
            return Ok(());
        }
    } else if archived.is_empty() {
        return Ok(());
    }
    publish_nipia_archival_list(tenant, state).await
}

/// Publish a kind:13535 archived identities list event (NIP-IA).
///
/// Queries all current archived identities and emits a relay-signed,
/// NIP-70-protected replaceable-by-convention snapshot with one `p` tag per
/// archived identity, carrying its replacement as a third element when it has
/// one.
pub async fn publish_nipia_archival_list(
    tenant: &TenantContext,
    state: &Arc<AppState>,
) -> anyhow::Result<()> {
    const MAX_REPLACEMENT_ATTEMPTS: usize = 8;
    let relay_pubkey = state.relay_keypair.public_key();
    let relay_pubkey_hex = relay_pubkey.to_hex();

    // A concurrent archive mutation can race between reading the current head and
    // replacing it. Rebuild from canonical state on rejection so an older snapshot
    // can never strand the final archive set.
    for _ in 0..MAX_REPLACEMENT_ATTEMPTS {
        let archived = state
            .db
            .list_archived(Scope::Home(tenant.community()))
            .await?;
        // Test-only barrier: lets a test hold a stale publisher here — after it
        // has read canonical state, before it replaces the head — so the
        // stale-read/late-write ordering the drift check must catch is
        // deterministic, not scheduler-dependent. Inert in production.
        #[cfg(test)]
        publish_test_hooks::after_list_archived(tenant.community()).await;
        let mut tags: Vec<Tag> = Vec::with_capacity(archived.len() + 1);
        tags.push(Tag::parse(["-"]).map_err(|e| anyhow::anyhow!("failed to build '-' tag: {e}"))?);

        for identity in &archived {
            let tag = match &identity.replaced_by {
                Some(replacement) => Tag::parse(["p", &identity.pubkey, replacement]),
                None => Tag::parse(["p", &identity.pubkey]),
            };
            tags.push(tag.map_err(|e| anyhow::anyhow!("failed to build p tag: {e}"))?);
        }

        // NIP-IA: each snapshot's created_at is strictly past the previous
        // one's, so clients can ask only for a newer list. The head is read
        // behind the replacement lock: two publishers racing on one head would
        // otherwise both stamp head + 1 and let a same-second replacement win
        // by event id.
        let (stored, was_inserted) = state
            .db
            .replace_addressable_event_after_head(
                Scope::Home(tenant.community()),
                KIND_IA_ARCHIVED_LIST as i32,
                &relay_pubkey.to_bytes(),
                |previous| {
                    let now = nostr::Timestamp::now().as_secs();
                    let created_at = previous.map_or(now, |previous| (previous + 1).max(now));
                    EventBuilder::new(Kind::Custom(KIND_IA_ARCHIVED_LIST as u16), "")
                        .tags(tags)
                        .custom_created_at(nostr::Timestamp::from(created_at))
                        .sign_with_keys(&state.relay_keypair)
                        .map_err(|e| {
                            buzz_db::DbError::InvalidData(format!(
                                "failed to sign kind:{KIND_IA_ARCHIVED_LIST}: {e}"
                            ))
                        })
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("archive snapshot write failed: {}", e.kind()))?;
        if !was_inserted {
            continue;
        }

        let current_archived = state
            .db
            .list_archived(Scope::Home(tenant.community()))
            .await?;
        // A replacement added while this list was built changes the state too.
        let listed = |identity: &buzz_db::archived_identities::ArchivedIdentity| {
            (identity.pubkey.clone(), identity.replaced_by.clone())
        };
        let snapshot_is_current = archived
            .iter()
            .map(listed)
            .eq(current_archived.iter().map(listed));
        if !snapshot_is_current {
            continue;
        }

        dispatch_persistent_event(
            tenant,
            state,
            &stored,
            KIND_IA_ARCHIVED_LIST,
            &relay_pubkey_hex,
            None,
        )
        .await;
        info!(
            archived_count = archived.len(),
            "NIP-IA archived identities list published"
        );
        return Ok(());
    }

    anyhow::bail!(
        "failed to publish kind:{KIND_IA_ARCHIVED_LIST} after {MAX_REPLACEMENT_ATTEMPTS} concurrent replacements"
    )
}

/// Store message `event` in DM `channel_id` and, when it is new and not
/// addressed only to agents, resurface the DM for every member who hid it
/// except its author, as a re-open does. The
/// message, the cleared hides and each viewer's replaced NIP-DV snapshot
/// commit together, so a reader who sees the message also sees the DM, and a
/// hide made after the message is left alone. Returns the stored message,
/// whether it was new, and the snapshots to dispatch before the message.
pub async fn persist_dm_message(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    channel_id: Uuid,
    thread_meta: Option<buzz_db::event::ThreadMetadataParams<'_>>,
) -> anyhow::Result<(StoredEvent, bool, Vec<StoredEvent>)> {
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Channel(tenant.community(), channel_id))
        .await?;
    let stored =
        persist_dm_message_in_transaction(&mut tx, state, event, channel_id, thread_meta).await?;
    tx.commit().await?;
    Ok(stored)
}

/// The body of [`persist_dm_message`] on a caller-owned transaction, for a
/// caller that commits related writes with the message. The caller owns
/// commit or rollback.
pub(crate) async fn persist_dm_message_in_transaction(
    tx: &mut buzz_db::CommunityTx,
    state: &Arc<AppState>,
    event: &Event,
    channel_id: Uuid,
    thread_meta: Option<buzz_db::event::ThreadMetadataParams<'_>>,
) -> anyhow::Result<(StoredEvent, bool, Vec<StoredEvent>)> {
    let author = effective_message_author(event, &state.relay_keypair.public_key());
    // A message that earns no attention (agent-only coordination) does not
    // resurface a DM.
    let hidden = buzz_core::attention::earns_attention(event)
        && buzz_db::dm::lock_dm_for_unhide(tx, channel_id, &author).await?;
    #[cfg(test)]
    notice_barrier::reached(channel_id, event.id.as_bytes()).await;
    let (stored, inserted) = buzz_db::event::insert_event_with_thread_metadata_in_transaction(
        tx,
        event,
        Some(channel_id),
        thread_meta,
    )
    .await?;
    let mut snapshots = Vec::new();
    if hidden && inserted {
        for viewer in buzz_db::dm::unhide_dm_for_recipients(tx, channel_id, &author).await? {
            snapshots.push(write_dm_visibility_snapshot(tx, state, &viewer).await?);
        }
    }
    Ok((stored, inserted, snapshots))
}

/// NIP-DV: publish the relay-signed, per-viewer DM visibility snapshot for
/// `viewer`. Called after any hide (41012) or unhide (41010 that clears
/// `hidden_at`); the latest event is always the authoritative hidden set, so
/// no client-side delta merge is needed.
pub async fn publish_dm_visibility_snapshot(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    viewer: &[u8],
) -> anyhow::Result<()> {
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Home(tenant.community()))
        .await?;
    let stored = write_dm_visibility_snapshot(&mut tx, state, viewer).await?;
    tx.commit().await?;
    dispatch_dm_visibility_snapshot(tenant, state, &stored).await;
    Ok(())
}

/// In `tx`, replace `viewer`'s snapshot (`d` = viewer pubkey, one `h` tag per
/// hidden DM) with one built from the state read under its replacement lock.
/// Returns the stored snapshot, for dispatch once `tx` commits. The snapshot
/// is dated past the last one under its lock, so it always replaces it.
async fn write_dm_visibility_snapshot(
    tx: &mut buzz_db::CommunityTx,
    state: &Arc<AppState>,
    viewer: &[u8],
) -> anyhow::Result<StoredEvent> {
    use buzz_db::replaceable::{ParameterizedReplacePrecondition, ParameterizedReplaceStatus};

    let viewer_hex = hex::encode(viewer);
    let relay_pubkey = state.relay_keypair.public_key();
    let visibility = buzz_db::dm::lock_dm_visibility(tx, &relay_pubkey.to_bytes(), viewer).await?;

    let mut tags: Vec<Tag> = Vec::with_capacity(visibility.hidden.len() + 2);
    tags.push(
        Tag::parse(["d", &viewer_hex])
            .map_err(|e| anyhow::anyhow!("failed to build d tag: {e}"))?,
    );
    // `p` = viewer so the relay's `#p`-gated read path scopes the snapshot to
    // its owner; no one else may query another viewer's hidden-DM set.
    tags.push(
        Tag::parse(["p", &viewer_hex])
            .map_err(|e| anyhow::anyhow!("failed to build p tag: {e}"))?,
    );
    for channel_id in &visibility.hidden {
        tags.push(
            Tag::parse(["h", &channel_id.to_string()])
                .map_err(|e| anyhow::anyhow!("failed to build h tag: {e}"))?,
        );
    }

    // Force created_at strictly past any prior snapshot for this viewer: a same-second
    // replacement whose random event id sorts higher is rejected by stale-write
    // protection, so a hide→re-open within one second could otherwise strand the stale
    // snapshot. Same guard as emit_addressable_discovery_event.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ts = visibility
        .latest_snapshot_at
        .map(|at| (u64::try_from(at).unwrap_or_default() + 1).max(now))
        .unwrap_or(now);

    let event = EventBuilder::new(Kind::Custom(KIND_DM_VISIBILITY as u16), "")
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from(ts))
        .sign_with_keys(&state.relay_keypair)
        .map_err(|e| anyhow::anyhow!("failed to sign kind:{KIND_DM_VISIBILITY}: {e}"))?;

    let result = state
        .db
        .replace_parameterized_event_in_transaction(
            Scope::Home(tx.community()),
            tx,
            &event,
            &viewer_hex,
            ParameterizedReplacePrecondition::Unconditional,
        )
        .await
        .map_err(|e| anyhow::anyhow!("DM visibility write failed: {}", e.kind()))?;
    // Anything else left the previous snapshot in place, which would still
    // hide what this transaction unhid, so the caller must roll back.
    if result.status != ParameterizedReplaceStatus::Inserted {
        anyhow::bail!("DM visibility snapshot for {viewer_hex} was not inserted");
    }
    info!(
        viewer = %viewer_hex,
        hidden_count = visibility.hidden.len(),
        "NIP-DV DM visibility snapshot written"
    );
    Ok(result.event)
}

/// Fan out a snapshot from [`persist_dm_message`] once its transaction commits.
pub async fn dispatch_dm_visibility_snapshot(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored: &StoredEvent,
) {
    let relay_pubkey_hex = state.relay_keypair.public_key().to_hex();
    dispatch_persistent_event(
        tenant,
        state,
        stored,
        KIND_DM_VISIBILITY,
        &relay_pubkey_hex,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn publish_nipia_delta(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    kind: u32,
    target_pubkey_hex: &str,
    consent_path: &str,
    actor_pubkey_hex: &str,
    request_event_id: &str,
    content: &str,
    reason: Option<&str>,
    replaced_by: Option<&str>,
) -> anyhow::Result<()> {
    let relay_pubkey_hex = state.relay_keypair.public_key().to_hex();

    let mut tags = vec![
        Tag::parse(["-"]).map_err(|e| anyhow::anyhow!("failed to build '-' tag: {e}"))?,
        Tag::parse(["p", target_pubkey_hex])
            .map_err(|e| anyhow::anyhow!("failed to build p tag: {e}"))?,
        Tag::parse(["consent", consent_path, actor_pubkey_hex])
            .map_err(|e| anyhow::anyhow!("failed to build consent tag: {e}"))?,
        Tag::parse(["e", request_event_id])
            .map_err(|e| anyhow::anyhow!("failed to build e tag: {e}"))?,
    ];

    if let Some(reason) = reason {
        tags.push(
            Tag::parse(["reason", reason])
                .map_err(|e| anyhow::anyhow!("failed to build reason tag: {e}"))?,
        );
    }
    if let Some(replaced_by) = replaced_by {
        tags.push(
            Tag::parse(["replaced-by", replaced_by])
                .map_err(|e| anyhow::anyhow!("failed to build replaced-by tag: {e}"))?,
        );
    }

    let event = EventBuilder::new(Kind::Custom(kind as u16), content)
        .tags(tags)
        .sign_with_keys(&state.relay_keypair)
        .map_err(|e| anyhow::anyhow!("failed to sign kind:{kind}: {e}"))?;

    let (stored, was_inserted) = state
        .db
        .insert_event(Scope::Home(tenant.community()), &event)
        .await?;
    if !was_inserted {
        return Ok(());
    }

    dispatch_persistent_event(tenant, state, &stored, kind, &relay_pubkey_hex, None).await;

    info!(
        target_pubkey = %target_pubkey_hex,
        relay = %relay_pubkey_hex,
        kind,
        consent = %consent_path,
        "NIP-IA delta event published"
    );
    Ok(())
}

/// Publish a kind:8002 archived-identity delta event (NIP-IA).
#[allow(clippy::too_many_arguments)]
pub async fn publish_nipia_archived(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_pubkey_hex: &str,
    consent_path: &str,
    actor_pubkey_hex: &str,
    request_event_id: &str,
    content: &str,
    reason: Option<&str>,
    replaced_by: Option<&str>,
) -> anyhow::Result<()> {
    publish_nipia_delta(
        tenant,
        state,
        KIND_IA_ARCHIVED,
        target_pubkey_hex,
        consent_path,
        actor_pubkey_hex,
        request_event_id,
        content,
        reason,
        replaced_by,
    )
    .await
}

/// Publish a kind:8003 unarchived-identity delta event (NIP-IA).
#[allow(clippy::too_many_arguments)]
pub async fn publish_nipia_unarchived(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_pubkey_hex: &str,
    consent_path: &str,
    actor_pubkey_hex: &str,
    request_event_id: &str,
    content: &str,
    reason: Option<&str>,
) -> anyhow::Result<()> {
    publish_nipia_delta(
        tenant,
        state,
        KIND_IA_UNARCHIVED,
        target_pubkey_hex,
        consent_path,
        actor_pubkey_hex,
        request_event_id,
        content,
        reason,
        None,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_with(creator: &nostr::Keys, tags: Vec<Vec<String>>) -> Event {
        nostr::EventBuilder::new(nostr::Kind::Custom(9007), "")
            .tags(
                tags.into_iter()
                    .map(|tag| nostr::Tag::parse(tag).expect("tag")),
            )
            .sign_with_keys(creator)
            .expect("sign")
    }

    fn tag(name: &str, value: &str) -> Vec<String> {
        vec![name.to_string(), value.to_string()]
    }

    /// An announced name the Git routes could only reach by stripping it is
    /// refused: `x.git` would be served as `x`.
    #[test]
    fn a_repo_name_ending_in_dot_git_is_refused() {
        for name in ["x", "x.gitx", "x.git-1", "a.b"] {
            assert!(validate_repo_id(name), "{name}");
        }
        for name in ["x.git", ".git", "x.git.git"] {
            assert!(!validate_repo_id(name), "{name}");
        }
    }

    #[test]
    fn initial_members_dedupes_and_leaves_out_the_creator() {
        let (creator, agent) = (nostr::Keys::generate(), nostr::Keys::generate());
        let h = tag("h", &Uuid::new_v4().to_string());
        let event = create_with(
            &creator,
            vec![
                h,
                tag("p", &agent.public_key().to_hex()),
                tag("p", &agent.public_key().to_hex()),
                tag("p", &creator.public_key().to_hex()),
            ],
        );
        assert_eq!(
            initial_members(&event).expect("members"),
            vec![agent.public_key().to_bytes().to_vec()]
        );
    }

    #[test]
    fn initial_members_rejects_bad_pubkeys_too_many_members_and_no_h_tag() {
        let creator = nostr::Keys::generate();
        let h = tag("h", &Uuid::new_v4().to_string());
        let bad = create_with(&creator, vec![h.clone(), tag("p", "not-hex")]);
        assert!(initial_members(&bad).is_err());

        let mut crowd = vec![h];
        for _ in 0..=MAX_INITIAL_MEMBERS {
            crowd.push(tag("p", &nostr::Keys::generate().public_key().to_hex()));
        }
        assert!(initial_members(&create_with(&creator, crowd)).is_err());

        let member = nostr::Keys::generate().public_key().to_hex();
        let headless = create_with(&creator, vec![tag("p", &member)]);
        assert!(initial_members(&headless).is_err());
    }

    #[test]
    fn workflow_deletion_retry_matches_authorized_dispatch() {
        let keys = nostr::Keys::generate();
        let workflow = format!("30620:{}:workflow", keys.public_key());
        let other = format!("30023:{}:article", keys.public_key());
        for (kind, tags, expected) in [
            (
                Kind::EventDeletion,
                vec![vec!["a", workflow.as_str()]],
                true,
            ),
            (
                Kind::EventDeletion,
                vec![vec!["a", workflow.as_str()], vec!["e", "malformed"]],
                false,
            ),
            (
                Kind::EventDeletion,
                vec![vec!["a", other.as_str()], vec!["a", workflow.as_str()]],
                false,
            ),
            (
                Kind::EventDeletion,
                vec![vec!["a", workflow.as_str()], vec!["a", other.as_str()]],
                true,
            ),
            (
                Kind::EventDeletion,
                vec![vec!["a", "306200:owner:id"]],
                false,
            ),
            (
                Kind::EventDeletion,
                vec![vec!["a", "30620abc:owner:id"]],
                false,
            ),
            (Kind::EventDeletion, vec![], false),
            (Kind::TextNote, vec![vec!["a", workflow.as_str()]], false),
        ] {
            let event = EventBuilder::new(kind, "")
                .tags(tags.into_iter().map(|tag| Tag::parse(tag).expect("tag")))
                .sign_with_keys(&keys)
                .expect("sign");
            assert_eq!(is_workflow_deletion(&event), expected, "{:?}", event.tags);
        }
    }

    #[test]
    fn group_members_snapshot_keeps_members_past_one_thousand() {
        let channel_id = Uuid::new_v4();
        let members: Vec<MemberRecord> = (0_u16..1_501)
            .map(|index| MemberRecord {
                channel_id,
                pubkey: vec![(index >> 8) as u8, index as u8],
                role: if index == 1_500 { "owner" } else { "member" }.to_string(),
                joined_at: chrono::Utc::now(),
                invited_by: None,
                removed_at: None,
            })
            .collect();

        let identity = buzz_db::channel::ChannelIdentity {
            channel_type: "forum".to_string(),
            labels: Vec::new(),
            created_by: vec![0xab; 32],
        };
        let tags = group_members_tags(&channel_id.to_string(), Some(&identity), &members)
            .expect("build tags");
        assert_eq!(
            tags.len(),
            1_504,
            "d, type and creator tags plus every member p tag"
        );
        assert_eq!(tags[1].as_slice(), ["t", "forum"]);
        assert_eq!(tags[2].as_slice(), ["P".to_string(), "ab".repeat(32)]);

        let late_pubkey = hex::encode(&members[1_500].pubkey);
        assert!(tags.iter().any(|tag| {
            let fields = tag.as_slice();
            fields.len() == 4
                && fields[0] == "p"
                && fields[1] == late_pubkey
                && fields[3] == "owner"
        }));
    }

    #[test]
    fn delete_tombstone_omits_absent_moderation_metadata() {
        let content =
            delete_tombstone_content("actor".to_string(), "target".to_string(), None, None, None);

        assert_eq!(content["type"], "message_deleted");
        assert_eq!(content["actor"], "actor");
        assert_eq!(content["target_event_id"], "target");
        assert!(content.get("action_id").is_none());
        assert!(content.get("reason_code").is_none());
        assert!(content.get("public_reason").is_none());
    }

    #[test]
    fn delete_tombstone_carries_optional_moderation_metadata() {
        let content = delete_tombstone_content(
            "actor".to_string(),
            "target".to_string(),
            Some("550e8400-e29b-41d4-a716-446655440000".to_string()),
            Some("spam".to_string()),
            Some("Removed for spam.".to_string()),
        );

        assert_eq!(content["type"], "message_deleted");
        assert_eq!(content["actor"], "actor");
        assert_eq!(content["target_event_id"], "target");
        assert_eq!(content["action_id"], "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(content["reason_code"], "spam");
        assert_eq!(content["public_reason"], "Removed for spam.");
        assert!(!content.to_string().contains("reporter"));
    }

    #[test]
    fn author_self_delete_with_moderation_metadata_skips_self_delete_path() {
        let keys = nostr::Keys::generate();
        let actor = keys.public_key().to_bytes();
        let event = EventBuilder::new(Kind::Custom(9005), "")
            .tags([Tag::parse(["public_reason", "Removed for spam."]).unwrap()])
            .sign_with_keys(&keys)
            .expect("sign");

        assert!(!author_delete_can_use_self_delete_path(
            &actor, &actor, &event
        ));
    }

    #[test]
    fn member_role_is_not_owner_or_admin_for_moderation_metadata() {
        let channel_id = Uuid::new_v4();
        let actor = vec![7_u8; 32];
        let members = vec![MemberRecord {
            channel_id,
            pubkey: actor.clone(),
            role: "member".to_string(),
            joined_at: chrono::Utc::now(),
            invited_by: None,
            removed_at: None,
        }];

        assert!(!actor_is_channel_owner_or_admin(&members, &actor));
    }

    #[test]
    fn admin_role_is_owner_or_admin_for_moderation_metadata() {
        let channel_id = Uuid::new_v4();
        let actor = vec![7_u8; 32];
        let members = vec![MemberRecord {
            channel_id,
            pubkey: actor.clone(),
            role: "admin".to_string(),
            joined_at: chrono::Utc::now(),
            invited_by: None,
            removed_at: None,
        }];

        assert!(actor_is_channel_owner_or_admin(&members, &actor));
    }
}
