//! Signed notifications are triggers; only current presence and Buzz grant authority.
use super::{
    sweep::{community, main_seat},
    Control, ControlError,
};
use crate::state::AppState;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use buzz_huddle_gate::{parse_room, Name, Parsed};
use livekit_api::{
    access_token::TokenVerifier, services::room::SendDataOptions, webhooks::WebhookReceiver,
};
use std::sync::Arc;

pub(crate) async fn handle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, StatusCode> {
    let control = state.livekit.get().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if body.len() > 64 * 1024 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let body = std::str::from_utf8(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let receiver = WebhookReceiver::new(TokenVerifier::with_api_key(
        &control.config.api_key,
        &control.config.api_secret,
    ));
    let event = receiver
        .receive(body, token)
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    control.emit(buzz_conformance::livekit::HuddleAction::Webhook {
        event: event.event.clone(),
        identity: event
            .participant
            .as_ref()
            .map(|participant| participant.identity.clone()),
        room: event.room.as_ref().map(|room| room.name.clone()),
    });
    control
        .lifecycle(&state, &event)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(room) = event.room else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let parsed = parse_room(&control.config.prefix, &room.name);
    if matches!(parsed, Parsed::Foreign) {
        return Ok(StatusCode::NO_CONTENT);
    }
    match event.event.as_str() {
        "participant_joined" => {
            control.request_sweep(community(&parsed));
            if let Some(participant) = event.participant {
                control
                    .hint_owner(&state, &room.name, &participant.identity, &participant.sid)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            }
        }
        "participant_left" | "room_finished" => control.request_sweep(community(&parsed)),
        _ => {}
    }
    Ok(StatusCode::NO_CONTENT)
}

impl Control {
    /// Coalesce triggers into the existing owned worker; no task per webhook.
    /// `None` asks for every room.
    pub(crate) fn request_sweep(&self, community: Option<u128>) {
        self.wanted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(community);
        self.wake.notify_one();
    }

    async fn hint_owner(
        &self,
        state: &AppState,
        room: &str,
        identity: &str,
        sid: &str,
    ) -> Result<(), ControlError> {
        let Parsed::Ours(Name::Main { community, huddle }) = parse_room(&self.config.prefix, room)
        else {
            return Ok(());
        };
        if sid.is_empty() {
            return Ok(());
        }
        let participants = self
            .rooms
            .list_participants(room)
            .await
            .map_err(|_| ControlError::Unavailable)?;
        let Some(info) = participants
            .iter()
            .find(|p| p.identity == identity && p.sid == sid)
        else {
            return Ok(());
        };
        let agent = match main_seat(state, community, huddle, info).await {
            Ok(seat) => seat,
            Err(ControlError::Denied) => None,
            Err(error) => return Err(error),
        };
        let Some(agent) = agent else {
            return Ok(());
        };
        let Some(owner) = agent.party.owner else {
            return Ok(());
        };
        let mut destinations = Vec::new();
        for candidate in &participants {
            let holder = match main_seat(state, community, huddle, candidate).await {
                Ok(seat) => seat,
                Err(ControlError::Denied) => None,
                Err(error) => return Err(error),
            };
            if let Some(holder) = holder {
                if holder.party.key == owner && holder.party.owner.is_none() {
                    destinations.push(candidate.identity.clone());
                }
            }
        }
        // LiveKit treats an empty destination list as broadcast.
        if destinations.is_empty() {
            return Ok(());
        }
        self.rooms
            .send_data(
                room,
                vec![],
                SendDataOptions {
                    kind: livekit_protocol::data_packet::Kind::Reliable,
                    destination_identities: destinations,
                    topic: Some("buzz.huddle.side-room".into()),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| ControlError::Unavailable)
    }
}
