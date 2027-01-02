//! Typed effect traces. Tokens, FI assertions and API credentials never enter them.
use super::Control;
use buzz_conformance::livekit::{
    Cause, Decision, Grant, HuddleAction, HuddleStep, Party, Renewed, Sources, Wire,
    HUDDLE_SCHEMA_VERSION,
};
use buzz_huddle_gate::Room;
use livekit_protocol::{ParticipantInfo, ParticipantPermission};
use uuid::Uuid;

fn party(p: &buzz_huddle_gate::Party) -> Party {
    Party {
        key: hex::encode(p.key.to_bytes()),
        admission: format!("{:032x}", p.admission),
        community: Uuid::from_u128(p.community),
        owner: p.owner.map(|key| hex::encode(key.to_bytes())),
        authorized: p.authorized,
        timed_out: p.timed_out,
    }
}

pub(super) fn decision(holder: &buzz_huddle_gate::Party, room: &Room) -> Decision {
    Decision {
        party: party(holder),
        agent: match room {
            Room::Main { .. } => None,
            Room::Side { agent, .. } => Some(party(agent)),
        },
    }
}

impl Control {
    pub(super) fn trace_renew(&self, request: &[u8; 32], plan: &super::renew::Renewal) {
        self.emit(HuddleAction::Renew {
            request: hex::encode(request),
            room: plan.main.room.clone(),
            identity: plan.main.identity.clone(),
            seats: std::iter::once(&plan.main)
                .chain(&plan.sides)
                .map(|update| Renewed {
                    room: update.room.clone(),
                    identity: update.identity.clone(),
                    decision: decision(&update.party, &update.grant_room),
                    seat: wire(
                        update
                            .permission
                            .as_ref()
                            .or(update.info.permission.as_ref())
                            .expect("a renewal requires observed participant permissions"),
                    ),
                    deadline_s: update.deadline,
                })
                .collect(),
        });
    }

    pub(super) fn trace_mint(
        &self,
        request: &[u8; 32],
        holder: &buzz_huddle_gate::Party,
        room: &Room,
        name: &str,
        grant: buzz_huddle_gate::Grant,
    ) {
        let agent = match room {
            Room::Main { .. } => None,
            Room::Side { agent, .. } => Some(party(agent)),
        };
        self.emit(HuddleAction::Mint {
            request: hex::encode(request),
            room: name.into(),
            grant: Grant {
                publish: match grant.publish {
                    buzz_huddle_gate::Sources::None => Sources::None,
                    buzz_huddle_gate::Sources::Mic => Sources::Mic,
                },
                subscribe: grant.subscribe,
            },
            decision: Decision {
                party: party(holder),
                agent,
            },
        });
    }

    pub(super) fn trace_refuse(&self, holder: &buzz_huddle_gate::Party, room: &Room) {
        let (name, agent) = match room {
            Room::Main { community, huddle } => (
                buzz_huddle_gate::Name::Main {
                    community: *community,
                    huddle: *huddle,
                },
                None,
            ),
            Room::Side {
                community,
                huddle,
                agent,
            } => (
                buzz_huddle_gate::Name::Side {
                    community: *community,
                    huddle: *huddle,
                    agent: agent.key,
                    admission: agent.admission,
                },
                Some(party(agent)),
            ),
        };
        self.emit(HuddleAction::Refuse {
            room: buzz_huddle_gate::room_name(&self.config.prefix, name),
            decision: Decision {
                party: party(holder),
                agent,
            },
        });
    }

    pub(super) fn trace_remove(&self, cause: &Cause, room: &str, identity: &str, revoke_ts_s: u64) {
        self.emit(HuddleAction::Remove {
            cause: cause.clone(),
            identity: identity.into(),
            room: room.into(),
            revoke_ts_s,
        });
    }

    pub(super) fn trace_listing(
        &self,
        scope: &Cause,
        room: &str,
        participants: Option<&[ParticipantInfo]>,
    ) {
        self.emit(HuddleAction::Listing {
            scope: scope.clone(),
            room: room.into(),
            identities: participants.map(|p| p.iter().map(|p| p.identity.clone()).collect()),
        });
    }

    pub(super) fn trace_deny(&self, pass: &str, room: &str, identity: &str) {
        self.emit(HuddleAction::Deny {
            pass: pass.into(),
            room: room.into(),
            identity: identity.into(),
        });
    }

    pub(super) fn trace_unavailable(&self, pass: &str, room: &str, identity: &str) {
        self.emit(HuddleAction::Unavailable {
            pass: pass.into(),
            room: room.into(),
            identity: identity.into(),
        });
    }

    pub(super) fn trace_keep(
        &self,
        pass: &str,
        name: &str,
        info: &ParticipantInfo,
        holder: &buzz_huddle_gate::Party,
        room: &Room,
    ) {
        // A kept decision has already required a present permission.
        let Some(permission) = info.permission.as_ref() else {
            tracing::error!("kept seat is missing its observed permission");
            self.trace_unavailable(pass, name, &info.identity);
            return;
        };
        self.emit(HuddleAction::Keep {
            pass: pass.into(),
            room: name.into(),
            identity: info.identity.clone(),
            decision: Decision {
                party: party(holder),
                agent: match room {
                    Room::Main { .. } => None,
                    Room::Side { agent, .. } => Some(party(agent)),
                },
            },
            seat: wire(permission),
        });
    }

    pub(super) fn emit(&self, action: HuddleAction) {
        let step = HuddleStep {
            schema_version: HUDDLE_SCHEMA_VERSION,
            at_s: chrono::Utc::now().timestamp() as u64,
            action,
        };
        #[cfg(test)]
        self.trace_steps.lock().unwrap().push(step.clone());
        if tracing::enabled!(target: "buzz::huddle_trace", tracing::Level::DEBUG) {
            match serde_json::to_string(&step) {
                Ok(json) => tracing::debug!(target: "buzz::huddle_trace", huddle_step = %json),
                Err(_) => tracing::warn!("huddle trace serialization failed"),
            }
        }
    }
}

// Exhaustive destructuring makes a protocol upgrade require a trace review.
#[allow(deprecated)]
pub(super) fn wire(permission: &ParticipantPermission) -> Wire {
    let ParticipantPermission {
        can_publish,
        can_subscribe,
        can_publish_data,
        can_publish_sources,
        can_update_metadata,
        hidden,
        recorder,
        agent,
        can_subscribe_metrics,
        can_manage_agent_session,
    } = permission;
    Wire {
        can_publish: *can_publish,
        can_subscribe: *can_subscribe,
        can_publish_data: *can_publish_data,
        can_publish_sources: can_publish_sources.clone(),
        can_update_metadata: *can_update_metadata,
        hidden: *hidden,
        recorder: *recorder,
        agent: *agent,
        can_subscribe_metrics: *can_subscribe_metrics,
        can_manage_agent_session: *can_manage_agent_session,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_huddle_gate::Key;
    use std::collections::HashMap;

    #[tokio::test]
    async fn effects_match_tokens_and_replay() {
        let mock = crate::livekit::test_support::Mock::start().await;
        let human = buzz_huddle_gate::Party {
            key: Key::from_bytes([1; 32]),
            admission: 1,
            community: 1,
            owner: None,
            authorized: true,
            timed_out: false,
        };
        let agent = buzz_huddle_gate::Party {
            key: Key::from_bytes([2; 32]),
            admission: 2,
            owner: Some(human.key),
            ..human
        };
        let main = Room::Main {
            community: 1,
            huddle: 2,
        };
        let side = Room::Side {
            community: 1,
            huddle: 2,
            agent,
        };
        for (i, (holder, room)) in [
            (&human, &main),
            (&agent, &main),
            (&human, &side),
            (&agent, &side),
        ]
        .into_iter()
        .enumerate()
        {
            let request = [i as u8; 32];
            let response = mock
                .control
                .mint(
                    &request,
                    holder,
                    room,
                    chrono::Utc::now().timestamp() as u64 + 20,
                    HashMap::new(),
                )
                .unwrap();
            let claims = jsonwebtoken::decode::<serde_json::Value>(
                &response.token,
                &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
                &jsonwebtoken::Validation::default(),
            )
            .unwrap()
            .claims;
            let step = mock
                .control
                .trace_steps
                .lock()
                .unwrap()
                .last()
                .cloned()
                .unwrap();
            let HuddleAction::Mint {
                request: recorded,
                room,
                grant,
                decision,
            } = step.action
            else {
                panic!("missing mint")
            };
            assert_eq!(recorded, hex::encode(request));
            assert_eq!(room, claims["video"]["room"]);
            assert_eq!(
                format!("{}:{}", decision.party.key, decision.party.admission),
                claims["sub"]
            );
            assert_eq!(grant.subscribe, claims["video"]["canSubscribe"]);
            assert_eq!(
                grant.publish != Sources::None,
                claims["video"]["canPublish"]
            );
            let sources: Vec<&str> = match grant.publish {
                Sources::None => vec![],
                Sources::Mic => vec!["microphone"],
            };
            assert_eq!(
                serde_json::json!(sources),
                claims["video"]
                    .get("canPublishSources")
                    .cloned()
                    .unwrap_or(serde_json::json!([]))
            );
            let pass = Uuid::new_v4().to_string();
            mock.control.emit(HuddleAction::Pass {
                pass: pass.clone(),
                rooms: vec![response.room.clone()],
            });
            mock.control.emit(HuddleAction::Listing {
                scope: Cause::Pass(pass.clone()),
                room: response.room.clone(),
                identities: Some(vec![response.identity.clone()]),
            });
            mock.control
                .trace_deny(&pass, &response.room, &response.identity);
            mock.control
                .remove(&Cause::Pass(pass), &response.room, &response.identity)
                .await
                .unwrap();
        }
        for room in [&main, &side] {
            let denied = buzz_huddle_gate::Party {
                authorized: false,
                ..human
            };
            assert!(matches!(
                mock.control.mint(
                    &[9; 32],
                    &denied,
                    room,
                    chrono::Utc::now().timestamp() as u64 + 20,
                    HashMap::new()
                ),
                Err(super::super::ControlError::Denied)
            ));
            let steps = mock.control.trace_steps.lock().unwrap();
            assert!(matches!(steps.last().unwrap().action,
                HuddleAction::Refuse { ref decision, .. } if !decision.party.authorized));
        }
        // A table-allowed seat with an elapsed deadline is not a table refusal.
        assert!(mock
            .control
            .mint(&[10; 32], &human, &main, 1, HashMap::new())
            .is_err());
        let steps = mock.control.trace_steps.lock().unwrap().clone();
        assert_eq!(steps.len(), 22);
        buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();
        let encoded = serde_json::to_string(&steps).unwrap();
        assert!(!encoded.contains("test-secret"));
        assert!(!encoded.contains("buzz.fi"));
        let roundtrip: Vec<HuddleStep> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(steps, roundtrip);
        mock.fail_removals.lock().unwrap().insert(("buzz-http-test:00000000-0000-0000-0000-000000000001:00000000-0000-0000-0000-000000000002".into(), "failed".into()));
        assert!(mock.control.remove(&Cause::Pass("failed".into()), "buzz-http-test:00000000-0000-0000-0000-000000000001:00000000-0000-0000-0000-000000000002", "failed").await.is_err());
        assert_eq!(
            mock.control.trace_steps.lock().unwrap().len(),
            22,
            "failed removal must not claim success"
        );
        mock.server.abort();
    }
}
