//! Liveness is current valid main presence, never a legacy media lease.
use super::{sweep::main_seat, Control, ControlError};
use crate::state::AppState;
use buzz_huddle_gate::{room_name, Name};

impl Control {
    pub(crate) async fn live_generation(
        &self,
        state: &AppState,
        community: buzz_core::CommunityId,
        huddle: uuid::Uuid,
    ) -> Result<Option<String>, ControlError> {
        let name = room_name(
            &self.config.prefix,
            Name::Main {
                community: community.as_uuid().as_u128(),
                huddle: huddle.as_u128(),
            },
        );
        let rooms = self
            .rooms
            .list_rooms(vec![name.clone()])
            .await
            .map_err(|_| ControlError::Unavailable)?;
        let Some(room) = rooms.into_iter().find(|room| room.name == name) else {
            return Ok(None);
        };
        if room.sid.is_empty() {
            return Err(ControlError::Unavailable);
        }
        let participants = self
            .rooms
            .list_participants(&name)
            .await
            .map_err(|_| ControlError::Unavailable)?;
        for participant in participants {
            match main_seat(
                state,
                community.as_uuid().as_u128(),
                huddle.as_u128(),
                &participant,
            )
            .await
            {
                Ok(Some(_)) => return Ok(Some(room.sid)),
                Ok(None) | Err(ControlError::Denied) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
}
