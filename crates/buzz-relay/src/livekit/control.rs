//! The RoomService and token-signing boundary. No media SDK is linked here.

use std::{collections::HashMap, time::Duration};

use buzz_huddle_gate::{
    decide, identity, parse_room, room_name, Name, Parsed, Party, Room, Sources,
};
use livekit_api::{
    access_token::VideoGrants,
    services::room::{RemoveParticipantOptions, RoomClient},
};
use serde::Serialize;

use super::LiveKitConfig;

/// Failures never include a credential or a token.
#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    /// Authority or an elapsed deadline refused a mint.
    #[error("huddle access denied")]
    Denied,
    /// Signing or RoomService failed.
    #[error("huddle service unavailable")]
    Unavailable,
}

/// A private HTTP grant. Deliberately has no Debug implementation.
#[derive(Serialize)]
pub struct GrantResponse {
    /// Client-facing LiveKit URL.
    pub url: String,
    /// Bearer token, never persisted or logged.
    pub token: String,
    /// Exact room bound into the token.
    pub room: String,
    /// Opaque main admission.
    pub admission: String,
    /// Canonical pubkey/admission identity.
    pub identity: String,
    /// Absolute Buzz lease deadline, in Unix seconds.
    pub deadline: u64,
}

/// A configured control client, usable only after its revocation probe passes.
pub struct Control {
    pub(super) config: LiveKitConfig,
    pub(super) rooms: RoomClient,
    pub(super) wake: tokio::sync::Notify,
    /// Communities the next triggered pass must cover. `None` is every room.
    pub(super) wanted: std::sync::Mutex<std::collections::HashSet<Option<u128>>>,
    /// The latest revocation probe passed. Mint refuses while it is false.
    revocable: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(super) unavailable_main: std::sync::Mutex<Option<String>>,
    #[cfg(test)]
    pub(super) renewal_checks: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(super) trace_steps: std::sync::Mutex<Vec<buzz_conformance::livekit::HuddleStep>>,
    #[cfg(test)]
    pub(super) renewal_barrier:
        std::sync::Mutex<Option<std::sync::Arc<super::renew::RenewalBarrier>>>,
}

impl Control {
    pub(crate) fn lease(&self) -> Duration {
        self.config.lease
    }

    /// Probe the server before returning a mint-capable client.
    pub async fn connect(config: LiveKitConfig) -> Result<Self, ControlError> {
        let rooms = RoomClient::with_api_key(&config.api_url, &config.api_key, &config.api_secret)
            .with_failover(false)
            .with_request_timeout(Duration::from_secs(5));
        probe(&rooms, &config.prefix).await?;
        Ok(Self {
            config,
            rooms,
            wake: tokio::sync::Notify::new(),
            wanted: Default::default(),
            revocable: true.into(),
            #[cfg(test)]
            unavailable_main: std::sync::Mutex::new(None),
            #[cfg(test)]
            renewal_checks: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            trace_steps: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            renewal_barrier: std::sync::Mutex::new(None),
        })
    }

    /// Re-probe revocation; mint stays gated until a probe passes again.
    pub(super) async fn reprobe(&self) -> Result<(), ControlError> {
        let result = probe(&self.rooms, &self.config.prefix).await;
        let passed = result.is_ok();
        // Log transitions only, so a refused join is explained exactly once.
        if self
            .revocable
            .swap(passed, std::sync::atomic::Ordering::SeqCst)
            != passed
        {
            if passed {
                tracing::info!("LiveKit revocation probe passed; huddle mint restored");
            } else {
                tracing::warn!(
                    "LiveKit revocation probe failed; huddle mint refused until it passes"
                );
            }
        }
        result
    }

    /// Refuse while the latest probe shows a minted token could not be revoked.
    pub(super) fn ready(&self) -> Result<(), ControlError> {
        self.revocable
            .load(std::sync::atomic::Ordering::SeqCst)
            .then_some(())
            .ok_or(ControlError::Unavailable)
    }

    /// Whether LiveKit would refuse this huddle's main room another seat.
    pub(super) async fn full(&self, community: u128, huddle: u128) -> Result<bool, ControlError> {
        let name = room_name(&self.config.prefix, Name::Main { community, huddle });
        let rooms = self
            .rooms
            .list_rooms(vec![name.clone()])
            .await
            .map_err(|_| ControlError::Unavailable)?;
        let Some(room) = rooms.into_iter().find(|room| room.name == name) else {
            return Ok(false);
        };
        // `num_participants` can lag a join, so count the seats themselves.
        let seats = self
            .rooms
            .list_participants(&name)
            .await
            .map_err(|_| ControlError::Unavailable)?;
        Ok(room.max_participants > 0 && seats.len() >= room.max_participants as usize)
    }

    /// Remove with an explicit future cutoff in seconds, regardless of sweep rate.
    pub async fn remove(
        &self,
        cause: &buzz_conformance::livekit::Cause,
        room: &str,
        identity: &str,
    ) -> Result<(), ControlError> {
        if matches!(parse_room(&self.config.prefix, room), Parsed::Foreign) {
            return Err(ControlError::Denied);
        }
        let cutoff = revocation_cutoff()?;
        self.rooms
            .remove_participant_with_options(
                room,
                identity,
                RemoveParticipantOptions {
                    revoke_token_ts: cutoff,
                },
            )
            .await
            .map_err(|error| {
                tracing::warn!(
                    operation = "RemoveParticipant",
                    room,
                    error = service_error(&error),
                    "LiveKit RoomService failed"
                );
                ControlError::Unavailable
            })?;
        self.trace_remove(cause, room, identity, cutoff as u64);
        Ok(())
    }

    /// Mint from the verified gate inputs and protected, relay-derived attributes.
    /// Callers must finish DB/FI admission before setting `party.authorized`.
    pub fn mint(
        &self,
        request: &[u8; 32],
        party: &Party,
        room: &Room,
        deadline: u64,
        attributes: HashMap<String, String>,
    ) -> Result<GrantResponse, ControlError> {
        self.ready()?;
        let (response, grant) = mint(
            &self.config,
            party,
            room,
            deadline,
            attributes,
            now_seconds()? as u64,
        )
        .inspect_err(|error| {
            // A deadline refusal is not a rejection by the grant table.
            if matches!(error, ControlError::Denied) && decide(party, room).is_none() {
                self.trace_refuse(party, room);
            }
        })?;
        self.trace_mint(request, party, room, &response.room, grant);
        Ok(response)
    }
}

/// LiveKit answers `not_found` here when token revocation is off, so only an
/// accepted removal shows that a revoked admission stays out. It sends the
/// cutoff evictions send, so clock skew that rejects them fails the probe too.
async fn probe(rooms: &RoomClient, prefix: &str) -> Result<(), ControlError> {
    // Random, deliberately noncanonical room: no real admission can use it.
    let probe = format!("{prefix}:probe:{}", uuid::Uuid::new_v4());
    rooms
        .remove_participant_with_options(
            &probe,
            "probe",
            RemoveParticipantOptions {
                revoke_token_ts: revocation_cutoff()?,
            },
        )
        .await
        .map_err(|_| ControlError::Unavailable)?;
    Ok(())
}

// Log categories only: SDK messages, URLs and response bodies may contain secrets.
pub(super) fn service_error(error: &livekit_api::services::ServiceError) -> &str {
    use livekit_api::services::{ServerError, ServiceError};
    match error {
        ServiceError::Twirp(ServerError::Twirp(error)) => match error.code.as_str() {
            "canceled"
            | "unknown"
            | "invalid_argument"
            | "malformed"
            | "deadline_exceeded"
            | "not_found"
            | "bad_route"
            | "already_exists"
            | "permission_denied"
            | "unauthenticated"
            | "resource_exhausted"
            | "failed_precondition"
            | "aborted"
            | "out_of_range"
            | "unimplemented"
            | "internal"
            | "unavailable"
            | "data_loss" => &error.code,
            _ => "other",
        },
        ServiceError::Twirp(ServerError::Request(error)) if error.is_timeout() => "timeout",
        ServiceError::Twirp(ServerError::Request(error)) if error.is_decode() => "response_decode",
        ServiceError::Twirp(ServerError::Request(_)) => "transport",
        ServiceError::Twirp(ServerError::Url(_)) => "url",
        ServiceError::Twirp(ServerError::Prost(_)) => "decode",
        ServiceError::AccessToken(_) => "access_token",
        ServiceError::Env(_) => "environment",
    }
}

fn now_seconds() -> Result<i64, ControlError> {
    let now = chrono::Utc::now().timestamp();
    if now <= 0 {
        return Err(ControlError::Unavailable);
    }
    Ok(now)
}

/// LiveKit accepts a cutoff only within 60 s of its own clock.
fn revocation_cutoff() -> Result<i64, ControlError> {
    now_seconds()?
        .checked_add(30)
        .ok_or(ControlError::Unavailable)
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    sub: &'a str,
    nbf: u64,
    exp: u64,
    video: VideoGrants,
    attributes: HashMap<String, String>,
}

fn mint(
    config: &LiveKitConfig,
    party: &Party,
    room: &Room,
    deadline: u64,
    mut attributes: HashMap<String, String>,
    now: u64,
) -> Result<(GrantResponse, buzz_huddle_gate::Grant), ControlError> {
    let grant = decide(party, room).ok_or(ControlError::Denied)?;
    if deadline <= now || deadline > now.saturating_add(config.lease.as_secs()) {
        return Err(ControlError::Denied);
    }
    // A side seat also carries its agent's deadline, which only the agent's
    // renewals move (presence::seat).
    if matches!(room, Room::Side { .. }) {
        attributes.insert("buzz.agent.deadline".into(), deadline.to_string());
    } else {
        attributes.remove("buzz.agent.deadline");
    }
    attributes.remove(super::presence::TIMEOUT_MIC);
    if party.timed_out
        && super::presence::permission_ceiling(party, room)
            .is_some_and(|grant| grant.publish == Sources::Mic)
    {
        attributes.insert(super::presence::TIMEOUT_MIC.into(), "1".into());
    }
    let name = match room {
        Room::Main { community, huddle } => Name::Main {
            community: *community,
            huddle: *huddle,
        },
        Room::Side {
            community,
            huddle,
            agent,
        } => Name::Side {
            community: *community,
            huddle: *huddle,
            agent: agent.key,
            admission: agent.admission,
        },
    };
    let room = room_name(&config.prefix, name);
    let identity = identity(party.key, party.admission);
    attributes.insert("buzz.deadline".into(), deadline.to_string());
    attributes.remove("buzz.owner");
    if let Some(owner) = party.owner {
        attributes.insert("buzz.owner".into(), hex::encode(owner.to_bytes()));
    }
    let sources = match grant.publish {
        Sources::None => vec![],
        Sources::Mic => vec!["microphone".into()],
    };
    let claims = Claims {
        iss: &config.api_key,
        sub: &identity,
        nbf: now,
        exp: deadline,
        video: VideoGrants {
            room_join: true,
            room: room.clone(),
            can_publish: Some(grant.publish != Sources::None),
            can_subscribe: Some(grant.subscribe),
            can_publish_data: Some(false),
            can_update_own_metadata: Some(false),
            can_publish_sources: sources,
            ..Default::default()
        },
        attributes,
    };
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(config.api_secret.as_bytes()),
    )
    .map_err(|_| ControlError::Unavailable)?;
    Ok((
        GrantResponse {
            url: config.url.clone(),
            token,
            room,
            admission: format!("{:032x}", party.admission),
            identity,
            deadline,
        },
        grant,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_huddle_gate::Key;

    #[tokio::test]
    async fn startup_refuses_disabled_revocation_and_remove_uses_seconds_plus_thirty() {
        use axum::{body::Bytes, http::StatusCode, routing::post, Router};
        use prost::Message;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let enabled = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let flag = enabled.clone();
        let router = Router::new().route(
            "/twirp/livekit.RoomService/RemoveParticipant",
            post(move |body: Bytes| {
                let tx = tx.clone();
                let flag = flag.clone();
                async move {
                    let request = livekit_protocol::RoomParticipantIdentity::decode(body).unwrap();
                    tx.send(request).await.unwrap();
                    if flag.load(Ordering::SeqCst) {
                        (StatusCode::OK, Vec::new())
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            br#"{"code":"not_found","msg":"participant does not exist"}"#.to_vec(),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = LiveKitConfig {
            url: format!("ws://{address}"),
            api_url: format!("http://{address}"),
            prefix: "buzz-test".into(),
            api_key: "example".into(),
            api_secret: "example-secret".into(),
            lease: Duration::from_secs(20),
            sweep_tick: Duration::from_secs(5),
        };
        let before_probe = now_seconds().unwrap();
        assert!(matches!(
            Control::connect(config.clone()).await,
            Err(ControlError::Unavailable)
        ));
        let probe = rx.recv().await.unwrap();
        assert!(probe.room.starts_with("buzz-test:probe:"));
        assert_eq!(probe.identity, "probe");
        // LiveKit bounds the cutoff against its own clock, so a probe with any
        // other cutoff could pass while it rejects every removal.
        assert!((before_probe + 30..=now_seconds().unwrap() + 30).contains(&probe.revoke_token_ts));
        enabled.store(true, Ordering::SeqCst);
        let control = Control::connect(config).await.unwrap();
        rx.recv().await.unwrap();
        assert!(matches!(
            control
                .remove(
                    &buzz_conformance::livekit::Cause::Pass("test".into()),
                    "other:room",
                    "holder"
                )
                .await,
            Err(ControlError::Denied)
        ));
        assert!(rx.try_recv().is_err());
        let before = now_seconds().unwrap();
        control
            .remove(
                &buzz_conformance::livekit::Cause::Pass("test".into()),
                "buzz-test:room",
                "holder",
            )
            .await
            .unwrap();
        let remove = rx.recv().await.unwrap();
        assert_eq!(remove.room, "buzz-test:room");
        assert_eq!(remove.identity, "holder");
        assert!((before + 30..=now_seconds().unwrap() + 30).contains(&remove.revoke_token_ts));
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn signed_tokens_preserve_all_four_seats_and_reject_denied_or_expired() {
        let config = LiveKitConfig {
            url: "wss://media.example.org/".into(),
            api_url: "https://media.example.org/".into(),
            prefix: "buzz".into(),
            api_key: "example-key".into(),
            api_secret: "example-secret".into(),
            lease: Duration::from_secs(120),
            sweep_tick: Duration::from_secs(30),
        };
        let human = Party {
            key: Key::from_bytes([1; 32]),
            admission: 1,
            community: 1,
            owner: None,
            authorized: true,
            timed_out: false,
        };
        let agent = Party {
            key: Key::from_bytes([2; 32]),
            admission: 2,
            community: 1,
            owner: Some(human.key),
            authorized: true,
            timed_out: false,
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
        let now = chrono::Utc::now().timestamp() as u64;
        for (party, room, publish, subscribe, sources) in [
            (&human, &main, true, true, vec!["microphone"]),
            (&agent, &main, true, false, vec!["microphone"]),
            (&human, &side, true, false, vec!["microphone"]),
            (&agent, &side, false, true, vec![]),
        ] {
            let response = mint(&config, party, room, now + 120, HashMap::new(), now)
                .unwrap()
                .0;
            let claims = jsonwebtoken::decode::<serde_json::Value>(
                &response.token,
                &jsonwebtoken::DecodingKey::from_secret(config.api_secret.as_bytes()),
                &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
            )
            .unwrap()
            .claims;
            assert_eq!(claims["sub"], response.identity);
            assert_eq!(claims["exp"], now + 120);
            let deadline = (now + 120).to_string();
            assert_eq!(claims["attributes"]["buzz.deadline"], deadline);
            assert_eq!(
                claims["attributes"].get("buzz.agent.deadline"),
                matches!(room, Room::Side { .. }).then_some(&serde_json::json!(deadline))
            );
            assert_eq!(claims["nbf"], now);
            let video = &claims["video"];
            assert_eq!(video["room"], response.room);
            assert_eq!(video["roomJoin"], true);
            assert_eq!(video["canPublish"], publish);
            assert_eq!(video["canSubscribe"], subscribe);
            assert_eq!(video["canPublishData"], false);
            assert_eq!(video["canUpdateOwnMetadata"], false);
            assert_eq!(
                video
                    .get("canPublishSources")
                    .cloned()
                    .unwrap_or(serde_json::json!([])),
                serde_json::json!(sources)
            );
            assert!(video.get("roomAdmin").is_none());
        }
        for party in [
            Party {
                authorized: false,
                ..human
            },
            Party {
                community: 3,
                ..human
            },
        ] {
            assert!(matches!(
                mint(&config, &party, &main, now + 120, HashMap::new(), now),
                Err(ControlError::Denied)
            ));
        }
        assert!(matches!(
            mint(&config, &human, &main, now, HashMap::new(), now),
            Err(ControlError::Denied)
        ));
        assert!(matches!(
            mint(&config, &human, &main, now + 121, HashMap::new(), now),
            Err(ControlError::Denied)
        ));
    }
}
