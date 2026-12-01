//! A single authenticated relay session. The owner drives reads and writes,
//! matching subscription IDs from relay messages.

use std::{sync::Arc, time::Duration};

use buzz_ws_client::{NostrWsConnection, RelayMessage, WsClientError};
use nostr::{Event, NostrSigner, Tag};
use serde_json::{json, Value};
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// One authenticated connection; the caller owns reconnect and message routing.
pub struct RelaySession {
    connection: NostrWsConnection,
}

impl RelaySession {
    pub(crate) fn from_connection(connection: NostrWsConnection) -> Self {
        Self { connection }
    }

    pub(crate) async fn send_event(
        &mut self,
        event: Event,
    ) -> Result<buzz_ws_client::OkResponse, WsClientError> {
        self.connection.send_event(event).await
    }

    /// Connect and complete NIP-42 authentication within a bounded time.
    pub async fn connect(
        url: &str,
        signer: &Arc<dyn NostrSigner>,
        auth_tag: Option<&Tag>,
    ) -> Result<Self, WsClientError> {
        let connection = timeout(
            CONNECT_TIMEOUT,
            NostrWsConnection::connect_authenticated(url, signer, auth_tag),
        )
        .await
        .map_err(|_| WsClientError::Timeout)??;
        Ok(Self { connection })
    }

    pub(crate) async fn connect_with_connector(
        url: &str,
        signer: &Arc<dyn NostrSigner>,
        connector: Option<buzz_ws_client::Connector>,
    ) -> Result<Self, WsClientError> {
        let connection = timeout(CONNECT_TIMEOUT, async {
            let mut conn = NostrWsConnection::connect_with_headers_and_connector(
                url,
                buzz_ws_client::HeaderMap::new(),
                connector,
            )
            .await?;
            conn.authenticate(signer, None).await?;
            Ok::<_, WsClientError>(conn)
        })
        .await
        .map_err(|_| WsClientError::Timeout)??;
        Ok(Self { connection })
    }

    /// Send a subscription with raw Nostr filter objects.
    pub async fn request(&mut self, id: &str, filters: Vec<Value>) -> Result<(), WsClientError> {
        let mut request = vec![json!("REQ"), json!(id)];
        request.extend(filters);
        self.send(Value::Array(request)).await
    }

    /// Close a subscription.
    pub async fn close(&mut self, id: &str) -> Result<(), WsClientError> {
        self.send(json!(["CLOSE", id])).await
    }

    /// Read the next subscription message.
    pub async fn next(&mut self, wait: Duration) -> Result<RelayMessage, WsClientError> {
        // Bound the whole read, including a Pong write, not just the socket read.
        timeout(wait, self.connection.next_event(wait))
            .await
            .map_err(|_| WsClientError::Timeout)?
    }

    async fn send(&mut self, message: Value) -> Result<(), WsClientError> {
        timeout(WRITE_TIMEOUT, self.connection.send_raw(&message))
            .await
            .map_err(|_| WsClientError::Timeout)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use nostr::{EventBuilder, Keys, Kind};
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn authenticates_and_reads_subscription_messages() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::TextNote, "hello")
            .sign_with_keys(&keys)
            .unwrap();
        let expected = event.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.send(Message::Text(
                json!(["AUTH", "challenge"]).to_string().into(),
            ))
            .await
            .unwrap();
            let auth: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(auth[0], "AUTH");
            let auth_event: Event = serde_json::from_value(auth[1].clone()).unwrap();
            auth_event.verify().unwrap();
            ws.send(Message::Text(
                json!(["OK", auth_event.id.to_hex(), true, ""])
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let req: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(
                req,
                json!(["REQ", "sub", {"#h": ["channel"], "kinds": [30078]}, {"authors": ["abc"]}])
            );
            for msg in [
                json!(["EVENT", "sub", expected]),
                json!(["EOSE", "sub"]),
                json!(["CLOSED", "sub", "closed"]),
            ] {
                ws.send(Message::Text(msg.to_string().into()))
                    .await
                    .unwrap();
            }
            let close: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(close, json!(["CLOSE", "sub"]));
        });
        let signer: Arc<dyn NostrSigner> = Arc::new(keys);
        let mut session = RelaySession::connect(&url, &signer, None).await.unwrap();
        session
            .request(
                "sub",
                vec![
                    json!({"#h": ["channel"], "kinds": [30078]}),
                    json!({"authors": ["abc"]}),
                ],
            )
            .await
            .unwrap();
        let wait = Duration::from_secs(2);
        assert!(
            matches!(session.next(wait).await.unwrap(), RelayMessage::Event { subscription_id, .. } if subscription_id == "sub")
        );
        assert!(
            matches!(session.next(wait).await.unwrap(), RelayMessage::Eose { subscription_id } if subscription_id == "sub")
        );
        assert!(
            matches!(session.next(wait).await.unwrap(), RelayMessage::Closed { subscription_id, message } if subscription_id == "sub" && message == "closed")
        );
        session.close("sub").await.unwrap();
        server.await.unwrap();
    }
}
