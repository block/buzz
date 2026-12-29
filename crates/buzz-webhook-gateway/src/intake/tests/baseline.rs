use super::*;
use crate::{
    channel_subscriptions::fixtures::TestSubscriptions,
    config::RelayScheme,
    fanout::Fanout,
    forwarder::{tests::FakeRelay, Forwarder},
    postgres::PostgresStore,
    relay_client::SubmitResult,
    signer::GatewayKeySigner,
};
use futures_util::{stream, StreamExt};
use nostr::Keys;
use std::time::{Duration as StdDuration, Instant};

#[tokio::test]
#[ignore = "requires an empty BUZZ_LOAD_DATABASE_URL scratch database"]
async fn signed_webhook_baseline() {
    tokio::time::timeout(StdDuration::from_secs(90), run())
        .await
        .expect("gateway did not drain");
}

async fn run() {
    const COUNT: usize = 500;
    let pool = sqlx::PgPool::connect(&std::env::var("BUZZ_LOAD_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let empty: bool =
        sqlx::query_scalar("SELECT NOT EXISTS (SELECT FROM pg_tables WHERE schemaname = 'public')")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(empty, "use a fresh disposable database");
    PostgresStore::migrate_scratch(&pool).await.unwrap();
    let store = Arc::new(PostgresStore::new(pool.clone()));
    let fx = fixture_with_store(
        store.clone(),
        Provider::Github,
        COUNT as u32,
        None,
        Default::default(),
    )
    .await;
    set_secret(&fx, 2, b"whsec", 0).await;
    let keys = Keys::generate();
    let mut subscriptions = TestSubscriptions::default();
    subscriptions
        .add(fx.id, keys.public_key(), Uuid::new_v4(), "true")
        .await;
    let fanout = Fanout {
        store: store.clone(),
        subscriptions: Arc::new(subscriptions),
        concurrency: 8,
        retry_max_age: Duration::hours(24),
        now: Utc::now,
    };
    let forwarder = Forwarder {
        store,
        client: FakeRelay::new(vec![SubmitResult::Accepted; COUNT]),
        signer: Arc::new(GatewayKeySigner::new(keys)),
        scheme: RelayScheme::Https,
        concurrency: 8,
        retry_max_age: Duration::hours(24),
        now: Utc::now,
    };
    let (recorder, handle) = crate::metrics::test_recorder();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let start = Instant::now();
    let fx = &fx;
    let send = |i| async move {
        let (status, _) = deliver(
            fx,
            HOST_NAME,
            b"whsec",
            &format!("load-{i}"),
            br#"{"action":"opened","number":42}"#,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    };
    let intake = async {
        stream::iter(0..COUNT).for_each_concurrent(16, send).await;
        Instant::now()
    };
    let drain = async {
        loop {
            let completed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM webhook_gateway_messages WHERE state = 'accepted'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if completed == COUNT as i64 {
                break;
            }
            tokio::time::sleep(StdDuration::from_millis(20)).await;
        }
    };
    let (sent, ()) = tokio::select! {
        result = async { tokio::join!(intake, drain) } => result,
        _ = fanout.run() => panic!("fan-out stopped"),
        _ = forwarder.run() => panic!("forwarder stopped"),
    };
    println!(
        "accepted={COUNT} completed={COUNT} intake={:?} drain={:?} total={:?}",
        sent - start,
        sent.elapsed(),
        start.elapsed()
    );
    for line in handle
        .render()
        .lines()
        .filter(|line| line.starts_with("webhook_gateway_queue_age_seconds_"))
    {
        println!("{line}");
    }
}
