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
        let Some(sid) = self.room_sid(&name).await? else {
            return Ok(None);
        };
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
                // The listing names a room, not a generation: report the SID
                // only if that room was not replaced around the listing.
                Ok(Some(_)) => {
                    return match self.room_sid(&name).await? {
                        Some(current) if current == sid => Ok(Some(sid)),
                        Some(_) => Err(ControlError::Unavailable),
                        None => Ok(None),
                    }
                }
                Ok(None) | Err(ControlError::Denied) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    async fn room_sid(&self, name: &str) -> Result<Option<String>, ControlError> {
        let rooms = self
            .rooms
            .list_rooms(vec![name.to_owned()])
            .await
            .map_err(|_| ControlError::Unavailable)?;
        match rooms.into_iter().find(|room| room.name == name) {
            Some(room) if room.sid.is_empty() => Err(ControlError::Unavailable),
            room => Ok(room.map(|room| room.sid)),
        }
    }
}
