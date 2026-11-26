//! Leave addresses only the authenticated actor's exact admission.
use super::{Control, ControlError};
use buzz_huddle_gate::{identity, parse_room, room_name, Key, Name, Parsed};

impl Control {
    pub(super) async fn leave(
        &self,
        community: u128,
        huddle: u128,
        actor: Key,
        admission: u128,
    ) -> Result<(), ControlError> {
        let who = identity(actor, admission);
        let main = room_name(&self.config.prefix, Name::Main { community, huddle });
        // Tombstone even an absent main: the token may still be in flight.
        let mut failed = self.remove(&main, &who).await.is_err();
        let rooms = self
            .rooms
            .list_rooms(vec![])
            .await
            .map_err(|_| ControlError::Unavailable)?;
        for room in rooms {
            let Parsed::Ours(Name::Side {
                community: c,
                huddle: h,
                agent,
                admission: a,
            }) = parse_room(&self.config.prefix, &room.name)
            else {
                continue;
            };
            if c != community || h != huddle {
                continue;
            }
            if agent == actor && a == admission {
                // Every seat here depends on this agent's exact main admission.
                match self.rooms.list_participants(&room.name).await {
                    Ok(participants) => {
                        for participant in participants {
                            if participant.identity == who {
                                continue;
                            }
                            failed |= self
                                .remove(&room.name, &participant.identity)
                                .await
                                .is_err();
                        }
                    }
                    Err(_) => failed = true,
                }
            }
            // Also tombstone our identity when it hasn't registered yet.
            failed |= self.remove(&room.name, &who).await.is_err();
        }
        if failed {
            Err(ControlError::Unavailable)
        } else {
            Ok(())
        }
    }
}
