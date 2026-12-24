//! Multi-node fan-out: deliver events other relay nodes published to Redis to
//! this node's local subscribers.
//!
//! One dispatcher reads the pub/sub broadcast and only routes. Delivery runs on
//! [`WORKERS`] workers, each with a bounded queue. Every event of one
//! `(community, topic)` goes to the same worker, so each channel's events keep
//! their order while different channels are delivered concurrently.
//!
//! A slow delivery holds only its own worker and is delivered late. Falling
//! behind never closes a connection: a database stall slows every node's
//! deliveries at once, and closing their recipients then would send the whole
//! fleet back to that database at the same moment (Review-Proven Rule 9).
//!
//! An event is dropped on this node when its worker's queue is full, when one
//! delivery attempt runs past [`MAX_DELIVERY_ATTEMPT`] (a database connection
//! that stops answering would otherwise hold its worker forever), or when the
//! dispatcher lags the broadcast and skips it. Every drop is counted, and
//! the syncs the dropped events would have reached get `CLOSED "resync: ..."`
//! (NIP-AR Sync rule 5). A reaction whose derived recipients cannot be read
//! reaches the subscriptions its own tags match and is counted under
//! `recipients_unread` for the derived `#p` subscribers it missed; artifact
//! syncs do not subscribe to reactions. A plain subscription is not told. Its
//! client may replay the event when it next reconnects, but only if later
//! deliveries did not move its resume cursor past the event by more than the
//! client's replay slack. A live mention subscription is not told either: this
//! is a loss the relay does not signal (NIP-LM), and its client's periodic read
//! of history covers it.
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use buzz_core::event::StoredEvent;
use buzz_core::CommunityId;
use buzz_pubsub::ChannelEvent;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{broadcast, mpsc};
use tracing::warn;

use super::event::{
    deliver_pubsub_event, pubsub_route, pubsub_stored_event, take_local_echo, PubsubDelivery,
};
use crate::state::AppState;
use crate::subscription::FanoutRoute;

/// Delivery workers per node.
pub const WORKERS: usize = 16;
/// Events each worker may hold before the dispatcher drops new ones.
pub const WORKER_QUEUE: usize = 1024;
/// How long a worker spends on one delivery before dropping it. Measured
/// from when the worker starts the delivery, so time spent waiting in the
/// queue never counts: a stall delays a backlog instead of dropping it. The
/// bound only cuts off a delivery that hangs, such as an access-gate read on
/// a database connection that stopped answering.
pub const MAX_DELIVERY_ATTEMPT: Duration = Duration::from_secs(30);
/// The resync reason for a sync whose live entry was dropped here.
const LAG_RESYNC: &str = "resync: live delivery lagged";

/// An event waiting for its worker, with the kind of topic it arrived on. The
/// route travels with it so the worker delivers to the scopes that topic
/// reaches, and no others.
type Queued = (CommunityId, StoredEvent, FanoutRoute);

/// Start multi-node fan-out for `rx`: the dispatcher and its workers. The
/// returned handle ends when the broadcast closes.
pub fn spawn(
    state: Arc<AppState>,
    rx: broadcast::Receiver<ChannelEvent>,
) -> tokio::task::JoinHandle<()> {
    let (dispatcher, queues) = Dispatcher::new(WORKERS, WORKER_QUEUE);
    for queue in queues {
        tokio::spawn(run_worker(Arc::clone(&state), queue));
    }
    tokio::spawn(dispatcher.run(state, rx))
}

/// Delivers one worker's queue in order.
async fn run_worker(state: Arc<AppState>, mut queue: mpsc::Receiver<Queued>) {
    while let Some((community_id, stored, route)) = queue.recv().await {
        deliver_queued(&state, community_id, &stored, route).await;
    }
}

/// Deliver one queued event, dropping it when the attempt runs past
/// [`MAX_DELIVERY_ATTEMPT`] or could not match every subscription.
async fn deliver_queued(
    state: &Arc<AppState>,
    community_id: CommunityId,
    stored: &StoredEvent,
    route: FanoutRoute,
) {
    let delivery = deliver_pubsub_event(state, community_id, stored, route);
    match tokio::time::timeout(MAX_DELIVERY_ATTEMPT, delivery).await {
        Ok(PubsubDelivery::Complete) => {}
        Ok(PubsubDelivery::RecipientsUnread) => {
            // Artifact syncs do not subscribe to kind-7 reactions, and plain
            // `#p` subscriptions are never closed on a DB stall (Rule 9).
            metrics::counter!(
                "buzz_multinode_fanout_dropped_total",
                "reason" => "recipients_unread"
            )
            .increment(1);
        }
        Err(_) => drop_event(state, community_id, stored, route, "stale"),
    }
}

/// Count a dropped event and resync the syncs it would have reached. A
/// delivery cut off partway may have reached some of them; a resync costs
/// them a re-read, never a gap. No connection is closed.
fn drop_event(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
    route: FanoutRoute,
    reason: &'static str,
) {
    metrics::counter!("buzz_multinode_fanout_dropped_total", "reason" => reason).increment(1);
    let matches = state
        .sub_registry
        .fan_out_routed(community_id, stored, route);
    state.artifact_syncs.resync_matches(&matches, LAG_RESYNC);
}

/// Routes broadcast events to worker queues.
struct Dispatcher {
    queues: Vec<mpsc::Sender<Queued>>,
}

impl Dispatcher {
    /// A dispatcher over `workers` queues of `capacity` events, and the
    /// receiving ends for the workers.
    fn new(workers: usize, capacity: usize) -> (Self, Vec<mpsc::Receiver<Queued>>) {
        let (queues, receivers) = (0..workers.max(1))
            .map(|_| mpsc::channel(capacity.max(1)))
            .unzip();
        (Self { queues }, receivers)
    }

    async fn run(self, state: Arc<AppState>, mut rx: broadcast::Receiver<ChannelEvent>) {
        loop {
            match rx.recv().await {
                Ok(channel_event) => self.dispatch(&state, channel_event),
                Err(broadcast::error::RecvError::Lagged(skipped)) => self.lagged(&state, skipped),
                Err(broadcast::error::RecvError::Closed) => {
                    tracing::error!("Multi-node fan-out broadcast channel closed");
                    return;
                }
            }
        }
    }

    /// Queue one event on its worker, or drop it when that worker is full. A
    /// local echo was already delivered, so it is dropped before queueing.
    /// An addressed event reaches every node that reads mentions in its
    /// community, so one that no local subscription selects is skipped here,
    /// before it can take a queue slot or a worker's time.
    fn dispatch(&self, state: &AppState, channel_event: ChannelEvent) {
        if take_local_echo(state, &channel_event) {
            return;
        }
        let route = pubsub_route(&channel_event);
        let queue = &self.queues[self.worker_for(&channel_event)];
        let community_id = channel_event.community_id;
        let stored = pubsub_stored_event(channel_event);
        if route == FanoutRoute::Addressed
            && !state
                .sub_registry
                .has_addressed_interest(community_id, &stored)
        {
            metrics::counter!("buzz_multinode_fanout_addressed_skipped_total").increment(1);
            return;
        }
        if let Err(
            TrySendError::Full((community_id, stored, route))
            | TrySendError::Closed((community_id, stored, route)),
        ) = queue.try_send((community_id, stored, route))
        {
            drop_event(state, community_id, &stored, route, "queue_full");
        }
    }

    /// The worker for an event: by its topic, and for the addressed topic,
    /// which carries every channel of a community, by its channel too. A
    /// channel's events stay in order on one worker either way.
    fn worker_for(&self, channel_event: &ChannelEvent) -> usize {
        let mut hasher = DefaultHasher::new();
        (
            channel_event.community_id,
            channel_event.topic,
            channel_event.channel_id,
        )
            .hash(&mut hasher);
        (hasher.finish() % self.queues.len() as u64) as usize
    }

    /// The dispatcher skipped `skipped` events it never saw. Any sync may have
    /// missed one, so every sync resyncs.
    fn lagged(&self, state: &AppState, skipped: u64) {
        metrics::counter!("buzz_multinode_fanout_lag_total").increment(skipped);
        warn!("Multi-node fan-out lagged by {skipped} messages");
        state.artifact_syncs.resync_all(LAG_RESYNC);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU8;

    use axum::extract::ws::Message;
    use buzz_core::tenant::CommunityId;
    use buzz_pubsub::EventTopic;
    use nostr::{EventBuilder, Filter, Keys, Kind};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use std::time::Duration;

    use super::*;
    use crate::subscription::ConnId;

    fn community() -> CommunityId {
        CommunityId::from_uuid(Uuid::nil())
    }

    const STORED: u16 = 1;

    /// A connection with one subscription to `kind`, its frame receiver, and
    /// its cancellation token.
    fn subscriber(
        state: &AppState,
        kind: u16,
    ) -> (ConnId, mpsc::Receiver<Message>, CancellationToken) {
        subscriber_with_buffer(state, kind, 64)
    }

    /// [`subscriber`] with an outbound buffer of `buffer` frames.
    fn subscriber_with_buffer(
        state: &AppState,
        kind: u16,
        buffer: usize,
    ) -> (ConnId, mpsc::Receiver<Message>, CancellationToken) {
        let conn_id = Uuid::new_v4();
        let (tx, rx) = mpsc::channel(buffer);
        let cancel = CancellationToken::new();
        state.conn_manager.register(
            conn_id,
            tx,
            mpsc::channel(10).0,
            mpsc::channel(1).0,
            None,
            cancel.clone(),
            community(),
            Arc::new(AtomicU8::new(0)),
            Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(CancellationToken::new()),
        );
        state.sub_registry.register(
            conn_id,
            "sub".to_string(),
            vec![Filter::new().kind(Kind::Custom(kind))],
            None,
        );
        (conn_id, rx, cancel)
    }

    fn event(kind: u16, n: usize) -> ChannelEvent {
        ChannelEvent {
            community_id: community(),
            topic: EventTopic::Global,
            channel_id: None,
            event: EventBuilder::new(Kind::Custom(kind), n.to_string())
                .sign_with_keys(&Keys::generate())
                .expect("sign event"),
        }
    }

    /// Events reach their subscriber through the workers, in publish order.
    #[tokio::test]
    async fn delivers_one_topic_in_order_through_workers() {
        let state = crate::state::tests::test_state().await;
        let (_conn, mut frames, cancel) = subscriber(&state, STORED);
        let (tx, rx) = broadcast::channel(64);
        let handle = spawn(Arc::clone(&state), rx);

        let sent: Vec<_> = (0..20).map(|n| event(STORED, n)).collect();
        for event in &sent {
            tx.send(event.clone()).expect("broadcast");
        }
        for event in &sent {
            let frame = tokio::time::timeout(Duration::from_secs(5), frames.recv())
                .await
                .expect("delivered in time")
                .expect("frame");
            let Message::Text(text) = frame else {
                panic!("expected an EVENT frame");
            };
            let v: serde_json::Value = serde_json::from_str(&text).expect("frame JSON");
            assert_eq!(v[2]["id"], event.event.id.to_hex());
        }
        assert!(!cancel.is_cancelled());
        drop(tx);
        handle
            .await
            .expect("dispatcher ends when the broadcast closes");
    }

    /// A connection with an idle sync on `kind`: the sync is what a dropped
    /// event must resync.
    fn sync(state: &AppState, kind: u16) -> (ConnId, CancellationToken) {
        let (conn_id, _frames, cancel) = subscriber(state, kind);
        state.artifact_syncs.insert_idle(conn_id, "sub");
        (conn_id, cancel)
    }

    /// How many events were counted as dropped for `reason`.
    fn dropped(snapshotter: &metrics_util::debugging::Snapshotter, reason: &str) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| {
                key.key().name() == "buzz_multinode_fanout_dropped_total"
                    && key.key().labels().any(|label| label.value() == reason)
            })
            .map(|(.., value)| match value {
                metrics_util::debugging::DebugValue::Counter(n) => n,
                other => panic!("expected a counter, got {other:?}"),
            })
            .sum()
    }

    /// A full worker queue drops the event: it is counted, the syncs it would
    /// have reached resync, and no connection closes. A local echo arriving on
    /// the full queue was already delivered, so it is no drop.
    #[tokio::test]
    async fn full_worker_queue_resyncs_the_dropped_events_syncs_and_closes_nothing() {
        let state = crate::state::tests::test_state().await;
        let (_plain, _frames, plain_cancel) = subscriber(&state, STORED);
        let (synced, sync_cancel) = sync(&state, STORED);
        let (unmatched, _) = sync(&state, 7);
        // Hold the only queue's receiver without draining it.
        let (dispatcher, _queues) = Dispatcher::new(1, 1);
        dispatcher.dispatch(&state, event(STORED, 0));

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let echo = event(STORED, 1);
            state.mark_local_event(echo.community_id, &echo.event.id);
            dispatcher.dispatch(&state, echo);
        });
        assert_eq!(dropped(&snapshotter, "queue_full"), 0, "an echo is no drop");
        assert_eq!(state.artifact_syncs.pending_resync(synced, "sub"), None);

        metrics::with_local_recorder(&recorder, || dispatcher.dispatch(&state, event(STORED, 2)));
        assert_eq!(dropped(&snapshotter, "queue_full"), 1);
        assert_eq!(
            state.artifact_syncs.pending_resync(synced, "sub"),
            Some(LAG_RESYNC)
        );
        assert_eq!(
            state.artifact_syncs.pending_resync(unmatched, "sub"),
            None,
            "only the syncs the event would have reached"
        );
        assert!(!plain_cancel.is_cancelled() && !sync_cancel.is_cancelled());
    }

    /// Dispatcher lag resyncs every sync and closes no connection.
    #[tokio::test]
    async fn dispatcher_lag_resyncs_every_sync_and_closes_nothing() {
        let state = crate::state::tests::test_state().await;
        let (_plain, _frames, plain_cancel) = subscriber(&state, STORED);
        let (first, first_cancel) = sync(&state, STORED);
        let (second, second_cancel) = sync(&state, 7);
        let (dispatcher, _queues) = Dispatcher::new(1, 1);

        dispatcher.lagged(&state, 7);
        for conn in [first, second] {
            assert_eq!(
                state.artifact_syncs.pending_resync(conn, "sub"),
                Some(LAG_RESYNC)
            );
        }
        assert!(
            !plain_cancel.is_cancelled()
                && !first_cancel.is_cancelled()
                && !second_cancel.is_cancelled()
        );
    }

    /// A recipient the access gate cannot check (every database read fails)
    /// misses the event without a retry and stays connected.
    #[tokio::test(start_paused = true)]
    async fn recipient_the_gate_cannot_check_misses_the_event_and_stays_connected() {
        let state = crate::state::tests::test_state().await;
        state.db.pool().close().await;
        let channel_id = Uuid::new_v4();
        state
            .channel_visibility_cache
            .insert((community(), channel_id), "private".to_string());
        let (conn, mut frames, cancel) = subscriber(&state, STORED);
        state
            .conn_manager
            .set_authenticated_pubkey(conn, vec![7; 32]);
        state.sub_registry.register(
            conn,
            "channel".to_string(),
            vec![Filter::new().kind(Kind::Custom(STORED))],
            Some(channel_id),
        );
        let in_channel = ChannelEvent {
            topic: EventTopic::Channel(channel_id),
            channel_id: Some(channel_id),
            ..event(STORED, 0)
        };

        let started = tokio::time::Instant::now();
        deliver_pubsub_event(
            &state,
            community(),
            &pubsub_stored_event(in_channel),
            FanoutRoute::Channel,
        )
        .await;
        assert_eq!(started.elapsed(), Duration::ZERO, "no retry");
        assert!(frames.try_recv().is_err(), "the gate let nothing through");
        assert!(!cancel.is_cancelled());

        let open = event(STORED, 1);
        let id = open.event.id.to_hex();
        deliver_pubsub_event(
            &state,
            community(),
            &pubsub_stored_event(open),
            FanoutRoute::Channel,
        )
        .await;
        let Ok(Message::Text(text)) = frames.try_recv() else {
            panic!("expected the open event");
        };
        let v: serde_json::Value = serde_json::from_str(&text).expect("frame JSON");
        assert_eq!(v[2]["id"], id);
    }

    /// A reaction whose derived recipients cannot be read still reaches a `#p`
    /// subscription matching its literal `p` tag, misses a `#p` subscription
    /// for an untagged target author, counts `recipients_unread`, and closes
    /// no connection.
    #[tokio::test]
    async fn reaction_with_unreadable_recipients_is_delivered_by_its_tags_and_dropped() {
        let state = crate::state::tests::test_state().await;
        state.db.pool().close().await;
        let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
        let tagged_recipient = Keys::generate().public_key().to_hex();
        let untagged_author = Keys::generate().public_key().to_hex();

        let register_p_sub = |recipient: &str| {
            let conn_id = Uuid::new_v4();
            let (tx, rx) = mpsc::channel(64);
            let cancel = CancellationToken::new();
            state.conn_manager.register(
                conn_id,
                tx,
                mpsc::channel(10).0,
                mpsc::channel(1).0,
                None,
                cancel.clone(),
                community(),
                Arc::new(AtomicU8::new(0)),
                Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(CancellationToken::new()),
            );
            state.sub_registry.register(
                conn_id,
                "sub".to_string(),
                vec![Filter::new()
                    .kind(Kind::Reaction)
                    .custom_tags(p_tag, [recipient])],
                None,
            );
            (rx, cancel)
        };

        let (mut tagged_frames, tagged_cancel) = register_p_sub(&tagged_recipient);
        let (mut untagged_frames, untagged_cancel) = register_p_sub(&untagged_author);
        let reaction = ChannelEvent {
            event: EventBuilder::new(Kind::Reaction, "+")
                .tags([nostr::Tag::parse(["p", &tagged_recipient]).expect("p tag")])
                .sign_with_keys(&Keys::generate())
                .expect("sign reaction"),
            ..event(7, 0)
        };
        let id = reaction.event.id.to_hex();
        let stored = pubsub_stored_event(reaction);

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        deliver_queued(&state, community(), &stored, FanoutRoute::Channel).await;

        let Ok(Message::Text(text)) = tagged_frames.try_recv() else {
            panic!("expected the reaction for the tagged #p subscriber");
        };
        let v: serde_json::Value = serde_json::from_str(&text).expect("frame JSON");
        assert_eq!(v[2]["id"], id);
        assert!(
            untagged_frames.try_recv().is_err(),
            "untagged author #p subscriber misses the live reaction when recipient lookup fails"
        );
        assert_eq!(dropped(&snapshotter, "recipients_unread"), 1);
        assert!(!tagged_cancel.is_cancelled() && !untagged_cancel.is_cancelled());
    }

    /// A delivery that hangs (here on a database that accepts the connection
    /// but never answers) is cut off at the bound: it is counted, the sync it
    /// matched resyncs, no connection closes, and the next event queued on
    /// the same worker is delivered.
    #[tokio::test(start_paused = true)]
    async fn hung_delivery_is_dropped_at_the_bound_and_the_worker_moves_on() {
        let silent_db = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!(
            "postgres://buzz@{}/buzz",
            silent_db.local_addr().expect("addr")
        );
        let state = crate::state::tests::test_state_with_database_url_and_pool_options(
            &url,
            sqlx::postgres::PgPoolOptions::new().acquire_timeout(Duration::from_secs(3600)),
        )
        .await;
        let channel_id = Uuid::new_v4();
        let (conn, mut frames, cancel) = subscriber(&state, STORED);
        state.sub_registry.register(
            conn,
            "channel".to_string(),
            vec![Filter::new().kind(Kind::Custom(STORED))],
            Some(channel_id),
        );
        state.artifact_syncs.insert_idle(conn, "channel");
        let hangs = ChannelEvent {
            topic: EventTopic::Channel(channel_id),
            channel_id: Some(channel_id),
            ..event(STORED, 0)
        };
        let next = event(STORED, 1);
        let next_id = next.event.id.to_hex();

        let (dispatcher, mut queues) = Dispatcher::new(1, 8);
        dispatcher.dispatch(&state, hangs);
        dispatcher.dispatch(&state, next);
        drop(dispatcher);

        // The worker drains both events, then ends because the queue closed.
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let started = tokio::time::Instant::now();
        WithRecorder {
            recorder: &recorder,
            future: Box::pin(run_worker(Arc::clone(&state), queues.pop().expect("queue"))),
        }
        .await;
        assert_eq!(
            started.elapsed(),
            MAX_DELIVERY_ATTEMPT,
            "cut off at the bound"
        );
        let Ok(Message::Text(text)) = frames.try_recv() else {
            panic!("expected the next event");
        };
        let v: serde_json::Value = serde_json::from_str(&text).expect("frame JSON");
        assert_eq!(v[2]["id"], next_id, "the hung event was not delivered");
        assert!(frames.try_recv().is_err());
        assert_eq!(dropped(&snapshotter, "stale"), 1);
        assert_eq!(
            state.artifact_syncs.pending_resync(conn, "channel"),
            Some(LAG_RESYNC)
        );
        assert!(!cancel.is_cancelled());
    }

    fn addressed_event(recipient: &str, channel_id: Uuid) -> ChannelEvent {
        ChannelEvent {
            community_id: community(),
            topic: EventTopic::Addressed,
            channel_id: Some(channel_id),
            event: EventBuilder::new(Kind::Custom(9), "hi")
                .tags([nostr::Tag::parse(["p", recipient]).expect("p tag")])
                .sign_with_keys(&Keys::generate())
                .expect("sign event"),
        }
    }

    /// One addressed topic carries every channel of a community, so the
    /// worker is chosen by channel too: a channel stays on one worker, in
    /// order, and a community's channels spread over all of them.
    ///
    /// Mutation: drop `channel_id` from the `worker_for` hash → every
    /// addressed event of the community lands on one worker.
    #[test]
    fn addressed_events_spread_over_workers_by_channel() {
        let (dispatcher, _queues) = Dispatcher::new(WORKERS, 1);
        let recipient = Keys::generate().public_key().to_hex();
        let channel = Uuid::new_v4();
        assert_eq!(
            dispatcher.worker_for(&addressed_event(&recipient, channel)),
            dispatcher.worker_for(&addressed_event(&recipient, channel)),
            "one channel, one worker"
        );
        let workers: std::collections::HashSet<_> = (0..256)
            .map(|_| dispatcher.worker_for(&addressed_event(&recipient, Uuid::new_v4())))
            .collect();
        assert!(workers.len() > WORKERS / 2, "spread: {workers:?}");
    }

    fn register_addressed(state: &AppState, conn: ConnId, recipient: &str) {
        register_addressed_as(state, conn, "mentions", recipient, 0);
    }

    /// An addressed subscription `sub`, promised delivery on link `epoch`.
    fn register_addressed_as(
        state: &AppState,
        conn: ConnId,
        sub: &str,
        recipient: &str,
        epoch: u64,
    ) -> Option<crate::subscription::RemovedSubscription> {
        state.sub_registry.register_filters_scoped(
            community(),
            conn,
            sub.to_string(),
            vec![(
                Filter::new().kind(Kind::Custom(9)).custom_tags(
                    nostr::SingleLetterTag::lowercase(nostr::Alphabet::P),
                    [recipient],
                ),
                crate::subscription::SubscriptionScope::default().with_addressed(
                    crate::subscription::AddressedAccess::default().on_link_epoch(epoch),
                ),
            )],
        )
    }

    /// Retain what one addressed claim retains: the addressed topic and
    /// the global topic.
    async fn retain_like_a_claim(state: &AppState, tenant: &buzz_core::tenant::TenantContext) {
        crate::handlers::close::retain_addressed_topics(state, community()).await;
        state.pubsub.retain_topic(tenant, EventTopic::Global).await;
    }

    /// Every node that reads mentions in a community receives all of its
    /// addressed events, so the dispatcher drops the ones nothing here
    /// selects before they take a queue slot, and queues the rest with the
    /// route they arrived on.
    ///
    /// Mutation: drop the `has_addressed_interest` check from `dispatch` → the
    /// unmatched events fill the one-slot queue and `queue_full` drops are
    /// counted, and the matched event is lost.
    #[tokio::test]
    async fn unmatched_addressed_events_are_skipped_before_queueing() {
        let state = crate::state::tests::test_state().await;
        let me = Keys::generate().public_key().to_hex();
        let someone_else = Keys::generate().public_key().to_hex();
        let conn = Uuid::new_v4();
        register_addressed(&state, conn, &me);
        let (dispatcher, mut queues) = Dispatcher::new(1, 1);
        let channel = Uuid::new_v4();

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            for _ in 0..3 {
                dispatcher.dispatch(&state, addressed_event(&someone_else, channel));
            }
        });
        assert_eq!(dropped(&snapshotter, "queue_full"), 0);
        assert!(queues[0].try_recv().is_err(), "nothing was queued");

        let mine = addressed_event(&me, channel);
        let id = mine.event.id;
        dispatcher.dispatch(&state, mine);
        let (community_id, stored, route) = queues[0].try_recv().expect("the matched event");
        assert_eq!(community_id, community());
        assert_eq!(stored.event.id, id);
        assert_eq!(stored.channel_id, Some(channel), "the envelope's channel");
        assert_eq!(route, FanoutRoute::Addressed, "the route survives queueing");
    }

    /// An event published to its channel topic and to an addressed topic
    /// echoes back on both. Each echo is recorded and consumed on its own.
    ///
    /// Mutation: have `take_local_echo` read `local_event_ids` for addressed
    /// topics too → the first assertion fails (the channel record suppresses
    /// the addressed copy), or after one consumed echo the other's is lost.
    #[tokio::test]
    async fn echo_records_are_kept_per_topic() {
        let state = crate::state::tests::test_state().await;
        let channel = Uuid::new_v4();
        let me = Keys::generate().public_key().to_hex();
        let addressed = addressed_event(&me, channel);
        let on_channel = ChannelEvent {
            topic: EventTopic::Channel(channel),
            ..addressed.clone()
        };

        state.mark_local_event(community(), &addressed.event.id);
        assert!(
            !take_local_echo(&state, &addressed),
            "the channel record does not cover the addressed copy"
        );
        state.mark_local_addressed_event(community(), &addressed.event.id);
        assert!(take_local_echo(&state, &on_channel), "channel echo");
        assert!(!take_local_echo(&state, &on_channel), "consumed once");
        assert!(
            take_local_echo(&state, &addressed),
            "the addressed record survived the channel echo"
        );
        assert!(!take_local_echo(&state, &addressed), "consumed once");
    }

    /// The sweep a Redis loss runs ends every live mention subscription
    /// promised delivery before the new link epoch with a CLOSED frame,
    /// releases its topics, and leaves other subscriptions alone. A holder a
    /// pending same-ID REQ is replacing is retired without a frame. (The
    /// watcher that runs it is covered by the next test.)
    ///
    /// Mutation: drop the `release_scope_topic_keys` call from the sweep → the
    /// refcounts stay 1.
    #[tokio::test]
    async fn link_loss_closes_addressed_subscriptions_and_only_those() {
        use crate::handlers::close::{close_addressed_subscriptions_before, SubOwner};
        let state = crate::state::tests::test_state().await;
        let me = Keys::generate().public_key().to_hex();
        let tenant = buzz_core::tenant::TenantContext::resolved(community(), "t.local");
        let (conn, mut frames, cancel) = subscriber(&state, STORED);
        register_addressed(&state, conn, &me);
        let (replaced, mut replaced_frames, _) = subscriber(&state, STORED);
        register_addressed(&state, replaced, &me);
        for _ in 0..2 {
            retain_like_a_claim(&state, &tenant).await;
        }
        let claimed = SubOwner {
            owner: 1,
            claimed: true,
        };
        let subs = state.conn_manager.subscriptions_for(conn).expect("subs");
        subs.lock().await.extend([
            ("sub".to_string(), claimed),
            ("mentions".to_string(), claimed),
        ]);
        // A same-ID REQ is pending on the second connection: it owns the ID.
        let subs = state
            .conn_manager
            .subscriptions_for(replaced)
            .expect("subs");
        subs.lock().await.insert(
            "mentions".to_string(),
            SubOwner {
                owner: 2,
                claimed: false,
            },
        );

        close_addressed_subscriptions_before(&state, crate::addressed::LINK_LOST, 1).await;

        let Ok(Message::Text(text)) = frames.try_recv() else {
            panic!("expected CLOSED");
        };
        let frame: serde_json::Value = serde_json::from_str(&text).expect("frame");
        assert_eq!(
            frame,
            serde_json::json!(["CLOSED", "mentions", crate::addressed::LINK_LOST])
        );
        assert!(frames.try_recv().is_err());
        assert!(
            replaced_frames.try_recv().is_err(),
            "a replaced holder gets no frame"
        );
        assert!(state.sub_registry.addressed_subscriptions().is_empty());
        assert!(
            state.sub_registry.get_filters(conn, "sub").is_some(),
            "a plain subscription is untouched"
        );
        let held = state.conn_manager.subscriptions_for(conn).expect("subs");
        let held = held.lock().await;
        assert!(held.contains_key("sub") && !held.contains_key("mentions"));
        assert_topic_refcounts(&state, &tenant, 0).await;
        assert!(!cancel.is_cancelled());
    }

    /// The link-loss CLOSED is queued while the connection's lifecycle lock is
    /// held, and the holder is retired under the same lock. A same-ID REQ must
    /// take that lock to claim the ID, so nothing of its own (EOSE, events) can
    /// be queued ahead of a CLOSED meant for the subscription it replaced.
    ///
    /// Mutation: retire and send without taking the lifecycle lock → the CLOSED
    /// is queued while the test still holds it.
    #[tokio::test]
    async fn link_loss_close_is_queued_under_the_lifecycle_lock() {
        use crate::handlers::close::close_addressed_subscriptions_before;
        let state = crate::state::tests::test_state().await;
        let me = Keys::generate().public_key().to_hex();
        let (conn, mut frames, _cancel) = subscriber(&state, STORED);
        register_addressed(&state, conn, &me);
        let subs = state.conn_manager.subscriptions_for(conn).expect("subs");
        let held = subs.lock().await;

        let sweeping = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                close_addressed_subscriptions_before(&state, crate::addressed::LINK_LOST, 1).await;
            }
        });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(
            frames.try_recv().is_err(),
            "no CLOSED while the lock is held"
        );
        assert_eq!(
            state.sub_registry.addressed_subscriptions().len(),
            1,
            "not retired while the lock is held"
        );

        drop(held);
        sweeping.await.expect("sweep");
        let Ok(Message::Text(text)) = frames.try_recv() else {
            panic!("expected CLOSED");
        };
        let frame: serde_json::Value = serde_json::from_str(&text).expect("frame");
        assert_eq!(
            frame,
            serde_json::json!(["CLOSED", "mentions", crate::addressed::LINK_LOST])
        );
        assert!(state.sub_registry.addressed_subscriptions().is_empty());
    }

    /// A link-loss CLOSED that cannot be queued ends the connection instead
    /// (the client reconnects and resubscribes); it is never detached to be
    /// queued later.
    ///
    /// Mutation: drop the `cancel_conn` after a failed `send_to` → the
    /// connection stays up with its subscription gone and no CLOSED.
    #[tokio::test]
    async fn a_link_loss_close_that_cannot_be_queued_ends_the_connection() {
        use crate::handlers::close::close_addressed_subscriptions_before;
        let state = crate::state::tests::test_state().await;
        let me = Keys::generate().public_key().to_hex();
        let (conn, mut frames, cancel) = subscriber_with_buffer(&state, STORED, 1);
        register_addressed(&state, conn, &me);
        assert!(state
            .conn_manager
            .send_to(conn, "earlier frame".to_string()));

        close_addressed_subscriptions_before(&state, crate::addressed::LINK_LOST, 1).await;

        assert!(cancel.is_cancelled());
        assert!(matches!(frames.try_recv(), Ok(Message::Text(text)) if &*text == "earlier frame"));
        assert!(frames.try_recv().is_err(), "nothing queued after it");
    }

    /// The addressed topic and the global topic are retained `count`
    /// times.
    async fn assert_topic_refcounts(
        state: &AppState,
        tenant: &buzz_core::tenant::TenantContext,
        count: usize,
    ) {
        assert_eq!(
            state
                .pubsub
                .topic_refcount(tenant, EventTopic::Addressed)
                .await,
            count,
            "addressed topic retention"
        );
        assert_eq!(
            state
                .pubsub
                .topic_refcount(tenant, EventTopic::Global)
                .await,
            count,
            "global topic retention"
        );
    }

    /// A real link-state transition, seen by the production `watch_link`,
    /// closes the addressed holders promised delivery on the epoch before it.
    /// A same-ID REQ that took over its ID on the recovered link between the
    /// watcher's listing and its close survives, and the old holder it
    /// replaced is retired without a frame.
    ///
    /// Mutation: drop the `close_addressed_subscriptions_before` call from
    /// `artifact_sync::watch_link` → no CLOSED for `x` arrives. Close the
    /// listed ID without checking its holder (the old by-ID sweep) → the
    /// replacement `m` is closed too and loses its topics.
    #[tokio::test]
    async fn link_loss_through_the_watcher_closes_older_holders_and_spares_a_replacement() {
        use crate::handlers::close::{
            test_seam::{Pause, SWEEP_PAUSE},
            SubOwner,
        };
        let state = crate::state::tests::test_state().await;
        let me = Keys::generate().public_key().to_hex();
        let tenant = buzz_core::tenant::TenantContext::resolved(community(), "t.local");
        let (conn, mut frames, cancel) = subscriber(&state, STORED);
        let first_epoch = state.pubsub.link_state().borrow().epoch;
        for sub in ["m", "x"] {
            register_addressed_as(&state, conn, sub, &me, first_epoch);
            retain_like_a_claim(&state, &tenant).await;
        }
        let claimed = SubOwner {
            owner: 1,
            claimed: true,
        };
        let subs = state.conn_manager.subscriptions_for(conn).expect("subs");
        subs.lock()
            .await
            .extend([("m".to_string(), claimed), ("x".to_string(), claimed)]);

        let pause = Arc::new(Pause::default());
        let watcher = tokio::spawn(SWEEP_PAUSE.scope(
            Arc::clone(&pause),
            crate::handlers::artifact_sync::watch_link(Arc::clone(&state)),
        ));
        // Let the watcher record the epoch it starts from.
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        state.pubsub.record_link_loss_for_tests();
        let recovered = state.pubsub.link_state().borrow().epoch;
        assert_eq!(recovered, first_epoch + 1);
        tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
            .await
            .expect("the watcher listed the holders on the epoch change");

        // The client's REQ for `m` takes over on the recovered epoch.
        let replaced = register_addressed_as(&state, conn, "m", &me, recovered)
            .expect("m replaced the older holder");
        retain_like_a_claim(&state, &tenant).await;
        crate::handlers::close::release_scope_topics(&state, &tenant, &replaced.scope).await;
        pause.resume.notify_one();

        let closed = tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .expect("the watcher closed the older holder")
            .expect("frame");
        let Message::Text(text) = closed else {
            panic!("expected CLOSED");
        };
        let frame: serde_json::Value = serde_json::from_str(&text).expect("frame");
        assert_eq!(
            frame,
            serde_json::json!(["CLOSED", "x", crate::addressed::LINK_LOST])
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(frames.try_recv().is_err(), "the replacement gets no CLOSED");
        let holders = state.sub_registry.addressed_subscriptions();
        assert_eq!(holders, vec![(conn, "m".to_string())]);
        assert!(state
            .sub_registry
            .addressed_subscriptions_before(recovered)
            .is_empty());
        let held = state.conn_manager.subscriptions_for(conn).expect("subs");
        let held = held.lock().await;
        assert!(held.contains_key("m") && !held.contains_key("x"));
        drop(held);
        assert_topic_refcounts(&state, &tenant, 1).await;
        assert!(!cancel.is_cancelled());
        watcher.abort();
    }

    /// Polls `future` with `recorder` as the local metrics recorder, so a
    /// task's metrics are visible to the test that awaits it.
    struct WithRecorder<'a, F> {
        recorder: &'a metrics_util::debugging::DebuggingRecorder,
        future: std::pin::Pin<Box<F>>,
    }

    impl<F: std::future::Future> std::future::Future for WithRecorder<'_, F> {
        type Output = F::Output;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<F::Output> {
            let this = &mut *self;
            metrics::with_local_recorder(this.recorder, || this.future.as_mut().poll(cx))
        }
    }
}
