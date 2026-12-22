//! Applying a membership authority's member list (NIP-MA).
//!
//! A channel that names a membership authority has no membership but the
//! authority's own kind:39002. [`Db::apply_authority_list`] is the only
//! writer of such a channel's `channel_members` rows, and it bypasses every
//! policy the relay applies to individual adds and removals (`join_role`,
//! `admin_adds`, `channel_add_policy`, archive state, last-owner checks): the
//! authority has the final say. Everything else that writes membership
//! refuses these channels (see `channel_members::refuse_authority_channel`).
//!
//! Each accepted list is also recorded in `membership_authority_lists`, in the
//! same transaction, for the decisions that may cite it later.
//!
//! A kind:39002 is addressable per signer, so a channel can hold one live list
//! per key that has signed for it: the current authority's, and the handoff
//! list of each key that handed the channel on (NIP-MA, "Handoff"), and, while
//! the channel has no authority, the relay's own. Replacement stays per
//! signer, so a key's newest list is exactly its handoff list. Order does not:
//! a list is accepted only if it is newer than the newest live list of any
//! signer ([`newest_member_list`]), so the channel has one order.
//!
//! The list's size is bounded by the relay's maximum event size, which caps
//! how many members one list can name. The spec leaves very large channels
//! open (`docs/nips/NIP-MA.md`, "Open questions").

use std::collections::BTreeMap;

use buzz_core::channel::{ChannelType, MemberRole};
use buzz_core::membership_authority::{
    accept, ListHead, ListPin, ListRejection, ListedAuthority, NextAuthority,
    MEMBERSHIP_AUTHORITY_TAG,
};
use buzz_core::{CommunityId, StoredEvent};
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use nostr::{EventId, PublicKey};
use sqlx::PgPool;
use uuid::Uuid;

use crate::channel_members::{
    acquire_channel_membership_lock, lock_channel_ttl_shared_in_transaction,
    replace_member_list_on, UPSERT_MEMBERS_SQL,
};
use crate::error::{DbError, Result};
use crate::store::membership_authority_change::{
    drop_pending_requests, resign_group_state, retire_relay_member_list, set_authority,
    RELAY_GROUP_STATE_KINDS,
};
use crate::store::membership_authority_lists::ListRecord;
use crate::{Db, Scope};

/// A member whose role the list changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChange {
    /// The member's 32-byte key.
    pub pubkey: Vec<u8>,
    /// The role the member had before the list.
    pub from: MemberRole,
    /// The role the list gives.
    pub to: MemberRole,
}

/// What an accepted list changed about a channel's active membership, in key
/// order. All three are empty for a renewal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthorityListChanges {
    /// People the list adds, with the role it gives them. A person returning
    /// after a removal counts as added.
    pub added: Vec<(Vec<u8>, MemberRole)>,
    /// Members whose role the list changes.
    pub role_changed: Vec<RoleChange>,
    /// People the list drops, with the role they had.
    pub removed: Vec<(Vec<u8>, MemberRole)>,
}

impl AuthorityListChanges {
    /// The key of everyone the list added, dropped or changed the role of.
    pub fn pubkeys(&self) -> impl Iterator<Item = &[u8]> {
        self.added
            .iter()
            .map(|(pubkey, _)| pubkey.as_slice())
            .chain(
                self.role_changed
                    .iter()
                    .map(|change| change.pubkey.as_slice()),
            )
            .chain(self.removed.iter().map(|(pubkey, _)| pubkey.as_slice()))
    }

    /// Whether the list leaves the active membership as it was.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.role_changed.is_empty() && self.removed.is_empty()
    }
}

/// What an accepted list did to the channel's authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityChange {
    /// Nothing: the signer was the authority and stays it.
    None,
    /// An owner gave a channel that had no authority one.
    Upgraded,
    /// The authority handed the channel to another key, or, with `None`,
    /// back to the relay.
    HandedOff {
        /// The next authority's 32-byte key, or `None` for the relay.
        to: Option<Vec<u8>>,
    },
}

/// An authority list that was accepted and applied.
#[derive(Debug, Clone)]
pub struct AppliedAuthorityList {
    /// The stored list event: the channel's current list, or, for a handoff,
    /// the list the channel's membership is until the next authority's.
    pub stored: StoredEvent,
    /// The channel's type, for the notices that follow the change.
    pub channel_type: String,
    /// The channel's creator, who reads the channel's kind:39000 without being
    /// a member until the first list lands (NIP-MA).
    pub creator: Vec<u8>,
    /// What the list changed about membership.
    pub changes: AuthorityListChanges,
    /// How many enabled workflows the list disabled, in the same transaction:
    /// those owned by the people it removed or left unable to write in the
    /// channel. The caller drops its trigger cache when this is not zero.
    pub workflows_disabled: u64,
    /// What the list changed about the authority.
    pub change: AuthorityChange,
    /// The channel's authority as of the commit: the signer, or the key the
    /// list handed the channel to, or `None` for a channel back with the
    /// relay.
    pub authority: Option<Vec<u8>>,
    /// The relay-signed events the change stored in the same transaction, to
    /// deliver after the commit: kind:39000 and kind:39001, and, for a
    /// handoff to `none`, the relay's kind:39002. Empty for no change.
    pub resigned: Vec<StoredEvent>,
}

/// Why an upgrade or handoff list was refused for a reason that is not a
/// well-formedness or ordering rule. Nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ChangeRefusal {
    /// The signer is a member of the channel but not an owner, so it can't
    /// upgrade it.
    #[error("only an owner can give a channel a membership authority")]
    NotAnOwner,
    /// The list names `none` as the authority of a channel that has none.
    #[error("a channel without a membership authority can't be handed to none")]
    UpgradeToNone,
    /// The channel is a default channel (the relay joins people into it), which
    /// can't have a membership authority.
    #[error("a default channel can't have a membership authority")]
    DefaultChannel,
    /// The channel is archived, so it can't be given an authority.
    #[error("an archived channel can't be given a membership authority")]
    Archived,
    /// The key the list names is not a point on the curve, so it can never sign
    /// a list. Accepting it would leave the channel with an authority nobody can
    /// be.
    #[error("membership_authority must name a valid public key")]
    InvalidKey,
}

/// The outcome of [`Db::apply_authority_list`].
#[derive(Debug, Clone)]
pub enum AuthorityListWrite {
    /// The list was accepted: membership is exactly the list and the list is
    /// the channel's current one. Committed.
    Applied(Box<AppliedAuthorityList>),
    /// The accept rule refused the list. Nothing was written.
    Refused(ListRejection),
    /// The list is the channel's stored current list: a resend of one already
    /// accepted (a retry after a lost OK). Nothing was written and nothing
    /// follows from it.
    Duplicate,
    /// The channel is gone, or the signer is neither its authority nor an
    /// owner it could be upgraded by, so the list is not one this channel
    /// accepts. Nothing was written.
    NotAuthorityChannel,
    /// The list is an upgrade or a handoff that its channel can't take (see
    /// [`ChangeRefusal`]). Nothing was written.
    Declined(ChangeRefusal),
}

/// What [`Db::apply_authority_list`] needs besides the list.
#[derive(Clone, Copy)]
pub struct AuthorityListPolicy<'a> {
    /// The relay's signing key. A list that changes the channel's authority
    /// has the relay re-sign what it says about the channel in the same
    /// transaction, and the relay's own lists are part of the channel's order.
    pub relay_keys: &'a nostr::Keys,
    /// Whether an owner's list that names an authority may give a channel
    /// without one an authority. The relay's setting for authority channels:
    /// a channel's own authority is never gated by it.
    pub allow_upgrade: bool,
    /// The relay's `mentionable_groups` switch: the publication policy for the
    /// `mentionable` flag of the kind:39000 an authority change re-signs. With
    /// it off, a group is re-signed without the flag whatever its row says.
    pub mentionable_groups: bool,
}

/// The channel row an authority list is judged against, read under the
/// channel's locks.
struct SealedChannel {
    channel_type: ChannelType,
    creator: PublicKey,
    authority: Option<Vec<u8>>,
    archived: bool,
    default_channel: bool,
}

/// Whether the list carries a `membership_authority` tag, whatever it holds:
/// the lists that may change the channel's authority. They take the relay's
/// group-state locks up front, before the membership lock, because the change
/// re-signs what those locks guard.
fn names_an_authority(event: &nostr::Event) -> bool {
    event
        .tags
        .iter()
        .any(|tag| tag.kind().to_string() == MEMBERSHIP_AUTHORITY_TAG)
}

/// A key the list names as the next authority, if it is a point on the curve,
/// as the relay's create check requires: a key that can't sign would leave the
/// channel with an authority nobody can be.
fn valid_authority_key(key: &str) -> Option<PublicKey> {
    PublicKey::from_hex(key)
        .ok()
        .filter(|key| key.xonly().is_ok())
}

/// Accept `event` as the authority's list for `channel_id` and make the
/// channel's membership exactly that list, in one transaction. A list that
/// names another authority, or `none`, also hands the channel on; an owner's
/// list that names an authority for a channel without one upgrades it.
///
/// Locks come in the channel lock order: the list's replacement lock, then,
/// for a list that names an authority, the relay's replacement locks for the
/// channel's kind:39000, 39001 and 39002 (which a change re-signs), the
/// membership lock, the shared TTL lock, then the channel row. The head is read
/// under them, so two lists racing are applied in order and the older is
/// refused ([`ListRejection::NotNewer`]). The channel may be archived: an
/// archived channel still takes its authority's list, so it can remove someone
/// or name an owner who can unarchive it. A deleted channel takes nothing.
async fn apply_authority_list(
    pool: &PgPool,
    push_enqueue: Option<crate::runtime::push_enqueue::PushEnqueue>,
    community_id: CommunityId,
    channel_id: Uuid,
    event: &nostr::Event,
    now: u64,
    policy: AuthorityListPolicy<'_>,
) -> Result<AuthorityListWrite> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Channel(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    tx.set_push_enqueue(push_enqueue);

    let kind = buzz_core::kind::event_kind_i32(event);
    let signer = event.pubkey.to_bytes();
    let relay = policy.relay_keys.public_key().to_bytes();
    crate::replaceable::take_replacement_lock(&mut tx, kind, &signer, Some(channel_id)).await?;
    if names_an_authority(event) {
        for relay_kind in RELAY_GROUP_STATE_KINDS {
            crate::replaceable::take_replacement_lock(
                &mut tx,
                relay_kind,
                &relay,
                Some(channel_id),
            )
            .await?;
        }
    }
    acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
    lock_channel_ttl_shared_in_transaction(&mut tx, channel_id).await?;

    // The row lock orders this write against a channel delete: either the
    // delete commits first and the channel reads as gone, or it waits for
    // this commit and then retires the list this write stored.
    #[allow(clippy::type_complexity)]
    let channel: Option<(Option<Vec<u8>>, String, Vec<u8>, bool, bool)> = sqlx::query_as(
        "SELECT membership_authority, channel_type::text, created_by, \
                archived_at IS NOT NULL, auto_join FROM channels \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL FOR NO KEY UPDATE",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;
    let Some((authority, channel_type, creator, archived, default_channel)) = channel else {
        tx.rollback().await?;
        return Ok(AuthorityListWrite::NotAuthorityChannel);
    };
    let sealed = SealedChannel {
        channel_type: channel_type.parse().map_err(|_| {
            DbError::InvalidData(format!("invalid channel type in database: {channel_type}"))
        })?,
        creator: PublicKey::from_slice(&creator)
            .map_err(|_| DbError::InvalidData("channel creator is not a valid key".into()))?,
        authority,
        archived,
        default_channel,
    };

    // Newer than every list the channel has accepted, whoever signed it.
    let held = newest_member_list(tx.conn(), community_id, channel_id, &relay).await?;
    // A resend of a kept list is not a stale list but one already accepted:
    // the same event id, so the same list.
    if held.as_ref().is_some_and(|head| head.id == event.id)
        || list_is_kept(&mut tx, channel_id, event.id.as_bytes()).await?
    {
        tx.rollback().await?;
        return Ok(AuthorityListWrite::Duplicate);
    }

    // The signer's own live list, which this one replaces: read before the
    // replacement, which hard-deletes it.
    let replaced = signer_live_list(&mut tx, kind, &signer, channel_id).await?;

    // Whose list this is. The authority's is accepted as ever. For a channel
    // with none, an owner's list that names an authority is an upgrade, which
    // the relay's settings may refuse. Anything else is not a list this
    // channel takes.
    let is_authority = sealed.authority.as_deref() == Some(signer.as_slice());
    let upgrade = sealed.authority.is_none() && policy.allow_upgrade && names_an_authority(event);
    if !is_authority && !upgrade {
        tx.rollback().await?;
        return Ok(AuthorityListWrite::NotAuthorityChannel);
    }
    if upgrade {
        // A signer with no standing in the channel learns nothing about it:
        // it gets the answer a channel that does not exist gives. Only a member
        // is told it is not an owner. A `writer` reads nothing of the channel.
        let role = current_role(&mut tx, channel_id, &signer).await?;
        match role {
            None | Some(MemberRole::Writer) => {
                tx.rollback().await?;
                return Ok(AuthorityListWrite::NotAuthorityChannel);
            }
            Some(MemberRole::Owner) => {}
            Some(_) => {
                tx.rollback().await?;
                return Ok(AuthorityListWrite::Declined(ChangeRefusal::NotAnOwner));
            }
        }
    }
    let channel_text = channel_id.to_string();
    let pin = ListPin {
        authority: &event.pubkey,
        channel_id: &channel_text,
        community: community_id.as_uuid(),
        channel_type: Some(sealed.channel_type),
        creator: Some(&sealed.creator),
    };
    let list = match accept(event, &pin, held.as_ref(), now) {
        Ok(list) => list,
        Err(rejection) => {
            tx.rollback().await?;
            return Ok(AuthorityListWrite::Refused(rejection));
        }
    };

    // What the list does to the channel's authority. A tag naming the signer,
    // the channel's current authority, changes nothing; any other value hands
    // the channel on, and for a channel that has none it is the upgrade.
    let signer_hex = event.pubkey.to_hex();
    let change = match (list.listed_authority(), upgrade) {
        (ListedAuthority::Unchanged, _) => AuthorityChange::None,
        (ListedAuthority::Key(next), false) if next == signer_hex => AuthorityChange::None,
        (ListedAuthority::Key(next), upgrade) => match valid_authority_key(&next) {
            Some(_) if upgrade => AuthorityChange::Upgraded,
            Some(key) => AuthorityChange::HandedOff {
                to: Some(key.to_bytes().to_vec()),
            },
            None => {
                tx.rollback().await?;
                return Ok(AuthorityListWrite::Declined(ChangeRefusal::InvalidKey));
            }
        },
        (ListedAuthority::Relay, true) => {
            tx.rollback().await?;
            return Ok(AuthorityListWrite::Declined(ChangeRefusal::UpgradeToNone));
        }
        (ListedAuthority::Relay, false) => AuthorityChange::HandedOff { to: None },
    };
    if change == AuthorityChange::Upgraded {
        let refusal = if sealed.archived {
            Some(ChangeRefusal::Archived)
        } else if sealed.default_channel {
            Some(ChangeRefusal::DefaultChannel)
        } else {
            None
        };
        if let Some(refusal) = refusal {
            tx.rollback().await?;
            return Ok(AuthorityListWrite::Declined(refusal));
        }
    }

    let changes = write_membership(
        &mut tx,
        channel_id,
        &signer,
        event.id.as_bytes(),
        &list.members,
    )
    .await?;

    // The people the list removed, or left unable to write, no longer own
    // workflows that fire in the channel: they are disabled in this
    // transaction, so the list is not accepted without it. It is not a step
    // the relay takes afterwards and may fail to take, with a resend of the
    // list told it was a duplicate.
    let departed: Vec<Vec<u8>> = changes
        .removed
        .iter()
        .map(|(pubkey, _)| pubkey.clone())
        .chain(
            changes
                .added
                .iter()
                .map(|(pubkey, role)| (pubkey, *role))
                .chain(
                    changes
                        .role_changed
                        .iter()
                        .map(|change| (&change.pubkey, change.to)),
                )
                .filter(|(_, role)| !role.can_write_channel())
                .map(|(pubkey, _)| pubkey.clone()),
        )
        .collect();
    let workflows_disabled = crate::workflow::disable_workflows_for_owners_in_channel_on_conn(
        &mut tx, channel_id, &departed,
    )
    .await?;

    // The same transaction checks that the stored list names exactly the
    // active members, so a list can never disagree with the rows.
    let (stored, inserted) = replace_member_list_on(&mut tx, channel_id, event).await?;
    if !inserted {
        // The head moved past this list between the read above and the
        // insert, which the locks make impossible; refuse rather than commit
        // membership for a list that is not stored.
        tx.rollback().await?;
        return Ok(AuthorityListWrite::Refused(ListRejection::NotNewer));
    }
    // The channel row records the list as the channel's current one, which is
    // also what tells the creator's metadata grant that the first list is in.
    // The reads that need either fact take it from this row, not from `events`.
    sqlx::query(
        "UPDATE channels SET membership_authority_list_id = $3 \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(event.id.as_bytes().as_slice())
    .execute(tx.conn())
    .await?;
    // The relay re-signs the channel's discovery events after the commit, best
    // effort. A change queues the durable follow-up in this transaction (see
    // [`queue_discovery_refresh`]).
    if !changes.is_empty() {
        queue_discovery_refresh(&mut tx, channel_id).await?;
    }
    // Kept in the same transaction as the list: a decision may cite it after a
    // newer one has replaced it, and a list that is accepted is never missing
    // from the history.
    let seconds = i64::try_from(event.created_at.as_secs())
        .map_err(|_| DbError::InvalidTimestamp(i64::MAX))?;
    let list_created_at =
        DateTime::<Utc>::from_timestamp(seconds, 0).ok_or(DbError::InvalidTimestamp(seconds))?;
    let removed: Vec<Vec<u8>> = changes
        .removed
        .iter()
        .filter(|(_, role)| *role != MemberRole::Writer)
        .map(|(pubkey, _)| pubkey.clone())
        .collect();
    // A writer reads nothing of the channel, the list included: the keys the
    // list names one, and the writers it dropped, may not read it.
    let blocked: Vec<Vec<u8>> = list
        .members
        .iter()
        .filter(|(_, role)| **role == MemberRole::Writer)
        .map(|(key, _)| {
            hex::decode(key)
                .map_err(|_| DbError::InvalidData("list member is not a hex key".into()))
        })
        .chain(
            changes
                .removed
                .iter()
                .filter(|(_, role)| *role == MemberRole::Writer)
                .map(|(pubkey, _)| Ok(pubkey.clone())),
        )
        .collect::<Result<_>>()?;
    // The key's earlier list, which this one replaced, is no longer one the
    // relay serves, handoff list or not.
    if let Some(replaced) = &replaced {
        crate::store::membership_authority_lists::demote_handoff(&mut tx, channel_id, replaced)
            .await?;
    }
    crate::store::membership_authority_lists::record_list(
        &mut tx,
        channel_id,
        event.id.as_bytes(),
        list_created_at,
        &list.members,
        &ListRecord {
            removed: &removed,
            blocked: &blocked,
            // An upgrade naming another key leaves the owner's list live in
            // the owner's own coordinate, where nothing but the owner's next
            // list replaces it. It stands in for a handoff list: served,
            // kept, and protected from deletion, because a reader pinned to
            // the channel's creator finds the authority through it.
            handoff: match &change {
                AuthorityChange::HandedOff { .. } => true,
                AuthorityChange::Upgraded => matches!(
                    &list.next_authority,
                    Some(NextAuthority::Key(next)) if *next != event.pubkey.to_hex()
                ),
                AuthorityChange::None => false,
            },
        },
    )
    .await?;

    // The change itself, in the same transaction as the list that makes it.
    let (authority, resigned) = match &change {
        AuthorityChange::None => (Some(signer.to_vec()), Vec::new()),
        AuthorityChange::Upgraded | AuthorityChange::HandedOff { to: Some(_) } => {
            let next = match &list.next_authority {
                Some(NextAuthority::Key(next)) => hex::decode(next)
                    .map_err(|_| DbError::InvalidData("next authority is not a hex key".into()))?,
                _ => return Err(DbError::InvalidData("authority change has no key".into())),
            };
            set_authority(&mut tx, channel_id, Some(&next)).await?;
            if change == AuthorityChange::Upgraded {
                retire_relay_member_list(&mut tx, channel_id, &relay).await?;
            }
            let resigned = resign_group_state(&mut tx, channel_id, &policy, false).await?;
            (Some(next), resigned)
        }
        AuthorityChange::HandedOff { to: None } => {
            set_authority(&mut tx, channel_id, None).await?;
            // Pending requests were the old authority's to decide. They go as if
            // withdrawn, in the same step.
            drop_pending_requests(&mut tx, channel_id).await?;
            let resigned = resign_group_state(&mut tx, channel_id, &policy, true).await?;
            (None, resigned)
        }
    };
    tx.commit().await?;

    Ok(AuthorityListWrite::Applied(Box::new(
        AppliedAuthorityList {
            stored,
            channel_type: sealed.channel_type.as_str().to_owned(),
            creator: sealed.creator.to_bytes().to_vec(),
            changes,
            workflows_disabled,
            change,
            authority,
            resigned,
        },
    )))
}

/// The generic outbox kind of the follow-up that re-signs a channel's
/// discovery events (kinds 39000 to 39002) after a committed membership change:
/// an authority list's, or an ordinary kind:9000 or kind:9001.
pub const AUTHORITY_DISCOVERY_KIND: &str = "authority_discovery";

/// Claims allowed before the follow-up fails as exhausted: with the worker's
/// backoff (one second up to five minutes) about an hour of retries.
pub const AUTHORITY_DISCOVERY_ATTEMPTS: i32 = 16;

/// How long the follow-up waits before its first claim, so the inline refresh
/// that follows the commit normally runs first and the worker finds it done.
pub const AUTHORITY_DISCOVERY_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// Queue, in `tx` (the membership change's own transaction), the durable
/// follow-up that re-signs `channel_id`'s discovery events from its roster.
/// The relay re-signs them after the commit, best effort; a refresh that fails
/// (or a relay that stops) is still done by the worker of
/// [`AUTHORITY_DISCOVERY_KIND`], which skips what the inline refresh already
/// did.
pub(crate) async fn queue_discovery_refresh(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
) -> Result<()> {
    crate::outbox::enqueue_in_transaction(
        tx,
        &crate::outbox::NewOutboxItem {
            channel_id: Some(channel_id),
            kind: AUTHORITY_DISCOVERY_KIND,
            dedup_key: None,
            payload: &serde_json::json!({}),
            max_attempts: AUTHORITY_DISCOVERY_ATTEMPTS,
            run_after: AUTHORITY_DISCOVERY_GRACE,
            expires_after: None,
        },
    )
    .await?;
    Ok(())
}

/// The role `pubkey` holds in the channel's current membership, if it is an
/// active member.
async fn current_role(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<Option<MemberRole>> {
    let community_id = tx.community();
    // scope-lint: roster: the signer's standing counts whatever its role, writers included
    let role: Option<String> = sqlx::query_scalar(
        "SELECT role::text FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND removed_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?;
    role.map(|role| {
        role.parse::<MemberRole>()
            .map_err(|_| DbError::InvalidData(format!("invalid role in database: {role}")))
    })
    .transpose()
}

/// The position of the newest list the channel has accepted, of any signer:
/// the one a new list must be newer than, and the one the relay's own list
/// must be dated past. It is read from the kept lists, so it survives an
/// operator taking a kind:39002 down (NIP-MA, "Archive and deletion"): taking
/// it down changes no membership, and the next list must still be newer. A
/// superseded list is hard-deleted ([`crate::replaceable::hard_deletes_superseded`]),
/// but the kept lists hold each list's own `created_at`, so the newest is
/// still known. `relay_pubkey` is the relay's key, whose lists are in the
/// channel's order while it has no authority: its head is a keyed read of its
/// own coordinate. A channel whose lists predate the kept-lists rows falls
/// back to its authority's newest kind:39002, live or taken down.
pub(crate) async fn newest_member_list(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
    relay_pubkey: &[u8],
) -> Result<Option<ListHead>> {
    let head: Option<(DateTime<Utc>, Vec<u8>)> = sqlx::query_as(
        "SELECT created_at, id FROM ( \
           (SELECT created_at, id FROM events \
            WHERE community_id = $1 AND kind = 39002 AND pubkey = $3 \
              AND channel_id = $2 \
            ORDER BY created_at DESC, id ASC LIMIT 1) \
           UNION ALL \
           (SELECT created_at, list_id FROM membership_authority_lists \
            WHERE community_id = $1 AND channel_id = $2 \
            ORDER BY created_at DESC, list_id ASC LIMIT 1) \
           UNION ALL \
           (SELECT e.created_at, e.id FROM channels c \
            JOIN events e ON e.community_id = c.community_id AND e.kind = 39002 \
                         AND e.pubkey = c.membership_authority AND e.channel_id = c.id \
            WHERE c.community_id = $1 AND c.id = $2 \
              AND NOT EXISTS (SELECT 1 FROM membership_authority_lists k \
                              WHERE k.community_id = $1 AND k.channel_id = $2) \
            ORDER BY e.created_at DESC, e.id ASC LIMIT 1) \
         ) heads ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(relay_pubkey)
    .fetch_optional(conn)
    .await?;
    head.map(|(created_at, id)| {
        Ok(ListHead {
            created_at: u64::try_from(created_at.timestamp())
                .map_err(|_| DbError::InvalidTimestamp(created_at.timestamp()))?,
            id: EventId::from_slice(&id)
                .map_err(|_| DbError::InvalidData("stored list id is not 32 bytes".into()))?,
        })
    })
    .transpose()
}

/// The id of the signer's live kind:39002 for the channel, which a newer list
/// from the same key replaces.
async fn signer_live_list(
    tx: &mut crate::CommunityTx,
    kind: i32,
    signer: &[u8],
    channel_id: Uuid,
) -> Result<Option<Vec<u8>>> {
    let (head_sql, _) = crate::replaceable::replacement_sql(
        true,
        crate::replaceable::hard_deletes_superseded(kind),
    );
    // scope-lint: manual: replacement_sql head read: events WHERE community_id = $1 (replacement_scope!)
    let head: Option<(DateTime<Utc>, Vec<u8>)> = sqlx::query_as(head_sql)
        .bind(tx.community().as_uuid())
        .bind(kind)
        .bind(signer)
        .bind(channel_id)
        .fetch_optional(tx.conn())
        .await?;
    Ok(head.map(|(_, id)| id))
}

/// Whether the channel's kept lists include `list_id`: a list resent after it
/// was accepted, whether it is the current list or a handoff list.
async fn list_is_kept(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    list_id: &[u8],
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2 AND list_id = $3)",
    )
    .bind(tx.community().as_uuid())
    .bind(channel_id)
    .bind(list_id)
    .fetch_one(tx.conn())
    .await?)
}

/// Make the channel's active `channel_members` rows exactly `members`: add the
/// people it names, change roles, and soft-delete the rest, as kind:9001 does
/// so their history stays. Each removal records `list_id`, the list that
/// made it, so a reader of the list can tell this list's removals from an
/// earlier one's. Returns what changed. A list that matches the rows writes
/// nothing.
async fn write_membership(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    authority: &[u8],
    list_id: &[u8],
    members: &BTreeMap<String, MemberRole>,
) -> Result<AuthorityListChanges> {
    let community_id = tx.community();
    // scope-lint: roster: the list is the whole roster, writers included
    let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT pubkey, role::text FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND removed_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_all(tx.conn())
    .await?;
    let mut active: BTreeMap<Vec<u8>, MemberRole> = BTreeMap::new();
    for (pubkey, role) in rows {
        let role = role
            .parse::<MemberRole>()
            .map_err(|_| DbError::InvalidData(format!("invalid role in database: {role}")))?;
        active.insert(pubkey, role);
    }

    let mut changes = AuthorityListChanges::default();
    let mut writes: Vec<(Vec<u8>, &'static str)> = Vec::new();
    for (key, role) in members {
        let pubkey = hex::decode(key)
            .map_err(|_| DbError::InvalidData("list member is not a hex key".into()))?;
        match active.remove(&pubkey) {
            None => {
                writes.push((pubkey.clone(), role.as_str()));
                changes.added.push((pubkey, *role));
            }
            Some(current) if current != *role => {
                writes.push((pubkey.clone(), role.as_str()));
                changes.role_changed.push(RoleChange {
                    pubkey,
                    from: current,
                    to: *role,
                });
            }
            Some(_) => {}
        }
    }
    // What the list did not name is what it drops.
    changes.removed = active.into_iter().collect();

    if !writes.is_empty() {
        let (keys, roles): (Vec<Vec<u8>>, Vec<&str>) = writes.into_iter().unzip();
        sqlx::query(UPSERT_MEMBERS_SQL)
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .bind(&keys)
            .bind(&roles)
            .bind(authority)
            .execute(tx.conn())
            .await?;
    }
    if !changes.removed.is_empty() {
        let dropped: Vec<&[u8]> = changes
            .removed
            .iter()
            .map(|(pubkey, _)| pubkey.as_slice())
            .collect();
        // scope-lint: roster: a removal applies to any active member, writers included
        sqlx::query(
            "UPDATE channel_members \
             SET removed_at = clock_timestamp(), sync_modified_at = clock_timestamp(), \
                 removed_by = $1, removed_by_event = $5 \
             WHERE community_id = $2 AND channel_id = $3 AND pubkey = ANY($4) AND removed_at IS NULL",
        )
        .bind(authority)
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(&dropped)
        .bind(list_id)
        .execute(tx.conn())
        .await?;
    }
    Ok(changes)
}

/// A reader's grant to read a channel's member list (kind:39002) without
/// reading the channel (NIP-MA, "Who can read the list"). It rides the reader's
/// member-channel read ([`crate::channel_members::ChannelSet::list_grants`]),
/// apart from its memberships, so it never widens them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListGrant {
    /// The channel whose list it covers.
    pub channel: Uuid,
    /// The one list it covers, by its event id: a reader reads the lists its
    /// grants name and no other, so a replacement list is never returned to a
    /// reader the earlier one removed.
    pub list_id: Vec<u8>,
    /// Whether the reader holds it as the channel's authority (it reads each
    /// list the channel keeps that does not block it), rather than as a key a
    /// list names or removed. A key admitted only as an authority reads those
    /// alone.
    pub as_authority: bool,
}

/// The lists a user may read without reading their channels:
/// [`Db::member_list_grants`]. `$1` is the community, `$2` the user. Each row is
/// a live list as its channel (as `id`) and its list id. A reader's member-channel read selects the
/// same rows with its memberships (`channel_members::get_member_channels_read_at`), and the named
/// access lookup (`channel_members::get_named_access`) limits them to the channels it is asked about.
///
/// Both halves read the lists the channel keeps (`membership_authority_lists`,
/// one row for every live list a key besides the relay signed) and drop a list
/// that blocks the user (it names the user a writer, or removed it while one):
///
/// - the channels the user is the authority of, reached through the partial
///   index on channels with an authority, and every list of each;
/// - the lists that name the user or that removed it, reached through the
///   user's own membership rows. Only a key a list named or removed has a row
///   in its channel, so no other channel is looked at; an active member who is
///   not a writer reads the channel's lists through the channel and is left out.
///
/// No arm names `events`: this read is part of every reader's access lookup,
/// which must not wait on a lock on it. A list the channel keeps is a row of
/// `membership_authority_lists`, which holds the list's id, so the lists a
/// reader is granted are named by those rows alone, and the read of the lists
/// themselves (by id, from `events`) drops one that was taken down.
pub(crate) const MEMBER_LIST_GRANTS_SQL: &str =
    "SELECT h.channel_id AS id, h.list_id AS list_id, FALSE AS as_authority FROM channel_members m \
             JOIN membership_authority_lists h ON h.community_id = m.community_id \
               AND h.channel_id = m.channel_id \
             WHERE m.community_id = $1 AND m.pubkey = $2 \
               AND (m.removed_at IS NOT NULL OR m.role::text = 'writer') \
               AND ((h.readers_known AND NOT ($2 = ANY(h.blocked)) \
                     AND ($2 = ANY(h.members) OR $2 = ANY(h.removed))) \
                    OR (NOT h.readers_known AND m.removed_at IS NOT NULL \
                        AND m.removed_by_event = h.list_id AND m.role::text <> 'writer')) \
             UNION \
             SELECT h.channel_id AS id, h.list_id AS list_id, TRUE AS as_authority FROM channels c \
             JOIN membership_authority_lists h ON h.community_id = c.community_id \
               AND h.channel_id = c.id \
             WHERE c.community_id = $1 AND c.membership_authority = $2 AND c.deleted_at IS NULL \
               AND ((h.readers_known AND NOT ($2 = ANY(h.blocked))) \
                    OR (NOT h.readers_known AND NOT EXISTS ( \
                        SELECT 1 FROM channel_members w \
                        WHERE w.community_id = h.community_id AND w.channel_id = h.channel_id \
                          AND w.pubkey = $2 AND w.role::text = 'writer' \
                          AND (w.removed_at IS NULL OR w.removed_by_event = h.list_id))))";

/// A relay key for tests that call [`Db::apply_authority_list`] directly.
#[cfg(test)]
pub(crate) fn test_policy() -> AuthorityListPolicy<'static> {
    static KEYS: std::sync::OnceLock<nostr::Keys> = std::sync::OnceLock::new();
    AuthorityListPolicy {
        relay_keys: KEYS.get_or_init(nostr::Keys::generate),
        allow_upgrade: true,
        mentionable_groups: true,
    }
}

impl Db {
    /// Whether `key` is the membership authority of any live channel of the
    /// community: the one fact that lets a key that is not a community member
    /// publish and read its own channels' authority events (NIP-MA). Read from
    /// the writer, as an admission fence is.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "is_membership_authority", system = "postgresql")]
    pub async fn is_membership_authority(&self, scope: Scope, key: &[u8]) -> Result<bool> {
        let community = scope.home_key()?;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM channels \
             WHERE community_id = $1 AND membership_authority = $2 AND deleted_at IS NULL)",
        )
        .bind(community.as_uuid())
        .bind(key)
        .fetch_one(&self.pool)
        .await?)
    }

    /// The live channels, open or private, whose membership authority is the
    /// user: where a key that is no community member reads the channel's
    /// kind:39000 (NIP-MA). Follows the channel's current `membership_authority`,
    /// so after a handoff the outgoing key has none of them.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "authority_channels", system = "postgresql")]
    pub async fn authority_channels(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let Scope::User(community_id, user) = &scope else {
            return Err(DbError::InvalidData(
                "authority_channels needs a user scope".into(),
            ));
        };
        Ok(sqlx::query_scalar(
            "SELECT id FROM channels \
             WHERE community_id = $1 AND membership_authority = $2 AND deleted_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(user.to_bytes().as_slice())
        .fetch_all(&self.pool)
        .await?)
    }
}

impl Db {
    /// Which of `candidates` may read the list `list_id`, a list some key signed
    /// for the channel (NIP-MA, "Who can read the list"), without reading the
    /// channel: the channel's authority as it is now, a key the list names, and
    /// a key the list removed, except a key that is a `writer` on the list or
    /// that the list removed while it was one. A list the channel keeps no row
    /// for (the relay's own) has no such reader.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "member_list_readers", system = "postgresql")]
    pub async fn member_list_readers(
        &self,
        scope: Scope,
        list_id: &[u8],
        candidates: &[Vec<u8>],
    ) -> Result<Vec<Vec<u8>>> {
        let (community_id, channel_id) = scope.channel_key()?;
        let rows = sqlx::query_scalar(
            "SELECT cand.key FROM membership_authority_lists h \
             LEFT JOIN channels c ON c.community_id = h.community_id AND c.id = h.channel_id \
               AND c.deleted_at IS NULL \
             CROSS JOIN LATERAL unnest($4::bytea[]) AS cand(key) \
             WHERE h.community_id = $1 AND h.channel_id = $2 AND h.list_id = $3 \
               AND ((h.readers_known AND NOT (cand.key = ANY(h.blocked)) \
                     AND (cand.key = c.membership_authority OR cand.key = ANY(h.members) \
                          OR cand.key = ANY(h.removed))) \
                    OR (NOT h.readers_known \
                        AND NOT EXISTS (SELECT 1 FROM channel_members w \
                                        WHERE w.community_id = h.community_id \
                                          AND w.channel_id = h.channel_id \
                                          AND w.pubkey = cand.key AND w.role::text = 'writer' \
                                          AND (w.removed_at IS NULL \
                                               OR w.removed_by_event = h.list_id)) \
                        AND (cand.key = c.membership_authority \
                             OR EXISTS (SELECT 1 FROM channel_members r \
                                        WHERE r.community_id = h.community_id \
                                          AND r.channel_id = h.channel_id \
                                          AND r.pubkey = cand.key AND r.removed_at IS NOT NULL \
                                          AND r.removed_by_event = h.list_id))))",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(list_id)
        .bind(candidates)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// The lists (kind:39002) the user may read without reading their channel
    /// (NIP-MA, "Who can read the list"), in one query: of the channels the
    /// user is the authority of, every list unless it blocks the user; and any
    /// list that names the user or removed it, unless it blocks the user. A
    /// list blocks a key it names a `writer`, and a key it removed while one.
    ///
    /// The read of a list stays on its channel; no other kind of the channel is
    /// readable through it. Every other reader of a list is a member or reads
    /// an open channel, and gets it through the channel scope.
    /// A reader's own member-channel read carries the same grants
    /// ([`crate::channel_members::ChannelSet::list_grants`]); this is the
    /// stand-alone form.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "member_list_grants", system = "postgresql")]
    pub async fn member_list_grants(&self, scope: Scope) -> Result<Vec<ListGrant>> {
        let Scope::User(community_id, user) = &scope else {
            return Err(DbError::InvalidData(
                "member_list_grants needs a user scope".into(),
            ));
        };
        let rows: Vec<(Uuid, Vec<u8>, bool)> = sqlx::query_as(MEMBER_LIST_GRANTS_SQL)
            .bind(community_id.as_uuid())
            .bind(user.to_bytes().as_slice())
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(channel, list_id, as_authority)| ListGrant {
                channel,
                list_id,
                as_authority,
            })
            .collect())
    }

    /// Whether the event `list_id` is a list the channel keeps for a key that
    /// is not the relay: the current list of its authority, or a handoff list.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "is_authority_list", system = "postgresql")]
    pub async fn is_authority_list(&self, scope: Scope, list_id: &[u8]) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM membership_authority_lists \
             WHERE community_id = $1 AND channel_id = $2 AND list_id = $3)",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(list_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Whether `signer` has a live kind:39002 in the channel that the channel
    /// keeps as an authority's list (see [`Db::is_authority_list`]).
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "has_authority_list", system = "postgresql")]
    pub async fn has_authority_list(&self, scope: Scope, signer: &[u8]) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM events l \
             JOIN membership_authority_lists h ON h.community_id = l.community_id \
               AND h.channel_id = l.channel_id AND h.list_id = l.id \
             WHERE l.community_id = $1 AND l.channel_id = $2 AND l.kind = 39002 \
               AND l.pubkey = $3 AND l.deleted_at IS NULL)",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(signer)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Accept `event` as the membership authority's kind:39002 for the
    /// channel, make the channel's membership exactly the list and store it
    /// as the channel's current list, in one transaction. `now` is the
    /// relay's clock in Unix seconds, for the accept rule's future limit.
    ///
    /// The list must pass [`buzz_core::membership_authority::accept`] pinned
    /// to the channel's authority, id, community, type and creator, against
    /// the newest list the channel holds, of any signer. The event's signature is the caller's to check.
    /// An archived channel accepts a list; a deleted one does not. No relay
    /// policy applies to the adds and removals: the authority has the final
    /// say.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "apply_authority_list", system = "postgresql")]
    pub async fn apply_authority_list(
        &self,
        scope: Scope,
        event: &nostr::Event,
        now: u64,
        policy: AuthorityListPolicy<'_>,
    ) -> Result<AuthorityListWrite> {
        let (community_id, channel_id) = scope.channel_key()?;
        apply_authority_list(
            &self.pool,
            self.push_enqueue.clone(),
            community_id,
            channel_id,
            event,
            now,
            policy,
        )
        .await
    }
}
