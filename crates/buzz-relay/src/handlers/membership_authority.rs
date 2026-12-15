//! Membership authority rules (NIP-MA, `docs/nips/NIP-MA.md`).
//!
//! A channel can name one key, its membership authority, when it is created,
//! or be given one later by an owner's upgrade list. Only that key's member
//! list (kind:39002) sets the channel's membership, so every other path that
//! would add or remove someone is refused here or in `buzz-db`. The authority
//! can hand the channel to another key or back to the relay with a list that
//! names the next one. Every rule keys on the stored
//! `channels.membership_authority` column, never on the
//! `BUZZ_MEMBERSHIP_AUTHORITY_ENABLED` flag: the flag gates only whether a
//! channel may be given an authority (a create that names one, an upgrade),
//! and turning it off never unseals an existing channel or blocks a handoff.

use std::sync::Arc;

use buzz_core::channel::ChannelType;
use buzz_core::membership_authority::decision::{parse_decision, Decision};
use buzz_core::membership_authority::{is_lower_hex_key, MEMBERSHIP_AUTHORITY_TAG};
use buzz_core::TenantContext;
use buzz_db::membership_authority::{AuthorityListWrite, ChangeRefusal};
use buzz_db::membership_authority_requests::DecisionWrite;
use nostr::{Event, PublicKey};
use uuid::Uuid;

use super::event::deliver_persistent_event;
use super::ingest::{IngestError, IngestResult};
use crate::state::AppState;

/// What a key admitted only as a channel's named membership authority is told
/// when it tries anything else: what any non-member is told.
pub(crate) const NOT_A_RELAY_MEMBER: &str = "restricted: not a relay member";

/// The kinds a key that is no community member may publish as the named
/// authority of a channel (NIP-MA): the channel's member list and its decisions
/// on membership requests. The routing of each limits it to a channel the
/// signer is the authority of.
pub(crate) fn authority_only_may_write(kind: u32) -> bool {
    matches!(
        kind,
        buzz_core::kind::KIND_NIP29_GROUP_MEMBERS | buzz_core::kind::KIND_NIP29_REQUEST_DECISION
    )
}

/// The kinds a key that is no community member may read as the named authority
/// of a channel: the channel's metadata (it needs it to sign a list), its member
/// list, its pending requests and its own kind:9023 decisions, which it reads
/// back to know what it decided. What it reads of them is limited to its own
/// channels by the grants, since it has no channel access of its own, and a
/// decision is further limited to the ones it signed: the read's SQL matches
/// the reader's own pubkey in the channels it is the live authority of, so a
/// filter need not name any author.
pub(crate) fn authority_only_may_read(kind: u32) -> bool {
    matches!(
        kind,
        buzz_core::kind::KIND_NIP29_GROUP_METADATA
            | buzz_core::kind::KIND_NIP29_GROUP_MEMBERS
            | buzz_core::kind::KIND_NIP29_REQUEST_DECISION
    ) || buzz_core::membership_authority::decision::is_request_kind(kind)
}

/// What a key admitted only as a channel's named authority is told when a read
/// is more than a plain filter of the kinds its grant covers.
pub(crate) const AUTHORITY_READS_PLAIN_ONLY: &str = "restricted: membership authority access allows plain reads of its channel's authority kinds only";

/// The members of a plain filter as raw JSON: NIP-01's own (`ids`, `authors`,
/// `kinds`, `since`, `until`, `limit`, `#<letter>`) and the two that only shape
/// a plain read (`consistency`, `before_id`). Anything else (a feed, a thread,
/// a search, an artifact, effective-edit, a git read, and whatever mode is
/// added later) dispatches before the grants are resolved and reads past them,
/// so it is refused by default.
fn is_plain_raw_filter(raw: &serde_json::Value) -> bool {
    raw.as_object().is_some_and(|filter| {
        filter.keys().all(|key| {
            matches!(
                key.as_str(),
                "ids"
                    | "authors"
                    | "kinds"
                    | "since"
                    | "until"
                    | "limit"
                    | "consistency"
                    | "before_id"
            ) || key
                .strip_prefix('#')
                .is_some_and(|tag| tag.len() == 1 && tag.chars().all(|c| c.is_ascii_alphabetic()))
        })
    })
}

/// Whether every filter is a plain read of kinds [`authority_only_may_read`]
/// allows, and names some. The one gate of an authority-only read: the REQ and
/// COUNT paths ask it of the typed filter (a `search` and a channel-name lookup,
/// which reads any listed channel without asking the grants, are the modes a
/// typed filter can carry), the HTTP routes of the raw one
/// ([`authority_only_may_read_raw`]).
pub(crate) fn authority_only_may_read_filter(filter: &nostr::Filter) -> bool {
    filter.search.is_none()
        && !buzz_core::channel_lookup::has_marker(filter)
        && filter.kinds.as_ref().is_some_and(|kinds| {
            !kinds.is_empty()
                && kinds
                    .iter()
                    .all(|kind| authority_only_may_read(u32::from(kind.as_u16())))
        })
}

/// [`authority_only_may_read_filter`] for a filter as raw JSON, as the HTTP
/// routes see it before they route on what it names: a plain filter, of kinds
/// the grant covers.
pub(crate) fn authority_only_may_read_raw(raw: &serde_json::Value) -> bool {
    is_plain_raw_filter(raw)
        && raw
            .get("kinds")
            .and_then(|kinds| kinds.as_array())
            .is_some_and(|kinds| {
                !kinds.is_empty()
                    && kinds.iter().all(|kind| {
                        kind.as_u64()
                            .and_then(|kind| u32::try_from(kind).ok())
                            .is_some_and(authority_only_may_read)
                    })
            })
}

/// Refusal for a kind:9007 that names an authority and also names members.
pub(crate) const CREATE_WITH_MEMBERS: &str = "a channel with a membership authority starts with \
     no members; its authority publishes the member list";

/// Refusal for a kind:9002 that carries `membership_authority`. A channel's
/// authority changes only by a list (an upgrade, a handoff), never by a
/// settings event.
pub(crate) const AUTHORITY_IMMUTABLE: &str =
    "a channel's membership authority can't be changed by a settings event";

/// Refusal for a kind:5 or kind:9005 that targets a member list a membership
/// authority signed: a channel's current list, or a handoff list the relay
/// still serves. Such a list is replaced by a newer one from its signer, never
/// removed: deleting it would leave the channel with no list for clients to
/// follow, or a reader that missed a handoff with no way to find it.
pub(crate) const MEMBER_LIST_UNDELETABLE: &str =
    "a membership authority's member list can't be deleted";

/// Refuses a deletion aimed at `target` when it is a member list that
/// `channel` keeps for a key besides the relay, whichever key is the
/// channel's authority now and whether or not it has one. Any other event
/// passes. Callers run it after they have decided the sender may delete the
/// target, so the refusal reveals nothing a sender without authority could not
/// already see.
pub(crate) async fn refuse_member_list_deletion(
    state: &crate::state::AppState,
    community: buzz_core::CommunityId,
    target: &buzz_core::StoredEvent,
) -> anyhow::Result<()> {
    let Some(channel) = target
        .channel_id
        .filter(|_| event_kind(&target.event) == buzz_core::kind::KIND_NIP29_GROUP_MEMBERS)
    else {
        return Ok(());
    };
    if state
        .db
        .is_authority_list(
            buzz_db::Scope::Channel(community, channel),
            target.event.id.as_bytes(),
        )
        .await?
    {
        anyhow::bail!(MEMBER_LIST_UNDELETABLE);
    }
    Ok(())
}

/// [`refuse_member_list_deletion`] for a deletion by coordinate: a kind:5 whose
/// `a` tag names `signer`'s kind:39002 for `channel`.
pub(crate) async fn refuse_member_list_coordinate_deletion(
    state: &crate::state::AppState,
    community: buzz_core::CommunityId,
    channel: Option<uuid::Uuid>,
    signer: &[u8],
) -> anyhow::Result<()> {
    let Some(channel) = channel else {
        return Ok(());
    };
    if state
        .db
        .has_authority_list(buzz_db::Scope::Channel(community, channel), signer)
        .await?
    {
        anyhow::bail!(MEMBER_LIST_UNDELETABLE);
    }
    Ok(())
}

fn event_kind(event: &Event) -> u32 {
    u32::from(event.kind.as_u16())
}

/// Refusal for a kind:9005 that targets a request the authority has not yet
/// decided. Only its requester can take a pending request back, with a
/// kind:5: a channel admin removing it would decide it unseen.
pub(crate) const PENDING_REQUEST_UNREMOVABLE: &str =
    "a pending membership request can't be removed";

/// Refusal for a kind:5 or kind:9005 that targets a request the authority
/// has decided, or a decision. The relay keeps both for the life of the
/// channel. (NIP-MA forbids only removing a pending request; refusing these
/// too is this relay's reading of "keeps a request and its decision".)
pub(crate) const REQUEST_RECORD_UNDELETABLE: &str =
    "a decided membership request and its decision can't be deleted";

/// Refusal for a kind:5 by anyone but the requester of a pending request: an
/// agent's owner may delete the agent's events, but the request is the
/// requester's to take back, not its owner's.
pub(crate) const WITHDRAWAL_NOT_BY_REQUESTER: &str =
    "only the requester can withdraw a pending membership request";

/// Who asks to delete a request record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestRecordDeleter {
    /// A kind:5. The deletion path has already established that the sender may
    /// delete the target (its author, or its agent's owner); a pending request
    /// is taken back only by the key that stored it.
    Author,
    /// A kind:9005 by a channel admin.
    Admin,
}

/// The request-record rules for deleting `target`, in the channel it was
/// stored in:
///
/// - a kind:9023 decision is never deleted;
/// - a decided request is never deleted;
/// - a pending request is deleted only by its requester: the key stored with
///   it, which must be `actor` ([`RequestRecordDeleter::Author`]).
///
/// Any other event, and a request that has no row (it was withdrawn, or the
/// channel has no membership authority and keeps no rows), pass. Callers run
/// it after they have decided the sender may delete the target.
pub(crate) async fn refuse_request_record_deletion(
    state: &AppState,
    community: buzz_core::CommunityId,
    target: &buzz_core::StoredEvent,
    by: RequestRecordDeleter,
    actor: &[u8],
) -> anyhow::Result<()> {
    use buzz_core::membership_authority::decision::is_request_kind;
    let kind = u32::from(target.event.kind.as_u16());
    let is_decision = kind == buzz_core::kind::KIND_NIP29_REQUEST_DECISION;
    let Some(channel) = target
        .channel_id
        .filter(|_| is_decision || is_request_kind(kind))
    else {
        return Ok(());
    };
    if is_decision {
        anyhow::bail!(REQUEST_RECORD_UNDELETABLE);
    }
    match state
        .db
        .get_membership_request(
            buzz_db::Scope::Channel(community, channel),
            target.event.id.as_bytes(),
        )
        .await?
    {
        None => Ok(()),
        Some(request) if request.decided => anyhow::bail!(REQUEST_RECORD_UNDELETABLE),
        Some(_) if by == RequestRecordDeleter::Admin => {
            anyhow::bail!(PENDING_REQUEST_UNREMOVABLE)
        }
        Some(request) if request.pubkey.as_slice() != actor => {
            anyhow::bail!(WITHDRAWAL_NOT_BY_REQUESTER)
        }
        Some(_) => Ok(()),
    }
}

/// Whether `actor` withdraws its own pending request by deleting `target`:
/// the request is `actor`'s own and still pending (only a channel with a
/// membership authority has such a request). Such a deletion needs no channel membership, since a
/// request that waits for the authority may outlive the requester's access
/// (it can be removed from a private channel while its request stands).
pub(crate) async fn is_own_pending_request(
    state: &AppState,
    community: buzz_core::CommunityId,
    target: &buzz_core::StoredEvent,
    actor: &[u8],
) -> anyhow::Result<bool> {
    let kind = u32::from(target.event.kind.as_u16());
    let Some(channel) = target
        .channel_id
        .filter(|_| buzz_core::membership_authority::decision::is_request_kind(kind))
    else {
        return Ok(false);
    };
    if target.event.pubkey.to_bytes().as_slice() != actor {
        return Ok(false);
    }
    Ok(state
        .db
        .get_membership_request(
            buzz_db::Scope::Channel(community, channel),
            target.event.id.as_bytes(),
        )
        .await?
        .is_some_and(|request| !request.decided))
}

/// Whether a kind:5 naming `targets` takes back only its sender's own pending
/// requests: every target is one. A kind:5 that names anything else too (an
/// ordinary message, another person's request) faces the channel's membership
/// gate for the whole event, so the withdrawal can't carry it past the gate.
/// (Ingest takes one target per kind:5 today; this keeps the gate right if
/// that changes.)
pub(crate) async fn withdraws_only_own_requests(
    state: &AppState,
    community: buzz_core::CommunityId,
    targets: &[buzz_core::StoredEvent],
    actor: &[u8],
) -> anyhow::Result<bool> {
    if targets.is_empty() {
        return Ok(false);
    }
    for target in targets {
        if !is_own_pending_request(state, community, target, actor).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The refusal for every kind:39002 that is not an accepted authority list.
/// It is the answer a client has always got for the relay's own kind.
const RELAY_ONLY: &str = "restricted: relay-only kind";

/// The channel a client-submitted kind:39002 is the member list of, when it is
/// a list this relay may take for a live channel of this community: one its
/// membership authority signed (an ordinary list, or a handoff), or one that
/// names an authority for a channel that has none, which an owner signs to
/// give the channel one (an upgrade) and which only a relay with
/// `BUZZ_MEMBERSHIP_AUTHORITY_ENABLED` takes. Any other kind:39002 (an ordinary
/// channel's without that tag, another signer's, a missing or deleted channel's,
/// one without exactly one `d` tag) is refused with `restricted: relay-only
/// kind`, as before.
///
/// This only routes the event. The list itself is judged by
/// [`buzz_core::membership_authority::accept`] against the stored lists, and
/// the upgrade's signer against the channel's roster, under the channel's
/// locks, in [`accept_list`].
pub(crate) async fn list_channel(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
) -> Result<Uuid, IngestError> {
    let refuse = || IngestError::Rejected(RELAY_ONLY.into());
    let mut d_tags = event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == "d");
    let (Some(d_tag), None) = (d_tags.next(), d_tags.next()) else {
        return Err(refuse());
    };
    let channel_id = d_tag
        .content()
        .and_then(|value| value.parse::<Uuid>().ok())
        .ok_or_else(refuse)?;
    let names_an_authority = || {
        event
            .tags
            .iter()
            .any(|tag| tag.kind().to_string() == MEMBERSHIP_AUTHORITY_TAG)
    };
    let Some(channel) = super::ingest::load_channel_for_write(tenant, state, channel_id).await?
    else {
        return Err(refuse());
    };
    if channel.membership_authority_key() == Some(event.pubkey) {
        return Ok(channel_id);
    }
    // A channel with none: only an upgrade is a list it takes, and an
    // ordinary channel's list is cheap to turn away without a read of its
    // roster.
    if channel.membership_authority.is_none()
        && state.config.membership_authority_enabled
        && names_an_authority()
    {
        return Ok(channel_id);
    }
    // A list the channel already accepted and keeps (a handoff, or an upgrade
    // naming another key) was signed by a key that is no longer the channel's
    // authority, so its resend, after an `OK` that was lost, would be turned
    // away here. The same event id is the same list: route it, and
    // [`accept_list`] answers it as the duplicate it is, changing nothing.
    let kept = state
        .db
        .is_authority_list(
            buzz_db::Scope::Channel(tenant.community(), channel_id),
            event.id.as_bytes(),
        )
        .await
        .map_err(|error| {
            IngestError::Internal(format!("error: member list read failed: {}", error.kind()))
        })?;
    if kept {
        return Ok(channel_id);
    }
    Err(refuse())
}

/// Accept the authority's list `event` for `channel_id`: apply it to the
/// channel's membership, store it as the current list and fan it out. The
/// caller checked the signature, the signer's authentication and the write
/// gates, and that [`list_channel`] named this channel.
pub(crate) async fn accept_list(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    channel_id: Uuid,
) -> Result<IngestResult, IngestError> {
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or_default();
    let write = state
        .db
        .apply_authority_list(
            buzz_db::Scope::Channel(tenant.community(), channel_id),
            event,
            now,
            buzz_db::membership_authority::AuthorityListPolicy {
                relay_keys: &state.relay_keypair,
                allow_upgrade: state.config.membership_authority_enabled,
                mentionable_groups: state.config.mentionable_groups,
            },
        )
        .await
        .map_err(|error| match error {
            buzz_db::DbError::CreatedAtFloorRejected => {
                IngestError::Rejected("invalid: event timestamp too far from server time".into())
            }
            other => {
                IngestError::Internal(format!("error: member list write failed: {}", other.kind()))
            }
        })?;
    let applied = match write {
        AuthorityListWrite::Applied(applied) => applied,
        AuthorityListWrite::Refused(rejection) => {
            return Err(IngestError::Rejected(format!("invalid: {rejection}")));
        }
        // A resend of the current list, whose OK was lost: confirmed like any
        // stored event, with nothing written and no effects.
        AuthorityListWrite::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate:".into(),
            });
        }
        // The channel was deleted, or its authority is not this signer, between
        // the routing read and the write.
        AuthorityListWrite::NotAuthorityChannel => {
            return Err(IngestError::Rejected(RELAY_ONLY.into()));
        }
        AuthorityListWrite::Declined(refusal) => {
            // Malformed input is `invalid:`; a list the channel's state or
            // the signer's standing forbids is `restricted:`.
            let prefix = match refusal {
                ChangeRefusal::UpgradeToNone | ChangeRefusal::InvalidKey => "invalid",
                _ => "restricted",
            };
            return Err(IngestError::Rejected(format!("{prefix}: {refusal}")));
        }
    };

    // The commit is the acceptance, and it carries the durable effect on the
    // people the list removed: their workflows in the channel are disabled in
    // it. What follows keeps the relay's caches and its subscribers in step
    // with the new membership.
    if applied.workflows_disabled > 0 {
        state
            .workflow_engine
            .invalidate_channel_workflows(tenant.community(), channel_id);
    }
    for pubkey in applied.changes.pubkeys() {
        state.invalidate_membership(tenant, channel_id, pubkey);
    }
    // The first list ends the creator's read of the channel's kind:39000: drop
    // what its cached metadata grants say.
    state.invalidate_metadata_grants(tenant, channel_id, &applied.creator);
    // What the authority may read of the channel's lists turns on the current
    // list (a list that names it a writer, or removed it as one, takes its
    // list grant away; a renewal gives it back), and the grants ride its
    // cached access: drop it with each accepted list.
    state.invalidate_metadata_grants(tenant, channel_id, &event.pubkey.to_bytes());
    // A handoff or an upgrade moves the channel's grants to a new authority:
    // drop its cached access too, so it does not wait for the entry to age out
    // (the signer's, which loses them, is dropped above).
    if applied.change != buzz_db::membership_authority::AuthorityChange::None {
        if let Some(authority) = applied.authority.as_deref() {
            state.invalidate_metadata_grants(tenant, channel_id, authority);
        }
    }
    // Awaited, so the list reaches the subscribers it removed before they are
    // closed below, and each of them reads the list that removed it.
    deliver_persistent_event(
        tenant,
        state,
        &applied.stored,
        buzz_core::kind::KIND_NIP29_GROUP_MEMBERS,
        &event.pubkey.to_hex(),
    )
    .await;
    super::side_effects::announce_authority_list(
        tenant,
        state,
        channel_id,
        &event.pubkey.to_bytes(),
        &applied.channel_type,
        &applied.changes,
        &applied.resigned,
    )
    .await;

    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: String::new(),
    })
}

/// Refusal for a kind:9023 whose signer is not the channel's membership
/// authority, or that names no channel this community has.
const NOT_THE_AUTHORITY: &str =
    "restricted: only a channel's membership authority can decide its requests";

/// A kind:9023 that is well formed, or the refusal.
pub(crate) fn parse(event: &Event) -> Result<Decision, IngestError> {
    parse_decision(event).map_err(|error| IngestError::Rejected(format!("invalid: {error}")))
}

/// Accept the kind:9023 `event`, the authority's decision on a pending
/// request: check it against the request and the lists the channel kept,
/// store it and settle the request in one transaction, and fan the decision
/// out to the people it concerns. Nothing about the channel's membership
/// changes: only the authority's list does that, and the decision cites the
/// one that did. The caller checked the signature, the signer's
/// authentication and the write gates.
pub(crate) async fn accept_decision(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    decision: &Decision,
) -> Result<IngestResult, IngestError> {
    let channel_id = decision.channel;
    match super::ingest::load_channel_for_write(tenant, state, channel_id).await? {
        Some(channel) if channel.membership_authority_key() == Some(event.pubkey) => {}
        _ => return Err(IngestError::Rejected(NOT_THE_AUTHORITY.into())),
    }
    let write = state
        .db
        .decide_membership_request(
            buzz_db::Scope::Channel(tenant.community(), channel_id),
            event,
            decision,
        )
        .await
        .map_err(|error| {
            IngestError::Internal(format!(
                "error: membership decision failed: {}",
                error.kind()
            ))
        })?;
    let stored = match write {
        DecisionWrite::Decided(stored) => stored,
        DecisionWrite::Duplicate(_) => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate:".into(),
            });
        }
        DecisionWrite::Refused(reason) => {
            return Err(IngestError::Rejected(format!("invalid: {reason}")));
        }
        DecisionWrite::NotAuthorityChannel => {
            return Err(IngestError::Rejected(NOT_THE_AUTHORITY.into()));
        }
    };
    deliver_persistent_event(
        tenant,
        state,
        &stored,
        buzz_core::kind::KIND_NIP29_REQUEST_DECISION,
        &event.pubkey.to_hex(),
    )
    .await;
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: String::new(),
    })
}

/// The authority a kind:9007 names, if the relay honors it.
///
/// With `enabled` false the tag is ignored, so the create is an ordinary one
/// (the behavior of a relay that does not know the NIP). With it on, a tag
/// present must be the channel's only one, hold a 64-character lowercase hex
/// key that is a valid public key, on a stream, forum or group, and the
/// create must name no members: the channel starts with none. The error is
/// the text after the `invalid: ` prefix the caller adds.
pub(crate) fn create_authority(
    event: &Event,
    enabled: bool,
    channel_type: ChannelType,
) -> Result<Option<Vec<u8>>, &'static str> {
    if !enabled {
        return Ok(None);
    }
    let mut tags = event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == MEMBERSHIP_AUTHORITY_TAG);
    let Some(tag) = tags.next() else {
        return Ok(None);
    };
    if tags.next().is_some() {
        return Err("a channel create may carry only one membership_authority tag");
    }
    let authority = tag
        .content()
        .filter(|value| is_lower_hex_key(value))
        .and_then(|value| PublicKey::from_hex(value).ok())
        // A key that is no point on the curve can never sign a list.
        .filter(|key| key.xonly().is_ok())
        .ok_or("membership_authority must be a 64-character lowercase hex public key")?;
    if !matches!(
        channel_type,
        ChannelType::Stream | ChannelType::Forum | ChannelType::Group
    ) {
        return Err("only a stream, forum or group can have a membership authority");
    }
    if event.tags.iter().any(|tag| tag.kind().to_string() == "p") {
        return Err(CREATE_WITH_MEMBERS);
    }
    Ok(Some(authority.to_bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn create(tags: &[&[&str]]) -> Event {
        EventBuilder::new(Kind::Custom(9007), "")
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(&Keys::generate())
            .expect("sign")
    }

    fn key() -> String {
        Keys::generate().public_key().to_hex()
    }

    /// Flag off: the tag is ignored whatever it holds. Flag on: it is read.
    /// Mutation: stop checking `enabled` → the first assertion goes RED.
    #[test]
    fn the_flag_gates_only_creating_an_authority_channel() {
        let authority = key();
        let event = create(&[&["membership_authority", &authority]]);
        assert_eq!(
            create_authority(&event, false, ChannelType::Stream),
            Ok(None)
        );
        let bad = create(&[&["membership_authority", "nonsense"]]);
        assert_eq!(create_authority(&bad, false, ChannelType::Stream), Ok(None));
        assert_eq!(
            create_authority(&event, true, ChannelType::Stream),
            Ok(Some(hex::decode(&authority).expect("hex")))
        );
        assert_eq!(
            create_authority(&create(&[]), true, ChannelType::Stream),
            Ok(None)
        );
    }

    /// The tag value is a lowercase hex public key, once, on the right type,
    /// with no `p` tags.
    /// Mutation: drop any one of the checks in `create_authority` → RED.
    #[test]
    fn a_malformed_authority_create_is_refused() {
        let authority = key();
        let upper = authority.to_uppercase();
        for (tags, channel_type) in [
            (vec![vec!["membership_authority"]], ChannelType::Stream),
            (vec![vec!["membership_authority", ""]], ChannelType::Stream),
            (
                vec![vec!["membership_authority", &authority[..62]]],
                ChannelType::Stream,
            ),
            (
                vec![vec!["membership_authority", &upper]],
                ChannelType::Stream,
            ),
            (
                vec![vec!["membership_authority", &"0".repeat(64)]],
                ChannelType::Stream,
            ),
            (
                vec![
                    vec!["membership_authority", &authority],
                    vec!["membership_authority", &authority],
                ],
                ChannelType::Stream,
            ),
            (
                vec![vec!["membership_authority", &authority]],
                ChannelType::Dm,
            ),
            (
                vec![vec!["membership_authority", &authority]],
                ChannelType::System,
            ),
            (
                vec![vec!["membership_authority", &authority]],
                ChannelType::Workflow,
            ),
        ] {
            let event = create(&tags.iter().map(Vec::as_slice).collect::<Vec<_>>());
            assert!(
                create_authority(&event, true, channel_type).is_err(),
                "{tags:?} on {channel_type:?}"
            );
        }
        for channel_type in [ChannelType::Stream, ChannelType::Forum, ChannelType::Group] {
            let ok = create(&[&["membership_authority", &authority]]);
            assert!(create_authority(&ok, true, channel_type).is_ok());
        }
        let with_member = create(&[&["membership_authority", &authority], &["p", &key()]]);
        assert_eq!(
            create_authority(&with_member, true, ChannelType::Stream),
            Err(CREATE_WITH_MEMBERS)
        );
    }
}
