//! Leave addresses only the authenticated actor's exact admission.
use super::{Control, ControlError};
use buzz_conformance::livekit::{Cause, HuddleAction};
use buzz_huddle_gate::{identity, parse_room, room_name, Key, Name, Parsed};

impl Control {
    pub(super) async fn leave(
        &self,
        request: &[u8; 32],
        community: u128,
        huddle: u128,
        actor: Key,
        admission: u128,
    ) -> Result<(), ControlError> {
        let who = identity(actor, admission);
        let main = room_name(&self.config.prefix, Name::Main { community, huddle });
        let request = hex::encode(request);
        let cause = Cause::Leave(request.clone());
        // This huddle's side rooms, parsed once: (name, agent, agent admission).
        let sides = self.rooms.list_rooms(vec![]).await.map(|rooms| {
            rooms
                .into_iter()
                .filter_map(|room| match parse_room(&self.config.prefix, &room.name) {
                    Parsed::Ours(Name::Side {
                        community: c,
                        huddle: h,
                        agent,
                        admission,
                    }) if c == community && h == huddle => Some((room.name, agent, admission)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        self.emit(HuddleAction::Leave {
            request: request.clone(),
            room: main.clone(),
            identity: who.clone(),
            rooms: sides
                .as_ref()
                .ok()
                .map(|sides| sides.iter().map(|(name, ..)| name.clone()).collect()),
        });
        // A listing failure must not prevent tombstoning an absent/in-flight main.
        let mut failed = self.remove(&cause, &main, &who).await.is_err();
        let sides = sides.map_err(|_| ControlError::Unavailable)?;
        for (room, agent, agent_admission) in sides {
            if agent == actor && agent_admission == admission {
                // Every seat here depends on this agent's exact main admission.
                match self.rooms.list_participants(&room).await {
                    Ok(participants) => {
                        self.trace_listing(&cause, &room, Some(&participants));
                        for participant in participants {
                            if participant.identity == who {
                                continue;
                            }
                            failed |= self
                                .remove(&cause, &room, &participant.identity)
                                .await
                                .is_err();
                        }
                    }
                    Err(_) => {
                        self.trace_listing(&cause, &room, None);
                        failed = true;
                    }
                }
            }
            // Tombstone our identity in every side room of the huddle, not only
            // those we were listed in: a side grant still in flight has not
            // registered yet, and the listing cannot say which grants exist.
            failed |= self.remove(&cause, &room, &who).await.is_err();
        }
        if failed {
            Err(ControlError::Unavailable)
        } else {
            Ok(())
        }
    }
}
