//! Live delivery of group mentions, off the ordinary fan-out path.
//!
//! An event that `g`-tags a group is a mention of the group's members. Every
//! subscription in the community that reads mentions through its reader's
//! groups (see [`crate::reader_groups`]) is a candidate, so finding the
//! members takes a membership read, and each member then needs a channel
//! access check. Ordinary channel and `#p` recipients must not wait for either.
//! So the ordinary fan-out never looks at groups: it delivers as if groups did
//! not exist, and [`enqueue`] puts the event on a bounded queue here.
//!
//! The queue holds one item per event, without its recipients. [`WORKERS`]
//! workers drain it, and all events of one channel go to one worker, so the
//! group mentions of a channel are delivered in order. For each event a worker
//! asks the database one question, which of the connected readers were in a
//! group the event names when the relay received it, and then runs the ordinary
//! access gate and send for those members only, on gates of its own
//! ([`AppState::for_group_fanout`]). A connected reader who is in none of the
//! groups costs no read of their own.
//!
//! A mention can be lost here in two ways (besides a failed channel access
//! check, which drops it for that reader with a log line, as for `#p`): the
//! queue is full, or it is not delivered within [`MAX_DELIVERY_ATTEMPT`] of
//! being queued (a membership read that fails is retried until then). Counting
//! from the queueing, not from when a worker takes it up, bounds how far back a
//! client must read after a close. Neither is silent. Each is logged and
//! counted, and the subscriptions that may have been owed the mention are
//! closed with [`crate::addressed::LINK_LOST`], so their clients replay it from
//! history. The closes are spread over [`CLOSE_SPREAD`], so that the clients of
//! a node that fell behind do not all come back at once, and a subscription is
//! closed once however many mentions were lost meanwhile. A subscription that
//! reads no groups is never touched.
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_core::event::StoredEvent;
use buzz_core::CommunityId;
use buzz_db::Scope;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::warn;

use super::multinode_fanout::MAX_DELIVERY_ATTEMPT;
use crate::state::AppState;
use crate::subscription::{FanoutMatch, FanoutRoute};

/// Delivery workers per node. Each runs one membership read or one event's
/// access checks at a time, so this bounds what group mentions take from the
/// database pool.
pub const WORKERS: usize = 4;
/// Events each worker may hold before the next one counts as lost.
pub const WORKER_QUEUE: usize = 1024;
/// How long the closes after a loss are spread over.
pub const CLOSE_SPREAD: Duration = Duration::from_secs(10);
/// Pause before a failed membership read is tried again.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

/// An event whose group mentions are still to be delivered, and when their
/// time is up.
type Queued = (CommunityId, StoredEvent, Instant);

/// The workers' queues. The receiving ends wait here for [`spawn`].
pub struct GroupFanout {
    queues: Vec<mpsc::Sender<Queued>>,
    receivers: Mutex<Vec<mpsc::Receiver<Queued>>>,
}

impl Default for GroupFanout {
    fn default() -> Self {
        Self::new(WORKERS, WORKER_QUEUE)
    }
}

impl GroupFanout {
    /// `workers` queues of `capacity` events each.
    pub(crate) fn new(workers: usize, capacity: usize) -> Self {
        let (queues, receivers) = (0..workers.max(1))
            .map(|_| mpsc::channel(capacity.max(1)))
            .unzip();
        Self {
            queues,
            receivers: Mutex::new(receivers),
        }
    }

    /// The queue of an event: one per channel, so a channel's events stay in
    /// order.
    fn queue_for(&self, community_id: CommunityId, stored: &StoredEvent) -> &mpsc::Sender<Queued> {
        let mut hasher = DefaultHasher::new();
        (community_id, stored.channel_id).hash(&mut hasher);
        &self.queues[(hasher.finish() % self.queues.len() as u64) as usize]
    }
}

/// Start the workers of `state`'s queue. A second call starts none.
pub fn spawn(state: &Arc<AppState>) {
    let receivers = std::mem::take(
        &mut *state
            .group_fanout
            .receivers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let state = Arc::new(state.for_group_fanout());
    for mut queue in receivers {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            while let Some((community_id, stored, deadline)) = queue.recv().await {
                deliver(&state, community_id, &stored, deadline).await;
            }
        });
    }
}

/// Queue the group mentions of `stored`, which reached this node by `route`,
/// if a subscription here may be owed one. Never waits, so the caller's
/// ordinary delivery is not delayed, and does not depend on that delivery
/// finishing. A full queue is a loss (see the module docs).
pub(super) fn enqueue(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
    route: FanoutRoute,
) {
    if !route.reaches_addressed_scopes()
        || !state.sub_registry.has_group_interest(community_id, stored)
    {
        return;
    }
    let queue = state.group_fanout.queue_for(community_id, stored);
    let deadline = Instant::now() + MAX_DELIVERY_ATTEMPT;
    if queue
        .try_send((community_id, stored.clone(), deadline))
        .is_err()
    {
        let owed = candidates(state, community_id, stored);
        let owed = owed.into_iter().map(|(found, _)| found).collect();
        lose(state, stored, owed, "queue_full");
    }
}

/// The subscriptions that may be owed `stored` as a group mention, each with
/// its reader. A message does not mention its own author, on any of the
/// author's connections.
fn candidates(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
) -> Vec<(FanoutMatch, Vec<u8>)> {
    let author = stored.event.pubkey.to_bytes();
    state
        .sub_registry
        .fan_out_groups(community_id, stored)
        .into_iter()
        .filter_map(|found| {
            let reader = state.conn_manager.pubkey_for_conn(found.conn_id())?;
            (reader != author).then_some((found, reader))
        })
        .collect()
}

/// Deliver `stored` to the readers it mentions through their groups.
async fn deliver(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
    deadline: Instant,
) {
    let candidates = candidates(state, community_id, stored);
    let readers: HashSet<&Vec<u8>> = candidates.iter().map(|(_, reader)| reader).collect();
    if readers.is_empty() {
        return;
    }
    let readers: Vec<Vec<u8>> = readers.into_iter().cloned().collect();
    // Out of time already: no read is begun, since dropping one as it starts
    // discards its pool connection, once for every event of an old backlog.
    let members = if Instant::now() >= deadline {
        None
    } else {
        let read = members_at_receipt(state, community_id, stored, &readers);
        tokio::time::timeout_at(deadline, read).await.ok()
    };
    let Some(members) = members else {
        let owed = candidates.into_iter().map(|(found, _)| found).collect();
        return lose(state, stored, owed, "stale");
    };
    let mentioned: Vec<FanoutMatch> = candidates
        .into_iter()
        .filter(|(_, reader)| members.contains(reader))
        .map(|(found, _)| found)
        .collect();
    if mentioned.is_empty() {
        return;
    }
    let sent =
        super::event::deliver_fanout_matches(state, community_id, stored, mentioned.clone(), None);
    match tokio::time::timeout_at(deadline, sent).await {
        Ok(Ok((_, drop_count))) => {
            if drop_count > 0 {
                warn!(
                    event_id = %stored.event.id.to_hex(),
                    drop_count,
                    "group mention fan-out: connection(s) could not take a frame"
                );
            }
        }
        Ok(Err(e)) => tracing::error!("Failed to serialize event for group fan-out: {e}"),
        // Some may have been sent it already: they replay it, and deduplicate.
        Err(_) => lose(state, stored, mentioned, "stale"),
    }
}

/// Which of `readers` were in a group `stored` names when the relay received
/// it, and still are. A failed read is tried again until the caller's
/// deadline.
async fn members_at_receipt(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
    readers: &[Vec<u8>],
) -> HashSet<Vec<u8>> {
    let groups = super::groups::mentioned_groups_lenient(stored);
    loop {
        #[cfg(test)]
        test_seam::stall(community_id).await;
        let read = state
            .db
            .group_readers_at(
                Scope::Channels(community_id, groups.clone()),
                readers,
                stored.received_at,
            )
            .await;
        match read {
            Ok(members) => return members,
            Err(e) => {
                warn!(error_kind = %e.kind(), "group mention fan-out: membership read failed; retrying");
                tokio::time::sleep(RETRY_PAUSE).await;
            }
        }
    }
}

/// Record that `stored` may not reach the subscriptions `owed` it, and close
/// them, spread over [`CLOSE_SPREAD`]. One already waiting for such a close is
/// not closed twice; until its close it keeps receiving.
fn lose(state: &AppState, stored: &StoredEvent, owed: Vec<FanoutMatch>, reason: &'static str) {
    let closing: Vec<FanoutMatch> = owed
        .into_iter()
        .filter(|found| state.sub_registry.claim_group_loss(found))
        .collect();
    metrics::counter!("buzz_group_fanout_lost_total", "reason" => reason).increment(1);
    metrics::counter!("buzz_group_fanout_loss_closes_total").increment(closing.len() as u64);
    warn!(
        event_id = %stored.event.id.to_hex(),
        reason,
        closing = closing.len(),
        "group mention not delivered; closing the subscriptions that may have missed it"
    );
    if closing.is_empty() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let start = Instant::now();
        let count = closing.len() as u32;
        for (nth, found) in closing.iter().enumerate() {
            tokio::time::sleep_until(start + CLOSE_SPREAD * nth as u32 / count).await;
            if let Some(retired) = state.sub_registry.silence(found) {
                super::close::close_silenced_mention_subscription(&state, found, retired);
            }
        }
    });
}

/// Holds the membership read of one test's community.
#[cfg(test)]
pub(crate) mod test_seam {
    use super::CommunityId;
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};
    use tokio::sync::Semaphore;

    static STALLS: LazyLock<Mutex<HashMap<CommunityId, Arc<Semaphore>>>> =
        LazyLock::new(Mutex::default);

    /// Hold every membership read of `community` until the returned semaphore
    /// is closed.
    pub(crate) fn stall_reads(community: CommunityId) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        STALLS
            .lock()
            .expect("stalls")
            .insert(community, Arc::clone(&gate));
        gate
    }

    pub(super) async fn stall(community: CommunityId) {
        let gate = STALLS.lock().expect("stalls").get(&community).cloned();
        if let Some(gate) = gate {
            // Never granted: this returns when the test closes the gate.
            let _ = gate.acquire().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU8;

    use axum::extract::ws::Message;
    use nostr::{EventBuilder, Filter, Keys, Kind, Tag};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::*;
    use crate::subscription::{AddressedAccess, SubscriptionScope};

    fn community() -> CommunityId {
        CommunityId::from_uuid(Uuid::nil())
    }

    /// A connection that reads kind 9 mentions through its reader's groups.
    fn reader(state: &AppState) -> mpsc::Receiver<Message> {
        let conn_id = Uuid::new_v4();
        let (tx, rx) = mpsc::channel(16);
        state.conn_manager.register(
            conn_id,
            tx,
            mpsc::channel(10).0,
            mpsc::channel(1).0,
            None,
            CancellationToken::new(),
            community(),
            Arc::new(AtomicU8::new(0)),
            Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(CancellationToken::new()),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, Keys::generate().public_key().to_bytes().to_vec());
        state.sub_registry.register_filters_scoped(
            community(),
            conn_id,
            "g".to_string(),
            vec![(
                Filter::new().kind(Kind::Custom(9)),
                SubscriptionScope::default().with_reader_groups(AddressedAccess::default()),
            )],
        );
        rx
    }

    fn group_mention() -> StoredEvent {
        let event = EventBuilder::new(Kind::Custom(9), "hi")
            .tag(Tag::parse(["g", &Uuid::new_v4().to_string()]).expect("g"))
            .sign_with_keys(&Keys::generate())
            .expect("sign");
        StoredEvent::new(event, Some(Uuid::new_v4()))
    }

    fn counted(snapshotter: &metrics_util::debugging::Snapshotter) -> HashMap<String, u64> {
        let mut counts = HashMap::new();
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            if let metrics_util::debugging::DebugValue::Counter(n) = value {
                *counts.entry(key.key().name().to_owned()).or_default() += n;
            }
        }
        counts
    }

    fn closed(message: Message) -> bool {
        matches!(message, Message::Text(text)
            if text.contains("CLOSED") && text.contains(crate::addressed::LINK_LOST))
    }

    /// Read the CLOSED for a loss. Bounded, so a close that never comes fails
    /// the test instead of hanging it.
    async fn expect_closed(frames: &mut mpsc::Receiver<Message>) {
        let frame = tokio::time::timeout(MAX_DELIVERY_ATTEMPT * 3, frames.recv())
            .await
            .expect("a CLOSED in time");
        assert!(closed(frame.expect("a CLOSED")));
    }

    /// Every event the queue has no room for is counted, each subscription
    /// that may have been owed one is closed exactly once, and the closes are
    /// spread over [`CLOSE_SPREAD`] instead of arriving together.
    /// Mutation: skip `claim_group_loss`, or close without the pause → RED.
    #[tokio::test(start_paused = true)]
    async fn an_overflow_closes_each_reader_once_and_spreads_the_closes() {
        let mut state = (*crate::state::tests::test_state().await).clone();
        state.group_fanout = Arc::new(GroupFanout::new(1, 1));
        let mut readers: Vec<_> = (0..10).map(|_| reader(&state)).collect();
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let start = Instant::now();
        metrics::with_local_recorder(&recorder, || {
            for _ in 0..4 {
                enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
            }
        });
        // One snapshot: taking it resets the counters.
        let counts = counted(&snapshotter);
        assert_eq!(counts["buzz_group_fanout_lost_total"], 3);
        assert_eq!(
            counts["buzz_group_fanout_loss_closes_total"], 10,
            "one close for each subscription, not one for each loss"
        );

        for frames in &mut readers {
            expect_closed(frames).await;
        }
        let last = start.elapsed();
        assert!(
            last >= CLOSE_SPREAD * 8 / 10 && last <= CLOSE_SPREAD,
            "the last close came after {last:?}"
        );
        tokio::time::sleep(CLOSE_SPREAD).await;
        for frames in &mut readers {
            assert!(frames.try_recv().is_err(), "closed once");
        }
        assert!(state.sub_registry.addressed_subscriptions().is_empty());
    }

    /// The channel copy of an event, which the addressed copy accompanies on
    /// another node, queues no group work, and neither does an event nobody
    /// here can be owed.
    /// Mutation: drop either condition from `enqueue` → RED.
    #[tokio::test]
    async fn only_an_addressed_copy_someone_reads_is_queued() {
        let state = crate::state::tests::test_state().await;
        let queued = || {
            let queue = &state.group_fanout.queues;
            queue
                .iter()
                .map(|q| q.max_capacity() - q.capacity())
                .sum::<usize>()
        };
        enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
        assert_eq!(queued(), 0, "no reader");
        let _frames = reader(&state);
        enqueue(&state, community(), &group_mention(), FanoutRoute::Channel);
        assert_eq!(queued(), 0, "the channel copy");
        enqueue(
            &state,
            community(),
            &group_mention(),
            FanoutRoute::Addressed,
        );
        enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
        assert_eq!(queued(), 2);
    }

    /// A membership read that keeps failing is retried until the delivery's
    /// time is up, and then the mention counts as lost and its subscription is
    /// closed, rather than dropped without a word.
    /// Mutation: return no members on a failed read → no CLOSED → RED.
    #[tokio::test(start_paused = true)]
    async fn a_membership_read_that_keeps_failing_ends_in_a_close() {
        let state = crate::state::tests::test_state().await;
        state.db.pool().close().await;
        let mut frames = reader(&state);
        spawn(&state);
        let start = Instant::now();
        enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
        expect_closed(&mut frames).await;
        assert!(start.elapsed() >= MAX_DELIVERY_ATTEMPT);
    }

    /// The delivery of an event the relay itself sends queues its group work
    /// like the other two entry points: it does not wait for a membership read,
    /// which here fails and is retried for the whole delivery time.
    /// Mutation: await `deliver` in `fan_out_event_to_local_subscribers`
    /// instead of queueing → it returns only after the deadline → RED.
    #[tokio::test(start_paused = true)]
    async fn a_relay_sent_event_does_not_wait_for_its_group_read() {
        let state = crate::state::tests::test_state().await;
        state.db.pool().close().await;
        let mut frames = reader(&state);
        let start = Instant::now();
        super::super::event::fan_out_event_to_local_subscribers(
            &state,
            community(),
            &group_mention(),
        )
        .await;
        assert!(start.elapsed() < Duration::from_secs(1));
        spawn(&state);
        expect_closed(&mut frames).await;
    }

    /// A mention's time runs while it waits in the queue, so a node with a
    /// backlog closes its readers instead of delivering ever later.
    /// Mutation: start the clock when a worker takes the event → RED.
    #[tokio::test(start_paused = true)]
    async fn time_spent_in_the_queue_counts() {
        let state = crate::state::tests::test_state().await;
        state.db.pool().close().await;
        let mut frames = reader(&state);
        enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
        tokio::time::sleep(MAX_DELIVERY_ATTEMPT).await;
        let taken = Instant::now();
        spawn(&state);
        expect_closed(&mut frames).await;
        assert!(taken.elapsed() < Duration::from_secs(5));
    }
}
