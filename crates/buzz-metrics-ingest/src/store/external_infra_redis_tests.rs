//! Explicit CI lane against real Redis, without flushing shared data.
use super::*;

#[tokio::test]
#[ignore = "requires Redis"]
async fn shared_request_quota_is_all_or_nothing_for_ip_and_global_budgets() {
    let url = std::env::var("REDIS_URL").expect("real Redis tests require REDIS_URL");
    let store = RedisStore::new(&url).unwrap();
    let scope = format!("metrics-ingest:test:{}", uuid::Uuid::new_v4());
    let global = format!("{scope}:global");
    let a = format!("{scope}:a");
    let b = format!("{scope}:b");
    let c = format!("{scope}:c");
    assert!(store.admit_request(&a, 1, &global, 2).await.unwrap());
    for _ in 0..5 {
        assert!(!store.admit_request(&a, 1, &global, 2).await.unwrap());
    }
    assert!(store.admit_request(&b, 1, &global, 2).await.unwrap());
    assert!(!store.admit_request(&c, 1, &global, 2).await.unwrap());
    let mut conn = store.connection.clone();
    let count: u64 = redis::cmd("GET")
        .arg(&global)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(count, 2);
    let exists: bool = redis::cmd("EXISTS")
        .arg(&c)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(
        !exists,
        "global denial must not allocate a new identity bucket"
    );
    let _: usize = redis::cmd("DEL")
        .arg(&[global, a, b])
        .query_async(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires Redis"]
async fn shared_redis_claim_and_quota_are_atomic_and_expire_with_the_security_floor() {
    let url = std::env::var("REDIS_URL").expect("real Redis tests require REDIS_URL");
    let a = RedisStore::new(&url).unwrap();
    let b = RedisStore::new(&url).unwrap();
    let scope = format!("metrics-ingest:test:{}", uuid::Uuid::new_v4());
    let key = format!("{scope}:quota");
    let quota_started = std::time::Instant::now();
    let (one, two) = tokio::join!(a.charge(&key, 1), b.charge(&key, 1));
    assert_ne!(one.unwrap(), two.unwrap());
    let id = EventId::from_hex(&"11".repeat(32)).unwrap();
    let replay_started = std::time::Instant::now();
    let (one, two) = tokio::join!(a.claim(&scope, &id), b.claim(&scope, &id));
    assert_ne!(one.unwrap(), two.unwrap());
    let replay_key = buzz_auth::nip98_replay_key_for_scope(&scope, &id);
    let mut connection = a.connection.clone();
    let ttl: i64 = redis::cmd("TTL")
        .arg(&replay_key)
        .query_async(&mut connection)
        .await
        .unwrap();
    let remaining = 250_u64.saturating_sub(replay_started.elapsed().as_secs() + 1);
    assert!((remaining as i64..=250).contains(&ttl));
    let quota_ttl: i64 = redis::cmd("TTL")
        .arg(&key)
        .query_async(&mut connection)
        .await
        .unwrap();
    let remaining = 60_u64.saturating_sub(quota_started.elapsed().as_secs() + 1);
    assert!((remaining as i64..=60).contains(&quota_ttl));
    let _: usize = redis::cmd("DEL")
        .arg(&[key, replay_key])
        .query_async(&mut connection)
        .await
        .unwrap();
}
