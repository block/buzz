//! Reconstruct authority from current Buzz state; RoomService is only presence.
use super::{
    presence::{self, Seat},
    Control, ControlError,
};
use crate::state::AppState;
use buzz_huddle_gate::{decide, identity, parse_room, room_name, Name, Parsed, Room};
use std::collections::HashMap;
use uuid::Uuid;

impl Control {
    /// Inspect all owned rooms, evicting invalid seats. Foreign rooms are untouched.
    /// A failed list or remove is reported even when other rooms can be swept.
    pub async fn sweep(&self, state: &AppState) -> Result<(), ControlError> {
        let rooms = self
            .rooms
            .list_rooms(vec![])
            .await
            .map_err(|_| ControlError::Unavailable)?;
        let mut failed = false;
        let mut snapshots = Vec::new();
        for room in rooms {
            let parsed = parse_room(&self.config.prefix, &room.name);
            if matches!(parsed, Parsed::Foreign) {
                continue;
            }
            match self.rooms.list_participants(&room.name).await {
                Ok(participants) => snapshots.push((room.name, parsed, participants)),
                Err(_) => {
                    failed = true;
                }
            }
        }
        let mut mains: HashMap<(String, String), Seat> = HashMap::new();
        // Validate exact main admissions before dependent seats. This map lasts
        // one sweep only; it is not an authority cache or a retry ledger.
        for (name, parsed, participants) in &snapshots {
            if let Parsed::Ours(Name::Main { community, huddle }) = parsed {
                for info in participants {
                    let mut valid = None;
                    if let Some(mut seat) =
                        presence::seat(info, *community, chrono::Utc::now().timestamp() as u64)
                    {
                        seat.party.authorized = match presence::authorized(
                            state,
                            Uuid::from_u128(*huddle),
                            info,
                            &seat,
                        )
                        .await
                        {
                            Ok(allowed) => allowed,
                            Err(_) => {
                                failed = true;
                                false
                            }
                        };
                        if decide(
                            &seat.party,
                            &Room::Main {
                                community: *community,
                                huddle: *huddle,
                            },
                        )
                        .is_some_and(|grant| {
                            presence::permissions_match(info.permission.as_ref(), grant)
                        }) {
                            valid = Some(seat);
                        }
                    }
                    if let Some(seat) = valid {
                        mains.insert((name.clone(), info.identity.clone()), seat);
                    } else if self.remove(name, &info.identity).await.is_err() {
                        failed = true;
                    }
                }
            }
        }
        for (name, parsed, participants) in &snapshots {
            if matches!(parsed, Parsed::Ours(Name::Main { .. })) {
                continue;
            }
            for info in participants {
                let mut valid = false;
                if let Parsed::Ours(Name::Side {
                    community,
                    huddle,
                    agent,
                    admission,
                }) = parsed
                {
                    let main = room_name(
                        &self.config.prefix,
                        Name::Main {
                            community: *community,
                            huddle: *huddle,
                        },
                    );
                    let holder = mains.get(&(main.clone(), info.identity.clone()));
                    let agent = mains.get(&(main, identity(*agent, *admission)));
                    if let (Some(holder), Some(agent), Some(mut seat)) = (
                        holder,
                        agent,
                        presence::seat(info, *community, chrono::Utc::now().timestamp() as u64),
                    ) {
                        let now = chrono::Utc::now().timestamp() as u64;
                        if holder.deadline > now
                            && agent.deadline > now
                            && seat.deadline <= holder.deadline.min(agent.deadline)
                            && seat.party.owner == holder.party.owner
                            && seat.parent == holder.parent
                        {
                            seat.party.authorized = match presence::authorized(
                                state,
                                Uuid::from_u128(*huddle),
                                info,
                                &seat,
                            )
                            .await
                            {
                                Ok(allowed) => allowed,
                                Err(_) => {
                                    failed = true;
                                    false
                                }
                            };
                            valid = decide(
                                &seat.party,
                                &Room::Side {
                                    community: *community,
                                    huddle: *huddle,
                                    agent: agent.party,
                                },
                            )
                            .is_some_and(|grant| {
                                presence::permissions_match(info.permission.as_ref(), grant)
                            });
                        }
                    }
                }
                // Malformed names inside our namespace also reach this removal.
                if !valid && self.remove(name, &info.identity).await.is_err() {
                    failed = true;
                }
            }
        }
        if failed {
            Err(ControlError::Unavailable)
        } else {
            Ok(())
        }
    }
}
