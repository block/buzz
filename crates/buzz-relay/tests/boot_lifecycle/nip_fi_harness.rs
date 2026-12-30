//! Shared fixtures for the JWT and Nostr boot suites.
use super::VALID_RELAY_PRIVATE_KEY;
use futures_util::{SinkExt, StreamExt};
use nostr::Keys;
use serde_json::Value;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

pub(super) const OPERATOR: &str = "operator.example.org";
pub(super) const TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const EVIDENCE_HEADER: &str = "nostr-federated-identity";
pub(super) const OPERATOR_PATH: &str = "/operator/communities/nip-fi-allowlist";
pub(super) const COMMUNITY_PATH: &str = "/api/nip-fi/allowlist";
pub(super) const ADD: u16 = 9037;
pub(super) const REMOVE: u16 = 9038;
pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub(super) const DENIED_NOTICE: &str = "restricted: authorization denied";

pub(super) async fn send(socket: &mut Socket, frame: Value) {
    tokio::time::timeout(TIMEOUT, socket.send(Message::text(frame.to_string())))
        .await
        .expect("WebSocket send deadline")
        .expect("WebSocket send");
}

pub(super) async fn ws_frame(socket: &mut Socket, matches: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if matches(&frame) {
                        return frame;
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("expected a matching frame on the socket, got {other:?}"),
            }
        }
    })
    .await
    .expect("deadline waiting for matching WebSocket frame")
}

pub(super) struct Community {
    pub(super) host: &'static str,
    pub(super) id: buzz_core::CommunityId,
    pub(super) owner: Keys,
}

pub(super) async fn seed(host: &'static str, members_only: bool) -> Community {
    let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
    let db = buzz_db::Db::from_pool(sqlx::PgPool::connect(&database_url).await.unwrap());
    let owner = Keys::generate();
    let relay_keys = Keys::parse(VALID_RELAY_PRIVATE_KEY).unwrap();
    let result = db
        .create_community_with_owner_and_nip_fi_policy(
            buzz_db::Scope::Fleet,
            host,
            &owner.public_key().to_hex(),
            &[],
            false,
            members_only,
            &relay_keys,
        )
        .await
        .unwrap();
    let buzz_db::CreateCommunityWithOwnerResult::Created(community) = result.outcome else {
        panic!("fixture could not provision {host}");
    };
    Community {
        host,
        id: community.id,
        owner,
    }
}
