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
        let listed = self.rooms.list_rooms(vec![]).await;
        let rooms = listed.as_ref().ok().map(|rooms| rooms.iter().filter(|room| matches!(
            parse_room(&self.config.prefix, &room.name),
            Parsed::Ours(Name::Side { community: c, huddle: h, .. }) if c == community && h == huddle
        )).map(|room| room.name.clone()).collect::<Vec<_>>());
        self.emit(HuddleAction::Leave {
            request: request.clone(),
            room: main.clone(),
            identity: who.clone(),
            rooms,
        });
        // A listing failure must not prevent tombstoning an absent/in-flight main.
        let mut failed = self.remove(&cause, &main, &who).await.is_err();
        let rooms = listed.map_err(|_| ControlError::Unavailable)?;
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
                        self.trace_listing(&cause, &room.name, Some(&participants));
                        for participant in participants {
                            if participant.identity == who {
                                continue;
                            }
                            failed |= self
                                .remove(&cause, &room.name, &participant.identity)
                                .await
                                .is_err();
                        }
                    }
                    Err(_) => {
                        self.trace_listing(&cause, &room.name, None);
                        failed = true;
                    }
                }
            }
            // Also tombstone our identity when it hasn't registered yet.
            failed |= self.remove(&cause, &room.name, &who).await.is_err();
        }
        if failed {
            Err(ControlError::Unavailable)
        } else {
            Ok(())
        }
    }
}
