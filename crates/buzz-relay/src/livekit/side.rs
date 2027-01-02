//! Side grants depend on two exact, currently valid main admissions.
use super::{presence::Seat, sweep::main_seat, Control, ControlError};
use crate::state::AppState;
use buzz_huddle_gate::{decide, identity, room_name, Key, Name, Room};
use uuid::Uuid;

pub(super) struct SideAdmission {
    pub holder: Seat,
    pub agents: Vec<Seat>,
}

impl Control {
    pub(super) async fn side_admission(
        &self,
        state: &AppState,
        community: u128,
        huddle: Uuid,
        actor: Key,
        admission: u128,
    ) -> Result<SideAdmission, ControlError> {
        let main = room_name(
            &self.config.prefix,
            Name::Main {
                community,
                huddle: huddle.as_u128(),
            },
        );
        let participants = self
            .rooms
            .list_participants(&main)
            .await
            .map_err(|_| ControlError::Unavailable)?;
        let who = identity(actor, admission);
        let info = participants
            .iter()
            .find(|info| info.identity == who)
            .ok_or(ControlError::Denied)?;
        let holder = main_seat(state, community, huddle.as_u128(), info)
            .await?
            .ok_or(ControlError::Denied)?;
        let mut agents = Vec::new();
        for info in &participants {
            // Parse/filter before DB work, but never trust this as authority.
            let Some(candidate) = super::presence::seat(
                info,
                community,
                chrono::Utc::now().timestamp() as u64,
                false,
            ) else {
                continue;
            };
            let room = Room::Side {
                community,
                huddle: huddle.as_u128(),
                agent: buzz_huddle_gate::Party {
                    authorized: true,
                    ..candidate.party
                },
            };
            if candidate.party.owner.is_none() || decide(&holder.party, &room).is_none() {
                continue;
            }
            let Some(agent) = main_seat(state, community, huddle.as_u128(), info).await? else {
                continue;
            };
            agents.push(agent);
        }
        Ok(SideAdmission { holder, agents })
    }
}
