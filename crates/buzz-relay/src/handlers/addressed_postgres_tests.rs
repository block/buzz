//! Postgres- and Redis-backed tests for live mention subscriptions: what an
//! addressed REQ is delivered, checked against what history returns for the
//! same filter, and the same on two relays that share Redis.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::Json;
use buzz_core::TenantContext;
use buzz_db::Scope;
use buzz_pubsub::EventTopic;
use nostr::Keys;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::group_fanout::test_seam::{stall_reads, Read};
use super::group_state_postgres_tests::{create_channel, edit_channel, test_conn_with_buffer};
use super::system_channel_postgres_tests::{publish, req, sorted, Fixture};
use crate::connection::ConnectionState;

/// A relay on the shared database and Redis that serves live mentions.
async fn relay(host: Option<&str>) -> Fixture {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let mut state = (*state).clone();
    Arc::make_mut(&mut state.config).live_mentions_enabled = true;
    let state = Arc::new(state);
    let host = host.map_or_else(
        || format!("addressed-{}.local", Uuid::new_v4().simple()),
        str::to_owned,
    );
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .expect("ensure community")
        .id;
    Fixture {
        state,
        tenant: TenantContext::resolved(community, &host),
        host,
    }
}

/// Run the relay's Redis link and multi-node delivery, as the binary does.
async fn start_redis_delivery(f: &Fixture) {
    tokio::spawn(Arc::clone(&f.state.pubsub).run_subscriber());
    super::group_fanout::spawn(&f.state);
    tokio::spawn(super::multinode_fanout::spawn(
        Arc::clone(&f.state),
        f.state.pubsub.subscribe_local(),
    ));
    tokio::spawn(super::artifact_sync::watch_link(Arc::clone(&f.state)));
    f.state
        .pubsub
        .link_state()
        .wait_for(|link| link.up)
        .await
        .expect("Redis link up");
}

/// One frame the relay sent a test connection.
#[derive(Debug, PartialEq)]
enum Frame {
    Event { sub: String, id: String },
    Eose,
    Closed { reason: String },
}

/// A WebSocket connection of `reader` on a relay, with the REQs it sent.
struct Reader {
    conn: Arc<ConnectionState>,
    rx: mpsc::Receiver<axum::extract::ws::Message>,
}

impl Reader {
    /// A registered connection, scoped to `channels` like a token when given.
    fn connect(f: &Fixture, reader: &Keys, channels: Option<Vec<Uuid>>) -> Self {
        Self::connect_with_buffer(f, reader, channels, 256)
    }

    /// [`Self::connect`] with an outbound buffer of `buffer` frames.
    fn connect_with_buffer(
        f: &Fixture,
        reader: &Keys,
        channels: Option<Vec<Uuid>>,
        buffer: usize,
    ) -> Self {
        let (conn, rx) = test_conn_with_buffer(&f.tenant, reader, buffer);
        if channels.is_some() {
            let mut auth = conn.auth_state.lock().expect("auth state");
            let crate::connection::AuthState::Authenticated(ctx) = &mut *auth else {
                panic!("test connection is authenticated");
            };
            ctx.channel_ids = channels;
        }
        f.state.conn_manager.register(
            conn.conn_id,
            conn.send_tx.clone(),
            conn.ctrl_tx.clone(),
            conn.terminal_ctrl_tx.clone(),
            None,
            conn.cancel.clone(),
            f.tenant.community(),
            conn.backpressure_count.clone(),
            conn.subscriptions.clone(),
            conn.grace_limit,
            crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
        );
        f.state
            .conn_manager
            .set_authenticated_pubkey(conn.conn_id, reader.public_key().to_bytes().to_vec());
        Self { conn, rx }
    }

    /// Send a REQ and return the frames up to its EOSE or CLOSED.
    async fn req(&mut self, f: &Fixture, sub: &str, filters: Vec<Value>) -> Vec<Frame> {
        let filters: Vec<nostr::Filter> = filters
            .into_iter()
            .map(|filter| serde_json::from_value(filter).expect("filter"))
            .collect();
        let before = vec![None; filters.len()];
        super::req::handle_req(
            sub.to_owned(),
            filters,
            before,
            Arc::clone(&self.conn),
            Arc::clone(&f.state),
        )
        .await;
        let mut frames = Vec::new();
        loop {
            let frame = self
                .next_frame(Duration::from_secs(10))
                .await
                .unwrap_or_else(|| panic!("no EOSE or CLOSED for {sub}: {frames:?}"));
            let done = !matches!(frame, Frame::Event { .. });
            frames.push(frame);
            if done {
                return frames;
            }
        }
    }

    /// Send a REQ and return as soon as the handler finishes, without
    /// reading its frames: a client that does not drain its buffer.
    async fn req_without_reading(&self, f: &Fixture, sub: &str, filters: Vec<Value>) {
        let filters: Vec<nostr::Filter> = filters
            .into_iter()
            .map(|filter| serde_json::from_value(filter).expect("filter"))
            .collect();
        let before = vec![None; filters.len()];
        super::req::handle_req(
            sub.to_owned(),
            filters,
            before,
            Arc::clone(&self.conn),
            Arc::clone(&f.state),
        )
        .await;
    }

    async fn close(&self, f: &Fixture, sub: &str) {
        super::close::handle_close(sub.to_owned(), Arc::clone(&self.conn), Arc::clone(&f.state))
            .await;
    }

    async fn next_frame(&mut self, wait: Duration) -> Option<Frame> {
        loop {
            let message = tokio::time::timeout(wait, self.rx.recv()).await.ok()??;
            let axum::extract::ws::Message::Text(text) = message else {
                continue;
            };
            let frame: Value = serde_json::from_str(&text).expect("relay frame");
            let sub = frame[1].as_str().unwrap_or_default().to_owned();
            return Some(match frame[0].as_str() {
                Some("EVENT") => Frame::Event {
                    sub,
                    id: frame[2]["id"].as_str().expect("id").to_owned(),
                },
                Some("EOSE") => Frame::Eose,
                Some("CLOSED") => Frame::Closed {
                    reason: frame[2].as_str().unwrap_or_default().to_owned(),
                },
                _ => continue,
            });
        }
    }

    /// Every EVENT arriving within `wait`, as `(sub, id)`.
    async fn events_within(&mut self, wait: Duration) -> Vec<(String, String)> {
        let deadline = tokio::time::Instant::now() + wait;
        let mut events = Vec::new();
        while let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) {
            match self.next_frame(remaining).await {
                Some(Frame::Event { sub, id }) => events.push((sub, id)),
                Some(other) => panic!("unexpected frame {other:?}"),
                None => break,
            }
        }
        events
    }

    /// The next live EVENT, as `(sub, id)`.
    async fn next_event(&mut self) -> (String, String) {
        match self.next_frame(Duration::from_secs(10)).await {
            Some(Frame::Event { sub, id }) => (sub, id),
            other => panic!("expected a live event, got {other:?}"),
        }
    }
}

fn ids(frames: &[Frame]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Event { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// The topics a marker-alone mentions subscription retains: the addressed
/// topic and the global one.
fn mention_topics() -> crate::subscription::SubscriptionScope {
    crate::subscription::SubscriptionScope::default()
        .with_addressed(crate::subscription::AddressedAccess::new(None))
}

fn mentions(recipient: &Keys) -> Value {
    json!({"kinds": [9], "#p": [recipient.public_key().to_hex()], "#t": [crate::addressed::MARKER]})
}

/// The same filter without the marker: what history reads for it.
fn history_filter(recipient: &Keys) -> Value {
    json!({"kinds": [9], "#p": [recipient.public_key().to_hex()]})
}

/// Post a kind:9 by `author` in `channel` that mentions `who`, through
/// ingest (so the production dispatch runs), and return its id.
async fn mention(f: &Fixture, author: &Keys, channel: Uuid, who: &Keys, text: &str) -> String {
    publish(
        f,
        author,
        9,
        text,
        &[
            &["h", &channel.to_string()],
            &["p", &who.public_key().to_hex()],
        ],
    )
    .await
}

async fn open_channel(f: &Fixture, owner: &Keys, extra: &[&[&str]]) -> Uuid {
    let channel = create_channel(&f.state, &f.tenant, owner, extra).await;
    edit_channel(
        &f.state,
        &f.tenant,
        owner,
        channel,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the channel");
    channel
}

async fn add_member(f: &Fixture, owner: &Keys, channel: Uuid, who: &Keys) {
    publish(
        f,
        owner,
        9000,
        "",
        &[
            &["h", &channel.to_string()],
            &["p", &who.public_key().to_hex()],
        ],
    )
    .await;
}

/// Alice's channels, none of which Bob can read except the listed open one
/// and the private one he is a member of.
struct Channels {
    open_listed: Uuid,
    private_member: Uuid,
    private_other: Uuid,
    unlisted_open: Uuid,
    system_open: Uuid,
}

/// A private channel: a stream channel is open unless it says otherwise.
async fn private_channel(f: &Fixture, owner: &Keys) -> Uuid {
    create_channel(&f.state, &f.tenant, owner, &[&["visibility", "private"]]).await
}

async fn alice_channels(f: &Fixture, alice: &Keys, bob: &Keys) -> Channels {
    let private_member = private_channel(f, alice).await;
    add_member(f, alice, private_member, bob).await;
    Channels {
        open_listed: open_channel(f, alice, &[]).await,
        private_member,
        private_other: private_channel(f, alice).await,
        unlisted_open: open_channel(f, alice, &[&["unlisted", "true"]]).await,
        system_open: open_channel(f, alice, &[&["channel_type", "system"]]).await,
    }
}

/// An addressed REQ is delivered a mention from exactly the channels the
/// same filter reads in history, and from no other: a private channel Bob
/// is not in, an unlisted open channel, and a system channel are all left
/// out of both. The ids delivered live equal the ids history returns.
///
/// Mutation: drop `gate_addressed_recipients` from `check_fanout_access` →
/// the live set also holds the unlisted and system mentions and no longer
/// equals history. The private-other mention is still dropped, by the
/// private-channel membership check that runs after the gate.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn live_mentions_reach_exactly_the_channels_history_reads() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let c = alice_channels(&f, &alice, &bob).await;

    let mut live = Reader::connect(&f, &bob, None);
    let opened = live.req(&f, "m", vec![mentions(&bob)]).await;
    assert!(
        matches!(opened.as_slice(), [Frame::Eose]),
        "no history yet: {opened:?}"
    );

    let mut posted = Vec::new();
    for (label, channel) in [
        ("open listed", c.open_listed),
        ("private member", c.private_member),
        ("private other", c.private_other),
        ("unlisted open", c.unlisted_open),
        ("system open", c.system_open),
    ] {
        posted.push((label, mention(&f, &alice, channel, &bob, label).await));
    }
    let delivered: Vec<String> = live
        .events_within(Duration::from_secs(2))
        .await
        .into_iter()
        .map(|(sub, id)| {
            assert_eq!(sub, "m");
            id
        })
        .collect();

    let id_of = |label: &str| {
        posted
            .iter()
            .find(|(l, _)| *l == label)
            .map(|(_, id)| id.clone())
            .expect("posted")
    };
    let labels: Vec<&str> = posted
        .iter()
        .filter(|(_, id)| delivered.contains(id))
        .map(|(label, _)| *label)
        .collect();
    assert_eq!(
        sorted(delivered.clone()),
        sorted(vec![id_of("open listed"), id_of("private member")]),
        "live delivery reached: {labels:?}"
    );

    let mut reader = Reader::connect(&f, &bob, None);
    let history = ids(&reader.req(&f, "h", vec![history_filter(&bob)]).await);
    assert_eq!(
        sorted(history),
        sorted(delivered),
        "history for the same filter reads the same channels"
    );
    // History through the production helper agrees too.
    assert_eq!(
        req(&f, &bob, history_filter(&bob)).await.len(),
        2,
        "history reads the two readable channels"
    );
}

/// A token scoped to some channels is delivered mentions only from them,
/// as in history, even from another channel Bob is a member of.
///
/// Mutation: drop the token check from `AddressedAccess::permits` → the
/// member-channel mention is delivered.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_scoped_token_limits_live_mentions_like_history() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let c = alice_channels(&f, &alice, &bob).await;

    let scope = Some(vec![c.open_listed]);
    let mut live = Reader::connect(&f, &bob, scope.clone());
    live.req(&f, "m", vec![mentions(&bob)]).await;
    let inside = mention(&f, &alice, c.open_listed, &bob, "inside").await;
    mention(&f, &alice, c.private_member, &bob, "outside").await;
    assert_eq!(
        live.events_within(Duration::from_secs(2)).await,
        vec![("m".to_owned(), inside.clone())]
    );

    let mut reader = Reader::connect(&f, &bob, scope);
    assert_eq!(
        ids(&reader.req(&f, "h", vec![history_filter(&bob)]).await),
        vec![inside],
        "history for the token reads the same channel"
    );
}

/// A member removed from a private channel receives no mention posted
/// immediately after the removal, on the same relay.
///
/// The removal drops the member's cached channel access and membership on
/// this relay (`invalidate_membership`), and the delivery gate and the
/// private-channel membership check both read them.
///
/// Mutation: drop the `invalidate_membership` call in `persist_remove_user`
/// → the second mention is delivered from the stale caches.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_removed_member_gets_no_mention_posted_right_after() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = private_channel(&f, &alice).await;
    add_member(&f, &alice, channel, &bob).await;

    let mut live = Reader::connect(&f, &bob, None);
    live.req(&f, "m", vec![mentions(&bob)]).await;
    let before = mention(&f, &alice, channel, &bob, "while a member").await;
    assert_eq!(live.next_event().await, ("m".to_owned(), before));

    publish(
        &f,
        &alice,
        9001,
        "",
        &[
            &["h", &channel.to_string()],
            &["p", &bob.public_key().to_hex()],
        ],
    )
    .await;
    let after = mention(&f, &alice, channel, &bob, "after removal").await;
    assert_eq!(
        live.events_within(Duration::from_secs(2)).await,
        vec![],
        "nothing after the removal, including {after}"
    );
}

/// Two relays on one Redis, with the mention posts kept outside the replay
/// overlap: one made before the REQ (history only) and the rest after its EOSE
/// (live only). The overlap itself, an event committed while history is read,
/// can arrive in both and is for the client to deduplicate (NIP-LM); this test
/// does not exercise it. It covers delivery across the separate Redis topics.
/// The reader's first interest in addressed
/// mentions on the receiver is confirmed before history, so a mention posted
/// on the origin as soon as the REQ returns is delivered. Each sub id gets
/// one delivery on the origin and one on the receiver, even where a channel
/// subscription also covers the event. A same-ID replacement moves the
/// interest, and CLOSE releases it.
///
/// Mutation: drop the addressed topic echo mark in `publish_addressed_copy`
/// → the origin delivers twice. Route every topic to every scope in
/// `pubsub_route` → the receiver's channel sub delivers twice. Drop the
/// addressed release in `release_scope_topics` → the CLOSE refcounts stay 1.
/// (Readiness timing is pinned by the epoch test below; a post-EOSE race is
/// too quick on a local Redis to fail reliably.)
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn two_relays_deliver_posts_before_the_req_and_after_eose_once_per_sub_id() {
    let origin = relay(None).await;
    let receiver = relay(Some(&origin.host)).await;
    assert_eq!(origin.tenant.community(), receiver.tenant.community());
    start_redis_delivery(&origin).await;
    start_redis_delivery(&receiver).await;

    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&origin, &alice, &[]).await;

    // First-interest replay: a mention from before any subscription is in
    // the receiver's history, and a mention posted right after EOSE is live.
    let old = mention(&origin, &alice, channel, &bob, "before").await;
    let mut remote = Reader::connect(&receiver, &bob, None);
    let opened = remote.req(&receiver, "m", vec![mentions(&bob)]).await;
    assert!(matches!(opened.last(), Some(Frame::Eose)), "{opened:?}");
    assert_eq!(ids(&opened), vec![old], "history replays the older mention");
    let first = mention(&origin, &alice, channel, &bob, "right after EOSE").await;
    assert_eq!(remote.next_event().await, ("m".to_owned(), first));

    // One delivery per sub id on the origin and on the receiver. The
    // receiver's connection also holds a channel subscription that covers
    // the same event through the channel topic.
    let mut local = Reader::connect(&origin, &bob, None);
    local.req(&origin, "m", vec![mentions(&bob)]).await;
    remote
        .req(
            &receiver,
            "c",
            vec![json!({"kinds": [9], "#h": [channel.to_string()]})],
        )
        .await;
    let both = mention(&origin, &alice, channel, &bob, "both topics").await;
    assert_eq!(
        local.events_within(Duration::from_secs(2)).await,
        vec![("m".to_owned(), both.clone())],
        "origin: once, the Redis echo of its own publish is suppressed"
    );
    assert_eq!(
        sorted(remote.events_within(Duration::from_secs(2)).await),
        sorted(vec![("c".to_owned(), both.clone()), ("m".to_owned(), both)]),
        "receiver: once per sub id, never twice through the two topics"
    );

    // Same-ID replacement moves the interest; the old recipient is gone.
    remote.req(&receiver, "m", vec![mentions(&carol)]).await;
    assert_eq!(
        receiver
            .state
            .pubsub
            .topic_refcount(&receiver.tenant, EventTopic::Addressed)
            .await,
        1,
        "a replacement is one holder"
    );
    let bobs = mention(&origin, &alice, channel, &bob, "bob after replacement").await;
    let carols = mention(&origin, &alice, channel, &carol, "carol").await;
    let delivered = remote.events_within(Duration::from_secs(2)).await;
    assert!(
        delivered.contains(&("m".to_owned(), carols)),
        "the replacement receives carol's mention: {delivered:?}"
    );
    assert!(
        !delivered.contains(&("m".to_owned(), bobs)),
        "bob's mention no longer reaches sub m: {delivered:?}"
    );

    // CLOSE releases it.
    remote.close(&receiver, "m").await;
    assert_eq!(
        receiver
            .state
            .pubsub
            .topic_refcount(&receiver.tenant, EventTopic::Addressed)
            .await,
        0,
        "CLOSE released the addressed topic"
    );
    assert!(receiver
        .state
        .sub_registry
        .addressed_subscriptions()
        .is_empty());
}

/// A channel-less event of an addressed kind (a workflow approval request) is
/// what the same filter reads in history, so it is live too, through the
/// community-global topic: once per sub id on the relay that ingested it and
/// once on another relay, never twice (a global event is not published to an
/// addressed topic), and only to the recipient it names.
///
/// Mutation: drop `self.global = true` from `SubscriptionScope::with_addressed`
/// (or the Global topic from `confirm_addressed_live`) → the live copy never
/// arrives while history still returns it.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_channel_less_mention_is_live_once_per_relay() {
    let origin = relay(None).await;
    let receiver = relay(Some(&origin.host)).await;
    start_redis_delivery(&origin).await;
    start_redis_delivery(&receiver).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let approvals = |who: &Keys| json!({"kinds": [46010], "#p": [who.public_key().to_hex()], "#t": [crate::addressed::MARKER]});

    let mut local = Reader::connect(&origin, &bob, None);
    local.req(&origin, "m", vec![approvals(&bob)]).await;
    let mut remote = Reader::connect(&receiver, &bob, None);
    remote.req(&receiver, "m", vec![approvals(&bob)]).await;
    let mut other = Reader::connect(&origin, &carol, None);
    other.req(&origin, "m", vec![approvals(&carol)]).await;

    // Ingest does not accept kind 46010 from a client (the relay itself
    // writes it), so store and dispatch it as the relay's own write path does.
    let approval = nostr::EventBuilder::new(nostr::Kind::Custom(46010), "approve?")
        .tags([nostr::Tag::parse(["p", &bob.public_key().to_hex()]).expect("p tag")])
        .sign_with_keys(&alice)
        .expect("sign");
    let id = approval.id.to_hex();
    let (stored, inserted) = origin
        .state
        .db
        .insert_event(Scope::Home(origin.tenant.community()), &approval)
        .await
        .expect("store the approval request");
    assert!(inserted && stored.channel_id.is_none());
    super::event::dispatch_persistent_event(
        &origin.tenant,
        &origin.state,
        &stored,
        46010,
        &alice.public_key().to_hex(),
        None,
    )
    .await;
    let once = vec![("m".to_owned(), id.clone())];
    assert_eq!(
        local.events_within(Duration::from_secs(2)).await,
        once,
        "origin: once"
    );
    assert_eq!(
        remote.events_within(Duration::from_secs(2)).await,
        once,
        "receiver: once"
    );
    assert_eq!(
        other.events_within(Duration::from_secs(1)).await,
        vec![],
        "another recipient's subscription is not delivered it"
    );

    let mut reader = Reader::connect(&origin, &bob, None);
    let history = reader
        .req(
            &origin,
            "h",
            vec![json!({"kinds": [46010], "#p": [bob.public_key().to_hex()]})],
        )
        .await;
    assert_eq!(ids(&history), vec![id], "history returns the same event");
}

/// The `reason` of each `req_historical` route decision recorded while
/// `future` runs on this thread.
async fn history_route_reasons<F: std::future::Future>(future: F) -> (F::Output, Vec<String>) {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let output = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        future.await
    };
    let reasons = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, _, _, value)| {
            key.key().name() == "buzz_db_route_decision"
                && matches!(value, DebugValue::Counter(n) if *n > 0)
        })
        .filter_map(|(key, ..)| {
            let label = |name: &str| {
                key.key()
                    .labels()
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_owned())
            };
            (label("path").as_deref() == Some("req_historical")).then(|| label("reason"))?
        })
        .collect();
    (output, reasons)
}

/// `relay` with the same database also serving as its read replica, the
/// fence open on one beat "sent" now and a read budget, so routed reads can
/// take the replica.
async fn relay_with_reader() -> Fixture {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect");
    relay_with_reader_pool(pool).await
}

/// [`relay_with_reader`] with `reader` serving as the read replica.
async fn relay_with_reader_pool(reader: sqlx::PgPool) -> Fixture {
    let f = relay(None).await;
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect");
    let mut db = buzz_db::Db::from_pools(pool, reader);
    db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(30)));
    let mut state = (*f.state).clone();
    state.db = db;
    Fixture {
        state: Arc::new(state),
        ..f
    }
}

/// An addressed REQ's initial history reads a replica only once it has
/// replayed a heartbeat sent after the REQ's live interest was confirmed: a
/// replica that lags could miss a mention committed before the confirm, and
/// EOSE would then promise a complete history with no live copy to follow.
/// Without such a beat the REQ ends with the retryable live-unavailable
/// CLOSED and no EOSE, and nothing is read on the writer. An ordinary REQ
/// keeps its routed read.
///
/// Mutation: take `live_since` before the confirm in `handle_req` (for
/// example when the connection opens) → the first addressed read is served by
/// the replica on the earlier beat.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres and Redis"]
async fn an_addressed_req_reads_a_replica_only_after_a_beat_sent_since_its_confirm() {
    let f = relay_with_reader().await;
    start_redis_delivery(&f).await;
    let bob = Keys::generate();
    let mut reader = Reader::connect(&f, &bob, None);
    let fence = Arc::clone(f.state.db.fence());
    fence.force_open_for_tests(chrono::Utc::now());

    // The only beat predates the confirm, and no probe runs: retryable CLOSED.
    let (frames, reasons) = history_route_reasons(reader.req(&f, "m", vec![mentions(&bob)])).await;
    assert!(
        matches!(
            frames.as_slice(),
            [Frame::Closed { reason }] if reason == crate::addressed::LIVE_UNAVAILABLE
        ),
        "{frames:?}"
    );
    assert_eq!(reasons, vec!["heartbeat_behind_live".to_owned()]);

    let (frames, reasons) =
        history_route_reasons(reader.req(&f, "h", vec![history_filter(&bob)])).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(
        reasons,
        vec!["fresh".to_owned()],
        "control: an ordinary REQ takes the replica on the same beat"
    );

    // A beat sent while the addressed read waits: the replica.
    let beat = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        fence.force_open_for_tests(chrono::Utc::now());
    });
    let (frames, reasons) = history_route_reasons(reader.req(&f, "m2", vec![mentions(&bob)])).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(reasons, vec!["sent_since".to_owned()]);
    beat.await.expect("beat task");
}

/// An addressed REQ whose replica history page is cancelled by its statement
/// deadline ends with the retryable live-unavailable CLOSED NIP-LM names, not
/// the query-timeout reason, and no EOSE; nothing is read on the writer.
///
/// Mutation: map an addressed statement cancel to `QUERY_TIMED_OUT_CLOSED` in
/// `history_read_closed_reason` → the CLOSED reason differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres and Redis"]
async fn an_addressed_history_timeout_closes_as_live_unavailable() {
    use sqlx::Connection as _;
    use std::str::FromStr as _;
    let options = sqlx::postgres::PgConnectOptions::from_str(&crate::test_support::database_url())
        .expect("url")
        .options([("statement_timeout", "300")]);
    let reader = sqlx::postgres::PgPoolOptions::new()
        .connect_with(options)
        .await
        .expect("reader");
    let f = relay_with_reader_pool(reader).await;
    start_redis_delivery(&f).await;
    let bob = Keys::generate();
    let mut reader = Reader::connect(&f, &bob, None);
    f.state.db.fence().force_open_for_tests(chrono::Utc::now());

    // Hold the events table so the replica page waits past its deadline. A
    // beat sent during the wait lets the proof pass first.
    let mut locker = sqlx::PgConnection::connect(&crate::test_support::database_url())
        .await
        .expect("locker");
    sqlx::query("BEGIN").execute(&mut locker).await.unwrap();
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut locker)
        .await
        .expect("lock events");
    let fence = Arc::clone(f.state.db.fence());
    let beat = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        fence.force_open_for_tests(chrono::Utc::now());
    });

    let (frames, reasons) = history_route_reasons(reader.req(&f, "m", vec![mentions(&bob)])).await;
    sqlx::query("ROLLBACK").execute(&mut locker).await.unwrap();
    beat.await.expect("beat task");
    assert!(
        matches!(
            frames.as_slice(),
            [Frame::Closed { reason }] if reason == crate::addressed::LIVE_UNAVAILABLE
        ),
        "{frames:?}"
    );
    assert_eq!(reasons, vec!["statement_cancelled".to_owned()]);
}

/// A live mention frame that finds the send buffer full closes only that
/// mention subscription: once the client drains, it gets `CLOSED` with the
/// interrupted reason, nothing more arrives for it, its topic is released, and
/// the connection and its other subscriptions stay up. The client then
/// resubscribes and replays history.
///
/// Mutation: cancel the connection for an addressed holder in
/// `send_fanout_frames` (the old behavior) → the connection ends (RED). Skip
/// the silencing in `send_to_addressed_holder` → the second mention is queued (RED).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres and Redis"]
async fn a_full_buffer_on_a_live_mention_closes_only_that_subscription() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let mut reader = Reader::connect_with_buffer(&f, &bob, None, 2);
    reader.req(&f, "plain", vec![history_filter(&bob)]).await;
    reader.req(&f, "m", vec![mentions(&bob)]).await;
    let refcount = || async {
        f.state
            .pubsub
            .topic_refcount(&f.tenant, EventTopic::Addressed)
            .await
    };
    assert_eq!(refcount().await, 1);

    // Fill the two-slot buffer, then lose a live mention and post another.
    assert!(reader.conn.send(r#"["NOTICE","filler 1"]"#.to_owned()));
    assert!(reader.conn.send(r#"["NOTICE","filler 2"]"#.to_owned()));
    let lost = mention(&f, &alice, channel, &bob, "lost").await;
    let after = mention(&f, &alice, channel, &bob, "after the loss").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !reader.conn.cancel.is_cancelled(),
        "the connection stays up"
    );

    // The client drains: the fillers, then the CLOSED, and no mention frames.
    let mut frames = Vec::new();
    while let Some(frame) = reader.next_frame(Duration::from_millis(500)).await {
        frames.push(frame);
    }
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame, Frame::Closed { reason } if reason == crate::addressed::LINK_LOST)),
        "{frames:?}"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, Frame::Event { id, .. } if *id == lost || *id == after)),
        "nothing for the closed subscription: {frames:?}"
    );
    assert!(!reader.conn.cancel.is_cancelled());
    assert_eq!(refcount().await, 0, "its topic is released");
    assert!(
        reader.conn.subscriptions.lock().await.contains_key("plain"),
        "the other subscription stays"
    );

    // Resubscribing replays both from history (on a roomier connection: this
    // one's two slots cannot hold a two-event replay that is not read yet).
    let mut again = Reader::connect(&f, &bob, None);
    let frames = again.req(&f, "m", vec![mentions(&bob)]).await;
    let ids: Vec<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Event { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert!(ids.contains(&lost) && ids.contains(&after), "{frames:?}");
}

/// A lost live mention frame does not count toward the connection's
/// slow-client grace: one short of the limit, the connection still waits for
/// room and closes only the mention subscription.
///
/// Mutation: send addressed frames through `send_to_text_bytes` (the grace
/// path) in `send_fanout_frames` → the lost frame trips the limit and the
/// connection ends (RED).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres and Redis"]
async fn a_lost_mention_frame_does_not_trip_the_slow_client_grace() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let mut reader = Reader::connect_with_buffer(&f, &bob, None, 1);
    reader.req(&f, "plain", vec![history_filter(&bob)]).await;
    reader.req(&f, "m", vec![mentions(&bob)]).await;
    assert!(reader.conn.send(r#"["NOTICE","filler"]"#.to_owned()));
    reader.conn.backpressure_count.store(
        reader.conn.grace_limit - 1,
        std::sync::atomic::Ordering::Relaxed,
    );
    mention(&f, &alice, channel, &bob, "lost").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!reader.conn.cancel.is_cancelled(), "grace not tripped");

    let _filler = reader.rx.recv().await.expect("filler");
    let mut frames = Vec::new();
    while let Some(frame) = reader.next_frame(Duration::from_millis(500)).await {
        frames.push(frame);
    }
    assert!(
        frames.iter().any(
            |frame| matches!(frame, Frame::Closed { reason } if reason == crate::addressed::LINK_LOST)
        ),
        "{frames:?}"
    );
    assert!(!reader.conn.cancel.is_cancelled());
}

/// A live mention frame lost while the subscription's history replay waits
/// for room stops the replay: no `EOSE` follows (it would claim a history the
/// live stream then has a hole behind), the replay does not end the
/// connection, and the close's `CLOSED` arrives once there is room.
///
/// Mutation: drop the silenced check in `send_replay_frame` → the `EOSE` is
/// queued after the loss (RED).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres and Redis"]
async fn a_mention_lost_during_replay_stops_the_replay() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let history = mention(&f, &alice, channel, &bob, "in history").await;
    let mut reader = Reader::connect_with_buffer(&f, &bob, None, 1);

    // The history EVENT fills the one-slot buffer, so the EOSE waits for room.
    let replay = tokio::spawn(super::req::handle_req(
        "m".to_owned(),
        vec![serde_json::from_value(mentions(&bob)).expect("filter")],
        vec![None],
        Arc::clone(&reader.conn),
        Arc::clone(&f.state),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lost = mention(&f, &alice, channel, &bob, "lost during replay").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut frames = Vec::new();
    while let Some(frame) = reader.next_frame(Duration::from_millis(700)).await {
        frames.push(frame);
    }
    replay.await.expect("replay");
    assert!(
        matches!(frames.first(), Some(Frame::Event { id, .. }) if *id == history),
        "{frames:?}"
    );
    assert!(
        !frames.iter().any(|frame| matches!(frame, Frame::Eose)),
        "{frames:?}"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, Frame::Event { id, .. } if *id == lost)),
        "{frames:?}"
    );
    assert!(
        matches!(frames.last(), Some(Frame::Closed { reason }) if reason == crate::addressed::LINK_LOST),
        "{frames:?}"
    );
    assert!(!reader.conn.cancel.is_cancelled());
}

/// A client that never drains its buffer gets no `CLOSED`: after the bounded
/// wait the connection ends, as for a replay frame.
///
/// Mutation: skip the cancel when the wait expires → the connection stays up
/// with a silenced subscription the client still thinks is live (RED).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres and Redis"]
async fn a_full_buffer_that_never_drains_ends_the_connection() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let mut reader = Reader::connect_with_buffer(&f, &bob, None, 1);
    reader.req(&f, "m", vec![mentions(&bob)]).await;
    assert!(reader.conn.send(r#"["NOTICE","filler"]"#.to_owned()));
    mention(&f, &alice, channel, &bob, "lost").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!reader.conn.cancel.is_cancelled(), "still waiting for room");
    tokio::time::sleep(crate::handlers::close::ADDRESSED_REPLAY_ROOM_WAIT).await;
    assert!(reader.conn.cancel.is_cancelled(), "no room in time");
}

/// A same-ID REQ that replaces the subscription while its close waits for
/// room is left alone: no `CLOSED` reaches the replacement, and it keeps
/// receiving mentions.
///
/// Mutation: retire by sub ID instead of the lost frame's generation → the
/// replacement is closed (RED).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres and Redis"]
async fn a_replacement_during_the_close_wait_is_not_closed() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let mut reader = Reader::connect_with_buffer(&f, &bob, None, 1);
    reader.req(&f, "m", vec![mentions(&bob)]).await;
    assert!(reader.conn.send(r#"["NOTICE","filler"]"#.to_owned()));
    mention(&f, &alice, channel, &bob, "lost").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Replace "m" while the buffer is still full, so the replacement claims
    // the ID before the close finds room; then drain.
    let replace = tokio::spawn(super::req::handle_req(
        "m".to_owned(),
        vec![serde_json::from_value(mentions(&bob)).expect("filter")],
        vec![None],
        Arc::clone(&reader.conn),
        Arc::clone(&f.state),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _filler = reader.rx.recv().await.expect("filler");
    let frames = {
        let mut frames = Vec::new();
        while let Some(frame) = reader.next_frame(Duration::from_millis(700)).await {
            frames.push(frame);
        }
        frames
    };
    replace.await.expect("replacement REQ");
    assert!(
        matches!(frames.last(), Some(Frame::Eose))
            && !frames
                .iter()
                .any(|frame| matches!(frame, Frame::Closed { .. })),
        "the replacement's replay and EOSE, no CLOSED: {frames:?}"
    );
    let later = mention(&f, &alice, channel, &bob, "to the replacement").await;
    let mut seen = Vec::new();
    while let Some(frame) = reader.next_frame(Duration::from_millis(700)).await {
        seen.push(frame);
    }
    assert!(
        !seen
            .iter()
            .any(|frame| matches!(frame, Frame::Closed { .. })),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|frame| matches!(frame, Frame::Event { id, .. } if *id == later)),
        "{seen:?}"
    );
}

/// An addressed REQ whose EOSE cannot be queued ends the connection: otherwise
/// the replay stops with no EOSE and no CLOSED, the holder stays registered,
/// and live mentions flow on top of a history the client never saw finish.
///
/// Mutation: use `send_if_owner` for the addressed EOSE in `handle_req` → the
/// connection stays up (RED).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_addressed_replay_whose_eose_cannot_be_queued_ends_the_connection() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    mention(&f, &alice, channel, &bob, "one").await;

    // The one mention fills the one-slot buffer, so the EOSE cannot be queued.
    let reader = Reader::connect_with_buffer(&f, &bob, None, 1);
    reader
        .req_without_reading(&f, "m", vec![mentions(&bob)])
        .await;
    assert!(
        reader.conn.cancel.is_cancelled(),
        "an unqueued EOSE ends it"
    );
}

/// The same for a history EVENT that does not fit, and an ordinary REQ with
/// the same full buffer keeps its behavior.
///
/// Mutation: use `send_if_owner` for the addressed EVENT in `handle_req` →
/// the connection stays up (RED).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_addressed_replay_whose_event_cannot_be_queued_ends_the_connection() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    mention(&f, &alice, channel, &bob, "one").await;
    mention(&f, &alice, channel, &bob, "two").await;

    // The second EVENT cannot be queued behind the first.
    let reader = Reader::connect_with_buffer(&f, &bob, None, 1);
    reader
        .req_without_reading(&f, "m", vec![mentions(&bob)])
        .await;
    assert!(
        reader.conn.cancel.is_cancelled(),
        "an unqueued EVENT ends it"
    );

    // Control: an ordinary REQ with the same full buffer is not cancelled.
    let plain = Reader::connect_with_buffer(&f, &bob, None, 1);
    plain
        .req_without_reading(&f, "h", vec![history_filter(&bob)])
        .await;
    assert!(
        !plain.conn.cancel.is_cancelled(),
        "ordinary replay is as before"
    );
}

/// An addressed REQ replays at most `ADDRESSED_HISTORY_LIMIT` events, whatever
/// limit it names, so the most a connection can replay at once (4
/// subscriptions) fits the default 1000-frame buffer. Four such REQs replaying
/// in parallel to a client that does not drain all reach EOSE without the
/// connection being cancelled.
///
/// Mutation: drop `clamp_history_limit` from `handle_req` → each replay is the
/// whole history, not 200 events.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn four_addressed_replays_at_the_cap_fit_the_default_buffer() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    assert_eq!(f.state.config.send_buffer_size, 1_000, "the default buffer");
    let cap = crate::addressed::ADDRESSED_HISTORY_LIMIT;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    for n in 0..cap + 3 {
        mention(&f, &alice, channel, &bob, &format!("mention {n}")).await;
    }

    let mut reader = Reader::connect_with_buffer(&f, &bob, None, 1_000);
    let mut filter = mentions(&bob);
    filter["limit"] = json!(100_000);
    let subs = ["a", "b", "c", "d"];
    tokio::join!(
        reader.req_without_reading(&f, subs[0], vec![filter.clone()]),
        reader.req_without_reading(&f, subs[1], vec![filter.clone()]),
        reader.req_without_reading(&f, subs[2], vec![filter.clone()]),
        reader.req_without_reading(&f, subs[3], vec![filter.clone()]),
    );
    assert!(!reader.conn.cancel.is_cancelled(), "no cancel");

    // Each publish returns before its spawned dispatch task runs the local
    // fan-out, so a mention's live frame can reach a REQ that registered first
    // and also replays it.
    // Count each subscription's distinct events: the replay, capped.
    let mut events = std::collections::HashSet::new();
    let mut eoses = 0;
    while let Some(frame) = reader.next_frame(Duration::from_millis(200)).await {
        match frame {
            Frame::Event { sub, id } => {
                events.insert((sub, id));
            }
            Frame::Eose => eoses += 1,
            Frame::Closed { reason } => panic!("CLOSED {reason}"),
        }
    }
    assert_eq!((events.len(), eoses), (subs.len() * cap, subs.len()));
}

/// Readiness is judged on the epoch the claim was read on. With the topics
/// retained on a live link, a claim read on the current epoch is confirmed; one
/// read on any other epoch, or while the link was down, is not, so the REQ
/// would be refused rather than replay history over a possible gap.
///
/// Mutation: make `confirm_addressed_live` return true without comparing the
/// confirmed epoch → the stale-epoch and link-down claims are accepted.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn readiness_is_confirmed_only_on_the_epoch_the_claim_was_read_on() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let bob = Keys::generate();
    let mut reader = Reader::connect(&f, &bob, None);
    let opened = reader.req(&f, "m", vec![mentions(&bob)]).await;
    assert!(matches!(opened.as_slice(), [Frame::Eose]), "{opened:?}");

    let link = *f.state.pubsub.link_state().borrow();
    assert!(link.up);
    let retained = mention_topics();
    let confirm =
        |at_claim| super::req::confirm_addressed_live(at_claim, &retained, &reader.conn, &f.state);
    assert!(confirm(link).await, "the current epoch is confirmed");
    assert!(
        !confirm(buzz_pubsub::LinkState {
            epoch: link.epoch + 1,
            ..link
        })
        .await,
        "a claim read on another epoch is not confirmed"
    );
    assert!(
        !confirm(buzz_pubsub::LinkState { up: false, ..link }).await,
        "a claim read while the link was down is not confirmed"
    );
}

/// A confirmation that arrives after the last release of the topics is not
/// live: its REQ's own retain is gone (CLOSE, or a replacement, ran in
/// between), the release's debounced unsubscribe may already have run, and
/// subscribing again would leave a topic nobody holds. The REQ fails closed
/// rather than replaying history.
///
/// Mutation: drop the refcount check from the subscriber's `Confirm` arm →
/// the late confirmation is reported live (the subscriber re-subscribes).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_confirmation_after_the_last_release_is_not_live() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let bob = Keys::generate();
    let mut reader = Reader::connect(&f, &bob, None);
    reader.req(&f, "m", vec![mentions(&bob)]).await;
    let link = *f.state.pubsub.link_state().borrow();
    assert!(
        super::req::confirm_addressed_live(link, &mention_topics(), &reader.conn, &f.state).await,
        "control: confirmed while the REQ holds its topics"
    );

    reader.close(&f, "m").await;
    assert_eq!(
        f.state
            .pubsub
            .topic_refcount(&f.tenant, EventTopic::Addressed)
            .await,
        0
    );
    assert!(
        !super::req::confirm_addressed_live(link, &mention_topics(), &reader.conn, &f.state).await,
        "a confirmation after the last release is not live"
    );
}

/// The relay refuses a marked REQ it does not serve, a mixed REQ and an
/// over-budget one with a CLOSED, and registers nothing, through the real
/// handler on a connection that can be reached.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn refused_addressed_reqs_end_in_closed_and_register_nothing() {
    let f = relay(None).await;
    let bob = Keys::generate();
    let mut reader = Reader::connect(&f, &bob, None);
    let mixed = reader
        .req(
            &f,
            "m",
            vec![mentions(&bob), json!({"kinds": [1], "limit": 1})],
        )
        .await;
    assert!(
        matches!(mixed.as_slice(), [Frame::Closed { reason, .. }] if reason.contains("only filter")),
        "{mixed:?}"
    );
    let over = json!({
        "kinds": [9],
        "#p": (0..crate::subscription::MAX_ADDRESSED_P_VALUES + 1)
            .map(|_| Keys::generate().public_key().to_hex())
            .collect::<Vec<_>>(),
        "#t": [crate::addressed::MARKER],
    });
    let over = reader.req(&f, "m", vec![over]).await;
    assert!(
        matches!(over.as_slice(), [Frame::Closed { reason, .. }] if reason.starts_with("restricted:")),
        "{over:?}"
    );
    assert!(f.state.sub_registry.addressed_subscriptions().is_empty());
    assert_eq!(
        f.state
            .pubsub
            .topic_refcount(&f.tenant, EventTopic::Addressed)
            .await,
        0
    );
}

/// NIP-11 advertises the capability only while the relay serves it.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn nip11_advertises_live_mentions_only_when_enabled() {
    let on = relay(None).await;
    let mut off = (*on.state).clone();
    Arc::make_mut(&mut off.config).live_mentions_enabled = false;
    let off = Arc::new(off);
    for (state, enabled) in [(&on.state, true), (&off, false)] {
        let Ok(document) = crate::nip11::nip11_document(state, &on.host).await else {
            panic!("nip11 document");
        };
        let json = serde_json::to_value(&document).expect("json");
        let extensions: Vec<&str> = json["supported_extensions"]
            .as_array()
            .expect("extensions")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            extensions.contains(&crate::addressed::EXTENSION),
            enabled,
            "{extensions:?}"
        );
        assert_eq!(json.get("live_mentions").is_some(), enabled);
    }
}

/// Every tag constraint of a mentions read is evaluated before the page's
/// `LIMIT`: with an extra `#t` and `limit: 1`, a newer mention that fails the
/// `#t` must not take the only slot and hide an older one that matches.
///
/// Mutation: drop the `push_remaining_tag_values` call for addressed reads in
/// `handle_admitted_req` (leave `#t` to the post-filter) → the newer mention
/// takes the slot, the post-filter drops it and the page is empty → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_newer_mention_that_fails_a_tag_does_not_hide_an_older_one() {
    let f = relay(None).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let (h, p) = (channel.to_string(), bob.public_key().to_hex());
    let wanted = publish(
        &f,
        &alice,
        9,
        "older, tagged",
        &[&["h", &h], &["p", &p], &["t", "topic"]],
    )
    .await;
    // The mention that fails the `#t` must sort newer.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    publish(&f, &alice, 9, "newer, untagged", &[&["h", &h], &["p", &p]]).await;

    let mut filter = mentions(&bob);
    filter["#t"] = json!([crate::addressed::MARKER, "topic"]);
    filter["limit"] = json!(1);
    let mut reader = Reader::connect(&f, &bob, None);
    let frames = reader.req(&f, "s", vec![filter]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(ids(&frames), vec![wanted], "{frames:?}");
}

/// A relay that serves live mentions with group mentions `on` or off.
async fn relay_with_groups(on: bool) -> Fixture {
    let f = relay(None).await;
    let mut state = (*f.state).clone();
    Arc::make_mut(&mut state.config).mentionable_groups = on;
    Fixture {
        state: Arc::new(state),
        ..f
    }
}

/// A group of `owner` whose members are `members`, mentionable, in the
/// community of `f`.
async fn new_group(f: &Fixture, owner: &Keys, members: &[&Keys]) -> Uuid {
    let team = Uuid::new_v4();
    let name = format!("team-{}", team.simple());
    let team_id = team.to_string();
    let hexes: Vec<String> = members.iter().map(|m| m.public_key().to_hex()).collect();
    let mut tags: Vec<Vec<&str>> = vec![
        vec!["h", &team_id],
        vec!["name", &name],
        vec!["channel_type", "group"],
        vec!["mentionable", "true"],
    ];
    tags.extend(hexes.iter().map(|hex| vec!["p", hex.as_str()]));
    let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
    publish(f, owner, 9007, "", &tags).await;
    team
}

/// A kind:9 in `channel` that tags the groups (and no person).
async fn group_mention(f: &Fixture, author: &Keys, channel: Uuid, groups: &[Uuid]) -> String {
    let h = channel.to_string();
    let gs: Vec<String> = groups.iter().map(Uuid::to_string).collect();
    let mut tags: Vec<Vec<&str>> = vec![vec!["h", &h]];
    tags.extend(gs.iter().map(|g| vec!["g", g.as_str()]));
    let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
    publish(
        f,
        author,
        9,
        &format!("group mention {}", Uuid::new_v4()),
        &tags,
    )
    .await
}

/// The mentions-of-me filter with both markers, for `reader`.
fn groups_mentions(reader: &Keys) -> Value {
    json!({
        "kinds": [9],
        "#p": [reader.public_key().to_hex()],
        "#t": [crate::addressed::MARKER, crate::addressed::GROUPS_MARKER],
    })
}

fn id_set(ids: Vec<String>) -> std::collections::BTreeSet<String> {
    ids.into_iter().collect()
}

/// Mentions of me through my groups (NOSTR.md, Mentionable groups): history
/// and live return the events that tag me and the events that tag a group I
/// am in, from channels I am not in; a non-member never gets a group's event;
/// a plain `buzz:mentions` filter never gets a group-only event; the group
/// stays readable after it stops being mentionable; and a member who leaves
/// stops getting its events, with the subscription left open.
///
/// Mutation: drop the cap to the reader's groups from the group side (read
/// every group) → carol reads the group's events; drop the
/// `group_fanout::enqueue` calls → bob gets no live group mention; skip the
/// membership filter in `group_fanout::deliver` → carol gets it live; read
/// groups the reader was in only while mentionable → the earlier mentions
/// vanish; close on leave or keep delivering after it → the last two
/// assertions fail → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn mentions_through_my_groups_are_read_and_delivered_for_current_members_only() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let team_id = team.to_string();

    let by_group = group_mention(&f, &alice, channel, &[team]).await;
    let by_person = mention(&f, &alice, channel, &bob, "for bob").await;
    let by_both = publish(
        &f,
        &alice,
        9,
        "both",
        &[
            &["h", &channel.to_string()],
            &["p", &bob.public_key().to_hex()],
            &["g", &team_id],
        ],
    )
    .await;
    publish(&f, &alice, 9, "unrelated", &[&["h", &channel.to_string()]]).await;

    // Bob: the union, each event once.
    let mut live = Reader::connect(&f, &bob, None);
    let opened = live.req(&f, "g", vec![groups_mentions(&bob)]).await;
    assert!(matches!(opened.last(), Some(Frame::Eose)), "{opened:?}");
    assert_eq!(
        id_set(ids(&opened)),
        id_set(vec![by_group.clone(), by_person.clone(), by_both.clone()]),
        "{opened:?}"
    );
    assert_eq!(ids(&opened).len(), 3, "no event twice: {opened:?}");
    // A plain mentions filter never gets the group-only event.
    let mut plain = Reader::connect(&f, &bob, None);
    let frames = plain.req(&f, "p", vec![mentions(&bob)]).await;
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![by_person.clone(), by_both.clone()])
    );
    // Carol, in no group, reads none of it.
    let mut outsider = Reader::connect(&f, &carol, None);
    let frames = outsider.req(&f, "g", vec![groups_mentions(&carol)]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert!(ids(&frames).is_empty(), "{frames:?}");
    // Dave is in a group, but not the one these mentions name: the read is
    // capped to his own groups, so he reads none of it either.
    let dave = Keys::generate();
    let club = new_group(&f, &alice, &[&dave]).await;
    let mut elsewhere = Reader::connect(&f, &dave, None);
    let frames = elsewhere.req(&f, "g", vec![groups_mentions(&dave)]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert!(ids(&frames).is_empty(), "{frames:?}");

    // Live: bob gets a new group mention, carol and dave (whose
    // subscriptions the wildcard route also reaches) do not.
    let later = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(live.next_event().await, ("g".to_owned(), later.clone()));
    assert!(outsider
        .events_within(Duration::from_secs(1))
        .await
        .is_empty());
    assert!(elsewhere
        .events_within(Duration::from_secs(1))
        .await
        .is_empty());
    // And dave's own group's mention reaches dave, not bob.
    let theirs = group_mention(&f, &alice, channel, &[club]).await;
    assert_eq!(elsewhere.next_event().await, ("g".to_owned(), theirs));

    // Joined behind the cache (as on another pod): live delivery asks the
    // database who is in the group, so carol's cached absence, primed just
    // before the join so that it is fresh, does not hide the mention.
    let carol_key = carol.public_key().to_bytes();
    let carols_groups = || async {
        f.state
            .member_groups_cached(f.tenant.community(), &carol_key)
            .await
            .expect("carol's groups")
    };
    f.state
        .invalidate_membership_local(f.tenant.community(), team, &carol_key);
    assert!(!carols_groups().await.contains_key(&team));
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         VALUES ($1, $2, $3, 'member'::member_role)",
    )
    .bind(f.tenant.community().as_uuid())
    .bind(team)
    .bind(carol_key.to_vec())
    .execute(f.state.db.pool())
    .await
    .expect("add carol behind the cache");
    let welcome = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(
        outsider.next_event().await,
        ("g".to_owned(), welcome.clone())
    );
    assert_eq!(live.next_event().await, ("g".to_owned(), welcome.clone()));
    // Her history follows once the cache drops her entry.
    f.state
        .invalidate_membership_local(f.tenant.community(), team, &carol_key);
    assert!(carols_groups().await.contains_key(&team));

    // Bob leaves: the subscription stays open and the group's next event does
    // not reach him; a person mention still does.
    publish(
        &f,
        &alice,
        9001,
        "",
        &[&["h", &team_id], &["p", &bob.public_key().to_hex()]],
    )
    .await;
    let after = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(
        outsider.next_event().await,
        ("g".to_owned(), after.clone()),
        "carol is still in"
    );
    assert!(
        live.events_within(Duration::from_secs(1)).await.is_empty(),
        "bob left: not delivered, not closed: {after}"
    );
    let direct = mention(&f, &alice, channel, &bob, "still reachable").await;
    assert_eq!(live.next_event().await, ("g".to_owned(), direct.clone()));
    // And his history no longer holds the group's events.
    let mut gone = Reader::connect(&f, &bob, None);
    let frames = gone.req(&f, "h", vec![groups_mentions(&bob)]).await;
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![by_person, by_both.clone(), direct]),
        "{frames:?}"
    );

    // Earlier mentions stay when the group stops being mentionable: carol is
    // still a member and reads every mention since she joined.
    publish(
        &f,
        &alice,
        9002,
        "",
        &[&["h", &team_id], &["mentionable", "false"]],
    )
    .await;
    let mut member = Reader::connect(&f, &carol, None);
    let frames = member.req(&f, "m", vec![groups_mentions(&carol)]).await;
    // Carol joined after `by_group`, `by_both` and `later`, so those were
    // never hers: she reads what the relay received once she was in.
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![welcome, after]),
        "{frames:?}"
    );
    let _ = (by_group, by_both, later);
}

/// The group mentions a reader's history holds, on the REQ and on
/// `POST /query`, which must agree.
async fn group_history(f: &Fixture, reader: &Keys) -> std::collections::BTreeSet<String> {
    group_history_limited(f, reader, None).await
}

/// [`group_history`] with a page `limit`.
async fn group_history_limited(
    f: &Fixture,
    reader: &Keys,
    limit: Option<u64>,
) -> std::collections::BTreeSet<String> {
    let mut filter = groups_mentions(reader);
    if let Some(limit) = limit {
        filter["limit"] = json!(limit);
    }
    let mut conn = Reader::connect(f, reader, None);
    let req = id_set(ids(&conn
        .req(
            f,
            &Uuid::new_v4().simple().to_string(),
            vec![filter.clone()],
        )
        .await));
    let body = serde_json::to_vec(&[filter]).expect("body");
    let Json(page) = crate::api::bridge::query_as_member_for_test(
        &f.state,
        &f.tenant,
        &body,
        reader.public_key(),
    )
    .await
    .expect("query");
    let query = id_set(
        page.as_array()
            .expect("array")
            .iter()
            .map(|e| e["id"].as_str().expect("id").to_owned())
            .collect(),
    );
    assert_eq!(req, query, "REQ and /query read the same group mentions");
    req
}

/// Joining a group does not bring in its earlier mentions: a group mention
/// counts for a reader only if the relay received it while they were a member.
/// Through the real join, leave and rejoin events: a mention from before the
/// join is absent from the REQ history and `/query`, one after is present;
/// leave, a mention while away, rejoin: the away mention (and, with the start
/// moved to the rejoin, the earlier ones) is absent and one after the rejoin
/// is present. A member from the group's creation reads all of them.
/// Mutations: drop the start floor from the group side's SQL (`narrow`), drop
/// `member_since` from the rejoin writer, or floor on `joined_at` alone → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_group_mention_from_before_the_reader_joined_never_reaches_their_history() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let team_id = team.to_string();
    let tick = || tokio::time::sleep(Duration::from_millis(50));

    tick().await;
    let before_join = group_mention(&f, &alice, channel, &[team]).await;
    tick().await;
    publish(
        &f,
        &alice,
        9000,
        "",
        &[&["h", &team_id], &["p", &carol.public_key().to_hex()]],
    )
    .await;
    tick().await;
    let after_join = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(
        group_history(&f, &carol).await,
        id_set(vec![after_join.clone()]),
        "joining brings in none of the earlier mentions"
    );

    tick().await;
    publish(
        &f,
        &alice,
        9001,
        "",
        &[&["h", &team_id], &["p", &carol.public_key().to_hex()]],
    )
    .await;
    tick().await;
    let while_away = group_mention(&f, &alice, channel, &[team]).await;
    tick().await;
    // The rejoin must not be byte-identical to the join: an event id is a hash
    // of its content and its second-resolution `created_at`, so the same
    // signed 9000 within one second is a duplicate the relay accepts and
    // ignores, and carol would never rejoin.
    publish(
        &f,
        &alice,
        9000,
        "",
        &[
            &["h", &team_id],
            &["p", &carol.public_key().to_hex()],
            &["client", "rejoin"],
        ],
    )
    .await;
    tick().await;
    let after_rejoin = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(
        group_history(&f, &carol).await,
        id_set(vec![after_rejoin.clone()]),
        "a rejoin moves the start: nothing received before it counts"
    );

    // Bob has been a member since the group began.
    assert_eq!(
        group_history(&f, &bob).await,
        id_set(vec![before_join, after_join, while_away, after_rejoin])
    );
}

/// The same floor on the stored read and on live delivery, with a reader's
/// start moved relative to what the relay received. The stored read applies
/// it before `LIMIT`: three newer mentions that were received before the
/// reader's start must not crowd the two older ones that count out of a page
/// of two. Live, a reader whose current membership began after the relay
/// received a mention is not sent it, as a delayed delivery would see it.
/// Mutations: drop the start comparison from the SQL (`narrow`) → the page is
/// empty; from `GROUP_READERS_AT_SQL` → carol is sent the early mention;
/// from `GroupSide::matches` → the REQ post-filter keeps what the SQL left
/// out → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_start_floor_applies_before_limit_and_to_live_delivery() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob, &carol]).await;
    let community = *f.tenant.community().as_uuid();
    // Both have been in the group for days, so only carol's moved start
    // matters below.
    sqlx::query(
        "UPDATE channel_members SET joined_at = now() - interval '2 days' \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(community)
    .bind(team)
    .execute(f.state.db.pool())
    .await
    .expect("backdate the joins");
    let start = |when: &'static str| {
        let sql = format!(
            "UPDATE channel_members SET member_since = {when} \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3"
        );
        let (f, carol) = (&f, &carol);
        async move {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(community)
                .bind(team)
                .bind(carol.public_key().to_bytes().to_vec())
                .execute(f.state.db.pool())
                .await
                .expect("move the start");
            f.state.invalidate_membership_local(
                f.tenant.community(),
                team,
                &carol.public_key().to_bytes(),
            );
        }
    };

    // Two mentions that count, then (a second later, so they sort newer)
    // three whose receipt we move to a day ago, before carol's start.
    let counted = vec![
        group_mention(&f, &alice, channel, &[team]).await,
        group_mention(&f, &alice, channel, &[team]).await,
    ];
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let mut early = Vec::new();
    for _ in 0..3 {
        early.push(group_mention(&f, &alice, channel, &[team]).await);
    }
    for id in &early {
        sqlx::query(
            "UPDATE events SET received_at = now() - interval '1 day' \
             WHERE community_id = $1 AND id = decode($2, 'hex')",
        )
        .bind(community)
        .bind(id)
        .execute(f.state.db.pool())
        .await
        .expect("received earlier");
    }
    start("now() - interval '1 hour'").await;
    assert_eq!(
        group_history_limited(&f, &carol, Some(2)).await,
        id_set(counted.clone()),
        "the page is full of the mentions that count"
    );
    assert_eq!(
        group_history_limited(&f, &bob, None).await.len(),
        5,
        "bob, a member throughout, reads all five"
    );

    // Live: carol's current membership begins an hour from now.
    let mut live_bob = Reader::connect(&f, &bob, None);
    let mut live_carol = Reader::connect(&f, &carol, None);
    for (reader, who) in [(&mut live_bob, &bob), (&mut live_carol, &carol)] {
        let frames = reader.req(&f, "live", vec![groups_mentions(who)]).await;
        assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    }
    start("now() + interval '1 hour'").await;
    let fresh = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(live_bob.next_event().await, ("live".to_owned(), fresh));
    assert!(
        live_carol
            .events_within(Duration::from_secs(1))
            .await
            .is_empty(),
        "received before her start: not delivered"
    );
    assert!(group_history_limited(&f, &carol, None).await.is_empty());

    // Her start moves back before the mention: it is delivered again.
    start("now() - interval '1 hour'").await;
    let later = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(live_carol.next_event().await, ("live".to_owned(), later));
}

/// A group mention that another relay delivers over Redis is dated by when
/// its publisher stored it, not by when this relay reads the message: a
/// delivery that lags past the reader's join must not make an earlier mention
/// count. The time rides the addressed envelope through the real Redis link.
/// An envelope from a relay that predates the field has no time, and is dated
/// by this relay's clock, as it was before the field existed.
/// Mutation: publish the envelope without the time, drop it when decoding, or
/// build the live event with `StoredEvent::new` in `pubsub_stored_event` → the
/// old mention is delivered → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_group_mention_from_redis_is_dated_by_its_publishers_receive_time() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, carol) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&carol]).await;
    let mut live = Reader::connect(&f, &carol, None);
    let frames = live.req(&f, "live", vec![groups_mentions(&carol)]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");

    // A group mention by alice that is not stored: only its delivery is tested.
    let mention = || {
        let (h, g) = (channel.to_string(), team.to_string());
        nostr::EventBuilder::new(nostr::Kind::Custom(9), "group mention")
            .tags([
                nostr::Tag::parse(["h", &h]).expect("h"),
                nostr::Tag::parse(["g", &g]).expect("g"),
            ])
            .sign_with_keys(&alice)
            .expect("sign")
    };
    let publish_stored_at = |received_at: chrono::DateTime<chrono::Utc>| {
        let event = mention();
        let (state, tenant) = (Arc::clone(&f.state), f.tenant.clone());
        async move {
            state
                .pubsub
                .publish_addressed_event(&tenant, channel, &event, received_at)
                .await
                .expect("publish");
            event.id.to_hex()
        }
    };

    // Stored a day ago, read now: carol joined after it, and the late read does
    // not change that.
    publish_stored_at(chrono::Utc::now() - chrono::Duration::days(1)).await;
    assert!(
        live.events_within(Duration::from_secs(1)).await.is_empty(),
        "stored before her start: not delivered, however late it arrives"
    );
    // Stored after her start: delivered, so the path above is live.
    let current = publish_stored_at(chrono::Utc::now()).await;
    assert_eq!(live.next_event().await, ("live".to_owned(), current));
    // No time in the envelope (an older relay): this relay's clock, as before.
    let event = mention();
    let absent = event.id.to_hex();
    super::event::fan_out_pubsub_event(
        &f.state,
        buzz_pubsub::ChannelEvent {
            community_id: f.tenant.community(),
            topic: EventTopic::Addressed,
            channel_id: Some(channel),
            event,
            received_at: None,
        },
    )
    .await;
    assert_eq!(live.next_event().await, ("live".to_owned(), absent));
}

/// The relay publishes the time it stored an addressed event, not the time
/// it published it, on the addressed envelope: what the receivers of the
/// test above date the mention by.
/// Mutation: publish `Utc::now()` instead of the stored event's
/// `received_at` in `publish_reliably` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_addressed_copy_carries_the_time_the_event_was_stored() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, carol) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&carol]).await;
    let mut live = Reader::connect(&f, &carol, None);
    let frames = live.req(&f, "live", vec![groups_mentions(&carol)]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    let mut link = f.state.pubsub.subscribe_local();

    let (h, g) = (channel.to_string(), team.to_string());
    let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "group mention")
        .tags([
            nostr::Tag::parse(["h", &h]).expect("h"),
            nostr::Tag::parse(["g", &g]).expect("g"),
        ])
        .sign_with_keys(&alice)
        .expect("sign");
    let stored_at = chrono::Utc::now() - chrono::Duration::days(1);
    let stored =
        buzz_core::StoredEvent::with_received_at(event.clone(), stored_at, Some(channel), true);
    super::artifact_sync::publish_reliably(
        &f.state,
        &f.tenant,
        EventTopic::Channel(channel),
        &stored,
    )
    .await;
    let addressed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = link.recv().await.expect("link open");
            if message.topic == EventTopic::Addressed && message.event.id == event.id {
                return message;
            }
        }
    })
    .await
    .expect("the addressed copy arrives");
    assert_eq!(addressed.received_at, Some(stored_at));
}

/// The group side is always bounded in time: with no `since` it reads the
/// last week; with one it reads from there.
/// Mutation: leave the group side without a `since` when the client sends
/// none → the old mention is read → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_group_side_applies_a_default_window_and_honors_since() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let old = group_mention(&f, &alice, channel, &[team]).await;
    // Ingest refuses a channel event this old, so age the stored row.
    let aged = sqlx::query(
        "UPDATE events SET created_at = created_at - INTERVAL '10 days' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.tenant.community().as_uuid())
    .bind(hex::decode(&old).unwrap())
    .execute(f.state.db.pool())
    .await
    .expect("age the mention");
    assert_eq!(aged.rows_affected(), 1);
    let recent = group_mention(&f, &alice, channel, &[team]).await;
    let mut reader = Reader::connect(&f, &bob, None);
    let frames = reader.req(&f, "w", vec![groups_mentions(&bob)]).await;
    // (A live copy of an event committed just before the REQ may arrive
    // beside its history copy; NIP-LM tells clients to deduplicate.)
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![recent.clone()]),
        "{frames:?}"
    );
    let mut wide = groups_mentions(&bob);
    wide["since"] = json!(1);
    let frames = reader.req(&f, "x", vec![wide]).await;
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![old, recent]),
        "{frames:?}"
    );
}

/// A reader in more than 32 groups is read in chunks and every group counts.
/// Mutation: read only the first chunk, or chunk by more than 32 and drop the
/// rest → a mention of a later group is missing → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_reader_in_forty_groups_reads_the_mentions_of_all_of_them() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let mut expected = Vec::new();
    for _ in 0..40 {
        let team = new_group(&f, &alice, &[&bob]).await;
        expected.push(group_mention(&f, &alice, channel, &[team]).await);
    }
    let mut reader = Reader::connect(&f, &bob, None);
    let frames = reader.req(&f, "g", vec![groups_mentions(&bob)]).await;
    assert_eq!(id_set(ids(&frames)), id_set(expected.clone()), "{frames:?}");
    // The same through `POST /query`, which also pages the union.
    let query = |filter: Value| {
        let (f, bob) = (&f, &bob);
        async move {
            let body = serde_json::to_vec(&[filter]).expect("body");
            let page = crate::api::bridge::query_as_member_for_test(
                &f.state,
                &f.tenant,
                &body,
                bob.public_key(),
            )
            .await
            .expect("query");
            page.0.as_array().expect("array").clone()
        }
    };
    let mut seen = Vec::new();
    let mut cursor: Option<(u64, String)> = None;
    loop {
        let mut filter = groups_mentions(&bob);
        filter["limit"] = json!(16);
        if let Some((until, before)) = &cursor {
            filter["until"] = json!(until);
            filter["before_id"] = json!(before);
        }
        let page = query(filter).await;
        assert!(page.len() <= 16);
        seen.extend(page.iter().map(|e| e["id"].as_str().unwrap().to_owned()));
        match page.last() {
            Some(last) if page.len() == 16 => {
                cursor = Some((
                    last["created_at"].as_u64().unwrap(),
                    last["id"].as_str().unwrap().to_owned(),
                ));
            }
            _ => break,
        }
    }
    assert_eq!(seen.len(), 40, "no repeats or gaps across pages: {seen:?}");
    assert_eq!(id_set(seen), id_set(expected));
}

/// `POST /query` honors the same marker pair as the REQ, as history only:
/// the same events for the same filter, and the same refusals.
/// Mutation: skip the `reader_mentions::requested` hook in the bridge → the
/// pair is an ordinary `#t` constraint and returns nothing → RED; drop the
/// parse in `reader_mentions::query` → the refusals below pass through.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn query_reads_the_same_mentions_as_the_req() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let by_group = group_mention(&f, &alice, channel, &[team]).await;
    let by_person = mention(&f, &alice, channel, &bob, "for bob").await;
    let run = |who: &Keys, filter: Value| {
        let (f, who) = (&f, who.public_key());
        async move {
            // Through the dispatcher `POST /query` takes, so the routing of
            // the marker pair is under test, not only the reader.
            let body = serde_json::to_vec(&[filter]).expect("body");
            crate::api::bridge::query_as_member_for_test(&f.state, &f.tenant, &body, who).await
        }
    };
    let ids_of = |page: Json<Value>| -> Vec<String> {
        page.0
            .as_array()
            .expect("array")
            .iter()
            .map(|e| e["id"].as_str().expect("id").to_owned())
            .collect()
    };
    let mut reader = Reader::connect(&f, &bob, None);
    let req = ids(&reader.req(&f, "g", vec![groups_mentions(&bob)]).await);
    let http = ids_of(run(&bob, groups_mentions(&bob)).await.expect("bob"));
    assert_eq!(id_set(http.clone()), id_set(req));
    assert_eq!(id_set(http), id_set(vec![by_group, by_person]));
    // Carol is in no group.
    assert!(ids_of(run(&carol, groups_mentions(&carol)).await.expect("carol")).is_empty());

    let refused = |result: Result<Json<Value>, (StatusCode, Json<Value>)>| match result {
        Err((StatusCode::BAD_REQUEST, Json(body))) => body.to_string(),
        other => panic!("expected a 400, got {other:?}"),
    };
    // Someone else's `#p`, a lone second marker, `#g`, and `before_id`
    // without `until`.
    let mut other = groups_mentions(&bob);
    other["#p"] = json!([carol.public_key().to_hex()]);
    assert!(refused(run(&bob, other).await).contains("own pubkey"));
    let lone = json!({"kinds": [9], "#p": [bob.public_key().to_hex()],
                      "#t": [crate::addressed::GROUPS_MARKER]});
    assert!(refused(run(&bob, lone).await).contains("beside"));
    let mut with_g = groups_mentions(&bob);
    with_g["#g"] = json!([team.to_string()]);
    assert!(refused(run(&bob, with_g).await).contains("#g"));
    let mut cursor = groups_mentions(&bob);
    cursor["before_id"] = json!("a".repeat(64));
    assert!(refused(run(&bob, cursor).await).contains("until"));
}

/// The marker pair on a REQ is refused for a channel-scoped token, which may
/// not learn which groups its owner is in.
/// Mutation: drop the token check in `handle_admitted_req` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_groups_marker_is_refused_for_scoped_tokens() {
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let on = relay_with_groups(true).await;
    start_redis_delivery(&on).await;
    let channel = open_channel(&on, &alice, &[]).await;
    let mut scoped = Reader::connect(&on, &bob, Some(vec![channel]));
    let closed = scoped.req(&on, "g", vec![groups_mentions(&bob)]).await;
    assert!(
        matches!(closed.last(), Some(Frame::Closed { reason }) if reason == crate::reader_groups::SCOPED_TOKEN),
        "{closed:?}"
    );
    // The plain mentions filter still works for the same token.
    let ok = scoped.req(&on, "p", vec![mentions(&bob)]).await;
    assert!(matches!(ok.last(), Some(Frame::Eose)), "{ok:?}");
}

/// With the switch off the marker pair is refused on the REQ and on
/// `POST /query` with the same stable reason, so a client that learned the pair
/// from another pod falls back instead of reading nothing. A lone
/// `buzz:mentions-groups` stays an ordinary `#t` read, and `buzz:mentions` alone
/// is served, stored and live, as on a relay without the feature.
/// Mutation: drop the refusal from `parse_req`, require the switch in
/// `reader_mentions::requested`, or refuse the lone value → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn with_the_switch_off_the_marker_pair_is_refused_and_plain_mentions_work() {
    let f = relay_with_groups(false).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let marker = crate::addressed::GROUPS_MARKER;
    let h = channel.to_string();
    let tagged = publish(&f, &alice, 9, "tagged only", &[&["h", &h], &["t", marker]]).await;
    let direct = mention(&f, &alice, channel, &bob, "mentions bob").await;
    let lone = json!({"kinds": [9], "#t": [marker]});

    let mut reader = Reader::connect(&f, &bob, None);
    let frames = reader.req(&f, "pair", vec![groups_mentions(&bob)]).await;
    assert_eq!(
        frames,
        vec![Frame::Closed {
            reason: crate::addressed::GROUPS_NOT_ENABLED.to_owned()
        }]
    );
    assert!(f.state.sub_registry.addressed_subscriptions().is_empty());
    let frames = reader.req(&f, "lone", vec![lone.clone()]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(ids(&frames), vec![tagged.clone()]);
    let frames = reader.req(&f, "plain", vec![mentions(&bob)]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(ids(&frames), vec![direct]);
    let live = mention(&f, &alice, channel, &bob, "and live").await;
    assert_eq!(reader.next_event().await, ("plain".to_owned(), live));

    let run = |filter: Value| {
        let (f, bob) = (&f, &bob);
        async move {
            let body = serde_json::to_vec(&[filter]).expect("body");
            crate::api::bridge::query_as_member_for_test(
                &f.state,
                &f.tenant,
                &body,
                bob.public_key(),
            )
            .await
        }
    };
    let (status, Json(body)) = run(groups_mentions(&bob)).await.expect_err("refused");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.to_string()
            .contains(crate::addressed::GROUPS_NOT_ENABLED),
        "{body}"
    );
    let Json(page) = run(lone).await.expect("an ordinary read, not a refusal");
    assert_eq!(page.as_array().map(Vec::len), Some(1));
    assert_eq!(page[0]["id"], json!(tagged));
}

/// Drop what `f`'s node has cached about `reader`'s access, as after a deploy.
fn cool(f: &Fixture, reader: &Keys) {
    f.state.invalidate_membership_local(
        f.tenant.community(),
        Uuid::nil(),
        &reader.public_key().to_bytes(),
    );
    f.state
        .invalidate_all_accessible_channels_local(f.tenant.community());
}

/// A slow read for a group mention never holds up an ordinary mention: a group
/// mention, then a direct one in the same channel, with cold caches. The
/// direct one arrives while `slow` is still held for the group mention, on the
/// relay that took the messages and on another one; the group mention follows
/// once the read answers.
async fn a_direct_mention_overtakes_a_group_mention_waiting_for(slow: Read) {
    let origin = relay_with_groups(true).await;
    let mut receiver = relay(Some(&origin.host)).await;
    let mut state = (*receiver.state).clone();
    Arc::make_mut(&mut state.config).mentionable_groups = true;
    receiver.state = Arc::new(state);
    start_redis_delivery(&origin).await;
    start_redis_delivery(&receiver).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&origin, &alice, &[]).await;
    let team = new_group(&origin, &alice, &[&bob]).await;
    let mut local = Reader::connect(&origin, &bob, None);
    let mut remote = Reader::connect(&receiver, &bob, None);
    for (reader, f) in [(&mut local, &origin), (&mut remote, &receiver)] {
        let opened = reader.req(f, "g", vec![groups_mentions(&bob)]).await;
        assert!(matches!(opened.last(), Some(Frame::Eose)), "{opened:?}");
        cool(f, &bob);
    }

    let held = stall_reads(origin.tenant.community(), slow);
    let grouped = group_mention(&origin, &alice, channel, &[team]).await;
    let direct = mention(&origin, &alice, channel, &bob, "right after").await;
    for reader in [&mut local, &mut remote] {
        assert_eq!(reader.next_event().await, ("g".to_owned(), direct.clone()));
        assert!(
            reader
                .events_within(Duration::from_millis(300))
                .await
                .is_empty(),
            "the group read is still held"
        );
    }
    held.close();
    for reader in [&mut local, &mut remote] {
        assert_eq!(reader.next_event().await, ("g".to_owned(), grouped.clone()));
    }
}

/// Mutation: await `group_fanout::deliver` in the fan-out instead of queueing
/// it → the direct mention never arrives on either relay → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_slow_group_check_does_not_delay_a_direct_mention_on_either_relay() {
    a_direct_mention_overtakes_a_group_mention_waiting_for(Read::Members).await;
}

/// The ordinary workers run no read for an event read only through groups: not
/// even the channel visibility read that comes before anyone's access is
/// checked, which on another relay would hold the worker the next direct
/// mention waits for.
/// Mutation: admit an event with only group interest to the ordinary queue in
/// `multinode_fanout::dispatch` → no direct mention on the other relay → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_slow_visibility_read_for_a_group_mention_does_not_delay_a_direct_one() {
    a_direct_mention_overtakes_a_group_mention_waiting_for(Read::GroupEventVisibility).await;
}

/// A group mention's channel access check that waits for the community's open
/// channels never holds up a direct recipient who needs the same read. Neither
/// reader has joined the channel, so both depend on it, and it is cold.
/// Mutation: spawn the workers on the ordinary state instead of
/// `for_group_fanout` → the held gate no longer stops the worker, or, held on
/// the shared gate, stops the direct mention too → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_group_access_check_holds_no_gate_a_direct_mention_waits_on() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob, dave) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let mut grouped = Reader::connect(&f, &bob, None);
    grouped.req(&f, "g", vec![groups_mentions(&bob)]).await;
    let mut direct = Reader::connect(&f, &dave, None);
    direct.req(&f, "p", vec![mentions(&dave)]).await;
    cool(&f, &bob);
    cool(&f, &dave);

    let held = f
        .state
        .group_open_channels_reads
        .turn(f.tenant.community())
        .await
        .expect("the group workers' gate");
    let through_group = group_mention(&f, &alice, channel, &[team]).await;
    assert!(
        grouped
            .events_within(Duration::from_millis(300))
            .await
            .is_empty(),
        "control: the worker waits at the gate"
    );
    let to_dave = mention(&f, &alice, channel, &dave, "meanwhile").await;
    assert_eq!(direct.next_event().await, ("p".to_owned(), to_dave));
    drop(held);
    assert_eq!(grouped.next_event().await, ("g".to_owned(), through_group));
}

/// An event that names a reader both by `p` and through a group is sent once,
/// on the ordinary path: it does not wait for the group read, and the group
/// queue does not send it again.
/// Mutation: keep a match by both sides in `fan_out_groups` → two frames → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_reader_mentioned_both_ways_gets_one_frame_at_once() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob, &carol]).await;
    let mut both = Reader::connect(&f, &bob, None);
    both.req(&f, "g", vec![groups_mentions(&bob)]).await;
    let mut member = Reader::connect(&f, &carol, None);
    member.req(&f, "g", vec![groups_mentions(&carol)]).await;

    let held = stall_reads(f.tenant.community(), Read::Members);
    let id = publish(
        &f,
        &alice,
        9,
        "both",
        &[
            &["h", &channel.to_string()],
            &["p", &bob.public_key().to_hex()],
            &["g", &team.to_string()],
        ],
    )
    .await;
    assert_eq!(both.next_event().await, ("g".to_owned(), id.clone()));
    held.close();
    // The group queue has handled the event once carol has it.
    assert_eq!(member.next_event().await, ("g".to_owned(), id));
    assert!(both
        .events_within(Duration::from_millis(500))
        .await
        .is_empty());
}

/// Connected readers who are not in the group cost no read of their own: with
/// cold caches, one group mention reads the membership of all of them in one
/// question and then checks access only for the member.
/// Mutation: run the access gate before the membership filter, or read each
/// reader's own member set → the outsiders' sets are loaded → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn subscribers_outside_the_group_cause_no_read_of_their_own() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let outsiders: Vec<Keys> = (0..25).map(|_| Keys::generate()).collect();
    let mut open = Vec::new();
    for reader in outsiders.iter().chain([&bob]) {
        let mut conn = Reader::connect(&f, reader, None);
        let opened = conn.req(&f, "g", vec![groups_mentions(reader)]).await;
        assert!(matches!(opened.last(), Some(Frame::Eose)), "{opened:?}");
        open.push(conn);
    }
    for reader in outsiders.iter().chain([&bob]) {
        cool(&f, reader);
    }
    let id = group_mention(&f, &alice, channel, &[team]).await;
    let mut member = open.pop().expect("bob");
    assert_eq!(member.next_event().await, ("g".to_owned(), id));
    let loaded = |reader: &Keys| {
        f.state
            .has_member_channels_cached(f.tenant.community(), &reader.public_key().to_bytes())
    };
    assert!(loaded(&bob), "control: the member's access was checked");
    assert_eq!(outsiders.iter().filter(|o| loaded(o)).count(), 0);
}

/// A relay whose group queue holds one event and has no worker yet, with its
/// Redis link up.
async fn relay_with_an_idle_group_queue() -> Fixture {
    let f = relay_with_groups(true).await;
    let mut state = (*f.state).clone();
    state.group_fanout = Arc::new(super::group_fanout::GroupFanout::new(1, 1));
    tokio::spawn(Arc::clone(&state.pubsub).run_subscriber());
    state
        .pubsub
        .link_state()
        .wait_for(|link| link.up)
        .await
        .expect("Redis link up");
    Fixture {
        state: Arc::new(state),
        ..f
    }
}

/// A full group queue costs ordinary delivery nothing: direct mentions still
/// arrive, no subscription is closed, and the group mention that did not fit is
/// in the history the client reads periodically, also when the lost event is as
/// old as the relay accepts and the client reads from the overlap NIP-LM asks
/// for.
/// Mutation: await room in the queue instead of `try_send` → the direct mention
/// never arrives → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_full_group_queue_closes_nothing_and_history_holds_the_mention() {
    let f = relay_with_an_idle_group_queue().await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let mut grouped = Reader::connect(&f, &bob, None);
    let opened = grouped.req(&f, "g", vec![groups_mentions(&bob)]).await;
    assert!(matches!(opened.last(), Some(Frame::Eose)), "{opened:?}");

    let queued = group_mention(&f, &alice, channel, &[team]).await;
    // Signed almost 15 minutes ago: the oldest the relay takes, less a margin.
    let lost = nostr::EventBuilder::new(nostr::Kind::Custom(9), "late")
        .tags([
            nostr::Tag::parse(["h", &channel.to_string()]).expect("h"),
            nostr::Tag::parse(["g", &team.to_string()]).expect("g"),
        ])
        .custom_created_at(nostr::Timestamp::from(
            nostr::Timestamp::now().as_secs() - super::ingest::MAX_TIMESTAMP_DRIFT_SECS as u64 + 30,
        ))
        .sign_with_keys(&alice)
        .expect("sign");
    let accepted = super::ingest::ingest_event(
        &f.state,
        &f.tenant,
        lost.clone(),
        super::group_state_postgres_tests::http_auth(&alice),
    )
    .await
    .expect("ingest");
    assert!(accepted.accepted, "{}", accepted.message);
    let lost = lost.id.to_hex();
    let direct = mention(&f, &alice, channel, &bob, "after the loss").await;
    assert_eq!(grouped.next_event().await, ("g".to_owned(), direct.clone()));
    assert_eq!(grouped.next_frame(Duration::from_millis(500)).await, None);

    let mut again = groups_mentions(&bob);
    again["since"] = json!(nostr::Timestamp::now().as_secs() - 1_000);
    let mut reader = Reader::connect(&f, &bob, None);
    let read = reader.req(&f, "again", vec![again]).await;
    assert!(matches!(read.last(), Some(Frame::Eose)), "{read:?}");
    assert_eq!(id_set(ids(&read)), id_set(vec![queued, lost, direct]));
}

/// A subscription that replaces another under the same ID while a group mention
/// waits in the queue reads it from history, and is not sent it again.
/// Mutation: drop the generation check from `group_fanout::candidates` → the
/// replacement gets it twice → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_replacement_reads_a_waiting_group_mention_once() {
    let f = relay_with_an_idle_group_queue().await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let mut reader = Reader::connect(&f, &bob, None);
    reader.req(&f, "g", vec![groups_mentions(&bob)]).await;
    let waiting = group_mention(&f, &alice, channel, &[team]).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.state.group_fanout.queued() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the mention is queued");

    let replayed = reader.req(&f, "g", vec![groups_mentions(&bob)]).await;
    assert_eq!(ids(&replayed), vec![waiting]);
    super::group_fanout::spawn(&f.state);
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.state.group_fanout.queued() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a worker takes the mention");
    let next = group_mention(&f, &alice, channel, &[team]).await;
    assert_eq!(reader.next_event().await, ("g".to_owned(), next));
}

/// A message does not mention its own author through a group the author is in,
/// on all three entry points. The own messages are left out in SQL, before the
/// page limit, so a busy author's own posts cannot use up the page: with limit
/// 3 and five newer own posts, the one older mention by someone else is still
/// the page.
/// Mutation: drop `exclude_author` from `GroupSide::narrow` → the stored REQ
/// and `/query` pages are the author's own posts, not the mention; drop the
/// author check from `GroupSide::matches` or from
/// `group_fanout::deliver` → the own post is delivered or listed → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_message_does_not_mention_its_own_author_through_a_group() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &bob, &[]).await;
    let team = new_group(&f, &bob, &[&alice]).await;

    let theirs = group_mention(&f, &bob, channel, &[team]).await;
    // The own posts must sort newer than the mention.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    for _ in 0..5 {
        group_mention(&f, &alice, channel, &[team]).await;
    }
    let mut filter = groups_mentions(&alice);
    filter["limit"] = json!(3);

    // Stored REQ.
    let mut reader = Reader::connect(&f, &alice, None);
    let frames = reader.req(&f, "g", vec![filter.clone()]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![theirs.clone()]),
        "{frames:?}"
    );

    // `POST /query`.
    let body = serde_json::to_vec(&[filter]).expect("body");
    let Json(page) = crate::api::bridge::query_as_member_for_test(
        &f.state,
        &f.tenant,
        &body,
        alice.public_key(),
    )
    .await
    .expect("query");
    let listed: Vec<String> = page
        .as_array()
        .expect("array")
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(id_set(listed), id_set(vec![theirs]));

    // Live: her own post is not delivered to her, bob's is.
    group_mention(&f, &alice, channel, &[team]).await;
    assert!(
        reader
            .events_within(Duration::from_secs(1))
            .await
            .is_empty(),
        "her own message is not a mention of her"
    );
    let later = group_mention(&f, &bob, channel, &[team]).await;
    assert_eq!(reader.next_event().await, ("g".to_owned(), later));
}

/// Which constraint of the pair filter a group-side scenario checks.
#[derive(Clone, Copy)]
enum Constraint {
    Authors,
    ETag,
    ExtraT,
}

/// The group side keeps every constraint of the pair filter except `#p` and
/// the markers: with `authors`, `#e` or an extra `#t`, a reader gets, on the
/// REQ, on `/query` and live, only the group mentions that satisfy it, as the
/// `p` side does.
async fn constraint_case(which: Constraint) {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let (h, g) = (channel.to_string(), team.to_string());
    let anchor = publish(&f, &carol, 9, "anchor", &[&["h", &h]]).await;

    // A group mention by `author`, with the extra tags a scenario asks for.
    let post = |author: &Keys, e: bool, t: bool| {
        let (f, h, g, anchor) = (&f, h.clone(), g.clone(), anchor.clone());
        let author = author.clone();
        async move {
            let mut tags: Vec<Vec<&str>> = vec![vec!["h", &h], vec!["g", &g]];
            if e {
                tags.push(vec!["e", &anchor]);
            }
            if t {
                tags.push(vec!["t", "topic"]);
            }
            let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
            publish(f, &author, 9, &format!("post {}", Uuid::new_v4()), &tags).await
        }
    };
    // The scenario's filter, and which posts satisfy it.
    let mut filter = groups_mentions(&bob);
    let (hit, miss): (Box<dyn Fn() -> _>, Box<dyn Fn() -> _>) = match which {
        Constraint::Authors => {
            filter["authors"] = json!([alice.public_key().to_hex()]);
            (
                Box::new(|| post(&alice, false, false)),
                Box::new(|| post(&carol, false, false)),
            )
        }
        Constraint::ETag => {
            filter["#e"] = json!([anchor]);
            (
                Box::new(|| post(&alice, true, false)),
                Box::new(|| post(&alice, false, false)),
            )
        }
        Constraint::ExtraT => {
            filter["#t"] = json!([
                crate::addressed::MARKER,
                crate::addressed::GROUPS_MARKER,
                "topic"
            ]);
            (
                Box::new(|| post(&alice, false, true)),
                Box::new(|| post(&alice, false, false)),
            )
        }
    };
    let (hit_old, _miss_old) = (hit().await, miss().await);

    // Stored REQ.
    let mut reader = Reader::connect(&f, &bob, None);
    let frames = reader.req(&f, "g", vec![filter.clone()]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![hit_old.clone()]),
        "{frames:?}"
    );

    // `POST /query`.
    let body = serde_json::to_vec(&[filter]).expect("body");
    let Json(page) =
        crate::api::bridge::query_as_member_for_test(&f.state, &f.tenant, &body, bob.public_key())
            .await
            .expect("query");
    let listed: Vec<String> = page
        .as_array()
        .expect("array")
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(id_set(listed), id_set(vec![hit_old]));

    // Live: the post that fails the constraint is never delivered, the one
    // that satisfies it is (and arrives first, so nothing leaked before it).
    miss().await;
    let live = hit().await;
    assert_eq!(reader.next_event().await, ("g".to_owned(), live));
}

/// Mutation: build the group side without the filter's other constraints
/// (`GroupSide::new` keeping only the kinds) → the stored REQ, `/query` and
/// live delivery all return the post that fails the `authors` restriction →
/// RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_group_side_keeps_an_authors_restriction() {
    constraint_case(Constraint::Authors).await;
}

/// Mutation: as above, for `#e` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_group_side_keeps_an_e_tag_restriction() {
    constraint_case(Constraint::ETag).await;
}

/// Mutation: as above, for a `#t` value beside the markers → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_group_side_keeps_an_extra_t_value() {
    constraint_case(Constraint::ExtraT).await;
}

/// Which newer, non-matching mention sits above the older, matching one.
#[derive(Clone, Copy)]
enum Newer {
    /// A newer group mention without the extra `#t`, over an older direct
    /// mention with it.
    Group,
    /// A newer direct mention without the extra `#t`, over an older group
    /// mention with it.
    Direct,
    /// The marker alone (no groups): a newer direct mention without the extra
    /// `#t`, over an older direct mention with it. Not the pair read, so its
    /// page is main's.
    DirectOnly,
}

/// Every predicate of the pair filter is evaluated before a branch's `LIMIT`: with
/// an extra `#t` and `limit: 1`, a newer mention that fails the `#t` must not
/// take the only slot and hide an older one that matches, on the REQ and on
/// `/query`.
async fn short_page_case(newer: Newer) {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let (h, g, p) = (
        channel.to_string(),
        team.to_string(),
        bob.public_key().to_hex(),
    );
    let (hr, gr, pr) = (["h", h.as_str()], ["g", g.as_str()], ["p", p.as_str()]);
    let topic = ["t", "topic"];
    let (older_tags, newer_tags): (Vec<&[&str]>, Vec<&[&str]>) = match newer {
        Newer::Group => (vec![&hr, &pr, &topic], vec![&hr, &gr]),
        Newer::Direct => (vec![&hr, &gr, &topic], vec![&hr, &pr]),
        Newer::DirectOnly => (vec![&hr, &pr, &topic], vec![&hr, &pr]),
    };
    let wanted = publish(&f, &alice, 9, "older, matches", &older_tags).await;
    // The non-matching one must sort newer.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    publish(&f, &alice, 9, "newer, does not match", &newer_tags).await;

    let mut filter = match newer {
        Newer::DirectOnly => mentions(&bob),
        _ => groups_mentions(&bob),
    };
    let mut tags = filter["#t"].as_array().expect("markers").clone();
    tags.push(json!("topic"));
    filter["#t"] = json!(tags);
    filter["limit"] = json!(1);

    let mut reader = Reader::connect(&f, &bob, None);
    let frames = reader.req(&f, "s", vec![filter.clone()]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    if matches!(newer, Newer::DirectOnly) {
        // The marker alone is not the pair read: its generic tags stay with
        // the post-filter after the page is cut, exactly as on a relay
        // without group mentions, so the newer mention that fails the `#t`
        // takes the only slot and the page is empty. That short page is a
        // separate fix; this pins that the pair read's pushdown does not
        // change the marker-alone read.
        assert!(ids(&frames).is_empty(), "{frames:?} wanted={wanted}");
        return;
    }
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![wanted.clone()]),
        "{frames:?}"
    );

    let body = serde_json::to_vec(&[filter]).expect("body");
    let Json(page) =
        crate::api::bridge::query_as_member_for_test(&f.state, &f.tenant, &body, bob.public_key())
            .await
            .expect("query");
    let listed: Vec<String> = page
        .as_array()
        .expect("array")
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(id_set(listed), id_set(vec![wanted]));
}

/// Mutation: drop `push_remaining_tag_values` from the group-side and p-side
/// queries (leave `#t` to the post-filter) → the newer group mention takes
/// the only slot and the page is empty → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_newer_group_mention_that_fails_a_tag_does_not_hide_an_older_direct_one() {
    short_page_case(Newer::Group).await;
}

/// Mutation: as above, for the other branch → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_newer_direct_mention_that_fails_a_tag_does_not_hide_an_older_group_one() {
    short_page_case(Newer::Direct).await;
}

/// The marker alone is left as on main: its generic tags are not pushed, so
/// the page is short (a separate fix).
/// Mutation: push the tags for every addressed read, not only the pair →
/// the page is no longer main's → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_marker_alone_keeps_its_generic_tags_for_the_post_filter() {
    short_page_case(Newer::DirectOnly).await;
}

/// The statements of the pair that the writer served under the strong-read
/// cap: the `bridge_query` route decisions recorded while `read` runs.
async fn strong_statements<F, T>(read: F) -> (T, u64)
where
    F: std::future::Future<Output = T>,
{
    let (out, counts) = route_decisions(read).await;
    let served = counts
        .get(&("writer".to_owned(), "strong".to_owned()))
        .copied();
    (out, served.unwrap_or(0))
}

/// The `bridge_query` route decisions recorded while `read` runs, counted by
/// `(decision, reason)`.
async fn route_decisions<F, T>(read: F) -> (T, std::collections::BTreeMap<(String, String), u64>)
where
    F: std::future::Future<Output = T>,
{
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let out = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        read.await
    };
    let mut counts = std::collections::BTreeMap::new();
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        let labels = key
            .key()
            .labels()
            .map(|label| (label.key().to_owned(), label.value().to_owned()))
            .collect::<std::collections::BTreeMap<_, _>>();
        if key.key().name() != "buzz_db_route_decision"
            || labels.get("path").map(String::as_str) != Some("bridge_query")
        {
            continue;
        }
        if let metrics_util::debugging::DebugValue::Counter(n) = value {
            let decision = labels.get("decision").cloned().unwrap_or_default();
            let reason = labels.get("reason").cloned().unwrap_or_default();
            *counts.entry((decision, reason)).or_default() += n;
        }
    }
    (out, counts)
}

/// `POST /query` for the pair, as `who`, with the `consistency` of the filter.
async fn pair_query(
    f: &Fixture,
    who: &Keys,
    consistency: Option<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mut filter = groups_mentions(who);
    if let Some(consistency) = consistency {
        filter["consistency"] = consistency;
    }
    let body = serde_json::to_vec(&[filter]).expect("body");
    crate::api::bridge::query_as_member_for_test(&f.state, &f.tenant, &body, who.public_key()).await
}

/// `consistency: "strong"` pins the whole pair to the writer, as it pins any
/// other `/query` filter: the `p` side and every chunk of the group side
/// (40 groups are two chunks) each read from the writer under the strong-read
/// cap, one permit per statement; absent, none does. The rows are the same.
/// Mutation: read the `p` side routed, or the group side routed, or ignore
/// the field in the pair dispatcher → the count of strong statements is
/// wrong → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn consistency_strong_pins_both_sides_of_the_pair_to_the_writer() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let mut expected = Vec::new();
    for _ in 0..40 {
        let team = new_group(&f, &alice, &[&bob]).await;
        expected.push(group_mention(&f, &alice, channel, &[team]).await);
    }
    expected.push(
        publish(
            &f,
            &alice,
            9,
            "direct",
            &[
                &["h", &channel.to_string()],
                &["p", &bob.public_key().to_hex()],
            ],
        )
        .await,
    );
    let listed = |page: Json<Value>| {
        id_set(
            page.0
                .as_array()
                .expect("array")
                .iter()
                .map(|e| e["id"].as_str().expect("id").to_owned())
                .collect(),
        )
    };

    // The `p` side and two group chunks.
    let (page, strong) = strong_statements(pair_query(&f, &bob, Some(json!("strong")))).await;
    assert_eq!(listed(page.expect("strong read")), id_set(expected.clone()));
    assert_eq!(strong, 3, "every statement of the pair reads the writer");

    let (page, strong) = strong_statements(pair_query(&f, &bob, None)).await;
    assert_eq!(listed(page.expect("routed read")), id_set(expected));
    assert_eq!(strong, 0, "absent, no statement takes a strong permit");

    // A reader in no group reads only the `p` side.
    let carol = Keys::generate();
    let (page, strong) = strong_statements(pair_query(&f, &carol, Some(json!("strong")))).await;
    assert!(page
        .expect("strong read")
        .0
        .as_array()
        .expect("array")
        .is_empty());
    assert_eq!(strong, 1, "the p side alone reads the writer");
}

/// A strong pair read the writer cannot serve is shed as a plain strong read
/// is: 503 `database unavailable`, retryable; a routed pair read under the
/// same full cap still serves.
/// Mutation: take no permit on either side (read routed) → the strong read
/// is served → RED; map the error to a 500 → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_strong_pair_read_is_shed_when_the_strong_read_cap_is_full() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let wanted = group_mention(&f, &alice, channel, &[team]).await;

    let gate = f.state.db.strong_read_gate().clone();
    let mut held = Vec::new();
    while let Some(permit) = gate.admit(Duration::ZERO).await {
        held.push(permit);
    }
    assert!(!held.is_empty(), "the gate had permits to take");

    let started = std::time::Instant::now();
    let (status, Json(body)) = pair_query(&f, &bob, Some(json!("strong")))
        .await
        .expect_err("a full cap sheds the strong read");
    assert!(started.elapsed() < Duration::from_secs(5), "shed fast");
    assert_eq!(
        (status, body["error"].as_str()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some(crate::api::DATABASE_UNAVAILABLE)
        ),
        "{body}"
    );

    let Json(page) = pair_query(&f, &bob, None)
        .await
        .expect("a routed read needs no permit");
    assert_eq!(page.as_array().expect("array").len(), 1, "{page}");
    assert_eq!(page[0]["id"], json!(wanted));

    drop(held);
    let _ = pair_query(&f, &bob, Some(json!("strong")))
        .await
        .expect("released permits admit the strong read");
}

/// A `consistency` other than `"strong"` is a client error for the pair, as
/// on every other `/query` filter, before any read.
/// Mutation: ignore the field in the pair dispatcher → served, not 400 → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_unknown_consistency_on_the_pair_is_a_bad_request() {
    let f = relay_with_groups(true).await;
    let bob = Keys::generate();
    for bad in [json!("eventual"), json!(true), json!(["strong"])] {
        let (status, Json(body)) = pair_query(&f, &bob, Some(bad.clone()))
            .await
            .expect_err("rejected");
        assert_eq!(
            (status, body["error"].as_str()),
            (
                StatusCode::BAD_REQUEST,
                Some("consistency must be \"strong\" when present")
            ),
            "{bad}: {body}"
        );
    }
}

/// A reader that asks for forum posts only has no `p` side, so its
/// subscription holds the addressed topic alone. With nothing else on the pod
/// holding the global topic, Redis reports that topic unconfirmed, so readiness
/// must be judged on the topics the subscription retained: the reader gets
/// through to EOSE and its first live mention, rather than a CLOSED on a
/// healthy relay.
/// Mutation: confirm the global topic whatever the subscription retained →
/// CLOSED `live mention delivery unavailable` instead of EOSE → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_lone_forum_reader_is_confirmed_on_the_topics_it_holds() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let forum = open_channel(&f, &alice, &[&["channel_type", "forum"]]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let (h, g) = (forum.to_string(), team.to_string());
    let post = |text: &'static str| {
        let (f, alice, h, g) = (&f, &alice, h.clone(), g.clone());
        async move { publish(f, alice, 45001, text, &[&["h", &h], &["g", &g]]).await }
    };

    let mut filter = groups_mentions(&bob);
    filter["kinds"] = json!([45001]);
    let mut reader = Reader::connect(&f, &bob, None);
    assert_eq!(
        f.state
            .pubsub
            .topic_refcount(&f.tenant, EventTopic::Global)
            .await,
        0,
        "nothing holds the global topic"
    );
    let frames = reader.req(&f, "forum", vec![filter]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert!(ids(&frames).is_empty(), "{frames:?}");
    assert_eq!(
        f.state
            .pubsub
            .topic_refcount(&f.tenant, EventTopic::Global)
            .await,
        0,
        "the subscription never took the global topic"
    );

    let live = post("live").await;
    assert_eq!(reader.next_event().await, ("forum".to_owned(), live));
}

/// The index that a `p` join reads lowercases the signed value, so a newer
/// event whose only `p` is the reader's key in capitals joins, fills a page of
/// one on the direct branch, and the final match (which compares the tag as
/// signed) then discards it. The branch must apply the same literal `p` match
/// before its `LIMIT`, so the older group mention is not hidden, on the REQ
/// and on `/query`. The marker alone is main's read and is left as it is.
/// Mutation: drop the literal `p` match from the pair's direct branch → the
/// capitalised mention takes the slot and the page is empty → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_capitalised_p_does_not_hide_an_older_group_mention() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let wanted = group_mention(&f, &alice, channel, &[team]).await;
    // The capitalised mention must sort newer.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    publish(
        &f,
        &alice,
        9,
        "newer, capitalised",
        &[
            &["h", &channel.to_string()],
            &["p", &bob.public_key().to_hex().to_ascii_uppercase()],
        ],
    )
    .await;

    let mut filter = groups_mentions(&bob);
    filter["limit"] = json!(1);
    let mut reader = Reader::connect(&f, &bob, None);
    let frames = reader.req(&f, "s", vec![filter.clone()]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert_eq!(
        id_set(ids(&frames)),
        id_set(vec![wanted.clone()]),
        "{frames:?}"
    );

    let body = serde_json::to_vec(&[filter]).expect("body");
    let Json(page) =
        crate::api::bridge::query_as_member_for_test(&f.state, &f.tenant, &body, bob.public_key())
            .await
            .expect("query");
    let listed: Vec<String> = page
        .as_array()
        .expect("array")
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(id_set(listed), id_set(vec![wanted]));

    // The marker alone keeps main's page: the capitalised mention takes the
    // only slot and is dropped afterwards.
    let mut plain = mentions(&bob);
    plain["limit"] = json!(1);
    let mut alone = Reader::connect(&f, &bob, None);
    let frames = alone.req(&f, "p", vec![plain]).await;
    assert!(matches!(frames.last(), Some(Frame::Eose)), "{frames:?}");
    assert!(ids(&frames).is_empty(), "{frames:?}");
}

/// `POST /query` through the real router, as dev mode (no required token)
/// serves it: `X-Pubkey` or a NIP-98 event without a payload tag would read
/// the groups of whoever the caller names, so the pair needs a payload-bound
/// NIP-98 proof, as the compact membership read does. Other reads keep dev
/// mode, and with group mentions off the pair is an ordinary filter.
/// Mutation: leave the pair out of the proof-bound check in `query_events` →
/// the `X-Pubkey` read is served as bob → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_pair_needs_a_payload_bound_proof_in_dev_mode() {
    use axum::body::{to_bytes, Body};
    use base64::Engine as _;
    use sha2::{Digest as _, Sha256};
    use tower::ServiceExt as _;

    async fn post(
        f: &Fixture,
        body: &Value,
        header: Option<(&'static str, String)>,
    ) -> (StatusCode, Value) {
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/query")
            .header("host", &f.host);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let response = crate::router::build_router(Arc::clone(&f.state))
            .oneshot(
                request
                    .body(Body::from(serde_json::to_vec(body).expect("body")))
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 3 * 1024 * 1024)
            .await
            .expect("bytes");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    let nip98 = |f: &Fixture, who: &Keys, body: &Value, payload: bool| {
        let mut tags = vec![
            nostr::Tag::parse(["u", &format!("https://{}/query", f.host)]).unwrap(),
            nostr::Tag::parse(["method", "POST"]).unwrap(),
            nostr::Tag::parse(["nonce", &Uuid::new_v4().to_string()]).unwrap(),
        ];
        if payload {
            tags.push(
                nostr::Tag::parse([
                    "payload",
                    &hex::encode(Sha256::digest(serde_json::to_vec(body).unwrap())),
                ])
                .unwrap(),
            );
        }
        let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(who)
            .expect("sign");
        format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&event).expect("event"))
        )
    };

    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let channel = open_channel(&f, &alice, &[]).await;
    let team = new_group(&f, &alice, &[&bob]).await;
    let wanted = group_mention(&f, &alice, channel, &[team]).await;
    let pair = json!([groups_mentions(&bob)]);

    let (status, body) = post(&f, &pair, Some(("x-pubkey", bob.public_key().to_hex()))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "X-Pubkey: {body}");
    let unbound = nip98(&f, &bob, &pair, false);
    let (status, body) = post(&f, &pair, Some(("authorization", unbound))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no payload tag: {body}");
    let bound = nip98(&f, &bob, &pair, true);
    let (status, body) = post(&f, &pair, Some(("authorization", bound))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed: Vec<String> = body
        .as_array()
        .expect("array")
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(listed, [wanted]);

    // Dev mode is unchanged for every other read.
    let plain = json!([{"kinds": [9], "limit": 1}]);
    let (status, body) = post(&f, &plain, Some(("x-pubkey", bob.public_key().to_hex()))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // With group mentions off the pair is refused for what it asks, not for
    // the caller's proof, so a client can tell the two apart.
    let off = relay_with_groups(false).await;
    let (status, body) = post(&off, &pair, Some(("x-pubkey", bob.public_key().to_hex()))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string()
            .contains(crate::addressed::GROUPS_NOT_ENABLED),
        "{body}"
    );
}

/// A strong pair read whose first group statement is shed stops there: the
/// `p` side needs no permit here (a forum-only read has no kind for it), so
/// the group chunks are the statements that meet the full cap, and the read
/// fails on the first instead of waiting out a permit for each of the rest.
/// Mutation: collect every chunk before returning the error (as
/// `read_branches_at` did) → three shed statements, not one → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_strong_pair_read_stops_at_the_first_shed_group_chunk() {
    let f = relay_with_groups(true).await;
    start_redis_delivery(&f).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    // 70 groups: three chunks of at most 32.
    for _ in 0..70 {
        new_group(&f, &alice, &[&bob]).await;
    }
    let mut filter = groups_mentions(&bob);
    filter["kinds"] = json!([45001]);
    filter["consistency"] = json!("strong");
    let body = serde_json::to_vec(&[filter]).expect("body");

    let gate = f.state.db.strong_read_gate().clone();
    let mut held = Vec::new();
    while let Some(permit) = gate.admit(Duration::ZERO).await {
        held.push(permit);
    }
    assert!(!held.is_empty(), "the gate had permits to take");

    let (result, counts) = route_decisions(crate::api::bridge::query_as_member_for_test(
        &f.state,
        &f.tenant,
        &body,
        bob.public_key(),
    ))
    .await;
    let count = |decision: &str, reason: &str| {
        counts
            .get(&(decision.to_owned(), reason.to_owned()))
            .copied()
            .unwrap_or(0)
    };
    let (status, Json(error)) = result.expect_err("a full cap sheds the strong read");
    assert_eq!(
        (status, error["error"].as_str()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some(crate::api::DATABASE_UNAVAILABLE)
        ),
        "{error}"
    );
    assert_eq!(count("writer", "strong"), 0, "no statement ran");
    assert_eq!(
        count("rejected", "strong_read_cap"),
        1,
        "the read stopped at the first shed chunk"
    );
    drop(held);
}
