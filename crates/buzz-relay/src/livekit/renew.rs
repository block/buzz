//! Renewal decisions contain absolute values; sending never extends a lease.
use super::{presence::Seat, sweep::main_seat, Control, ControlError};
use crate::state::AppState;
use buzz_huddle_gate::{identity, room_name, Name, Parsed, Party, Room};
use livekit_api::services::room::UpdateParticipantOptions;
use std::collections::HashMap;
use uuid::Uuid;

pub(super) struct Update {
    pub room: String,
    pub identity: String,
    pub deadline: u64,
    pub fi: String,
    pub decision: buzz_conformance::livekit::Decision,
    pub seat: buzz_conformance::livekit::Wire,
}

pub(super) struct Renewal {
    pub decided_at: u64,
    pub old_deadline: u64,
    pub main: Update,
    pub sides: Vec<Update>,
}

impl Control {
    pub(super) async fn plan_renewal(
        &self,
        state: &AppState,
        huddle: Uuid,
        party: Party,
        decided_at: u64,
        deadline: u64,
        attributes: &HashMap<String, String>,
    ) -> Result<Renewal, ControlError> {
        let community = party.community;
        let main = room_name(
            &self.config.prefix,
            Name::Main {
                community,
                huddle: huddle.as_u128(),
            },
        );
        let own = identity(party.key, party.admission);
        let infos = self
            .rooms
            .list_participants(&main)
            .await
            .map_err(|_| ControlError::Unavailable)?;
        let mut mains = HashMap::<(String, String), Seat>::new();
        let mut proofs = HashMap::new();
        for info in &infos {
            let Some(candidate) = super::presence::seat(info, community, decided_at) else {
                continue;
            };
            if info.identity != own
                && candidate.party.owner != Some(party.key)
                && party.owner != Some(candidate.party.key)
            {
                continue;
            }
            #[cfg(test)]
            self.renewal_checks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(seat) = main_seat(state, community, huddle.as_u128(), info).await? {
                proofs.insert(
                    info.identity.clone(),
                    info.attributes.get("buzz.fi").cloned().unwrap_or_default(),
                );
                mains.insert((main.clone(), info.identity.clone()), seat);
            }
        }
        let holder = mains
            .get(&(main.clone(), own.clone()))
            .ok_or(ControlError::Denied)?;
        if holder.party.owner != party.owner || deadline <= decided_at {
            return Err(ControlError::Denied);
        }
        let main_info = infos
            .iter()
            .find(|info| info.identity == own)
            .ok_or(ControlError::Denied)?;
        let main_wire =
            super::trace::wire(main_info.permission.as_ref().ok_or(ControlError::Denied)?);
        let main_decision = super::trace::decision(
            &holder.party,
            &Room::Main {
                community,
                huddle: huddle.as_u128(),
            },
        );
        let old_deadline = holder.deadline;
        let new_fi = attributes.get("buzz.fi").cloned().unwrap_or_default();
        let mut sides = Vec::new();
        for seat in mains.values().filter(|seat| {
            seat.party.owner.is_some()
                && (identity(seat.party.key, seat.party.admission) == own
                    || seat.party.owner == Some(party.key))
        }) {
            let name = Name::Side {
                community,
                huddle: huddle.as_u128(),
                agent: seat.party.key,
                admission: seat.party.admission,
            };
            let room = room_name(&self.config.prefix, name);
            let parsed = Parsed::Ours(name);
            let agent_id = identity(seat.party.key, seat.party.admission);
            let infos = self
                .rooms
                .list_participants(&room)
                .await
                .map_err(|_| ControlError::Unavailable)?;
            for info in infos {
                if info.identity != own && agent_id != own {
                    continue;
                }
                let Some((judged, judged_room)) =
                    self.side_decision(state, &parsed, &info, &mains).await?
                else {
                    continue;
                };
                let holder = &mains[&(main.clone(), info.identity.clone())];
                let agent = &mains[&(main.clone(), agent_id.clone())];
                let holder_deadline = if info.identity == own {
                    deadline
                } else {
                    holder.deadline
                };
                let agent_deadline = if agent_id == own {
                    deadline
                } else {
                    agent.deadline
                };
                sides.push(Update {
                    room: room.clone(),
                    identity: info.identity.clone(),
                    deadline: holder_deadline.min(agent_deadline),
                    decision: super::trace::decision(&judged, &judged_room),
                    seat: super::trace::wire(info.permission.as_ref().ok_or(ControlError::Denied)?),
                    fi: if info.identity == own {
                        new_fi.clone()
                    } else {
                        proofs[&info.identity].clone()
                    },
                });
            }
        }
        Ok(Renewal {
            decided_at,
            old_deadline,
            main: Update {
                room: main,
                identity: own,
                deadline,
                fi: new_fi,
                decision: main_decision,
                seat: main_wire,
            },
            sides,
        })
    }

    pub(super) async fn apply_renewal(
        &self,
        request: &[u8; 32],
        plan: Renewal,
    ) -> Result<u64, ControlError> {
        // The authenticated handler validates before handing off this decision.
        // An already-decided update may land late; there is no remote CAS.
        #[cfg(test)]
        {
            let barrier = self.renewal_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier.pause(&plan).await;
            }
        }
        tracing::debug!(decided_at = plan.decided_at, "applying huddle renewal");
        self.apply_update(request, &plan.main).await?;
        for update in &plan.sides {
            if self.apply_update(request, update).await.is_err() {
                tracing::warn!("LiveKit dependent renewal failed; seat retains its prior deadline");
            }
        }
        Ok(plan.main.deadline)
    }

    async fn apply_update(&self, request: &[u8; 32], update: &Update) -> Result<(), ControlError> {
        self.emit(buzz_conformance::livekit::HuddleAction::Update {
            request: hex::encode(request),
            room: update.room.clone(),
            identity: update.identity.clone(),
            deadline_s: update.deadline,
        });
        self.rooms
            .update_participant(
                &update.room,
                &update.identity,
                UpdateParticipantOptions {
                    // LiveKit removes attributes whose update value is empty.
                    attributes: HashMap::from([
                        ("buzz.deadline".into(), update.deadline.to_string()),
                        ("buzz.fi".into(), update.fi.clone()),
                    ]),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| ControlError::Unavailable)?;
        Ok(())
    }
}

#[cfg(test)]
pub(super) struct RenewalBarrier {
    arrived: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Snapshot>>>,
    pub release: tokio::sync::Notify,
}
#[cfg(test)]
#[derive(Debug)]
pub(super) struct Snapshot {
    pub decided_at: u64,
    pub updates: Vec<(String, String, u64)>,
}
#[cfg(test)]
impl RenewalBarrier {
    pub fn arm() -> (
        std::sync::Arc<Self>,
        tokio::sync::oneshot::Receiver<Snapshot>,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            std::sync::Arc::new(Self {
                arrived: std::sync::Mutex::new(Some(tx)),
                release: tokio::sync::Notify::new(),
            }),
            rx,
        )
    }
    async fn pause(&self, plan: &Renewal) {
        if let Some(tx) = self.arrived.lock().unwrap().take() {
            let _ = tx.send(Snapshot {
                decided_at: plan.decided_at,
                updates: std::iter::once(&plan.main)
                    .chain(&plan.sides)
                    .map(|u| (u.room.clone(), u.identity.clone(), u.deadline))
                    .collect(),
            });
        }
        self.release.notified().await;
    }
}
