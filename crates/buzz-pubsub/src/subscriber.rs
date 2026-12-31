//! Redis pub/sub subscriber — fans out messages to local WS connections via broadcast.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex, Notify};

use crate::keepalive::Keepalive;
use crate::topic::EventTopicKey;
use crate::{ChannelEvent, LinkState};

/// Initial reconnect backoff (1 second).
const BACKOFF_INITIAL_SECS: u64 = 1;
/// Maximum reconnect backoff (30 seconds).
const BACKOFF_MAX_SECS: u64 = 30;

/// Local desired topic refcounts, keyed by fully scoped Redis topic.
pub(crate) type DesiredTopics = Arc<Mutex<HashMap<EventTopicKey, usize>>>;

/// Commands sent from relay subscription registration/removal to the Redis
/// pub/sub task.
#[derive(Debug)]
pub(crate) enum SubscriptionCommand {
    /// Ensure the topic is subscribed on the current Redis pub/sub connection.
    Subscribe(EventTopicKey),
    /// Unsubscribe only if the desired refcount is still zero when processed.
    UnsubscribeIfIdle(EventTopicKey),
    /// Subscribe if needed, then answer `Some` link epoch on which the server
    /// has confirmed the subscription. A topic nobody retains any more is not
    /// subscribed, and is answered `None`: its last release may already have
    /// unsubscribed it, and a subscription nobody wants would never be
    /// released.
    Confirm(EventTopicKey, oneshot::Sender<Option<u64>>),
}

/// Record a possible loss of messages: the epoch advances, so every reader
/// that started on the old epoch can tell.
pub(crate) fn mark_loss(link: &watch::Sender<LinkState>, up: bool) {
    link.send_modify(|state| {
        state.epoch += 1;
        state.up = up;
    });
}

/// Runs a dynamically scoped subscriber and forwards events to broadcast.
///
/// The desired refcount map is the source of truth. On every reconnect, this
/// task snapshots topics with count > 0 and subscribes to those exact Redis
/// channels before processing messages.
pub(crate) async fn run_subscriber(
    redis_url: String,
    broadcast_tx: broadcast::Sender<ChannelEvent>,
    desired_topics: DesiredTopics,
    mut subscription_rx: mpsc::Receiver<SubscriptionCommand>,
    subscription_changed: Arc<Notify>,
    link: watch::Sender<LinkState>,
) {
    let mut backoff_secs = BACKOFF_INITIAL_SECS;

    loop {
        let result = connect_and_subscribe(
            &redis_url,
            &broadcast_tx,
            desired_topics.clone(),
            &mut subscription_rx,
            &subscription_changed,
            &link,
            Keepalive::DEFAULT,
        )
        .await;
        if link.borrow().up {
            // Messages published while the link is down are not replayed.
            mark_loss(&link, false);
        }
        match result {
            Ok(()) => {
                // Stream ended cleanly (Redis returned None). The connection was
                // established and ran successfully, so reset backoff to the initial
                // value — a brief Redis restart should reconnect quickly.
                backoff_secs = BACKOFF_INITIAL_SECS;
                tracing::warn!("Redis pub/sub stream ended (clean disconnect) — reconnecting in {backoff_secs}s");
            }
            Err(e) => {
                tracing::error!("Redis pub/sub error: {e} — reconnecting in {backoff_secs}s");
            }
        }

        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(BACKOFF_MAX_SECS);

        tracing::info!("Attempting to reconnect to Redis pub/sub...");
    }
}

/// Establish a Redis pub/sub connection, subscribe to the current desired-topic
/// snapshot, and run the fan-out / command loop until the connection ends.
async fn connect_and_subscribe(
    redis_url: &str,
    broadcast_tx: &broadcast::Sender<ChannelEvent>,
    desired_topics: DesiredTopics,
    subscription_rx: &mut mpsc::Receiver<SubscriptionCommand>,
    subscription_changed: &Notify,
    link: &watch::Sender<LinkState>,
    keepalive: Keepalive,
) -> Result<(), redis::RedisError> {
    let (mut sink, mut stream) = keepalive.connect(redis_url).await?;
    let mut active_topics = HashSet::new();

    let initial_topics: Vec<EventTopicKey> = {
        let desired = desired_topics.lock().await;
        desired
            .iter()
            .filter_map(|(topic, count)| (*count > 0).then_some(*topic))
            .collect()
    };

    for topic in initial_topics {
        let channel = topic.redis_channel();
        keepalive.bounded(sink.subscribe(&channel)).await?;
        active_topics.insert(channel);
    }

    tracing::info!(
        topic_count = active_topics.len(),
        "Redis pub/sub subscriber connected with dynamic scoped subscriptions"
    );
    mark_loss(link, true);

    let heartbeat = keepalive.heartbeat(sink.clone());
    tokio::pin!(heartbeat);
    loop {
        tokio::select! {
            err = &mut heartbeat => return Err(err),
            () = subscription_changed.notified() => {
                // Retains signal this besides their best-effort queue hint.
                // Re-read the source of truth so a hint lost to a full queue
                // cannot leave the live connection missing a topic.
                for topic in missing_desired_topics(&desired_topics, &active_topics).await {
                    let channel = topic.redis_channel();
                    keepalive.bounded(sink.subscribe(&channel)).await?;
                    active_topics.insert(channel);
                }
            }
            Some(command) = subscription_rx.recv() => {
                match command {
                    SubscriptionCommand::Subscribe(topic) => {
                        let channel = topic.redis_channel();
                        if active_topics.insert(channel.clone()) {
                            keepalive.bounded(sink.subscribe(&channel)).await?;
                        }
                    }
                    SubscriptionCommand::Confirm(topic, reply) => {
                        if desired_refcount(&desired_topics, topic).await == 0 {
                            let _ = reply.send(None);
                            continue;
                        }
                        let channel = topic.redis_channel();
                        if !active_topics.contains(&channel) {
                            keepalive.bounded(sink.subscribe(&channel)).await?;
                            active_topics.insert(channel);
                        }
                        let _ = reply.send(Some(link.borrow().epoch));
                    }
                    SubscriptionCommand::UnsubscribeIfIdle(topic) => {
                        if desired_refcount(&desired_topics, topic).await == 0 {
                            let channel = topic.redis_channel();
                            if active_topics.remove(&channel) {
                                keepalive.bounded(sink.unsubscribe(&channel)).await?;
                            }
                        }
                    }
                }
            }
            msg = stream.next() => {
                let Some(msg) = msg else {
                    // Stream returned None — Redis connection closed.
                    return Ok(());
                };

                let payload: String = match msg.get_payload() {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("Failed to get pub/sub message payload: {e}");
                        mark_loss(link, true);
                        continue;
                    }
                };

                let channel_name = msg.get_channel_name();
                let topic_key = match EventTopicKey::parse_redis_channel(channel_name) {
                    Ok(topic_key) => topic_key,
                    Err(_) => {
                        tracing::warn!("Received pub/sub message on unexpected channel: {channel_name}");
                        continue;
                    }
                };

                let (event, channel_id, received_at) =
                    match crate::addressed::decode_payload(topic_key.topic, &payload) {
                        Ok(decoded) => decoded,
                        Err(e) => {
                            tracing::warn!("Failed to deserialize event from pub/sub: {e}");
                            mark_loss(link, true);
                            continue;
                        }
                    };

                let channel_event = ChannelEvent {
                    community_id: topic_key.community_id,
                    topic: topic_key.topic,
                    channel_id,
                    event,
                    received_at,
                };

                if let Err(_e) = broadcast_tx.send(channel_event) {
                    tracing::trace!(topic = %channel_name, "No broadcast receivers for topic — message dropped");
                }
            }
            else => {
                // Command channel closed and stream ended; let the reconnect loop retry.
                return Ok(());
            }
        }
    }
}

/// Retained topics the live connection has not subscribed yet.
pub(crate) async fn missing_desired_topics(
    desired_topics: &DesiredTopics,
    active_topics: &HashSet<String>,
) -> Vec<EventTopicKey> {
    desired_topics
        .lock()
        .await
        .iter()
        .filter_map(|(topic, count)| {
            (*count > 0 && !active_topics.contains(&topic.redis_channel())).then_some(*topic)
        })
        .collect()
}

async fn desired_refcount(desired_topics: &DesiredTopics, topic: EventTopicKey) -> usize {
    desired_topics
        .lock()
        .await
        .get(&topic)
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::{CommunityId, TenantContext};
    use uuid::Uuid;

    fn topic(id: u128) -> EventTopicKey {
        let ctx = TenantContext::resolved(CommunityId::from_uuid(Uuid::from_u128(id)), "test");
        EventTopicKey::from_context(&ctx, crate::EventTopic::Global)
    }

    #[tokio::test]
    async fn desired_refcount_returns_zero_for_absent_topic() {
        let desired = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(desired_refcount(&desired, topic(1)).await, 0);
    }

    #[tokio::test]
    async fn desired_refcount_reads_present_topic() {
        let desired = Arc::new(Mutex::new(HashMap::from([(topic(1), 3)])));
        assert_eq!(desired_refcount(&desired, topic(1)).await, 3);
    }

    mod keepalive {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        use super::*;
        use crate::keepalive::fake_redis::{FakeRedis, FAST};

        const BOUND: Duration = Duration::from_secs(2);

        #[tokio::test]
        async fn stalled_dynamic_confirm_is_not_confirmed_and_drops_socket() {
            let fake = FakeRedis::start().await;
            let (tx, _rx) = broadcast::channel(8);
            let desired = DesiredTopics::default();
            let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
            let changed = Notify::new();
            let (link, _link_rx) = watch::channel(LinkState::default());
            let sub = connect_and_subscribe(
                &fake.url,
                &tx,
                desired.clone(),
                &mut cmd_rx,
                &changed,
                &link,
                FAST,
            );
            tokio::pin!(sub);

            // Let the connection come up, then retain the topic (so the
            // confirmation is for a wanted topic) and stall SUBSCRIBE.
            tokio::time::timeout(Duration::from_millis(300), &mut sub)
                .await
                .expect_err("the connection stays up");
            desired.lock().await.insert(topic(1), 1);
            fake.hold_subscribe.store(true, Ordering::SeqCst);
            let (reply_tx, reply_rx) = oneshot::channel();
            cmd_tx
                .send(SubscriptionCommand::Confirm(topic(1), reply_tx))
                .await
                .unwrap();

            let err = tokio::time::timeout(BOUND, &mut sub)
                .await
                .expect("stalled SUBSCRIBE must end the connection")
                .unwrap_err();
            assert_eq!(err.kind(), redis::ErrorKind::Io);
            assert!(
                reply_rx.await.is_err(),
                "a stalled subscribe must not confirm"
            );
            tokio::time::timeout(BOUND, fake.closed.notified())
                .await
                .expect("old socket must be closed");
        }

        /// A confirmation that the subscriber handles after the topic's last
        /// release is answered "not live" and does not subscribe: the release's
        /// debounced unsubscribe may already have run, and a subscription
        /// nobody retains would never be released. Redis holds its SUBSCRIBE
        /// replies here, so a subscribe would end the connection instead of
        /// answering.
        ///
        /// Mutation: drop the refcount check in the `Confirm` arm → the
        /// subscriber subscribes, stalls, and the reply is dropped (RED).
        #[tokio::test]
        async fn confirmation_after_the_last_release_is_not_live_and_not_subscribed() {
            let fake = FakeRedis::start().await;
            let (tx, _rx) = broadcast::channel(8);
            let desired = DesiredTopics::default();
            let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
            let changed = Notify::new();
            let (link, _link_rx) = watch::channel(LinkState::default());
            let sub = connect_and_subscribe(
                &fake.url,
                &tx,
                desired.clone(),
                &mut cmd_rx,
                &changed,
                &link,
                FAST,
            );
            tokio::pin!(sub);
            fake.hold_subscribe.store(true, Ordering::SeqCst);

            let (reply_tx, reply_rx) = oneshot::channel();
            cmd_tx
                .send(SubscriptionCommand::Confirm(topic(1), reply_tx))
                .await
                .unwrap();
            let answer = tokio::select! {
                answer = reply_rx => answer,
                ended = &mut sub => panic!("the connection ended: {ended:?}"),
            };
            assert_eq!(answer, Ok(None), "an unretained topic is not live");

            // Control: the same request for a retained topic is subscribed (and
            // so stalls here, ending the connection).
            desired.lock().await.insert(topic(1), 1);
            let (reply_tx, reply_rx) = oneshot::channel();
            cmd_tx
                .send(SubscriptionCommand::Confirm(topic(1), reply_tx))
                .await
                .unwrap();
            let ended = tokio::time::timeout(BOUND, &mut sub)
                .await
                .expect("a retained topic's stalled SUBSCRIBE ends the connection");
            assert!(ended.is_err());
            assert!(reply_rx.await.is_err());
        }

        #[tokio::test]
        async fn subscriber_drops_socket_when_pong_withheld() {
            let fake = FakeRedis::start().await;
            fake.hold_pong.store(true, Ordering::SeqCst);
            let (tx, _rx) = broadcast::channel(8);
            let (_cmd_tx, mut cmd_rx) = mpsc::channel(8);
            let changed = Notify::new();
            let (link, _link_rx) = watch::channel(LinkState::default());
            let err = tokio::time::timeout(
                BOUND,
                connect_and_subscribe(
                    &fake.url,
                    &tx,
                    DesiredTopics::default(),
                    &mut cmd_rx,
                    &changed,
                    &link,
                    FAST,
                ),
            )
            .await
            .expect("withheld PONG must end the connection")
            .unwrap_err();
            assert_eq!(err.kind(), redis::ErrorKind::Io);
            tokio::time::timeout(BOUND, fake.closed.notified())
                .await
                .expect("old socket must be closed");
        }
    }
}
