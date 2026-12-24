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
//! queue is full, or one delivery runs past [`MAX_DELIVERY_ATTEMPT`] (a
//! membership read that fails is retried until then). Each loss is logged and
//! counted, and no subscription is told, as for a `#p` mention that
//! [`super::multinode_fanout`] drops: closing the readers of a node that fell
//! behind would send them all to the database it is waiting on. The periodic
//! history read NIP-LM requires of clients finds the mention.
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_core::event::StoredEvent;
use buzz_core::CommunityId;
use buzz_db::Scope;
use tokio::sync::mpsc;
use tracing::warn;

use super::multinode_fanout::MAX_DELIVERY_ATTEMPT;
use crate::state::AppState;
use crate::subscription::{FanoutMatch, FanoutRoute};

/// Delivery workers per node, so the events in delivery at once. Each takes one
/// connection for its membership read, and then checks the channel access of up
/// to 16 of the members it found at once, like any mention delivery.
pub const WORKERS: usize = 4;
/// Events each worker may hold before the next one counts as lost.
pub const WORKER_QUEUE: usize = 1024;
/// Pause before a failed membership read is tried again.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

/// An event whose group mentions are still to be delivered.
struct Queued {
    community_id: CommunityId,
    stored: StoredEvent,
    /// The first subscription generation that is too late for this event (see
    /// [`enqueue`]).
    before: u64,
}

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
            while let Some(queued) = queue.recv().await {
                let delivery = deliver(&state, &queued);
                if tokio::time::timeout(MAX_DELIVERY_ATTEMPT, delivery)
                    .await
                    .is_err()
                {
                    lose(&queued.stored, "stale");
                }
            }
        });
    }
}

/// Queue the group mentions of `stored`, which reached this node by `route`,
/// if a subscription here may be owed one. Never waits and looks at no
/// subscription, so the caller's ordinary delivery is not delayed, and does not
/// depend on that delivery finishing. A full queue is a loss (see the module
/// docs).
///
/// Only the subscriptions registered by now are owed the event live. One that
/// registers while it waits in the queue, such as a same-ID replacement, reads
/// history after that, and the event was stored before it came here.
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
    let queued = Queued {
        community_id,
        stored: stored.clone(),
        before: state.sub_registry.next_generation(),
    };
    let queue = state.group_fanout.queue_for(community_id, stored);
    if queue.try_send(queued).is_err() {
        lose(stored, "queue_full");
    }
}

/// The subscriptions that may be owed `queued` as a group mention, each with
/// its reader. A message does not mention its own author, on any of the
/// author's connections.
fn candidates(state: &AppState, queued: &Queued) -> Vec<(FanoutMatch, Vec<u8>)> {
    let author = queued.stored.event.pubkey.to_bytes();
    state
        .sub_registry
        .fan_out_groups(queued.community_id, &queued.stored)
        .into_iter()
        .filter(|found| found.generation < queued.before)
        .filter_map(|found| {
            let reader = state.conn_manager.pubkey_for_conn(found.conn_id())?;
            (reader != author).then_some((found, reader))
        })
        .collect()
}

/// Deliver `queued` to the readers it mentions through their groups.
async fn deliver(state: &AppState, queued: &Queued) {
    let candidates = candidates(state, queued);
    let readers: HashSet<&Vec<u8>> = candidates.iter().map(|(_, reader)| reader).collect();
    if readers.is_empty() {
        return;
    }
    let readers: Vec<Vec<u8>> = readers.into_iter().cloned().collect();
    let members = members_at_receipt(state, queued, &readers).await;
    let mentioned: Vec<FanoutMatch> = candidates
        .into_iter()
        .filter(|(_, reader)| members.contains(reader))
        .map(|(found, _)| found)
        .collect();
    if mentioned.is_empty() {
        return;
    }
    let Queued {
        community_id,
        stored,
        ..
    } = queued;
    match super::event::deliver_fanout_matches(state, *community_id, stored, mentioned, None).await
    {
        Ok((_, 0)) => {}
        Ok((_, drop_count)) => warn!(
            event_id = %stored.event.id.to_hex(),
            drop_count,
            "group mention fan-out: connection(s) could not take a frame"
        ),
        Err(e) => tracing::error!("Failed to serialize event for group fan-out: {e}"),
    }
}

/// Which of `readers` were in a group `stored` names when the relay received
/// it, and still are. A failed read is tried again until the caller's
/// time is up.
async fn members_at_receipt(
    state: &AppState,
    queued: &Queued,
    readers: &[Vec<u8>],
) -> HashSet<Vec<u8>> {
    let Queued {
        community_id,
        stored,
        ..
    } = queued;
    let groups = super::groups::mentioned_groups_lenient(stored);
    loop {
        #[cfg(test)]
        test_seam::stall(*community_id, test_seam::Read::Members).await;
        let read = state
            .db
            .group_readers_at(
                Scope::Channels(*community_id, groups.clone()),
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

/// Record that `stored` may not reach the readers it mentions through their
/// groups.
fn lose(stored: &StoredEvent, reason: &'static str) {
    metrics::counter!("buzz_group_fanout_lost_total", "reason" => reason).increment(1);
    warn!(
        event_id = %stored.event.id.to_hex(),
        reason,
        "group mention not delivered live"
    );
}

#[cfg(test)]
impl GroupFanout {
    /// How many events wait in the queues.
    pub(super) fn queued(&self) -> usize {
        self.queues
            .iter()
            .map(|queue| queue.max_capacity() - queue.capacity())
            .sum()
    }
}

/// Holds one kind of read for the events of one test's community.
#[cfg(test)]
pub(crate) mod test_seam {
    use super::CommunityId;
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};
    use tokio::sync::Semaphore;

    /// A read a test can hold.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) enum Read {
        /// The group workers' membership read.
        Members,
        /// The access gate's channel visibility read for an event that names a
        /// group, on whichever path runs it.
        GroupEventVisibility,
    }

    type Stalls = HashMap<(CommunityId, Read), Arc<Semaphore>>;

    static STALLS: LazyLock<Mutex<Stalls>> = LazyLock::new(Mutex::default);

    /// Hold every such read of `community` until the returned semaphore is
    /// closed.
    pub(crate) fn stall_reads(community: CommunityId, read: Read) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        STALLS
            .lock()
            .expect("stalls")
            .insert((community, read), Arc::clone(&gate));
        gate
    }

    pub(crate) async fn stall(community: CommunityId, read: Read) {
        let gate = STALLS
            .lock()
            .expect("stalls")
            .get(&(community, read))
            .cloned();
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
    fn reader(state: &AppState) -> (Uuid, mpsc::Receiver<Message>) {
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
        subscribe(state, conn_id);
        (conn_id, rx)
    }

    /// Open, or replace, the connection's subscription `g`.
    fn subscribe(state: &AppState, conn_id: Uuid) {
        state.sub_registry.register_filters_scoped(
            community(),
            conn_id,
            "g".to_string(),
            vec![(
                Filter::new().kind(Kind::Custom(9)),
                SubscriptionScope::default().with_reader_groups(AddressedAccess::default()),
            )],
        );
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

    /// A state whose group queue is one worker with room for one event.
    async fn state_with_room_for_one() -> AppState {
        let mut state = (*crate::state::tests::test_state().await).clone();
        state.group_fanout = Arc::new(GroupFanout::new(1, 1));
        state
    }

    /// Every event the queue has no room for is counted, and no subscription is
    /// told or closed.
    /// Mutation: drop the event without `lose` → RED.
    #[tokio::test]
    async fn an_overflow_is_counted_and_closes_nothing() {
        let state = state_with_room_for_one().await;
        let (_conn, mut frames) = reader(&state);
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            for _ in 0..4 {
                enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
            }
        });
        assert_eq!(counted(&snapshotter)["buzz_group_fanout_lost_total"], 3);
        assert!(frames.try_recv().is_err());
        assert_eq!(state.sub_registry.addressed_subscriptions().len(), 1);
    }

    /// The channel copy of an event, which the addressed copy accompanies on
    /// another node, queues no group work, and neither does an event nobody
    /// here can be owed.
    /// Mutation: drop either condition from `enqueue` → RED.
    #[tokio::test]
    async fn only_an_addressed_copy_someone_reads_is_queued() {
        let state = crate::state::tests::test_state().await;
        let send = |route| enqueue(&state, community(), &group_mention(), route);
        send(FanoutRoute::Local);
        assert_eq!(state.group_fanout.queued(), 0, "no reader");
        let _reader = reader(&state);
        send(FanoutRoute::Channel);
        assert_eq!(state.group_fanout.queued(), 0, "the channel copy");
        send(FanoutRoute::Addressed);
        send(FanoutRoute::Local);
        assert_eq!(state.group_fanout.queued(), 2);
    }

    /// A subscription registered while an event waits in the queue is not a
    /// candidate for it, whether it replaced one that was or is new: it reads
    /// the event from history. Later events reach it.
    /// Mutation: drop the generation check from `candidates` → RED.
    #[tokio::test]
    async fn a_queued_event_is_not_owed_to_a_later_registration() {
        let state = state_with_room_for_one().await;
        let (replaced, _frames) = reader(&state);
        let (kept, _kept_frames) = reader(&state);
        let queued = || {
            enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
            let mut receivers = state.group_fanout.receivers.lock().expect("receivers");
            receivers[0].try_recv().expect("queued")
        };
        let owed = |event: &Queued| -> HashSet<Uuid> {
            candidates(&state, event)
                .iter()
                .map(|(found, _)| found.conn_id())
                .collect()
        };
        let event = queued();
        assert_eq!(owed(&event), HashSet::from([replaced, kept]));
        subscribe(&state, replaced);
        let (new, _new_frames) = reader(&state);
        assert_eq!(owed(&event), HashSet::from([kept]));
        assert_eq!(owed(&queued()), HashSet::from([replaced, kept, new]));
    }

    /// A membership read that keeps failing is retried until the delivery's
    /// time is up. Then the mention is counted as lost, no subscription is
    /// closed, and the worker takes the next event.
    /// Mutation: return no members on a failed read → nothing is counted → RED.
    #[tokio::test(start_paused = true)]
    async fn a_membership_read_that_keeps_failing_is_counted_as_a_loss() {
        let state = state_with_room_for_one().await;
        state.db.pool().close().await;
        let (_conn, mut frames) = reader(&state);
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recording = metrics::set_default_local_recorder(&recorder);
        let state = Arc::new(state);
        spawn(&state);
        let send = || enqueue(&state, community(), &group_mention(), FanoutRoute::Local);
        let lost = || counted(&snapshotter).remove("buzz_group_fanout_lost_total");
        send();
        tokio::time::sleep(MAX_DELIVERY_ATTEMPT - Duration::from_millis(10)).await;
        send();
        assert!(lost().is_none_or(|n| n == 0), "still being retried");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(lost(), Some(1), "the first event");
        assert_eq!(state.group_fanout.queued(), 0, "the next one is taken");
        tokio::time::sleep(MAX_DELIVERY_ATTEMPT).await;
        assert_eq!(lost(), Some(1), "the second event");
        assert!(frames.try_recv().is_err());
        assert_eq!(state.sub_registry.addressed_subscriptions().len(), 1);
    }

    /// The delivery of an event the relay itself sends queues its group work
    /// like the other entry points: it does not wait for a membership read,
    /// which here fails and is retried for the whole delivery time.
    /// Mutation: await `deliver` in `fan_out_event_to_local_subscribers`
    /// instead of queueing → it returns late and queues nothing → RED.
    #[tokio::test(start_paused = true)]
    async fn a_relay_sent_event_does_not_wait_for_its_group_read() {
        let state = crate::state::tests::test_state().await;
        state.db.pool().close().await;
        let _reader = reader(&state);
        let event = group_mention();
        let sent =
            super::super::event::fan_out_event_to_local_subscribers(&state, community(), &event);
        tokio::time::timeout(Duration::from_secs(1), sent)
            .await
            .expect("no wait");
        assert_eq!(state.group_fanout.queued(), 1);
    }
}
