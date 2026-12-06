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
        (
            Uuid::new_v4(),
            GroupKeyAction::UpdateMessageAndReplyInThread,
        ),
    ];
    let channels = [Uuid::new_v4(), Uuid::new_v4()];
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
        for channel_id in channels {
            subscriptions.add(id, agent, channel_id, "true").await;
        }
        for (index, stage) in ["triggered", "resolved"].into_iter().enumerate() {
            store
                .insert_delivery(NewDelivery {
                    integration_id: id,
                    delivery_id: stage.into(),
                    event_type: stage.into(),
                    provider_timestamp: None,
                    headers: serde_json::json!({}),
                    body: br#"{"incident":"shared-key"}"#.to_vec(),
                    received_at: now - TimeDelta::seconds(2 - index as i64),
                })
                .await
                .unwrap();
        }
    }

    let subscriptions = Arc::new(subscriptions);
    let fanout = Fanout {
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
        store
            .complete_message(old, accepted("stale".into()), later)
            .await
            .unwrap();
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
        store
            .complete_message(&root, accepted(event.id.to_hex()), later)
            .await
            .unwrap();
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
    assert_eq!(edits.len(), 4);
    let replies = replies.into_iter().chain(edits);
    for reply in replies {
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
            GroupKeyAction::UpdateMessage | GroupKeyAction::UpdateMessageAndReplyInThread => {
                assert_eq!(event.kind.as_u16(), 40003);
                assert_eq!(tag.as_slice(), ["e", id.as_str()]);
                assert!(event.created_at.as_secs() > now.timestamp() as u64);
            }
        }
        store
            .complete_message(&reply, accepted(event.id.to_hex()), next)
            .await
            .unwrap();
        if action == GroupKeyAction::UpdateMessageAndReplyInThread {
            // A delayed failure from the edit cannot cancel the pending reply.
            store
                .complete_message(
                    &reply,
                    ForwardOutcome::Failed {
                        event_id: Some(event.id.to_hex()),
                        error: "stale edit outcome".into(),
                    },
                    next,
                )
                .await
                .unwrap();
        }
    }

    let followups = claim(next).await.unwrap();
    assert_eq!(followups.len(), channels.len());
    let retry_at = next + TimeDelta::seconds(1);
    let mut sent = std::collections::HashMap::new();
    for reply in followups {
        assert_eq!(reply.key.integration_id, actions[2].0);
        let root = &expected[&(reply.key.integration_id, reply.channel_id)];
        assert_eq!(
            reply.follow_up,
            Some(FollowUp {
                action: GroupKeyAction::ReplyInThread,
                root_event_id: root.clone()
            })
        );
        assert!(reply.event_id.is_none());
        let event = build_message_event(&signer, &reply).await.unwrap();
        assert_eq!(event.kind.as_u16(), 9);
        assert_eq!(event.content, "pagerduty: resolved");
        let tag = event.tags.iter().find(|t| t.as_slice()[0] == "e").unwrap();
        assert_eq!(tag.as_slice(), ["e", root.as_str(), "", "reply"]);
        sent.insert(reply.key.clone(), event.id);
        store
            .complete_message(
                &reply,
                ForwardOutcome::Retry {
                    event_id: Some(event.id.to_hex()),
                    error: "lost reply acknowledgement".into(),
                    next_attempt_at: retry_at,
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
