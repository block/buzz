//! One authenticated socket per community and source agent within a custodian.
//! A single task reads frames. Publish receipts use event IDs, while every
//! reader gets its own wire subscription IDs and bounded inbox. A publish
//! beyond the receipt limit waits for an earlier one to be acknowledged.
use crate::{channel_subscriptions::REFRESH_INTERVAL, remote_signer::RemoteSigner};
use buzz_ws_client::{
    connection::PUBLISH_OK_TIMEOUT_SECS, NostrWsConnection, OkResponse, RelayMessage, WsClientError,
};
use nostr::{Event, PublicKey, Url};
use serde_json::{json, Value};
use std::{
    collections::{hash_map::Entry, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch, Mutex, OwnedSemaphorePermit, Semaphore},
    time::{sleep_until, timeout, Instant},
};
use uuid::Uuid;

/// The commands queued, the subscriptions open and the publishes awaiting an
/// acknowledgement on one socket are each bounded by this.
pub(crate) const CAPACITY: usize = 64;
const MAX_SOCKETS: usize = 4096;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(PUBLISH_OK_TIMEOUT_SECS);
const INBOX: usize = 1024; // the largest initial membership snapshot is 1000 events
const IDLE: Duration = Duration::from_secs(60);
type Key = (Url, PublicKey);

#[derive(Clone, Default)]
pub(crate) struct SharedSockets(Arc<Mutex<HashMap<Key, Endpoint>>>);

#[derive(Clone)]
struct Endpoint {
    commands: mpsc::Sender<Command>,
    ready: watch::Receiver<bool>,
    /// One permit for each publish queued or awaiting its acknowledgement.
    slots: Arc<Semaphore>,
}

impl SharedSockets {
    pub(crate) async fn session(
        &self,
        custodian: &RemoteSigner,
        url: &str,
        agent: PublicKey,
    ) -> Result<SharedSession, WsClientError> {
        let origin = Url::parse(url).map_err(|e| WsClientError::Url(e.to_string()))?;
        let key = (origin, agent);
        let mut endpoints = self.0.lock().await;
        if endpoints.get(&key).is_some_and(|e| e.commands.is_closed()) {
            endpoints.remove(&key);
        }
        if endpoints.len() >= MAX_SOCKETS && !endpoints.contains_key(&key) {
            return Err(busy());
        }
        let endpoint = endpoints
            .entry(key.clone())
            .or_insert_with(|| self.start(key, custodian.clone()))
            .clone();
        drop(endpoints);
        let mut ready = endpoint.ready;
        ready
            .wait_for(|connected| *connected)
            .await
            .map_err(|_| WsClientError::ConnectionClosed)?;
        let (inbox, messages) = mpsc::channel(INBOX);
        Ok(SharedSession {
            commands: endpoint.commands,
            slots: endpoint.slots,
            inbox,
            messages,
            ids: HashMap::new(),
        })
    }

    fn start(&self, key: Key, custodian: RemoteSigner) -> Endpoint {
        let (commands, mut pending) = mpsc::channel(CAPACITY);
        let (ready, state) = watch::channel(false);
        let entries = Arc::downgrade(&self.0);
        let generation = commands.downgrade();
        tokio::spawn(async move {
            let connection = custodian.connect(key.0.as_str(), key.1).await;
            drop(custodian);
            match connection {
                Ok(connection) => {
                    ready.send_replace(true);
                    // Dropping the receiver signals every reader and outstanding publisher.
                    let _ = serve(connection, &mut pending).await;
                }
                Err(error) => warn_connect_failure(&error),
            }
            drop(pending);
            drop(ready);
            if let Some(entries) = entries.upgrade() {
                let mut entries = entries.lock().await;
                if entries.get(&key).is_some_and(|e| {
                    generation
                        .upgrade()
                        .is_some_and(|tx| tx.same_channel(&e.commands))
                }) {
                    entries.remove(&key);
                }
            }
        });
        Endpoint {
            commands,
            ready: state,
            slots: Arc::new(Semaphore::new(CAPACITY)),
        }
    }
}

fn warn_connect_failure(error: &WsClientError) {
    let upgrade_status = error.upgrade_rejection().map(|(status, _)| status);
    let reason = match error {
        WsClientError::WebSocket(_) if upgrade_status.is_some() => "upgrade_rejected",
        WsClientError::WebSocket(_) => "websocket",
        WsClientError::Json(_) => "invalid_json",
        WsClientError::EventBuilder(_) => "event_builder",
        WsClientError::Url(_) => "invalid_url",
        WsClientError::Timeout => "timeout",
        WsClientError::ConnectionClosed => "connection_closed",
        WsClientError::PolicyClose(_) => "policy_close",
        WsClientError::UnexpectedMessage(_) => "unexpected_message",
        WsClientError::AuthFailed(_) => "authentication",
        WsClientError::EventRejected(_) => "event_rejected",
        WsClientError::NoAuthChallenge => "missing_auth_challenge",
    };
    tracing::warn!(reason, upgrade_status, "relay WebSocket connection failed");
}

/// A caller's view of the shared socket. Dropping it closes its subscriptions.
pub(crate) struct SharedSession {
    commands: mpsc::Sender<Command>,
    slots: Arc<Semaphore>,
    inbox: mpsc::Sender<RelayMessage>,
    messages: mpsc::Receiver<RelayMessage>,
    ids: HashMap<String, String>,
}

struct Route {
    name: String,
    inbox: mpsc::Sender<RelayMessage>,
}

enum Command {
    Request {
        verb: &'static str,
        wire: String,
        route: Route,
        filters: Vec<Value>,
    },
    Close(String),
    Publish(Box<Event>, Receipt),
    Sweep,
}

/// A publisher's claim on the relay's answer. Its slot is free again once the
/// answer arrives, the publish is discarded or the socket closes.
struct Receipt {
    reply: oneshot::Sender<OkResponse>,
    _slot: OwnedSemaphorePermit,
}

fn busy() -> WsClientError {
    WsClientError::UnexpectedMessage("shared relay socket is busy".into())
}

impl SharedSession {
    fn queue(&self, command: Command) -> Result<(), WsClientError> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Closed(_) => WsClientError::ConnectionClosed,
                mpsc::error::TrySendError::Full(_) => busy(),
            })
    }

    /// Publish within the response timeout, which includes any wait for a slot.
    pub(super) async fn publish(&self, event: Event) -> Result<OkResponse, WsClientError> {
        timeout(RESPONSE_TIMEOUT, async {
            // A closing socket frees its slots, so no publisher waits on one for long.
            let slot = self.slots.clone().acquire_owned().await;
            let (reply, result) = oneshot::channel();
            let receipt = Receipt {
                reply,
                _slot: slot.map_err(|_| WsClientError::ConnectionClosed)?,
            };
            self.commands
                .send(Command::Publish(Box::new(event), receipt))
                .await
                .map_err(|_| WsClientError::ConnectionClosed)?;
            result.await.map_err(|_| WsClientError::ConnectionClosed)
        })
        .await
        .map_err(|_| WsClientError::Timeout)?
    }

    pub(super) fn request(&mut self, id: &str, filters: Vec<Value>) -> Result<(), WsClientError> {
        self.route_request("REQ", id, filters)
    }

    pub(crate) fn count(&mut self, id: &str, filter: Value) -> Result<(), WsClientError> {
        self.route_request("COUNT", id, vec![filter])
    }

    fn route_request(
        &mut self,
        verb: &'static str,
        id: &str,
        filters: Vec<Value>,
    ) -> Result<(), WsClientError> {
        let wire = self
            .ids
            .entry(id.to_owned())
            .or_insert_with(|| Uuid::new_v4().to_string())
            .clone();
        self.queue(Command::Request {
            verb,
            wire,
            route: Route {
                name: id.to_owned(),
                inbox: self.inbox.clone(),
            },
            filters,
        })
    }

    pub(super) fn close(&mut self, id: &str) -> Result<(), WsClientError> {
        if let Some(wire) = self.ids.get(id) {
            self.queue(Command::Close(wire.clone()))?;
            self.ids.remove(id);
        }
        Ok(())
    }

    pub(crate) async fn next(&mut self) -> Result<RelayMessage, WsClientError> {
        tokio::select! {
            biased;
            _ = self.commands.closed() => Err(WsClientError::ConnectionClosed),
            message = self.messages.recv() => message.ok_or(WsClientError::ConnectionClosed),
        }
    }
}

impl Drop for SharedSession {
    fn drop(&mut self) {
        self.messages.close();
        // A full queue already wakes the owner, which sweeps on every command.
        if !self.ids.is_empty() {
            let _ = self.commands.try_send(Command::Sweep);
        }
    }
}

pub(super) async fn send(
    connection: &mut NostrWsConnection,
    frame: Value,
) -> Result<(), WsClientError> {
    timeout(super::WRITE_TIMEOUT, connection.send_raw(&frame))
        .await
        .map_err(|_| WsClientError::Timeout)?
}

#[derive(Default)]
struct Pending {
    routes: HashMap<String, Route>,
    receipts: HashMap<String, (Instant, Receipt)>,
}

impl Pending {
    async fn command(
        &mut self,
        connection: &mut NostrWsConnection,
        command: Command,
    ) -> Result<(), WsClientError> {
        let retired: Vec<_> = self
            .routes
            .extract_if(|_, route| route.inbox.is_closed())
            .map(|(wire, _)| wire)
            .collect();
        for wire in retired {
            send(connection, json!(["CLOSE", wire])).await?;
        }
        match command {
            Command::Request {
                verb,
                wire,
                route,
                filters,
            } if !route.inbox.is_closed() => {
                if self.routes.len() >= CAPACITY && !self.routes.contains_key(&wire) {
                    let closed = RelayMessage::Closed {
                        subscription_id: route.name.clone(),
                        message: "shared socket subscription limit".into(),
                    };
                    return route.deliver(closed);
                }
                let mut frame = vec![json!(verb), json!(wire)];
                frame.extend(filters);
                self.routes.insert(wire, route);
                send(connection, Value::Array(frame)).await
            }
            Command::Close(wire) if self.routes.remove(&wire).is_some() => {
                send(connection, json!(["CLOSE", wire])).await
            }
            Command::Publish(event, receipt) if !receipt.reply.is_closed() => {
                // The slots bound the receipts. A dropped receipt makes the
                // outbox retry an ID that still awaits its previous answer.
                if let Entry::Vacant(pending) = self.receipts.entry(event.id.to_hex()) {
                    pending.insert((Instant::now() + RESPONSE_TIMEOUT, receipt));
                    send(connection, json!(["EVENT", event])).await?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn received(&mut self, mut message: RelayMessage) -> Result<(), WsClientError> {
        match &mut message {
            RelayMessage::Ok(ok) => {
                if let Some((_, receipt)) = self.receipts.remove(&ok.event_id) {
                    let _ = receipt.reply.send(ok.clone());
                }
            }
            RelayMessage::Count {
                subscription_id, ..
            } => {
                if let Some(route) = self.routes.remove(subscription_id) {
                    subscription_id.clone_from(&route.name);
                    route.deliver(message)?;
                }
            }
            RelayMessage::Event {
                subscription_id, ..
            }
            | RelayMessage::Eose { subscription_id }
            | RelayMessage::Closed {
                subscription_id, ..
            } => {
                if let Some(route) = self.routes.get(subscription_id) {
                    subscription_id.clone_from(&route.name);
                    route.deliver(message)?;
                }
            }
            RelayMessage::Notice { .. } => {
                // Finite queries treat an unscoped NOTICE as a refusal.
                for route in self.routes.values() {
                    route.deliver(message.clone())?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Route {
    fn deliver(&self, message: RelayMessage) -> Result<(), WsClientError> {
        match self.inbox.try_send(message) {
            // A full inbox would yield an incomplete snapshot. Force a fresh sync.
            Err(mpsc::error::TrySendError::Full(_)) => Err(busy()),
            _ => Ok(()),
        }
    }
}

async fn serve(
    mut connection: NostrWsConnection,
    commands: &mut mpsc::Receiver<Command>,
) -> Result<(), WsClientError> {
    let mut pending = Pending::default();
    let now = Instant::now();
    // Renew custody admission even when requests keep the socket busy.
    let spread = Duration::from_millis((Uuid::new_v4().as_u128() % 30_000) as u64);
    let renew = now + REFRESH_INTERVAL - spread;
    let mut idle = now + IDLE;
    loop {
        let active_deadline = pending
            .receipts
            .values()
            .map(|(until, _)| *until)
            .min()
            .unwrap_or(renew)
            .min(renew);
        let deadline = if pending.routes.is_empty() {
            active_deadline.min(idle)
        } else {
            active_deadline
        };
        if Instant::now() >= deadline {
            return Ok(());
        }
        tokio::select! {
            _ = sleep_until(deadline) => return Ok(()),
            command = commands.recv() => {
                let Some(command) = command else { return Ok(()) };
                idle = Instant::now() + IDLE;
                // Cleanup can write several CLOSE frames before the command. A
                // stalled write must still release the socket at its deadline.
                tokio::select! {
                    biased;
                    _ = sleep_until(active_deadline) => return Ok(()),
                    result = pending.command(&mut connection, command) => result?,
                }
            }
            message = connection.next_event(IDLE) => match message {
                Err(WsClientError::Timeout) => continue,
                other => pending.received(other?)?,
            }
        }
    }
}
