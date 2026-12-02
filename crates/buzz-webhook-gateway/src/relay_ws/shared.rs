//! One authenticated socket per community and source agent within a custodian.
//! A single task reads frames. Publish receipts use event IDs, while every
//! reader gets its own wire subscription IDs and bounded inbox.
use crate::{channel_subscriptions::REFRESH_INTERVAL, remote_signer::RemoteSigner};
use buzz_ws_client::{
    connection::PUBLISH_OK_TIMEOUT_SECS, NostrWsConnection, OkResponse, RelayMessage, WsClientError,
};
use nostr::{Event, PublicKey, Url};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch, Mutex},
    time::{sleep_until, timeout, Instant},
};
use uuid::Uuid;

const CAPACITY: usize = 64;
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
            if let Ok(connection) = connection {
                ready.send_replace(true);
                // Dropping the receiver signals every reader and outstanding publisher.
                let _ = serve(connection, &mut pending).await;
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
        }
    }
}

/// A caller's view of the shared socket. Dropping it closes its subscriptions.
pub(crate) struct SharedSession {
    commands: mpsc::Sender<Command>,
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
        wire: String,
        route: Route,
        filters: Vec<Value>,
    },
    Close(String),
    Publish(Box<Event>, oneshot::Sender<OkResponse>),
    Sweep,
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

    pub(super) async fn publish(&self, event: Event) -> Result<OkResponse, WsClientError> {
        let (reply, result) = oneshot::channel();
        self.queue(Command::Publish(Box::new(event), reply))?;
        timeout(RESPONSE_TIMEOUT, result)
            .await
            .map_err(|_| WsClientError::Timeout)?
            .map_err(|_| WsClientError::ConnectionClosed)
    }

    pub(super) fn request(&mut self, id: &str, filters: Vec<Value>) -> Result<(), WsClientError> {
        let wire = self
            .ids
            .entry(id.to_owned())
            .or_insert_with(|| Uuid::new_v4().to_string())
            .clone();
        self.queue(Command::Request {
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

    pub(super) async fn next(&mut self) -> Result<RelayMessage, WsClientError> {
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
    receipts: HashMap<String, (Instant, oneshot::Sender<OkResponse>)>,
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
                let mut frame = vec![json!("REQ"), json!(wire)];
                frame.extend(filters);
                self.routes.insert(wire, route);
                send(connection, Value::Array(frame)).await
            }
            Command::Close(wire) if self.routes.remove(&wire).is_some() => {
                send(connection, json!(["CLOSE", wire])).await
            }
            Command::Publish(event, reply) if !reply.is_closed() => {
                let id = event.id.to_hex();
                if self.receipts.len() < CAPACITY && !self.receipts.contains_key(&id) {
                    self.receipts
                        .insert(id, (Instant::now() + RESPONSE_TIMEOUT, reply));
                    send(connection, json!(["EVENT", event])).await?;
                }
                // A dropped reply makes the outbox retry an already pending ID or a full socket.
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn received(&mut self, mut message: RelayMessage) -> Result<(), WsClientError> {
        match &mut message {
            RelayMessage::Ok(ok) => {
                if let Some((_, reply)) = self.receipts.remove(&ok.event_id) {
                    let _ = reply.send(ok.clone());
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
