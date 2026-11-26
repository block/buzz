//! Advisory lifecycle from verified notifications and fresh presence.
//! Stored join events prove prior publication, never authority to join again.
use super::{sweep::main_seat, Control, ControlError};
use crate::state::AppState;
use buzz_core::TenantContext;
use buzz_huddle_gate::{parse_room, Name, Parsed};
use buzz_pubsub::EventTopic;
use livekit_protocol::WebhookEvent;
use nostr::{EventBuilder, Kind, Tag, Timestamp};
use uuid::Uuid;

impl Control {
    pub(super) async fn lifecycle(
        &self,
        state: &AppState,
        event: &WebhookEvent,
    ) -> Result<(), ControlError> {
        if !matches!(
            event.event.as_str(),
            "participant_joined" | "participant_left" | "room_finished"
        ) {
            return Ok(());
        }
        let Some(room) = &event.room else {
            return Ok(());
        };
        let Parsed::Ours(Name::Main { community, huddle }) =
            parse_room(&self.config.prefix, &room.name)
        else {
            return Ok(());
        };
        if event.id.is_empty() || room.sid.is_empty() || event.created_at <= 0 {
            return Ok(());
        }
        let community = buzz_core::CommunityId::from_uuid(Uuid::from_u128(community));
        let huddle = Uuid::from_u128(huddle);
        let rooms = self
            .rooms
            .list_rooms(vec![room.name.clone()])
            .await
            .map_err(|_| ControlError::Unavailable)?;
        let current = rooms.iter().find(|r| r.name == room.name);
        if current.is_some_and(|r| r.sid != room.sid) {
            return Ok(());
        }
        let participants = if current.is_some() {
            self.rooms
                .list_participants(&room.name)
                .await
                .map_err(|_| ControlError::Unavailable)?
        } else {
            vec![]
        };
        let (kind, parent, participant, admission) = match event.event.as_str() {
            "participant_joined" => {
                let Some(notified) = &event.participant else {
                    return Ok(());
                };
                if notified.sid.is_empty() {
                    return Ok(());
                }
                let Some(info) = participants
                    .iter()
                    .find(|p| p.identity == notified.identity && p.sid == notified.sid)
                else {
                    return Ok(());
                };
                let seat =
                    match main_seat(state, community.as_uuid().as_u128(), huddle.as_u128(), info)
                        .await
                    {
                        Ok(Some(seat)) => seat,
                        Ok(None) | Err(ControlError::Denied) => return Ok(()),
                        Err(error) => return Err(error),
                    };
                (
                    48101,
                    seat.parent,
                    Some(hex::encode(seat.party.key.to_bytes())),
                    Some(Uuid::from_u128(seat.party.admission).to_string()),
                )
            }
            "participant_left" | "room_finished" => {
                let identity = if event.event == "participant_left" {
                    let Some(info) = &event.participant else {
                        return Ok(());
                    };
                    if participants.iter().any(|p| p.identity == info.identity) {
                        return Ok(());
                    }
                    Some(info.identity.clone())
                } else {
                    // Even an empty recreated/existing room is not ours to end.
                    if current.is_some() {
                        return Ok(());
                    }
                    None
                };
                let mut tags = vec![("livekit_room".into(), vec![room.sid.clone()])];
                if let Some(identity) = &identity {
                    tags.push(("livekit_identity".into(), vec![identity.clone()]));
                }
                let previous = state
                    .db
                    .query_events(&buzz_db::EventQuery {
                        community_id: community,
                        kinds: Some(vec![48101]),
                        pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                        tag_values: tags,
                        limit: Some(1),
                        ..buzz_db::EventQuery::for_community(community)
                    })
                    .await
                    .map_err(|_| ControlError::Unavailable)?;
                let Some(join) = previous.first() else {
                    return Ok(());
                };
                let Some(parent) = join.channel_id else {
                    return Ok(());
                };
                let Ok(content) = serde_json::from_str::<serde_json::Value>(&join.event.content)
                else {
                    return Ok(());
                };
                if content["ephemeral_channel_id"] != huddle.to_string() {
                    return Ok(());
                }
                let parsed = identity
                    .as_deref()
                    .and_then(buzz_huddle_gate::parse_identity);
                let (participant, admission) = match parsed {
                    Some((key, id)) => (
                        Some(hex::encode(key.to_bytes())),
                        Some(Uuid::from_u128(id).to_string()),
                    ),
                    None => (None, None),
                };
                (
                    if identity.is_some() { 48102 } else { 48103 },
                    parent,
                    participant,
                    admission,
                )
            }
            _ => return Ok(()),
        };
        let Some(host) = state
            .db
            .lookup_community_host(community)
            .await
            .map_err(|_| ControlError::Unavailable)?
        else {
            return Ok(());
        };
        let tenant = TenantContext::resolved(community, host);
        match state
            .db
            .get_channel_for_event_write(community, parent)
            .await
        {
            Ok(channel) if channel.archived_at.is_none() => {}
            Ok(_) | Err(buzz_db::DbError::ChannelNotFound(_)) => return Ok(()),
            Err(_) => return Err(ControlError::Unavailable),
        }
        let mut content =
            serde_json::json!({"ephemeral_channel_id":huddle.to_string(),"generation":room.sid});
        if let Some(admission) = admission {
            content["admission_id"] = admission.into();
        }
        let mut tags = vec![
            Tag::parse(["h", &parent.to_string()]),
            Tag::parse(["livekit_room", room.sid.as_str()]),
            Tag::parse(["livekit_event", event.id.as_str()]),
        ]
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ControlError::Unavailable)?;
        if let Some(participant) = participant {
            tags.push(Tag::parse(["p", &participant]).map_err(|_| ControlError::Unavailable)?);
        }
        if let Some(info) = &event.participant {
            tags.push(
                Tag::parse(["livekit_identity", &info.identity])
                    .map_err(|_| ControlError::Unavailable)?,
            );
        }
        let signed = EventBuilder::new(Kind::Custom(kind), content.to_string())
            .tags(tags)
            .custom_created_at(Timestamp::from(event.created_at as u64))
            .sign_with_keys(&state.relay_keypair)
            .map_err(|_| ControlError::Unavailable)?;
        let (stored, _) = state
            .db
            .insert_event(community, &signed, Some(parent))
            .await
            .map_err(|_| ControlError::Unavailable)?;
        // Re-publish identical IDs on retries so a prior publish failure can recover.
        // Consumers deduplicate by event ID; no seat or webhook authority table.
        state.mark_local_event(community, &signed.id);
        crate::handlers::event::fan_out_event_to_local_subscribers(state, community, &stored).await;
        state
            .pubsub
            .publish_event(&tenant, EventTopic::Channel(parent), &signed)
            .await
            .map_err(|_| {
                state
                    .local_event_ids
                    .invalidate(&(community, signed.id.to_bytes()));
                ControlError::Unavailable
            })?;
        Ok(())
    }
}
