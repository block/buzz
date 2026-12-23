#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

//! Keep this test in its own process. Parallel tests can register the same
//! tracing callsites as disabled while the log subscriber is being installed.

use buzz_webhook_gateway::{
    fanout::run_test_batch,
    log_env_filter,
    store::{
        seed_test_secret, DeliveryMode, IntegrationConfig, MemoryStore, Mutation, NewDelivery,
        Operation, Provider, Registration, Store,
    },
};
use chrono::Utc;
use nostr::Keys;
use std::sync::Arc;
use uuid::Uuid;

#[tokio::test]
async fn settled_delivery_logs_outcomes_without_payloads() {
    use std::sync::Mutex;
    use tracing_subscriber::fmt::MakeWriter;

    struct LogWriter(Arc<Mutex<Vec<u8>>>);
    impl<'a> MakeWriter<'a> for LogWriter {
        type Writer = <Mutex<Vec<u8>> as MakeWriter<'a>>::Writer;
        fn make_writer(&'a self) -> Self::Writer {
            self.0.make_writer()
        }
    }
    let handle = buzz_webhook_gateway::metrics::install().unwrap();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_env_filter(log_env_filter(Some(
            "buzz_webhook_gateway=warn,buzz_webhook_gateway::delivery_outcome=debug",
        )))
        .with_writer(LogWriter(logs.clone()))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let store = Arc::new(MemoryStore::default());
    let empty = Uuid::new_v4();
    let queued = Uuid::new_v4();
    let broken = Uuid::new_v4();
    let invalid = Uuid::new_v4();
    let directed = Uuid::new_v4();
    let unbound = Uuid::new_v4();
    for id in [empty, queued, broken, invalid, directed, unbound] {
        let mut config = IntegrationConfig::default();
        if id == broken {
            config.expressions.message_expr = Some("payload.missing".into());
        }
        if id == directed || id == unbound {
            config.delivery_mode = DeliveryMode::CallerSelectsChannel;
            config.expressions.channel_expr = Some("payload.destination_channel_id".into());
        }
        let registration = (id == directed).then(|| Registration {
            agent: Keys::generate().public_key(),
            owner: Keys::generate().public_key(),
            secret: Some(vec![1]),
        });
        let now = Utc::now();
        store
            .apply(
                Operation {
                    operation_id: Uuid::new_v4(),
                    integration_id: id,
                    revision: 1,
                    mutation: Mutation::CreateIntegration {
                        registration,
                        community_host: "acme.communities.example.org".into(),
                        provider: Provider::Github,
                        config,
                    },
                },
                now,
            )
            .await
            .unwrap();
        store
            .admit_delivery(
                NewDelivery {
                    integration_id: id,
                    secret_id: seed_test_secret(&*store, id, now).await,
                    delivery_id: id.to_string(),
                    event_type: "pull_request.opened".into(),
                    body: if id == invalid {
                        b"not json".to_vec()
                    } else {
                        br#"{"secret":"do-not-log"}"#.to_vec()
                    },
                    received_at: now,
                },
                u32::MAX,
            )
            .await
            .unwrap();
    }
    let rules = [
        (empty, "false"),
        (queued, "true"),
        (broken, "true"),
        (invalid, "true"),
    ];
    assert_eq!(run_test_batch(store.clone(), &rules).await.unwrap(), 6);
    let failure = |id: Uuid| {
        store
            .delivery(id, &id.to_string())
            .unwrap()
            .last_error
            .unwrap()
    };
    let reason = failure(directed);
    assert!(reason.contains("destination_channel_id"), "{reason}");
    assert_eq!(
        failure(unbound),
        "caller-selected routing requires a registered source-agent"
    );
    let scrape = handle.render();
    for (name, count) in [
        ("queued", 1),
        ("no_matching_rule", 1),
        ("render_failed", 2),
        ("failed", 2),
    ] {
        let expected =
            format!("webhook_gateway_delivery_outcomes_total{{outcome=\"{name}\"}} {count}");
        assert!(scrape.lines().any(|line| line == expected), "{scrape}");
    }
    let bytes = logs.lock().unwrap();
    let events: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&bytes)
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(events.len(), 6);
    for (id, class, count, level, error) in [
        (empty, "no_matching_rule", 0, "DEBUG", None),
        (queued, "queued", 1, "DEBUG", None),
        (
            broken,
            "render_failed",
            1,
            "WARN",
            Some("expression_failed"),
        ),
        (unbound, "failed", 0, "WARN", None),
        (invalid, "failed", 0, "WARN", None),
        (
            directed,
            "render_failed",
            0,
            "WARN",
            Some("expression_failed"),
        ),
    ] {
        let event = events
            .iter()
            .find(|event| event["fields"]["integration_id"] == id.to_string())
            .unwrap();
        assert_eq!(event["level"], level);
        assert_eq!(event["fields"]["delivery_id"], id.to_string());
        assert_eq!(event["fields"]["outcome"], class);
        assert_eq!(event["fields"]["message_count"], count);
        assert_eq!(event["fields"]["error_class"].as_str(), error);
    }
    assert!(!String::from_utf8_lossy(&bytes).contains("do-not-log"));
}
