//! Membership requests (NIP-MA): a kind:9000, 9001, 9021 or 9022 in a channel
//! with a membership authority is stored for the authority to decide, never
//! applied.
//!
//! The checks are the ones the same event meets in any channel, by the same
//! functions ([`channel_authz::decide_put_target`],
//! [`channel_authz::decide_remove_target`], [`channel_authz::decide_self_join`]),
//! with three differences the spec names. A kind:9000 or kind:9001 that names
//! several people is refused whole if any one of them is refused, and every
//! person is judged against the current list, not against the people the
//! request itself adds before them. A request that would change nothing gets
//! its `OK` and is not stored. And a community moderator's kind:9001 skips
//! the role checks (see [`is_community_moderator`]), since the authority
//! decides anyway.
//!
//! The decision runs once, under the channel's locks, in
//! [`buzz_db::Db::store_membership_request`]; everything that needs a read
//! (agents' add policies and delegation, who owns an agent) is read first and handed to it.

use std::collections::HashMap;
use std::sync::Arc;

use buzz_core::channel::MemberRole;
use buzz_core::kind::{KIND_NIP29_JOIN_REQUEST, KIND_NIP29_PUT_USER, KIND_NIP29_REMOVE_USER};
use buzz_core::membership_authority::decision::request_shape;
use buzz_core::{StoredEvent, TenantContext};
use buzz_db::channel::{ChannelJoinRole, ChannelRecord};
use buzz_db::membership_authority_requests::{LockedChannel, RequestVerdict, RequestWrite};
use buzz_db::Scope;
use nostr::Event;

use super::channel_authz::{self, PutChannel, RemoveTarget, SelfJoin};
use super::ingest::IngestError;
use super::moderation_authz::{authorize_moderation_action, ModerationAction, ModerationTarget};
use super::side_effects::PutUserReport;
use crate::state::AppState;

/// The `OK` message of a stored request. A client must read it as "stored",
/// not "applied".
/// The answer to a request that is stored, and to a retry of one still pending:
/// `pending:` and the id of the stored request, which is the one the authority
/// will decide and a decision names. (NIP-MA fixes only the prefix.) A retry
/// signed anew has an id of its own, so the id is how a client learns which
/// request its retry joined.
pub(crate) fn pending_message(stored: &nostr::EventId) -> String {
    format!("pending: {}", stored.to_hex())
}

/// Refusal for a key that already has the most pending requests the channel
/// allows.
const TOO_MANY_PENDING: &str = "rate-limited: too many pending requests in this channel";

/// Refusal when the roster changed under the request between the relay's reads
/// and its write, and a check that needed a read can't be made again.
const CHANGED: &str = "the channel's members changed while the request was checked; send it again";

/// How an accepted request ended.
pub(crate) enum Outcome {
    /// Stored as pending, or already stored (`inserted` is false).
    Pending {
        stored: Box<StoredEvent>,
        inserted: bool,
    },
    /// It would change nothing: answered, not stored.
    NoOp,
    /// The request is still pending, stored before: a resend after a lost
    /// receipt, or the same request signed again. Answered `pending:`, not
    /// stored again. Holds the id of the request already stored.
    AlreadyPending(nostr::EventId),
}

/// How many moderator lookups each community's requests have made, so a test
/// can show the lookup is made only when it can change the outcome.
#[cfg(test)]
pub(crate) static MODERATOR_LOOKUPS: std::sync::Mutex<
    Option<HashMap<buzz_core::CommunityId, usize>>,
> = std::sync::Mutex::new(None);

/// Whether `actor` is a community moderator: a key the community moderation
/// authorization accepts for resolving reports, the check a kind:9044 meets.
/// Nothing else is asked of it, so it is the one answer both gates give.
///
/// It reads the community's roster, so a caller asks only when the answer can
/// change the outcome.
pub(crate) async fn is_community_moderator(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    actor: &[u8],
) -> Result<bool, IngestError> {
    #[cfg(test)]
    {
        let mut lookups = MODERATOR_LOOKUPS.lock().expect("lookup counter");
        *lookups
            .get_or_insert_with(HashMap::new)
            .entry(tenant.community())
            .or_default() += 1;
    }
    match authorize_moderation_action(
        tenant,
        state,
        actor,
        None,
        ModerationTarget::None,
        ModerationAction::ResolveReport,
    )
    .await
    {
        Ok(_) => Ok(true),
        // A failed read is not a refusal of the person.
        Err(error) if error.downcast_ref::<buzz_db::DbError>().is_some() => Err(
            IngestError::Internal("error: membership request failed".into()),
        ),
        Err(_) => Ok(false),
    }
}

/// Store `event`, a request in `channel`, for the authority to decide.
///
/// `moderator` is what the caller already learned of whether the sender is a
/// community moderator, if it asked.
pub(crate) async fn store(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    channel: &ChannelRecord,
    moderator: Option<bool>,
) -> Result<Outcome, IngestError> {
    let kind = u32::from(event.kind.as_u16());
    let actor = event.pubkey.to_bytes().to_vec();
    let rejected = |reason: String| IngestError::Rejected(format!("invalid: {reason}"));
    let internal = |error: buzz_db::DbError| {
        IngestError::Internal(format!(
            "error: membership request failed: {}",
            error.kind()
        ))
    };
    let group = super::groups::is_group(&channel.channel_type);

    // The people the request names, each with the role a kind:9000 asks for:
    // the set a decision on it will be checked against, and what a resend of
    // the request is compared by, from the one reading all three use.
    let targets: Vec<(Vec<u8>, Option<MemberRole>)> = request_shape(event)
        .map_err(|e| rejected(e.to_string()))?
        .into_iter()
        .map(|(key, role)| (key.to_vec(), role))
        .collect();

    // Reads the decision needs, made before the locks: the agent add policy
    // and delegation refusals of the people a kind:9000 names, and for a
    // group everyone's agent owner.
    let keys: Vec<Vec<u8>> = if matches!(kind, KIND_NIP29_PUT_USER | KIND_NIP29_JOIN_REQUEST) {
        targets.iter().map(|(key, _)| key.clone()).collect()
    } else {
        Vec::new()
    };
    let invite_refusals = state
        .db
        .channel_invite_refusals(Scope::Home(tenant.community()), &keys, &actor)
        .await
        .map_err(internal)?;
    let policies = if group {
        state
            .db
            .get_agent_channel_policies(Scope::Home(tenant.community()), &keys)
            .await
            .map_err(internal)?
    } else {
        HashMap::new()
    };
    // A removal by someone who is not an owner or admin needs to know whether
    // they own the agent they are removing, and a removal of an owner by
    // anyone but an owner needs to know whether they are its verified owner.
    // A community moderator's removal skips these checks, so it needs none of
    // the reads.
    let mut agent_owner: HashMap<Vec<u8>, bool> = HashMap::new();
    let mut verified_owner: HashMap<Vec<u8>, bool> = HashMap::new();
    let mut moderator = moderator;
    if kind == KIND_NIP29_REMOVE_USER && moderator != Some(true) {
        let roster = state
            .db
            .get_members_for_event_write(Scope::Channel(tenant.community(), channel.id))
            .await
            .map_err(internal)?;
        let mut refused = false;
        for (key, _) in &targets {
            match channel_authz::decide_remove_target(&roster, &actor, key) {
                Ok(RemoveTarget::Allow) => {}
                Ok(RemoveTarget::CheckAgentOwner) => {
                    let owns = super::side_effects::has_agent_removal_authority(
                        state,
                        tenant.community(),
                        key,
                        &actor,
                    )
                    .await
                    .map_err(|_| {
                        IngestError::Internal("error: membership request failed".into())
                    })?;
                    refused |= !owns;
                    agent_owner.insert(key.clone(), owns);
                }
                Ok(RemoveTarget::CheckOwnsOwnerAgent) => {
                    let owns = state
                        .db
                        .is_agent_owner(Scope::Home(tenant.community()), key, &actor)
                        .await
                        .map_err(internal)?;
                    refused |= !owns;
                    verified_owner.insert(key.clone(), owns);
                }
                Err(_) => refused = true,
            }
        }
        // The moderator lookup is made only when the ordinary checks would
        // refuse the request, so a member's removal costs nothing more.
        if refused && moderator.is_none() {
            moderator = Some(is_community_moderator(tenant, state, &actor).await?);
        }
    }
    let removal = Removal {
        agent_owner,
        verified_owner,
        moderator: moderator == Some(true),
    };

    let cap = state.config.membership_authority_max_pending_per_key;
    let write = state
        .db
        .store_membership_request(
            Scope::Channel(tenant.community(), channel.id),
            event,
            cap,
            move |locked| {
                decide(
                    kind,
                    &actor,
                    &targets,
                    &policies,
                    &invite_refusals,
                    &removal,
                    locked,
                )
            },
        )
        .await
        .map_err(internal)?;
    match write {
        RequestWrite::Stored(stored) => Ok(Outcome::Pending {
            stored,
            inserted: true,
        }),
        RequestWrite::Duplicate(stored) => Ok(Outcome::Pending {
            stored,
            inserted: false,
        }),
        RequestWrite::Pending(stored) => Ok(Outcome::AlreadyPending(stored.event.id)),
        RequestWrite::NoOp => Ok(Outcome::NoOp),
        RequestWrite::Refused(reason) => Err(rejected(reason)),
        RequestWrite::Capped => Err(IngestError::Rejected(TOO_MANY_PENDING.into())),
        RequestWrite::NotAuthorityChannel => {
            Err(IngestError::Rejected("invalid: channel not found".into()))
        }
        RequestWrite::Archived => Err(IngestError::Rejected("invalid: channel is archived".into())),
    }
}

/// What a kind:9001's checks need that the locks don't give.
struct Removal {
    /// Whether the sender owns each agent it removes, read for those whose
    /// removal turns on it.
    agent_owner: HashMap<Vec<u8>, bool>,
    /// Whether the sender is the verified owner, not a delegate, of each
    /// agent that holds the owner role.
    verified_owner: HashMap<Vec<u8>, bool>,
    /// The sender is a community moderator, so the role checks are skipped.
    moderator: bool,
}

/// The checks of one request against the channel as it stands under the
/// locks. `Err` is the reason it is refused.
fn decide(
    kind: u32,
    actor: &[u8],
    targets: &[(Vec<u8>, Option<MemberRole>)],
    policies: &HashMap<Vec<u8>, (String, Option<Vec<u8>>)>,
    invite_refusals: &HashMap<Vec<u8>, &'static str>,
    removal: &Removal,
    locked: &LockedChannel,
) -> Result<RequestVerdict, String> {
    let members = &locked.roster;
    let channel = &locked.channel;
    let active = |key: &[u8]| members.iter().find(|member| member.pubkey == key);
    // A group's people-only rule reads the target's recorded agent owner.
    let group_owner = |key: &[u8]| policies.get(key).and_then(|(_, owner)| owner.as_deref());
    let refusal = |key: &[u8]| invite_refusals.get(key).copied();
    let put_channel = PutChannel {
        visibility: &channel.visibility,
        join_role: ChannelJoinRole::parse_fail_closed(&channel.join_role),
        admin_adds: channel.admin_adds,
        group: super::groups::is_group(&channel.channel_type),
    };
    match kind {
        KIND_NIP29_JOIN_REQUEST => {
            match channel_authz::decide_self_join(
                &channel.visibility,
                channel.archived_at.is_some(),
                channel.admin_adds,
                active(actor).is_some(),
            )
            .map_err(|refusal| refusal.to_string())?
            {
                // The ordinary join gives an active member the same answer
                // and changes nothing.
                SelfJoin::AlreadyMember => Ok(RequestVerdict::NoOp),
                SelfJoin::May => {
                    channel_authz::decide_put_target(
                        &put_channel,
                        members,
                        actor,
                        actor,
                        None,
                        group_owner(actor),
                        refusal(actor),
                    )?;
                    Ok(RequestVerdict::Store)
                }
            }
        }
        KIND_NIP29_PUT_USER => {
            let mut report = PutUserReport::default();
            let mut changes = false;
            let mut refused = Vec::new();
            for (key, requested) in targets {
                match channel_authz::decide_put_target(
                    &put_channel,
                    members,
                    actor,
                    key,
                    *requested,
                    group_owner(key),
                    refusal(key),
                ) {
                    Ok(role) => {
                        changes |= active(key).is_none_or(|member| member.role != role.as_str());
                    }
                    Err(reason) => {
                        report.reject(key, reason.clone());
                        refused.push(reason);
                    }
                }
            }
            // Refused whole when any one person is, with the bare reason for
            // a request that names one.
            match (refused.as_slice(), targets.len()) {
                ([], _) => Ok(if changes {
                    RequestVerdict::Store
                } else {
                    RequestVerdict::NoOp
                }),
                ([reason], 1) => Err(reason.clone()),
                _ => Err(report.message()),
            }
        }
        KIND_NIP29_REMOVE_USER => {
            let mut report = PutUserReport::default();
            let mut refused = Vec::new();
            for (key, _) in targets {
                // A community moderator's removal is stored whatever the
                // sender's role, the target's included: the authority decides.
                if removal.moderator {
                    continue;
                }
                let reason = match channel_authz::decide_remove_target(members, actor, key) {
                    Ok(RemoveTarget::Allow) => continue,
                    Ok(
                        check @ (RemoveTarget::CheckAgentOwner | RemoveTarget::CheckOwnsOwnerAgent),
                    ) => {
                        let owns = if check == RemoveTarget::CheckAgentOwner {
                            &removal.agent_owner
                        } else {
                            &removal.verified_owner
                        };
                        match owns.get(key) {
                            Some(true) => continue,
                            Some(false) => {
                                channel_authz::ChannelAuthzError::ActorNotAuthorized.to_string()
                            }
                            None => CHANGED.to_owned(),
                        }
                    }
                    Err(denied) => denied.to_string(),
                };
                report.reject(key, reason.clone());
                refused.push(reason);
            }
            match (refused.as_slice(), targets.len()) {
                ([], _) => {}
                ([reason], 1) => return Err(reason.clone()),
                _ => return Err(report.message()),
            }
            // Everyone it names is already off the list: nothing to decide.
            Ok(if targets.iter().all(|(key, _)| active(key).is_none()) {
                RequestVerdict::NoOp
            } else {
                RequestVerdict::Store
            })
        }
        _ => {
            // A leave, which only the person themselves can send.
            if active(actor).is_none() {
                return Ok(RequestVerdict::NoOp);
            }
            channel_authz::decide_remove_target(members, actor, actor)
                .map_err(|denied| denied.to_string())?;
            Ok(RequestVerdict::Store)
        }
    }
}
