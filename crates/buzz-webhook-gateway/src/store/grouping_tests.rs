//! Shared contract for the memory and Postgres stores, exercised through fan-out
//! and the same event builder the forwarder uses.
use super::*;
use crate::fanout::Fanout;
use crate::forwarder::build_message_event;
use chrono::{TimeDelta, Timelike};
use nostr::{Keys, NostrSigner};
use std::sync::Arc;

#[tokio::test]
async fn grouped_delivery_memory() {
    exercise_grouped_delivery(Arc::new(MemoryStore::default())).await;
}

pub(crate) async fn exercise_grouped_delivery(store: Arc<dyn Store>) {
    let actions = [
        (Uuid::new_v4(), GroupKeyAction::ReplyInThread),
        (Uuid::new_v4(), GroupKeyAction::UpdateMessage),
    ];
    let channels = [Uuid::new_v4(), Uuid::new_v4()];
    let payload =
        serde_json::to_vec(&serde_json::json!({"incident": "x".repeat(32 * 1024)})).unwrap();
    let now = Utc::now().with_nanosecond(0).unwrap();
    let mut subscriptions = crate::channel_subscriptions::fixtures::TestSubscriptions::default();
    let agent = Keys::generate().public_key();
    for (id, action) in actions {
        let config = IntegrationConfig {
            expressions: IntegrationExpressions {
                group_key_expr: Some("payload.incident".into()),
                ..Default::default()
            },
            group_key_action: action,
            ..Default::default()
        };
        let op = Operation {
            operation_id: Uuid::new_v4(),
            integration_id: id,
            revision: 1,
            mutation: Mutation::CreateIntegration {
                registration: None,
                community_host: "relay.example.org".into(),
                provider: Provider::Pagerduty,
                config,
            },
        };
        store.apply(op, now).await.unwrap();
        let secret_id = seed_test_secret(store.as_ref(), id, now).await;
        for channel_id in channels {
            subscriptions.add(id, agent, channel_id, "true").await;
        }
        for (index, stage) in ["triggered", "resolved"].into_iter().enumerate() {
            store
                .insert_delivery(NewDelivery {
                    integration_id: id,
                    secret_id,
                    delivery_id: stage.into(),
                    event_type: stage.into(),
                    body: payload.clone(),
                    received_at: now - TimeDelta::seconds(2 - index as i64),
                })
                .await
                .unwrap();
        }
    }

    let subscriptions = Arc::new(subscriptions);
    let fanout = Fanout {
        channel_names: None,
        store: store.clone(),
        subscriptions: subscriptions.clone(),
        concurrency: 32,
        retry_max_age: TimeDelta::hours(1),
        now: Utc::now,
    };
    while fanout.run_once().await.unwrap() > 0 {}
    let lease = TimeDelta::milliseconds(100);
    let claim = |at| store.claim_due_messages(at, lease, 32);
    let (a, b) = tokio::join!(claim(now), claim(now));
    let roots: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    assert_eq!(
        roots.len(),
        actions.len() * channels.len(),
        "one root per integration and channel"
    );
    assert!(roots
        .iter()
        .all(|root| root.follow_up.is_none() && root.key.delivery_id == "triggered"));
    assert!(
        claim(now).await.unwrap().is_empty(),
        "followers must wait for acceptance"
    );

    // The first worker loses its lease. It cannot settle the group with a stale id.
    let later = now + lease;
    let reclaimed = claim(later).await.unwrap();
    assert_eq!(reclaimed.len(), roots.len());
    let accepted = |id| ForwardOutcome::Accepted { event_id: id };
    for old in &roots {
        assert!(!store
            .complete_message(old, accepted("stale".into()), later)
            .await
            .unwrap());
    }
    assert!(claim(later).await.unwrap().is_empty());
    let signer: Arc<dyn NostrSigner> = Arc::new(Keys::generate());
    let mut expected = std::collections::HashMap::new();
    for root in reclaimed {
        let event = build_message_event(&signer, &root).await.unwrap();
        let original = roots.iter().find(|r| r.key == root.key).unwrap();
        assert_eq!(
            event.id,
            build_message_event(&signer, original).await.unwrap().id
        );
        expected.insert(
            (root.key.integration_id, root.channel_id),
            event.id.to_hex(),
        );
        assert!(store
            .complete_message(&root, accepted(event.id.to_hex()), later)
            .await
            .unwrap());
    }
    let replies = store
        .claim_due_messages(later, TimeDelta::seconds(2), 32)
        .await
        .unwrap();
    assert_eq!(
        replies.len(),
        2,
        "only thread replies can share the root's timestamp"
    );
    for reply in &replies {
        assert_eq!(
            reply.follow_up.as_ref().unwrap().action,
            GroupKeyAction::ReplyInThread
        );
    }
    // Keep the replies leased while advancing to the next whole second.
    let next = now + TimeDelta::seconds(1);
    let edits = claim(next).await.unwrap();
    assert_eq!(edits.len(), channels.len());
    let retry_at = next + TimeDelta::seconds(1);
    let mut sent = std::collections::HashMap::new();
    for reply in replies.into_iter().chain(edits) {
        let id = &expected[&(reply.key.integration_id, reply.channel_id)];
        let action = actions
            .iter()
            .find(|a| a.0 == reply.key.integration_id)
            .unwrap()
            .1;
        assert_eq!(reply.key.delivery_id, "resolved");
        let root_event_id = id.clone();
        assert_eq!(
            reply.follow_up,
            Some(FollowUp {
                action,
                root_event_id
            })
        );
        let event = build_message_event(&signer, &reply).await.unwrap();
        assert_eq!(event.content, "pagerduty: resolved");
        let tag = event.tags.iter().find(|t| t.as_slice()[0] == "e").unwrap();
        match action {
            GroupKeyAction::ReplyInThread => {
                assert_eq!(event.kind.as_u16(), 9);
                assert_eq!(tag.as_slice(), ["e", id.as_str(), "", "reply"]);
            }
            GroupKeyAction::UpdateMessage => {
                assert_eq!(event.kind.as_u16(), 40003);
                assert_eq!(tag.as_slice(), ["e", id.as_str()]);
                assert!(event.created_at.as_secs() > now.timestamp() as u64);
            }
        }
        sent.insert(reply.key.clone(), event.id);
        store
            .complete_message(
                &reply,
                ForwardOutcome::Retry {
                    event_id: Some(event.id.to_hex()),
                    error: "lost acknowledgement".into(),
                    next_attempt_at: retry_at,
                    renew_join: false,
                },
                next,
            )
            .await
            .unwrap();
    }
    assert!(claim(next).await.unwrap().is_empty());
    let retries = claim(retry_at).await.unwrap();
    assert_eq!(retries.len(), sent.len());
    for retry in retries {
        let event = build_message_event(&signer, &retry).await.unwrap();
        assert_eq!(event.id, sent[&retry.key]);
        store
            .complete_message(&retry, accepted(event.id.to_hex()), retry_at)
            .await
            .unwrap();
    }
    assert!(claim(retry_at).await.unwrap().is_empty());
}

#[tokio::test]
async fn thread_replies_memory() {
    let store = Arc::new(MemoryStore::default());
    exercise_thread_replies(
        store.clone(),
        async || store.expire_groups(),
        async |key| {
            let row = store.message(key).unwrap();
            (row.state.as_str().to_owned(), row.last_error)
        },
    )
    .await;
}

/// A delivery whose `thread_key_expr` names a group replies under that group's
/// root whatever the group action is, waits for the root, carries its mentions,
/// and fails with `NO_THREAD_GROUP` when no live group can supply a root.
pub(crate) async fn exercise_thread_replies(
    store: Arc<dyn Store>,
    expire_groups: impl AsyncFn(),
    message_state: impl AsyncFn(&MessageKey) -> (String, Option<String>),
) {
    let id = Uuid::new_v4();
    let channel = Uuid::new_v4();
    let agent = Keys::generate().public_key();
    let who = Keys::generate().public_key();
    let now = Utc::now().with_nanosecond(0).unwrap();
    store
        .apply(
            Operation {
                operation_id: Uuid::new_v4(),
                integration_id: id,
                revision: 1,
                mutation: Mutation::CreateIntegration {
                    registration: None,
                    community_host: "relay.example.org".into(),
                    provider: Provider::Pagerduty,
                    config: IntegrationConfig {
                        expressions: IntegrationExpressions {
                            group_key_expr: Some("payload.id".into()),
                            thread_key_expr: Some(
                                r#"has(payload.parent) ? payload.parent : """#.into(),
                            ),
                            mentions_expr: Some("has(payload.who) ? [payload.who] : []".into()),
                            ..Default::default()
                        },
                        group_key_action: GroupKeyAction::UpdateMessage,
                        ..Default::default()
                    },
                },
            },
            now,
        )
        .await
        .unwrap();
    let secret_id = seed_test_secret(store.as_ref(), id, now).await;
    let mut subscriptions = crate::channel_subscriptions::fixtures::TestSubscriptions::default();
    let rule = subscriptions.add(id, agent, channel, "true").await;
    let fanout = Fanout {
        store: store.clone(),
        subscriptions: Arc::new(subscriptions),
        channel_names: None,
        concurrency: 8,
        retry_max_age: TimeDelta::hours(1),
        now: Utc::now,
    };
    let deliver = |delivery_id: &str, payload: serde_json::Value, age: i64| {
        let store = store.clone();
        let delivery_id = delivery_id.to_owned();
        async move {
            store
                .insert_delivery(NewDelivery {
                    integration_id: id,
                    secret_id,
                    delivery_id,
                    event_type: "update".into(),
                    body: serde_json::to_vec(&payload).unwrap(),
                    received_at: now - TimeDelta::seconds(age),
                })
                .await
                .unwrap();
        }
    };
    deliver("card", serde_json::json!({"id": "c1"}), 3).await;
    deliver(
        "reply",
        serde_json::json!({"id": "r1", "parent": "c1", "who": who.to_hex()}),
        2,
    )
    .await;
    deliver(
        "orphan",
        serde_json::json!({"id": "r2", "parent": "nope"}),
        1,
    )
    .await;
    while fanout.run_once().await.unwrap() > 0 {}

    let lease = TimeDelta::milliseconds(100);
    let roots = store.claim_due_messages(now, lease, 8).await.unwrap();
    assert_eq!(roots.len(), 1, "the reply waits for its root");
    let root = &roots[0];
    assert_eq!(root.key.delivery_id, "card");
    assert!(root.follow_up.is_none() && root.mentions.is_empty());
    assert!(store
        .claim_due_messages(now, lease, 8)
        .await
        .unwrap()
        .is_empty());

    let signer: Arc<dyn NostrSigner> = Arc::new(Keys::generate());
    let root_id = build_message_event(&signer, root)
        .await
        .unwrap()
        .id
        .to_hex();
    let later = now + lease;
    assert!(store
        .complete_message(
            root,
            ForwardOutcome::Accepted {
                event_id: root_id.clone()
            },
            later,
        )
        .await
        .unwrap());
    let replies = store.claim_due_messages(later, lease, 8).await.unwrap();
    assert_eq!(replies.len(), 1, "the skipped reply is never claimed");
    let reply = &replies[0];
    assert_eq!(reply.key.delivery_id, "reply");
    assert_eq!(
        reply.follow_up,
        Some(FollowUp {
            action: GroupKeyAction::ReplyInThread,
            root_event_id: root_id.clone()
        })
    );
    assert_eq!(reply.mentions, vec![who]);
    let event = build_message_event(&signer, reply).await.unwrap();
    assert_eq!(event.kind.as_u16(), 9);
    let tags: Vec<Vec<String>> = event.tags.iter().map(|t| t.clone().to_vec()).collect();
    assert!(tags.contains(&vec!["e".into(), root_id, "".into(), "reply".into()]));
    assert!(tags.contains(&vec!["p".into(), who.to_hex()]));
    assert!(store
        .complete_message(
            reply,
            ForwardOutcome::Accepted {
                event_id: event.id.to_hex()
            },
            later,
        )
        .await
        .unwrap());

    deliver("dead", serde_json::json!({"id": "d1"}), 0).await;
    deliver(
        "dead-reply",
        serde_json::json!({"id": "d2", "parent": "d1"}),
        0,
    )
    .await;
    while fanout.run_once().await.unwrap() > 0 {}
    let roots = store.claim_due_messages(later, lease, 8).await.unwrap();
    assert_eq!(roots.len(), 1, "the reply waits for its root");
    assert_eq!(roots[0].key.delivery_id, "dead");
    assert!(store
        .complete_message(
            &roots[0],
            ForwardOutcome::Failed {
                event_id: None,
                error: "refused".into()
            },
            later,
        )
        .await
        .unwrap());
    let key = |delivery_id: &str| MessageKey {
        integration_id: id,
        delivery_id: delivery_id.into(),
        subscription_id: rule,
    };
    assert_eq!(message_state(&key("dead-reply")).await.0, "queued");
    deliver(
        "dead-late",
        serde_json::json!({"id": "d3", "parent": "d1"}),
        0,
    )
    .await;
    while fanout.run_once().await.unwrap() > 0 {}
    assert_eq!(
        message_state(&key("dead-late")).await,
        ("failed".to_owned(), Some(NO_THREAD_GROUP.to_owned())),
        "a reply to a failed root fails without waiting for the sweep"
    );
    assert!(store
        .claim_due_messages(later + lease, lease, 8)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        message_state(&key("dead-reply")).await,
        ("failed".to_owned(), Some(NO_THREAD_GROUP.to_owned())),
        "the sweep fails a reply whose root failed"
    );
    assert_eq!(
        message_state(&key("orphan")).await,
        ("failed".to_owned(), Some(NO_THREAD_GROUP.to_owned())),
    );

    expire_groups().await;
    deliver("late", serde_json::json!({"id": "c9", "parent": "c1"}), 0).await;
    while fanout.run_once().await.unwrap() > 0 {}
    assert!(store
        .claim_due_messages(later + lease, lease, 8)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        message_state(&key("late")).await,
        ("failed".to_owned(), Some(NO_THREAD_GROUP.to_owned())),
    );
}
