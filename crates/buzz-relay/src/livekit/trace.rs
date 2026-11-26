//! Typed effect traces. Tokens, FI assertions and API credentials never enter them.
use super::Control;
use buzz_conformance::livekit::{
    Decision, Grant, HuddleAction, HuddleStep, Party, Sources, HUDDLE_SCHEMA_VERSION,
};
use buzz_huddle_gate::{parse_room, Name, Parsed, Room};
use uuid::Uuid;

fn party(p: &buzz_huddle_gate::Party) -> Party {
    Party {
        key: hex::encode(p.key.to_bytes()),
        admission: format!("{:032x}", p.admission),
        community: Uuid::from_u128(p.community),
        owner: p.owner.map(|key| hex::encode(key.to_bytes())),
        authorized: p.authorized,
    }
}

impl Control {
    pub(super) fn trace_mint(
        &self,
        request: &[u8; 32],
        holder: &buzz_huddle_gate::Party,
        room: &Room,
        name: &str,
        grant: buzz_huddle_gate::Grant,
    ) {
        let (community, huddle, agent) = match room {
            Room::Main { community, huddle } => (*community, *huddle, None),
            Room::Side {
                community,
                huddle,
                agent,
            } => (*community, *huddle, Some(party(agent))),
        };
        self.emit(
            community,
            huddle,
            HuddleAction::Mint {
                request: hex::encode(request),
                room: name.into(),
                grant: Grant {
                    publish: match grant.publish {
                        buzz_huddle_gate::Sources::None => Sources::None,
                        buzz_huddle_gate::Sources::Mic => Sources::Mic,
                        buzz_huddle_gate::Sources::MicCameraScreen => Sources::MicCameraScreen,
                    },
                    subscribe: grant.subscribe,
                },
                decision: Decision {
                    party: party(holder),
                    agent,
                },
            },
        );
    }

    pub(super) fn trace_remove(&self, room: &str, identity: &str, revoke_ts_s: u64) {
        let Parsed::Ours(name) = parse_room(&self.config.prefix, room) else {
            // Malformed names have no trustworthy huddle scope for this schema.
            return;
        };
        let (community, huddle) = match name {
            Name::Main { community, huddle }
            | Name::Side {
                community, huddle, ..
            } => (community, huddle),
        };
        self.emit(
            community,
            huddle,
            HuddleAction::Remove {
                identity: identity.into(),
                room: room.into(),
                revoke_ts_s,
            },
        );
    }

    fn emit(&self, community: u128, huddle: u128, action: HuddleAction) {
        let step = HuddleStep {
            schema_version: HUDDLE_SCHEMA_VERSION,
            at_s: chrono::Utc::now().timestamp() as u64,
            community: Uuid::from_u128(community),
            huddle: Uuid::from_u128(huddle),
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
                Sources::MicCameraScreen => vec!["microphone", "camera", "screen_share"],
            };
            assert_eq!(
                serde_json::json!(sources),
                claims["video"]
                    .get("canPublishSources")
                    .cloned()
                    .unwrap_or(serde_json::json!([]))
            );
            mock.control
                .remove(&response.room, &response.identity)
                .await
                .unwrap();
        }
        let steps = mock.control.trace_steps.lock().unwrap().clone();
        assert_eq!(steps.len(), 8);
        buzz_conformance::livekit::check_huddle("buzz-http-test", &steps).unwrap();
        let encoded = serde_json::to_string(&steps).unwrap();
        assert!(!encoded.contains("test-secret"));
        assert!(!encoded.contains("buzz.fi"));
        let roundtrip: Vec<HuddleStep> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(steps, roundtrip);
        mock.fail_removals.lock().unwrap().insert(("buzz-http-test:00000000-0000-0000-0000-000000000001:00000000-0000-0000-0000-000000000002".into(), "failed".into()));
        assert!(mock.control.remove("buzz-http-test:00000000-0000-0000-0000-000000000001:00000000-0000-0000-0000-000000000002", "failed").await.is_err());
        assert_eq!(
            mock.control.trace_steps.lock().unwrap().len(),
            8,
            "failed removal must not claim success"
        );
        mock.server.abort();
    }
}
