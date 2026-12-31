//! Protected presence is evidence of a prior mint, never current authority.
use buzz_db::{channel_members::HuddleChannelAuthority, Scope};
use buzz_huddle_gate::{decide, parse_identity, Grant, Key, Party, Room, Sources};
use livekit_api::services::room::UpdateParticipantOptions;
use livekit_protocol::{ParticipantInfo, ParticipantPermission, TrackSource};
use std::collections::HashMap;
use uuid::Uuid;

use super::ControlError;
use crate::state::AppState;

pub(super) struct Seat {
    pub party: Party,
    /// The holder's own lease, `buzz.deadline`.
    pub deadline: u64,
    /// A side seat's agent lease, `buzz.agent.deadline`; a main seat's own.
    pub agent_deadline: u64,
    pub parent: Uuid,
    delegated: bool,
}

/// Each admission writes only its own lease on a seat, so no renewal reads
/// another's. A seat lasts until the earlier of the two; a side seat without
/// its agent's lease is no seat.
pub(super) fn seat(info: &ParticipantInfo, community: u128, now: u64, side: bool) -> Option<Seat> {
    let (key, admission) = parse_identity(&info.identity)?;
    let parse = |raw: &String| raw.parse::<u64>().ok().filter(|d| d.to_string() == *raw);
    let deadline = parse(info.attributes.get("buzz.deadline")?)?;
    let agent_deadline = match side {
        true => parse(info.attributes.get("buzz.agent.deadline")?)?,
        false => deadline,
    };
    if deadline.min(agent_deadline) <= now {
        return None;
    }
    let parent_raw = info.attributes.get("buzz.parent")?;
    let parent = Uuid::parse_str(parent_raw).ok()?;
    if parent.to_string() != *parent_raw {
        return None;
    }
    let owner = match info.attributes.get("buzz.owner") {
        None => None,
        Some(raw) => {
            let bytes: [u8; 32] = hex::decode(raw).ok()?.try_into().ok()?;
            if hex::encode(bytes) != *raw {
                return None;
            }
            Some(Key::from_bytes(bytes))
        }
    };
    Some(Seat {
        party: Party {
            key,
            admission,
            community,
            owner,
            authorized: false,
            timed_out: false,
        },
        deadline,
        agent_deadline,
        parent,
        delegated: false,
    })
}

#[allow(deprecated)] // The pinned protocol still carries recorder/agent on the wire.
pub(super) fn permissions_match(permission: Option<&ParticipantPermission>, grant: Grant) -> bool {
    let Some(p) = permission else {
        return false;
    };
    let expected = match grant.publish {
        Sources::None => vec![],
        Sources::Mic => vec![TrackSource::Microphone as i32],
    };
    (!p.can_publish || (!p.can_publish_sources.is_empty() && grant.publish != Sources::None))
        && (!p.can_subscribe || grant.subscribe)
        && p.can_publish_sources
            .iter()
            .all(|source| expected.contains(source))
        && !p.can_publish_data
        && !p.can_update_metadata
        && !p.hidden
        && !p.recorder
        && !p.agent
        && !p.can_subscribe_metrics
        && !p.can_manage_agent_session
}

/// Prefix of the grant generation closing a virtual-issuer seat's `buzz.fi`.
pub(super) const FI_GRANT: &str = "grant:";

/// Protected attribute: when the relay began judging this admission, in Unix
/// milliseconds. Renewals leave it alone.
pub(super) const ADMITTED: &str = "buzz.admitted";

// Protected attribute used to restore only the microphone disabled by a timeout.
pub(super) const TIMEOUT_MIC: &str = "buzz.timeout.mic";

pub(super) fn timeout_suspended(info: &ParticipantInfo) -> bool {
    info.attributes
        .get(TIMEOUT_MIC)
        .is_some_and(|value| value == "1")
}

pub(super) fn permission_ceiling(party: &Party, room: &Room) -> Option<Grant> {
    decide(
        &Party {
            timed_out: false,
            ..*party
        },
        room,
    )
}

pub(super) fn timeout_update(
    info: &ParticipantInfo,
    party: &Party,
    room: &Room,
) -> Option<UpdateParticipantOptions> {
    let mut permission = info.permission.clone()?;
    if !permission_ceiling(party, room).is_some_and(|grant| grant.publish == Sources::Mic) {
        return None;
    }
    let suspended = timeout_suspended(info);
    let marker = match party.timed_out {
        true if permission.can_publish => "1",
        true if !permission.can_publish_sources.is_empty() && suspended => "1",
        true if !permission.can_publish_sources.is_empty() => "",
        false if suspended => "",
        _ => return None,
    };
    permission.can_publish = !party.timed_out;
    permission.can_publish_sources = if party.timed_out {
        Vec::new()
    } else {
        vec![TrackSource::Microphone as i32]
    };
    Some(UpdateParticipantOptions {
        permission: Some(permission),
        attributes: HashMap::from([(TIMEOUT_MIC.into(), marker.into())]),
        ..Default::default()
    })
}

/// Validate protected FI evidence and return whether it proves owner fallback.
/// The mint already capped the protected deadline by every authority expiry.
/// A virtual-issuer seat stands on its allowlist grant in every mode; a JWT
/// seat on the deny map, and only while the community enforces.
async fn fi_owner_allowed(
    state: &AppState,
    community: buzz_core::CommunityId,
    info: &ParticipantInfo,
    seat: &Seat,
    enforcing: bool,
) -> Result<bool, ControlError> {
    let Some(raw) = info.attributes.get("buzz.fi").filter(|raw| !raw.is_empty()) else {
        return if enforcing {
            Err(ControlError::Denied)
        } else {
            Ok(false)
        };
    };
    let mut fields = raw.split(' ');
    let issuer = fields.next().ok_or(ControlError::Denied)?;
    let issued_raw = fields.next().ok_or(ControlError::Denied)?;
    let mut rest = fields.peekable();
    let owner_raw = rest.next_if(|field| !field.starts_with(FI_GRANT));
    let generation = match rest.next() {
        None => None,
        Some(field) => Some(
            field
                .strip_prefix(FI_GRANT)
                .and_then(|raw| Some((raw, raw.parse::<i64>().ok()?)))
                .filter(|(raw, generation)| generation.to_string() == *raw)
                .ok_or(ControlError::Denied)?
                .1,
        ),
    };
    if rest.next().is_some() || issuer.is_empty() || issuer.chars().any(char::is_whitespace) {
        return Err(ControlError::Denied);
    }
    if buzz_auth::nip_fi::virtual_issuer::is_virtual_issuer(issuer) != generation.is_some() {
        return Err(ControlError::Denied);
    }
    if let Some(owner) = owner_raw {
        if seat
            .party
            .owner
            .is_none_or(|key| hex::encode(key.to_bytes()) != owner)
        {
            return Err(ControlError::Denied);
        }
    }
    let issued_s = issued_raw
        .parse::<i64>()
        .map_err(|_| ControlError::Denied)?;
    if issued_s < 0 || issued_s.to_string() != issued_raw {
        return Err(ControlError::Denied);
    }
    let issued = chrono::DateTime::from_timestamp(issued_s, 0).ok_or(ControlError::Denied)?;
    if let Some(generation) = generation {
        // The delegating owner's grant admitted an agent; else the actor's own.
        let principal = match owner_raw {
            Some(_) => seat.party.owner.ok_or(ControlError::Denied)?,
            None => seat.party.key,
        };
        return match state
            .db
            .nip_fi_virtual_grant_current(Scope::Home(community), &principal.to_bytes(), generation)
            .await
        {
            Ok(true) => Ok(owner_raw.is_some()),
            Ok(false) => Err(ControlError::Denied),
            Err(_) => Err(ControlError::Unavailable),
        };
    }
    if !enforcing {
        return Ok(false);
    }
    // Fixed at startup: a pod without one trusts no JWT issuer.
    let deny = state.nip_fi_deny_map.as_ref().ok_or(ControlError::Denied)?;
    let admitted = info
        .attributes
        .get(ADMITTED)
        .and_then(|raw| chrono::DateTime::from_timestamp_millis(raw.parse().ok()?));
    for key in std::iter::once(seat.party.key).chain(seat.party.owner) {
        if state
            .livekit_closes
            .covers(issuer, &key.to_bytes(), issued, admitted)
        {
            return Err(ControlError::Denied);
        }
        let key =
            nostr::PublicKey::from_slice(&key.to_bytes()).map_err(|_| ControlError::Denied)?;
        match deny.deny_status(issuer, &key, issued, chrono::Utc::now()) {
            buzz_auth::DenyStatus::Allowed => {}
            buzz_auth::DenyStatus::Denied | buzz_auth::DenyStatus::Unavailable => {
                return Err(ControlError::Denied)
            }
        }
    }
    Ok(owner_raw.is_some())
}

pub(super) async fn authorize(
    state: &AppState,
    huddle: Uuid,
    info: &ParticipantInfo,
    seat: &mut Seat,
    peer: Option<&Seat>,
) -> Result<(), ControlError> {
    match check(state, huddle, info, seat, peer).await {
        Ok((timed_out, delegated)) => {
            seat.party.authorized = true;
            seat.party.timed_out = timed_out;
            seat.delegated = delegated;
            Ok(())
        }
        Err(ControlError::Denied) => Ok(()),
        Err(error) => Err(error),
    }
}

async fn check(
    state: &AppState,
    huddle: Uuid,
    info: &ParticipantInfo,
    seat: &Seat,
    peer: Option<&Seat>,
) -> Result<(bool, bool), ControlError> {
    let community = buzz_core::CommunityId::from_uuid(Uuid::from_u128(seat.party.community));
    // Resolve from the room's community, ignoring any triggering request scope.
    let host = state
        .db
        .lookup_community_host(Scope::Fleet, community)
        .await
        .map_err(|_| ControlError::Unavailable)?
        .ok_or(ControlError::Denied)?;
    let policy = crate::nip_fi_policy::cached_lookup(state, &host)
        .await
        .map_err(|_| ControlError::Unavailable)?
        .ok_or(ControlError::Denied)?;
    if policy.community_id != *community.as_uuid() {
        return Err(ControlError::Denied);
    }
    let mode = state
        .config
        .nip_fi
        .effective_mode(policy.community_id, policy.requires_nip_fi);
    if mode.denies_unconditionally() {
        return Err(ControlError::Denied);
    }
    let fi_owner = fi_owner_allowed(state, community, info, seat, mode.enforces()).await?;
    let actor = seat.party.key.to_bytes();
    let owner = seat.party.owner.map(Key::to_bytes);
    // An agent seat may count its owner's relay membership only when the
    // relay accepts delegation or the seat's FI evidence names the owner.
    let delegated = state.config.allow_nip_oa_auth || fi_owner;
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_huddle_presence_read(community).await;
    let scope = Scope::Channel(community, huddle);
    let keys: Vec<&[u8]> = std::iter::once(actor.as_slice())
        .chain(owner.as_ref().map(|key| key.as_slice()))
        .collect();
    let (read, now) = match peer {
        Some(peer) => {
            let peer_actor = peer.party.key.to_bytes();
            let peer_owner = peer.party.owner.map(Key::to_bytes);
            let peer_keys: Vec<&[u8]> = std::iter::once(peer_actor.as_slice())
                .chain(peer_owner.as_ref().map(|key| key.as_slice()))
                .collect();
            let [read, peer_read] = state
                .db
                .huddle_channel_authorities(
                    scope,
                    [(seat.parent, &keys), (peer.parent, &peer_keys)],
                )
                .await
                .map_err(authority_error)?;
            let now = chrono::Utc::now();
            // The peer's protected FI evidence was checked on its exact
            // main admission. Re-evaluate its database authority in this
            // snapshot before using it to restore the side microphone.
            if authority(
                state,
                huddle,
                peer.parent,
                peer_owner.as_ref(),
                peer.delegated,
                &peer_read,
                now,
            )
            .is_none()
                || peer.deadline <= now.timestamp() as u64
            {
                return Err(ControlError::Denied);
            }
            (read, now)
        }
        None => {
            let read = state
                .db
                .huddle_channel_authority(scope, seat.parent, &keys)
                .await
                .map_err(authority_error)?;
            (read, chrono::Utc::now())
        }
    };
    let timed_out = authority(
        state,
        huddle,
        seat.parent,
        owner.as_ref(),
        delegated,
        &read,
        now,
    )
    .ok_or(ControlError::Denied)?;
    if seat.deadline.min(seat.agent_deadline) > now.timestamp() as u64 {
        Ok((timed_out, delegated))
    } else {
        Err(ControlError::Denied)
    }
}

fn authority_error(error: buzz_db::DbError) -> ControlError {
    match error {
        buzz_db::DbError::ChannelNotFound(_) => ControlError::Denied,
        _ => ControlError::Unavailable,
    }
}

/// Judge the owner binding, membership, moderation and channel rules from
/// one primary snapshot. A timeout narrows the participant's publishing
/// permission while leaving its admission in place.
fn authority(
    state: &AppState,
    huddle: Uuid,
    parent: Uuid,
    owner: Option<&[u8; 32]>,
    delegated: bool,
    read: &HuddleChannelAuthority,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<bool> {
    // A bound agent sits only beside its stored owner.
    if read
        .agent_owner
        .as_ref()
        .is_some_and(|stored| owner.is_none_or(|key| key.as_slice() != stored))
    {
        return None;
    }
    // Each key is a direct member, or the actor is a delegated agent whose
    // owner (the second key) is one. An open relay requires neither.
    let owner_member = owner.is_some() && read.relay_members[1];
    let members = !(state.config.require_relay_membership || read.members_only)
        || read
            .relay_members
            .iter()
            .enumerate()
            .all(|(i, member)| *member || (i == 0 && delegated && owner_member));
    if !members || read.restrictions.iter().any(|r| r.banned) {
        return None;
    }
    let timed_out = read
        .restrictions
        .iter()
        .any(|r| r.active_timeout(now).is_some());
    let shaped = read.channels[0].ttl_seconds.is_some() != (parent == huddle);
    (shaped
        && read.linked
        && read.channels.iter().all(|channel| {
            channel.archived_at.is_none()
                && !crate::handlers::groups::is_group(&channel.channel_type)
                && read
                    .roles
                    .iter()
                    .filter(|(id, _, _)| *id == channel.id)
                    .all(|(_, _, role)| match role.as_deref() {
                        Some(role) => crate::handlers::ingest::role_may_post(
                            Some(role),
                            crate::handlers::ingest::ChannelWrite::Post,
                        ),
                        None => crate::handlers::ingest::non_member_may_post(
                            &channel.visibility,
                            &channel.join_role,
                            channel.admin_adds,
                        ),
                    })
        }))
    .then_some(timed_out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(deprecated)]
    fn wire_permissions_must_be_a_subset_without_extra_privileges() {
        let grant = Grant {
            publish: Sources::Mic,
            subscribe: false,
        };
        let mic = ParticipantPermission {
            can_publish: true,
            can_publish_sources: vec![TrackSource::Microphone as i32],
            ..Default::default()
        };
        assert!(permissions_match(Some(&mic), grant));
        assert!(permissions_match(
            Some(&ParticipantPermission::default()),
            grant
        ));
        assert!(!permissions_match(None, grant));
        // SCREEN_SHARE_AUDIO is a separate wire source, not the microphone.
        assert!(!permissions_match(
            Some(&ParticipantPermission {
                can_publish: true,
                can_publish_sources: vec![TrackSource::ScreenShareAudio as i32],
                ..Default::default()
            }),
            Grant {
                publish: Sources::Mic,
                subscribe: true
            }
        ));

        let mut cases = Vec::new();
        for sources in [vec![], vec![999], vec![TrackSource::Camera as i32]] {
            cases.push(ParticipantPermission {
                can_publish_sources: sources,
                ..mic.clone()
            });
        }
        cases.extend([
            ParticipantPermission {
                can_subscribe: true,
                ..mic.clone()
            },
            ParticipantPermission {
                can_publish_data: true,
                ..mic.clone()
            },
            ParticipantPermission {
                can_update_metadata: true,
                ..mic.clone()
            },
            ParticipantPermission {
                hidden: true,
                ..mic.clone()
            },
            ParticipantPermission {
                recorder: true,
                ..mic.clone()
            },
            ParticipantPermission {
                agent: true,
                ..mic.clone()
            },
            ParticipantPermission {
                can_subscribe_metrics: true,
                ..mic.clone()
            },
            ParticipantPermission {
                can_manage_agent_session: true,
                ..mic.clone()
            },
        ]);
        for wire in cases {
            assert!(
                !permissions_match(Some(&wire), grant),
                "accepted wider wire: {wire:?}"
            );
        }
        assert!(!permissions_match(
            Some(&mic),
            Grant {
                publish: Sources::None,
                subscribe: true
            }
        ));
    }

    #[test]
    fn deadline_boundary_is_exclusive() {
        let mut info = ParticipantInfo {
            identity: buzz_huddle_gate::identity(Key::from_bytes([1; 32]), 1),
            attributes: std::collections::HashMap::from([
                ("buzz.parent".into(), Uuid::from_u128(2).to_string()),
                ("buzz.deadline".into(), "100".into()),
            ]),
            ..Default::default()
        };
        assert!(seat(&info, 3, 99, false).is_some());
        assert!(seat(&info, 3, 100, false).is_none());
        assert!(seat(&info, 3, 101, false).is_none());
        // A side seat without its agent's lease fails closed.
        assert!(seat(&info, 3, 99, true).is_none());
        info.attributes
            .insert("buzz.deadline".into(), "0100".into());
        assert!(seat(&info, 3, 99, false).is_none());
        info.attributes.insert("buzz.deadline".into(), "200".into());
        info.attributes
            .insert("buzz.agent.deadline".into(), "100".into());
        assert!(seat(&info, 3, 99, true)
            .is_some_and(|seat| (seat.deadline, seat.agent_deadline) == (200, 100)));
        assert!(seat(&info, 3, 100, true).is_none());
        // A main seat has one lease.
        assert!(seat(&info, 3, 100, false).is_some_and(|seat| seat.agent_deadline == 200));
        info.attributes
            .insert("buzz.agent.deadline".into(), "0100".into());
        assert!(seat(&info, 3, 99, true).is_none());
    }
}
