//! Protected presence is evidence of a prior mint, never current authority.
use buzz_db::Scope;
use buzz_huddle_gate::{decide, parse_identity, Grant, Key, Party, Room, Sources};
use livekit_api::services::room::UpdateParticipantOptions;
use livekit_protocol::{ParticipantInfo, ParticipantPermission, TrackSource};
use std::collections::HashMap;
use uuid::Uuid;

use super::ControlError;
use crate::{api::relay_members, state::AppState};

pub(super) struct Seat {
    pub party: Party,
    /// The holder's own lease, `buzz.deadline`.
    pub deadline: u64,
    /// A side seat's agent lease, `buzz.agent.deadline`; a main seat's own.
    pub agent_deadline: u64,
    pub parent: Uuid,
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

// Protected attribute used to restore only the microphone disabled by a timeout.
pub(super) const TIMEOUT_MIC: &str = "buzz.timeout.mic";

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
    let suspended = info
        .attributes
        .get(TIMEOUT_MIC)
        .is_some_and(|value| value == "1");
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
fn fi_owner_allowed(
    state: &AppState,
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
    let owner_raw = fields.next();
    if fields.next().is_some() || issuer.is_empty() || issuer.chars().any(char::is_whitespace) {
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
    if !enforcing {
        return Ok(false);
    }
    let deny = state
        .nip_fi_deny_map
        .as_ref()
        .ok_or(ControlError::Unavailable)?;
    for key in std::iter::once(seat.party.key).chain(seat.party.owner) {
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
) -> Result<(), ControlError> {
    match check(state, huddle, info, seat).await {
        Ok(timed_out) => {
            seat.party.authorized = true;
            seat.party.timed_out = timed_out;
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
) -> Result<bool, ControlError> {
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
    let fi_owner = fi_owner_allowed(state, info, seat, mode.enforces())?;
    let actor = seat.party.key.to_bytes();
    let owner = seat.party.owner.map(Key::to_bytes);
    if let Some((_, Some(stored))) = state
        .db
        .get_agent_channel_policy(Scope::Home(community), &actor)
        .await
        .map_err(|_| ControlError::Unavailable)?
    {
        if owner.as_ref().is_none_or(|key| key.as_slice() != stored) {
            return Err(ControlError::Denied);
        }
    }
    for key in std::iter::once(actor).chain(owner) {
        let token_owner = if key == actor && (state.config.allow_nip_oa_auth || fi_owner) {
            owner.and_then(|key| nostr::PublicKey::from_slice(&key).ok())
        } else {
            None
        };
        if matches!(
            relay_members::check_relay_membership_authoritative(
                state,
                community,
                &key,
                None,
                None,
                token_owner
            )
            .await
            .map_err(|_| ControlError::Unavailable)?,
            relay_members::MembershipDecision::Denied
        ) {
            return Err(ControlError::Denied);
        }
    }
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_huddle_presence_read(community).await;
    let timed_out = channels(
        state,
        community,
        huddle,
        seat.parent,
        &actor,
        owner.as_ref(),
    )
    .await
    .map_err(|error| match error {
        buzz_db::DbError::ChannelNotFound(_) => ControlError::Denied,
        _ => ControlError::Unavailable,
    })?
    .ok_or(ControlError::Denied)?;
    if seat.deadline.min(seat.agent_deadline) > chrono::Utc::now().timestamp() as u64 {
        Ok(timed_out)
    } else {
        Err(ControlError::Denied)
    }
}

/// The moderation and channel rules [`super::transaction::prepare`] and the
/// HTTP admission enforce under locks, judged from one lock-free snapshot:
/// presence never commits, so it leaves writers unblocked, but its reads must
/// still agree with each other. `Some(timed_out)` keeps the seat; `None` denies.
async fn channels(
    state: &AppState,
    community: buzz_core::CommunityId,
    huddle: Uuid,
    parent: Uuid,
    actor: &[u8; 32],
    owner: Option<&[u8; 32]>,
) -> buzz_db::Result<Option<bool>> {
    let keys: Vec<&[u8]> = std::iter::once(actor)
        .chain(owner)
        .map(|key| key.as_slice())
        .collect();
    let read = state
        .db
        .huddle_channel_authority(Scope::Channel(community, huddle), parent, &keys)
        .await?;
    if read.restrictions.iter().any(|r| r.banned) {
        return Ok(None);
    }
    let now = chrono::Utc::now();
    let timed_out = read
        .restrictions
        .iter()
        .any(|r| r.active_timeout(now).is_some());
    let shaped = read.channels[0].ttl_seconds.is_some() != (parent == huddle);
    Ok((shaped
        && read.linked
        && read.channels.iter().all(|channel| {
            channel.archived_at.is_none()
                && read
                    .roles
                    .iter()
                    .filter(|(id, _, _)| *id == channel.id)
                    .all(|(_, _, role)| match role.as_deref() {
                        Some(role) => crate::handlers::ingest::role_may_post(Some(role)),
                        None => crate::handlers::ingest::non_member_may_post(
                            &channel.visibility,
                            &channel.join_role,
                        ),
                    })
        }))
    .then_some(timed_out))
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
