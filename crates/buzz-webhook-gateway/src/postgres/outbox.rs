//! PostgreSQL implementation of [`OutboxStore`] for atomic fan-out and message delivery.
use super::PostgresStore;
use crate::store::{
    initial_message_state, storable, ClaimedMessage, DeliveryState, FanoutCommit, FanoutOutcome,
    FollowUp, ForwardOutcome, GroupKeyAction, MessageGroup, MessageKey, OutboxStore, StoreError,
    NO_THREAD_GROUP,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sqlx::Row;
use uuid::Uuid;

#[async_trait]
impl OutboxStore for PostgresStore {
    async fn complete_fanout(
        &self,
        integration_id: Uuid,
        delivery_id: &str,
        attempts: i32,
        outcome: FanoutOutcome,
        now: DateTime<Utc>,
    ) -> Result<FanoutCommit, StoreError> {
        let mut tx = self.pool.begin().await?;
        let (state, error, messages, author) = match outcome {
            FanoutOutcome::Fanned { messages } => (DeliveryState::Accepted, None, messages, None),
            FanoutOutcome::Directed { message, author } => (
                DeliveryState::Accepted,
                None,
                vec![message],
                Some(author.to_hex()),
            ),
            FanoutOutcome::Failed(error) => (
                DeliveryState::Failed,
                Some(storable(&error)),
                Vec::new(),
                None,
            ),
        };
        let received_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE webhook_gateway_deliveries
             SET state = $3, completed_at = $4, next_attempt_at = NULL, last_error = $5,
                 body = CASE WHEN $3 = 'accepted' THEN ''::bytea ELSE body END
             WHERE integration_id = $1 AND delivery_id = $2
               AND state = 'queued' AND attempts = $6
             RETURNING received_at",
        )
        .bind(integration_id)
        .bind(delivery_id)
        .bind(state.as_str())
        .bind(now)
        .bind(error)
        .bind(attempts)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(received_at) = received_at else {
            tx.rollback().await?;
            return Ok(FanoutCommit::Lost);
        };
        for message in &messages {
            let (mut state, mut content, mut error) = initial_message_state(message);
            if let Some(thread) = message
                .thread_group
                .as_ref()
                .filter(|_| state == DeliveryState::Queued)
            {
                let live: Option<String> = sqlx::query_scalar(
                    "UPDATE webhook_gateway_message_groups
                     SET updated_at = GREATEST(updated_at, $2)
                     WHERE id = $1
                       AND (root_event_id IS NOT NULL OR EXISTS (
                           SELECT 1 FROM webhook_gateway_messages pending
                           WHERE pending.group_id = webhook_gateway_message_groups.id
                             AND pending.state = 'queued'))
                     RETURNING id",
                )
                .bind(thread)
                .bind(now)
                .fetch_optional(&mut *tx)
                .await?;
                if live.is_none() {
                    (state, content, error) =
                        (DeliveryState::Failed, "", Some(NO_THREAD_GROUP.to_owned()));
                }
            }
            let queued = state == DeliveryState::Queued;
            // The upsert serializes enqueue order within this destination only.
            let group = message.group.as_ref().filter(|_| queued);
            let position: Option<i64> =
                if let Some(MessageGroup { id, .. }) = group {
                    Some(sqlx::query_scalar(
                    "INSERT INTO webhook_gateway_message_groups (id, last_position, updated_at)
                     VALUES ($1, 1, $2) ON CONFLICT (id) DO UPDATE
                     SET last_position = webhook_gateway_message_groups.last_position + 1,
                         updated_at = EXCLUDED.updated_at
                     RETURNING last_position",
                )
                .bind(id)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?)
                } else {
                    None
                };
            sqlx::query(
                "INSERT INTO webhook_gateway_messages
                     (integration_id, delivery_id, subscription_id, channel_id, content, state,
                      next_attempt_at, last_error, received_at, completed_at, group_id, group_position, group_key_action, source_agent,
                      message_data, mentions, thread_group_id)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
                 ON CONFLICT (integration_id, delivery_id, subscription_id) DO NOTHING",
            )
            .bind(integration_id)
            .bind(delivery_id)
            .bind(message.subscription_id)
            .bind(message.channel_id)
            .bind(content)
            .bind(state.as_str())
            .bind(queued.then_some(received_at))
            .bind(error)
            .bind(received_at)
            .bind((!queued).then_some(now))
            .bind(group.map(|group| &group.id))
            .bind(position)
            .bind(group.map(|group| group.action))
            .bind(&author)
            .bind(message.data.as_deref().filter(|_| queued))
            .bind(
                (queued && !message.mentions.is_empty())
                    .then(|| message.mentions.iter().map(|key| key.to_hex()).collect::<Vec<_>>()),
            )
            .bind(message.thread_group.as_ref().filter(|_| queued))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(FanoutCommit::Settled)
    }

    async fn claim_due_messages(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<ClaimedMessage>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        // A thread reply waits for its group's first message. When the group is
        // gone, or nothing in it can still produce that message, the wait is over.
        sqlx::query(
            "UPDATE webhook_gateway_messages m
             SET state = 'failed', next_attempt_at = NULL, completed_at = $1, last_error = $2
             WHERE m.state = 'queued' AND m.thread_group_id IS NOT NULL AND m.next_attempt_at <= $1
               AND NOT EXISTS (
                   SELECT 1 FROM webhook_gateway_message_groups g
                   WHERE g.id = m.thread_group_id
                     AND (g.root_event_id IS NOT NULL OR EXISTS (
                         SELECT 1 FROM webhook_gateway_messages pending
                         WHERE pending.group_id = g.id AND pending.state = 'queued')))",
        )
        .bind(now)
        .bind(NO_THREAD_GROUP)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "WITH due AS (
                 SELECT m.integration_id, m.delivery_id, m.subscription_id, g.root_event_id
                 FROM webhook_gateway_messages m
                 LEFT JOIN webhook_gateway_message_groups g
                   ON g.id = COALESCE(m.group_id, m.thread_group_id)
                 WHERE m.state = 'queued' AND m.next_attempt_at <= $1
                   AND ((m.group_id IS NULL AND (m.thread_group_id IS NULL OR g.root_event_id IS NOT NULL))
                    OR (m.group_id IS NOT NULL AND g.id IS NOT NULL AND NOT EXISTS (
                       SELECT 1 FROM webhook_gateway_messages older
                       WHERE older.group_id = m.group_id AND older.state = 'queued'
                         AND older.group_position < m.group_position)
                       AND (m.group_key_action = 'reply_in_thread' OR g.last_signed_at IS NULL
                            OR date_trunc('second', g.last_signed_at) < date_trunc('second', $1::timestamptz))))
                 ORDER BY m.next_attempt_at
                 LIMIT $3
                 FOR UPDATE OF m SKIP LOCKED
             ), claimed AS (
                 UPDATE webhook_gateway_messages m
                 SET attempts = m.attempts + 1,
                     next_attempt_at = $2,
                     signed_at = COALESCE(m.signed_at, $1)
                 FROM due
                 WHERE m.integration_id = due.integration_id
                   AND m.delivery_id = due.delivery_id
                   AND m.subscription_id = due.subscription_id
                 RETURNING m.integration_id, m.delivery_id, m.subscription_id, m.channel_id,
                           m.content, m.message_data, m.received_at, m.attempts, m.signed_at,
                           m.event_id, m.group_key_action, m.source_agent, m.signed_event,
                           m.join_signed_at, m.mentions, m.thread_group_id, due.root_event_id
             )
             SELECT c.*, i.community_host, COALESCE(c.source_agent, b.agent_pubkey) AS required_author
             FROM claimed c
             JOIN webhook_gateway_integrations i ON i.id = c.integration_id
             LEFT JOIN webhook_gateway_agent_bindings b ON b.integration_id = c.integration_id",
        )
        .bind(now)
        .bind(now + lease)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            let root: Option<String> = row.try_get("root_event_id")?;
            let thread: Option<String> = row.try_get("thread_group_id")?;
            let follow_up = match root {
                Some(root_event_id) => Some(FollowUp {
                    action: if thread.is_some() {
                        GroupKeyAction::ReplyInThread
                    } else {
                        row.try_get("group_key_action")?
                    },
                    root_event_id,
                }),
                None => None,
            };
            let mentions = row
                .try_get::<Option<Vec<String>>, _>("mentions")?
                .unwrap_or_default()
                .iter()
                .map(|key| {
                    nostr::PublicKey::from_hex(key)
                        .map_err(|_| StoreError::Invalid("invalid mention public key"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ClaimedMessage {
                // Only directed messages snapshot source_agent on the outbox row.
                caller_selected: row.try_get::<Option<String>, _>("source_agent")?.is_some(),
                required_author: super::public_key_column(&row, "required_author")?,
                follow_up,
                mentions,
                signed_event: row.try_get::<Option<sqlx::types::Json<nostr::Event>>, _>("signed_event")?.map(|j| j.0),
                key: MessageKey {
                    integration_id: row.try_get("integration_id")?,
                    delivery_id: row.try_get("delivery_id")?,
                    subscription_id: row.try_get("subscription_id")?,
                },
                community_host: row.try_get("community_host")?,
                channel_id: row.try_get("channel_id")?,
                content: row.try_get("content")?,
                data: row.try_get("message_data")?,
                received_at: row.try_get("received_at")?,
                attempts: row.try_get("attempts")?,
                signed_at: row.try_get("signed_at")?,
                join_signed_at: row.try_get("join_signed_at")?,
                event_id: row.try_get("event_id")?,
            })
        })
        .collect()
    }

    async fn save_signed_event(
        &self,
        message: &ClaimedMessage,
        event: &nostr::Event,
    ) -> Result<bool, StoreError> {
        let saved = sqlx::query(
            "UPDATE webhook_gateway_messages SET signed_event = $5
             WHERE integration_id = $1 AND delivery_id = $2 AND subscription_id = $3
               AND state = 'queued' AND attempts = $4 AND signed_at IS NOT NULL
               AND signed_event IS NULL",
        )
        .bind(message.key.integration_id)
        .bind(&message.key.delivery_id)
        .bind(message.key.subscription_id)
        .bind(message.attempts)
        .bind(sqlx::types::Json(event))
        .execute(&self.pool)
        .await?;
        Ok(saved.rows_affected() == 1)
    }

    async fn complete_message(
        &self,
        message: &ClaimedMessage,
        outcome: ForwardOutcome,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let renew_join = matches!(
            outcome,
            ForwardOutcome::Retry {
                renew_join: true,
                ..
            }
        );
        let (state, event_id, error, next_attempt_at, restamp) = match outcome {
            ForwardOutcome::Accepted { event_id } => {
                (DeliveryState::Accepted, Some(event_id), None, None, false)
            }
            ForwardOutcome::Failed { event_id, error } => {
                (DeliveryState::Failed, event_id, Some(error), None, false)
            }
            ForwardOutcome::Retry {
                event_id,
                error,
                next_attempt_at,
                ..
            } => (
                DeliveryState::Queued,
                event_id,
                Some(error),
                Some(next_attempt_at),
                false,
            ),
            ForwardOutcome::Restamp { error } => {
                (DeliveryState::Queued, None, Some(error), Some(now), true)
            }
        };
        let terminal = state != DeliveryState::Queued;
        let settled = sqlx::query_scalar::<_, bool>(
            "WITH settled AS (
             UPDATE webhook_gateway_messages
             SET state = $5,
                 event_id = CASE WHEN $10 THEN NULL ELSE COALESCE($6, event_id) END,
                 signed_at = CASE WHEN $10 THEN NULL ELSE signed_at END,
                 join_signed_at = CASE WHEN $10 THEN NULL WHEN $11 THEN $8 ELSE join_signed_at END,
                 signed_event = CASE WHEN $10 THEN NULL ELSE signed_event END,
                 last_error = $7,
                 next_attempt_at = $8,
                 completed_at = $9
             WHERE integration_id = $1 AND delivery_id = $2 AND subscription_id = $3
               AND state = 'queued' AND attempts = $4 AND signed_at IS NOT NULL
             RETURNING group_id, state, event_id, signed_at),
             grouped AS (
             UPDATE webhook_gateway_message_groups g
             SET root_event_id = COALESCE(g.root_event_id, s.event_id),
                 last_signed_at = s.signed_at, updated_at = $9
             FROM settled s WHERE s.state = 'accepted' AND g.id = s.group_id)
             SELECT EXISTS (SELECT 1 FROM settled)",
        )
        .bind(message.key.integration_id)
        .bind(&message.key.delivery_id)
        .bind(message.key.subscription_id)
        .bind(message.attempts)
        .bind(state.as_str())
        .bind(event_id)
        .bind(error.as_deref().map(storable))
        .bind(next_attempt_at)
        .bind(terminal.then_some(now))
        .bind(restamp)
        .bind(renew_join)
        .fetch_one(&self.pool)
        .await?;
        Ok(settled)
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::config::RelayScheme;
    use crate::fanout::Fanout;
    use crate::forwarder::Forwarder;
    use crate::relay_client::{LookupResult, RelayClient, SubmitResult};
    use crate::signer::{GatewayKeySigner, Identity};
    use crate::store::{
        DeliveryMode, DeliveryPage, GroupKeyAction, IntegrationConfig, IntegrationExpressions,
        Mutation, NewDelivery, Operation, Provider, Store,
    };
    use nostr::{Event, Keys, Url};
    use std::sync::{Arc, Mutex};

    struct AcceptingRelay(Mutex<Vec<(Url, Event)>>);

    #[async_trait]
    impl RelayClient for AcceptingRelay {
        async fn is_member(
            &self,
            _: &Url,
            _: Uuid,
            _: nostr::PublicKey,
            _: &Identity,
        ) -> Result<bool, String> {
            Ok(true)
        }
        async fn submit(&self, url: &Url, event: &Event, _: &Identity) -> SubmitResult {
            self.0.lock().unwrap().push((url.clone(), event.clone()));
            SubmitResult::Accepted
        }

        async fn find(&self, _: &Url, _: &[String], _: Uuid, _: &Identity) -> LookupResult {
            LookupResult::Missing
        }
    }

    async fn message_row(
        store: &PostgresStore,
        key: &MessageKey,
    ) -> (String, Option<String>, Option<String>, String) {
        sqlx::query_as(
            "SELECT state, event_id, last_error, content FROM webhook_gateway_messages
             WHERE integration_id = $1 AND delivery_id = $2 AND subscription_id = $3",
        )
        .bind(key.integration_id)
        .bind(&key.delivery_id)
        .bind(key.subscription_id)
        .fetch_one(store.pool())
        .await
        .unwrap()
    }

    /// Runs against a dedicated, disposable database: it applies the gateway
    /// migrations and claims every due row in it.
    #[tokio::test]
    #[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
    async fn postgres_store_fans_out_and_sends_messages() {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .expect("BUZZ_TEST_DATABASE_URL names a scratch database");
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        PostgresStore::migrate_scratch(&pool).await.unwrap();
        let store = Arc::new(PostgresStore::new(pool));
        let now = Utc::now();
        let (integration_id, other_integration) = (Uuid::new_v4(), Uuid::new_v4());
        let configured = IntegrationConfig {
            delivery_mode: DeliveryMode::CallerSelectsChannel,
            expressions: IntegrationExpressions {
                channel_expr: Some("payload.channel_id".to_owned()),
                message_expr: Some("payload.title".to_owned()),
                message_data_expr: Some("{\"status\": payload.action}".to_owned()),
                group_key_expr: Some("string(payload.number)".to_owned()),
                mentions_expr: Some("[payload.reviewer]".to_owned()),
                thread_key_expr: Some("string(payload.parent)".to_owned()),
            },
            group_key_action: GroupKeyAction::UpdateMessage,
        };
        for (id, config) in [
            (
                integration_id,
                IntegrationConfig {
                    expressions: IntegrationExpressions {
                        message_data_expr: Some("{\"action\": payload.action}".to_owned()),
                        ..Default::default()
                    },
                    ..IntegrationConfig::default()
                },
            ),
            (other_integration, configured.clone()),
        ] {
            let operation = Operation {
                operation_id: Uuid::new_v4(),
                integration_id: id,
                revision: 1,
                mutation: Mutation::CreateIntegration {
                    registration: None,
                    community_host: "acme.communities.example.org".to_owned(),
                    provider: Provider::Github,
                    config,
                },
            };
            store.apply(operation, now).await.unwrap();
        }
        let stored = store.integration(other_integration).await.unwrap().unwrap();
        assert_eq!(stored.config, configured, "every config column round-trips");

        let channel = Uuid::new_v4();
        let agent = Keys::generate().public_key();
        let mut subscriptions =
            crate::channel_subscriptions::fixtures::TestSubscriptions::default();
        let all = subscriptions
            .add(integration_id, agent, channel, "true")
            .await;
        let closed = subscriptions
            .add(
                integration_id,
                agent,
                Uuid::new_v4(),
                r#"payload.action == "closed""#,
            )
            .await;
        let subscriptions = Arc::new(subscriptions);

        let secret_id = crate::store::seed_test_secret(store.as_ref(), integration_id, now).await;
        for (delivery_id, received) in [
            ("d-1", now - Duration::seconds(10)),
            ("d-2", now - Duration::seconds(5)),
        ] {
            let delivery = NewDelivery {
                integration_id,
                secret_id,
                delivery_id: delivery_id.to_owned(),
                event_type: "pull_request.opened".to_owned(),
                body: br#"{"action":"opened"}"#.to_vec(),
                received_at: received,
            };
            store.insert_delivery(delivery).await.unwrap();
        }
        let fanout = Fanout {
            channel_names: None,
            store: store.clone(),
            subscriptions: subscriptions.clone(),
            concurrency: 64,
            retry_max_age: Duration::hours(1),
            now: Utc::now,
        };
        while fanout.run_once().await.unwrap() > 0 {}
        let key = |delivery_id: &str, subscription_id| MessageKey {
            integration_id,
            delivery_id: delivery_id.to_owned(),
            subscription_id,
        };
        let (state, _, _, content) = message_row(&store, &key("d-1", all)).await;
        assert_eq!(
            (state.as_str(), content.as_str()),
            ("queued", "github: pull_request.opened")
        );
        let data: Option<String> = sqlx::query_scalar(
            "SELECT message_data FROM webhook_gateway_messages
             WHERE integration_id = $1 AND delivery_id = 'd-1' AND subscription_id = $2",
        )
        .bind(integration_id)
        .bind(all)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(data.as_deref(), Some(r#"{"action":"opened"}"#));
        let unmatched: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_gateway_messages WHERE subscription_id = $1",
        )
        .bind(closed)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(unmatched, 0, "the filter kept the closed subscription out");
        let (delivery_state, body_len): (String, i32) = sqlx::query_as(
            "SELECT state, octet_length(body) FROM webhook_gateway_deliveries
             WHERE integration_id = $1 AND delivery_id = 'd-1'",
        )
        .bind(integration_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!((delivery_state.as_str(), body_len), ("accepted", 0));

        // Forward the oldest message first.
        let relay = Arc::new(AcceptingRelay(Mutex::default()));
        let forwarder = Forwarder {
            store: store.clone(),
            client: relay.clone(),
            signer: Arc::new(GatewayKeySigner::new(Keys::generate())),
            scheme: RelayScheme::Https,
            concurrency: 1,
            retry_max_age: Duration::hours(1),
            now: Utc::now,
        };
        assert_eq!(forwarder.run_once().await.unwrap(), 1);
        let (url, event) = relay.0.lock().unwrap()[0].clone();
        assert_eq!(url.as_str(), "https://acme.communities.example.org/events");
        assert!(event
            .tags
            .iter()
            .any(|tag| { tag.clone().to_vec() == ["message-data", r#"{"action":"opened"}"#] }));
        let (state, event_id, _, _) = message_row(&store, &key("d-1", all)).await;
        assert_eq!(state, "accepted");
        assert_eq!(event_id, Some(event.id.to_hex()));
        let timeline = store
            .list_deliveries(
                integration_id,
                DeliveryPage {
                    limit: 10,
                    ..DeliveryPage::default()
                },
            )
            .await
            .unwrap();
        let counts: Vec<_> = timeline
            .iter()
            .map(|d| {
                (
                    d.delivery_id.as_str(),
                    d.messages.queued,
                    d.messages.accepted,
                )
            })
            .collect();
        assert_eq!(counts, [("d-2", 1, 0), ("d-1", 0, 1)]);

        // A superseded worker cannot commit any outbox rows.
        let late = NewDelivery {
            integration_id,
            secret_id,
            delivery_id: "d-3".to_owned(),
            event_type: "pull_request.opened".to_owned(),
            body: br#"{"action":"opened"}"#.to_vec(),
            received_at: now,
        };
        store.insert_delivery(late).await.unwrap();
        let claim = store
            .claim_due(Utc::now(), Duration::seconds(60), 1)
            .await
            .unwrap()
            .remove(0);
        let fanned = || FanoutOutcome::Fanned {
            messages: vec![crate::store::NewMessage {
                group: None,
                thread_group: None,
                mentions: vec![],
                subscription_id: all,
                channel_id: channel,
                content: Ok("late".into()),
                data: None,
            }],
        };
        assert_eq!(
            store
                .complete_fanout(integration_id, "d-3", claim.attempts - 1, fanned(), now)
                .await
                .unwrap(),
            FanoutCommit::Lost
        );
        let stored: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_gateway_messages WHERE delivery_id = 'd-3'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(stored, 0);
        assert_eq!(
            store
                .complete_fanout(integration_id, "d-3", claim.attempts, fanned(), now)
                .await
                .unwrap(),
            FanoutCommit::Settled
        );

        assert_eq!(forwarder.run_once().await.unwrap(), 1);
        assert_eq!(forwarder.run_once().await.unwrap(), 1);
        store
            .reap_expired(Utc::now() + Duration::days(30), 14)
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_gateway_messages WHERE integration_id = $1",
        )
        .bind(integration_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(left, 0, "terminal messages reaped");

        // A queued thread reply refreshes its group and keeps it through retention.
        let at = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let stale = at - Duration::days(20);
        sqlx::query(
            "INSERT INTO webhook_gateway_message_groups (id, last_position, updated_at, root_event_id)
             VALUES ('thread-g', 1, $1, $2)",
        )
        .bind(stale)
        .bind("a".repeat(64))
        .execute(store.pool())
        .await
        .unwrap();
        store
            .insert_delivery(NewDelivery {
                integration_id,
                secret_id,
                delivery_id: "d-4".to_owned(),
                event_type: "pull_request.opened".to_owned(),
                body: br#"{"action":"opened"}"#.to_vec(),
                received_at: at,
            })
            .await
            .unwrap();
        let claim = store
            .claim_due(Utc::now(), Duration::seconds(60), 1)
            .await
            .unwrap()
            .remove(0);
        let reply = FanoutOutcome::Fanned {
            messages: vec![crate::store::NewMessage {
                group: None,
                thread_group: Some("thread-g".into()),
                mentions: vec![],
                subscription_id: all,
                channel_id: channel,
                content: Ok("reply".into()),
                data: None,
            }],
        };
        store
            .complete_fanout(integration_id, "d-4", claim.attempts, reply, at)
            .await
            .unwrap();
        let group_updated = || async {
            sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
                "SELECT max(updated_at) FROM webhook_gateway_message_groups WHERE id = 'thread-g'",
            )
            .fetch_one(store.pool())
            .await
            .unwrap()
        };
        assert_eq!(
            group_updated().await,
            Some(at),
            "thread activity refreshes the group"
        );
        sqlx::query(
            "UPDATE webhook_gateway_message_groups SET updated_at = $1 WHERE id = 'thread-g'",
        )
        .bind(stale)
        .execute(store.pool())
        .await
        .unwrap();
        store.reap_expired(at, 14).await.unwrap();
        assert_eq!(
            group_updated().await,
            Some(stale),
            "a queued reply keeps its group"
        );
        let (state, _, _, _) = message_row(&store, &key("d-4", all)).await;
        assert_eq!(state, "queued");
        sqlx::query("DELETE FROM webhook_gateway_messages WHERE delivery_id = 'd-4'")
            .execute(store.pool())
            .await
            .unwrap();
        store.reap_expired(at, 14).await.unwrap();
        assert_eq!(group_updated().await, None, "an idle group is reaped");

        crate::store::grouping_tests::exercise_grouped_delivery(store.clone()).await;
        crate::store::grouping_tests::exercise_thread_replies(
            store.clone(),
            async || {
                store
                    .reap_expired(Utc::now() + Duration::days(30), 14)
                    .await
                    .unwrap();
            },
            async |key| {
                sqlx::query_as(
                    "SELECT state, last_error FROM webhook_gateway_messages \
                     WHERE integration_id = $1 AND delivery_id = $2",
                )
                .bind(key.integration_id)
                .bind(&key.delivery_id)
                .fetch_one(store.pool())
                .await
                .unwrap()
            },
        )
        .await;
    }
}
