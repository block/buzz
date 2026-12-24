use super::*;
use buzz_db::Scope;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn idle_delivery_worker_does_not_admit_empty_communities() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL").expect("isolated database URL");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO communities (id, host) \
         SELECT gen_random_uuid(), 'empty-' || n || '.example' FROM generate_series(1, 1000) n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut state = crate::state::tests::test_state_with_database_pool(pool).await;
    Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().config)
        .unwrap()
        .push_enabled = true;

    for workers in [1, 4] {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        // The real worker, real database, and real backoff: idle checks at 0, 0.5,
        // and 1.5 seconds. Slower machines may complete fewer checks, never more.
        assert!(tokio::time::timeout(
            Duration::from_millis(1800),
            futures::future::join_all((0..workers).map(|_| run_delivery_worker(state.clone()))),
        )
        .await
        .is_err());

        let snapshot = snapshotter.snapshot().into_vec();
        let mut discoveries = 0;
        let mut admissions = 0;
        for (key, _, _, value) in snapshot {
            let DebugValue::Counter(count) = value else {
                continue;
            };
            if key.key().name() == "buzz_db_pool_acquire_attempts_total"
                && key
                    .key()
                    .labels()
                    .any(|label| label.key() == "operation" && label.value() == "maintenance")
            {
                discoveries += count;
            }
            if key.key().name() == "buzz_db_advisory_lock_acquisitions_total"
                && key
                    .key()
                    .labels()
                    .any(|label| label.key() == "lock_type" && label.value() == "deletion")
            {
                admissions += count;
            }
        }
        assert_eq!(
            admissions, 0,
            "idle communities must not open claim transactions"
        );
        assert!(
            (workers..=3 * workers).contains(&discoveries),
            "idle polling stays bounded: {discoveries}"
        );
        eprintln!("{workers} workers, 1,000 empty communities, 1.8s: {discoveries} discovery reads, {admissions} claim admissions");
    }
    state.begin_shutdown();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delivery_worker_reaches_later_pages_before_revisiting_busy_communities() {
    use axum::{extract::State, routing::post, Json, Router};
    use std::{collections::HashMap, future::IntoFuture};
    use tokio::sync::mpsc;

    async fn accept(
        State(seen): State<mpsc::UnboundedSender<uuid::Uuid>>,
        Json(body): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        seen.send(body["request_id"].as_str().unwrap().parse().unwrap())
            .unwrap();
        Json(serde_json::json!({"status": "accepted"}))
    }

    let pool = sqlx::PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    // 1,000 empty communities and 65 ready communities cross the discovery page.
    // The earliest ready community has more work than one claim batch can take.
    sqlx::raw_sql(
        r#"
        INSERT INTO communities (id, host)
        SELECT ('00000000-0000-0000-0000-' || lpad(n::text, 12, '0'))::uuid,
               'delivery-' || n || '.example' FROM generate_series(1, 1065) n;
        INSERT INTO push_leases (community_id, author, installation_id, source_event_id,
            source_created_at, generation, active, endpoint_hash, endpoint_grant,
            max_class, subscriptions, expires_at)
        SELECT id, decode(repeat('21',32),'hex'), 'install', decode(repeat('22',32),'hex'),
               1, 1, true, decode(repeat('23',32),'hex'), 'opaque-grant', 'default', '[]',
               4102444800 FROM communities WHERE host IN
               (SELECT 'delivery-' || n || '.example' FROM generate_series(1,65) n);
        INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig)
        SELECT l.community_id, decode(lpad(to_hex(n),64,'0'),'hex'), l.author,
               now(), 9, '[]', '', decode(repeat('24',64),'hex')
        FROM push_leases l CROSS JOIN generate_series(1,17) n
        WHERE n = 1 OR l.community_id = '00000000-0000-0000-0000-000000000001';
        INSERT INTO push_wake_outbox (community_id, author, installation_id, lease_generation,
            endpoint_hash, event_id, class, expires_at)
        SELECT l.community_id, l.author, l.installation_id, l.generation,
               l.endpoint_hash, e.id, 'default', l.expires_at
        FROM push_leases l JOIN events e ON e.community_id = l.community_id;
    "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let jobs: HashMap<uuid::Uuid, uuid::Uuid> = sqlx::query_as::<_, (uuid::Uuid, uuid::Uuid)>(
        "SELECT id, community_id FROM push_wake_outbox",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .collect();
    let (seen, mut received) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        axum::serve(
            listener,
            Router::new()
                .route("/deliver", post(accept))
                .with_state(seen),
        )
        .into_future(),
    );
    let mut state = crate::state::tests::test_state_with_database_pool(pool).await;
    let config = Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().config).unwrap();
    config.push_enabled = true;
    config.push_gateway_delivery_url = Some(format!("http://{address}/deliver").parse().unwrap());
    let started = Instant::now();
    let worker = run_delivery_worker(state.clone());
    let observe = async {
        let mut order = Vec::new();
        for _ in 0..81 {
            let id = received.recv().await.unwrap();
            order.push(jobs[&id]);
        }
        order
    };
    let order = tokio::select! {
        _ = worker => panic!("worker exited early"),
        result = tokio::time::timeout(Duration::from_secs(20), observe) => result.expect("deliver every community"),
    };
    state.begin_shutdown();
    server.abort();
    let hot: uuid::Uuid = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    let last: uuid::Uuid = "00000000-0000-0000-0000-000000000065".parse().unwrap();
    assert_eq!(order[..16], [hot; 16]);
    assert_eq!(
        order[79], last,
        "later discovery page progresses in the first sweep"
    );
    assert_eq!(
        order[80], hot,
        "busy community is revisited only after the full sweep"
    );
    eprintln!(
        "81 deliveries across 65 ready / 1,065 total communities: {:?}",
        started.elapsed()
    );
}

/// A mention wake for someone outside a listed channel reaches the gateway
/// only while they pass the connection gate and the channel stays listed.
/// Mutations: drop `channel_authorizes_wake` from `deliver_one`, swap it for
/// `is_member`, drop its admission check, or ignore any admission setting → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn nonmember_mention_wakes_reach_the_gateway_only_for_admitted_readers() {
    use crate::handlers::group_state_postgres_tests::{create_channel, http_auth};
    use crate::handlers::ingest::ingest_event;
    use axum::{extract::State, routing::post, Json, Router};
    use nostr::{EventBuilder, Kind, Tag};
    use std::{collections::HashMap, future::IntoFuture};
    use tokio::sync::mpsc;

    async fn accept(
        State(seen): State<mpsc::UnboundedSender<uuid::Uuid>>,
        Json(body): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        seen.send(body["request_id"].as_str().unwrap().parse().unwrap())
            .unwrap();
        Json(serde_json::json!({"status": "accepted"}))
    }

    let (seen, mut received) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        axum::serve(
            listener,
            Router::new()
                .route("/deliver", post(accept))
                .with_state(seen),
        )
        .into_future(),
    );
    let mut state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let config = Arc::make_mut(&mut Arc::get_mut(&mut state).expect("unshared state").config);
    config.push_gateway_delivery_url = Some(format!("http://{address}/deliver").parse().unwrap());
    config.require_relay_membership = true;
    config.pubkey_allowlist_enabled = true;
    config.allow_nip_oa_auth = false;

    let host = format!("push-gate-{}.local", uuid::Uuid::new_v4().simple());
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .expect("ensure community")
        .id;
    let tenant = buzz_core::TenantContext::resolved(community, &host);
    let owner = nostr::Keys::generate();
    let [admitted, banned, removed, not_allowlisted, agent] =
        std::array::from_fn(|_| nostr::Keys::generate());
    for (keys, allowlisted) in [
        (&owner, true),
        (&admitted, true),
        (&banned, true),
        (&removed, true),
        (&not_allowlisted, false),
    ] {
        assert!(
            state
                .db
                .add_relay_member(
                    Scope::Home(community),
                    &keys.public_key().to_hex(),
                    "member",
                    None,
                    &state.relay_keypair,
                )
                .await
                .expect("add relay member")
                .outcome
        );
        if allowlisted {
            sqlx::query("INSERT INTO pubkey_allowlist (community_id, pubkey) VALUES ($1, $2)")
                .bind(community.as_uuid())
                .bind(keys.public_key().to_bytes().as_slice())
                .execute(state.db.pool())
                .await
                .expect("allowlist");
        }
    }
    // An allowlisted agent whose owner is a member, while owner membership is off.
    sqlx::query("INSERT INTO pubkey_allowlist (community_id, pubkey) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(agent.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("allowlist agent");
    sqlx::query(
        "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) \
         VALUES ($1, $3, NULL), ($1, $2, $3) \
         ON CONFLICT (community_id, pubkey) DO UPDATE \
         SET agent_owner_pubkey = EXCLUDED.agent_owner_pubkey",
    )
    .bind(community.as_uuid())
    .bind(agent.public_key().to_bytes().as_slice())
    .bind(owner.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("record agent owner");
    state
        .db
        .ban_community_member(
            Scope::Home(community),
            &banned.public_key().to_bytes(),
            &owner.public_key().to_bytes(),
            None,
            None,
        )
        .await
        .expect("ban");
    assert!(matches!(
        state
            .db
            .remove_relay_member(
                Scope::Home(community),
                &removed.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .expect("remove from community")
            .outcome,
        buzz_db::relay_members::RemoveResult::Removed
    ));

    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let outsiders = [&admitted, &banned, &removed, &not_allowlisted, &agent];
    for (source, keys) in (1u8..).zip(outsiders) {
        assert_eq!(
            buzz_db::push::replace_active_lease(
                state.db.pool(),
                community,
                &keys.public_key().to_bytes(),
                "phone",
                buzz_db::push::LeaseVersion {
                    source_event_id: &[source; 32],
                    source_created_at: 10,
                    generation: 1,
                    expires_at: i64::MAX / 2,
                },
                // The outbox is unique per endpoint and event, so each lease gets its own.
                buzz_db::push::ActiveLease {
                    endpoint_hash: &keys.public_key().to_bytes(),
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &serde_json::json!([]),
                    skip_aware: false,
                    groups: false,
                },
            )
            .await
            .expect("activate lease"),
            buzz_db::push::ReplaceLeaseOutcome::Accepted
        );
    }

    // One mention of every outsider, queued for each as the matcher would.
    let deliver = |content: &'static str, authors: Vec<&nostr::Keys>| {
        let state = state.clone();
        let authors: Vec<Vec<u8>> = authors
            .into_iter()
            .map(|keys| keys.public_key().to_bytes().to_vec())
            .collect();
        let tenant = tenant.clone();
        let owner = owner.clone();
        let mentioned: Vec<nostr::PublicKey> =
            outsiders.iter().map(|keys| keys.public_key()).collect();
        async move {
            let mut event = EventBuilder::new(Kind::Custom(9), content)
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap());
            for key in mentioned {
                event = event.tag(Tag::public_key(key));
            }
            let event = event.sign_with_keys(&owner).unwrap();
            let ingested = ingest_event(&state, &tenant, event.clone(), http_auth(&owner))
                .await
                .expect("ingest mention");
            assert!(ingested.accepted, "{}", ingested.message);
            let mut queued = HashMap::new();
            for author in authors {
                let id: uuid::Uuid = sqlx::query_scalar(
                    "INSERT INTO push_wake_outbox (community_id, author, installation_id, \
                         lease_generation, endpoint_hash, event_id, class, expires_at) \
                     VALUES ($1, $2, 'phone', 1, $3, $4, 'default', $5) RETURNING id",
                )
                .bind(community.as_uuid())
                .bind(&author)
                .bind(&author)
                .bind(event.id.as_bytes().as_slice())
                .bind(i64::MAX / 2)
                .fetch_one(state.db.pool())
                .await
                .expect("queue wake");
                queued.insert(id, author);
            }
            let claimed = state
                .db
                .claim_due_push_wakes(
                    buzz_db::Scope::Community(community),
                    10,
                    Utc::now() + TimeDelta::seconds(60),
                )
                .await
                .expect("claim wakes");
            assert_eq!(claimed.len(), queued.len(), "every queued wake is claimed");
            let http = reqwest::Client::new();
            for wake in claimed {
                deliver_one(&state, &http, wake).await;
            }
            queued
        }
    };

    let queued = deliver("hello", outsiders.to_vec()).await;
    let mut sent = Vec::new();
    while let Ok(id) = received.try_recv() {
        sent.push(queued[&id].clone());
    }
    assert_eq!(
        sent,
        vec![admitted.public_key().to_bytes().to_vec()],
        "only the outsider who still passes the connection gate is woken"
    );

    let flip = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["visibility", "private"]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    let flipped = ingest_event(&state, &tenant, flip, http_auth(&owner))
        .await
        .expect("make private");
    assert!(flipped.accepted, "{}", flipped.message);
    deliver("hello again", vec![&admitted]).await;
    assert!(
        received.try_recv().is_err(),
        "a channel that turned private sends nothing"
    );

    state.begin_shutdown();
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn channel_member_wakes_follow_the_connection_gate() {
    use crate::handlers::group_state_postgres_tests::{create_channel, http_auth};
    use crate::handlers::ingest::ingest_event;
    use axum::{extract::State, routing::post, Json, Router};
    use nostr::{EventBuilder, Kind, Tag};
    use std::future::IntoFuture;
    use tokio::sync::mpsc;

    async fn accept(
        State(seen): State<mpsc::UnboundedSender<uuid::Uuid>>,
        Json(body): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        seen.send(body["request_id"].as_str().unwrap().parse().unwrap())
            .unwrap();
        Json(serde_json::json!({"status": "accepted"}))
    }

    let (seen, mut received) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        axum::serve(
            listener,
            Router::new()
                .route("/deliver", post(accept))
                .with_state(seen),
        )
        .into_future(),
    );
    let mut state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let config = Arc::make_mut(&mut Arc::get_mut(&mut state).expect("unshared state").config);
    config.push_gateway_delivery_url = Some(format!("http://{address}/deliver").parse().unwrap());
    config.require_relay_membership = false;

    let host = format!("push-close-{}.local", uuid::Uuid::new_v4().simple());
    let owner = nostr::Keys::generate();
    let buzz_db::CreateCommunityWithOwnerResult::Created(created) = state
        .db
        .create_community_with_owner(Scope::Fleet, &host, &owner.public_key().to_hex(), &owner)
        .await
        .expect("create community")
        .outcome
    else {
        panic!("community")
    };
    let community = created.id;
    let tenant = buzz_core::TenantContext::resolved(community, &host);
    let [member, stranger, banned] = std::array::from_fn(|_| nostr::Keys::generate());
    assert!(
        state
            .db
            .add_relay_member(
                Scope::Home(community),
                &member.public_key().to_hex(),
                "member",
                None,
                &owner,
            )
            .await
            .expect("add relay member")
            .outcome
    );
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    for (source, keys) in [(1u8, &member), (2, &stranger), (3, &banned)] {
        buzz_db::channel_members::add_member(
            state.db.pool(),
            community,
            channel,
            keys.public_key().as_bytes(),
            buzz_db::channel_members::MemberRole::Member,
            Some(owner.public_key().as_bytes()),
        )
        .await
        .expect("join channel");
        assert_eq!(
            buzz_db::push::replace_active_lease(
                state.db.pool(),
                community,
                &keys.public_key().to_bytes(),
                "phone",
                buzz_db::push::LeaseVersion {
                    source_event_id: &[source; 32],
                    source_created_at: 10,
                    generation: 1,
                    expires_at: i64::MAX / 2,
                },
                buzz_db::push::ActiveLease {
                    endpoint_hash: &keys.public_key().to_bytes(),
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &serde_json::json!([]),
                    skip_aware: false,
                    groups: false,
                },
            )
            .await
            .expect("activate lease"),
            buzz_db::push::ReplaceLeaseOutcome::Accepted
        );
    }

    state
        .db
        .ban_community_member(
            Scope::Home(community),
            &banned.public_key().to_bytes(),
            &owner.public_key().to_bytes(),
            None,
            None,
        )
        .await
        .expect("ban");

    // Queue a wake for each lease, as the matcher would, deliver them, and
    // return who reached the gateway.
    let http = reqwest::Client::new();
    let mut deliver = async |content: &str| {
        let event = EventBuilder::new(Kind::Custom(9), content)
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        let ingested = ingest_event(&state, &tenant, event.clone(), http_auth(&owner))
            .await
            .expect("ingest");
        assert!(ingested.accepted, "{}", ingested.message);
        let mut queued = std::collections::HashMap::new();
        for keys in [&member, &stranger, &banned] {
            let id: uuid::Uuid = sqlx::query_scalar(
                "INSERT INTO push_wake_outbox (community_id, author, installation_id, \
                     lease_generation, endpoint_hash, event_id, class, expires_at) \
                 VALUES ($1, $2, 'phone', 1, $2, $3, 'default', $4) RETURNING id",
            )
            .bind(community.as_uuid())
            .bind(keys.public_key().to_bytes().as_slice())
            .bind(event.id.as_bytes().as_slice())
            .bind(i64::MAX / 2)
            .fetch_one(state.db.pool())
            .await
            .expect("queue wake");
            queued.insert(id, keys.public_key());
        }
        let claimed = state
            .db
            .claim_due_push_wakes(
                Scope::Community(community),
                10,
                Utc::now() + TimeDelta::seconds(60),
            )
            .await
            .expect("claim wakes");
        assert_eq!(claimed.len(), 3);
        for wake in claimed {
            deliver_one(&state, &http, wake).await;
        }
        let mut sent = Vec::new();
        while let Ok(id) = received.try_recv() {
            sent.push(queued[&id]);
        }
        sent.sort();
        sent
    };

    // Open: a banned channel member gets no wake.
    let mut open = vec![member.public_key(), stranger.public_key()];
    open.sort();
    assert_eq!(deliver("while open").await, open);

    // The stranger keeps its channel membership and lease across the close,
    // and only the rostered member is still woken.
    assert!(matches!(
        state
            .db
            .set_community_require_relay_membership(Scope::Home(community), &host, true)
            .await
            .expect("close"),
        buzz_db::community_auth::MembershipPolicyOutcome::Applied { .. }
    ));
    assert_eq!(deliver("after close").await, vec![member.public_key()]);

    state.begin_shutdown();
    server.abort();
}

/// Everything the claim-budget tests share: a mentionable group `team` and an
/// open channel `stream`; `member` is in the stream, `grouped` and `outsider`
/// have opted-in leases, and only `grouped` is in the group. `event_id` is a
/// message in the stream that tags the group; `dm_event_id` is a separate
/// message in a DM between the owner and `member`. A mock gateway reports each
/// request id it accepts.
struct GroupDelivery {
    state: Arc<crate::state::AppState>,
    community: buzz_core::CommunityId,
    event_id: Vec<u8>,
    dm_event_id: Vec<u8>,
    grouped: Vec<u8>,
    outsider: Vec<u8>,
    member: Vec<u8>,
    received: tokio::sync::mpsc::UnboundedReceiver<uuid::Uuid>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl GroupDelivery {
    async fn new() -> Self {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, http_auth, make_group,
        };
        use crate::handlers::ingest::ingest_event;
        use axum::{extract::State, routing::post, Json, Router};
        use nostr::{EventBuilder, Kind, Tag};
        use std::future::IntoFuture;

        async fn accept(
            State(seen): State<tokio::sync::mpsc::UnboundedSender<uuid::Uuid>>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            seen.send(body["request_id"].as_str().unwrap().parse().unwrap())
                .unwrap();
            Json(serde_json::json!({"status": "accepted"}))
        }
        let (seen, received) = tokio::sync::mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            axum::serve(
                listener,
                Router::new()
                    .route("/deliver", post(accept))
                    .with_state(seen),
            )
            .into_future(),
        );
        let mut state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let config = Arc::make_mut(&mut Arc::get_mut(&mut state).expect("unshared state").config);
        config.push_gateway_delivery_url =
            Some(format!("http://{address}/deliver").parse().unwrap());
        config.mentionable_groups = true;
        let host = format!("push-budget-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let [grouped, outsider, member] = std::array::from_fn(|_| nostr::Keys::generate());
        let stream = create_channel(&state, &tenant, &owner, &[]).await;
        let team = make_group(&state, &tenant, &owner, &[&grouped]).await;
        edit_channel(&state, &tenant, &owner, team, &[&["mentionable", "true"]])
            .await
            .expect("mentionable");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(community.as_uuid())
        .bind(stream)
        .bind(member.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("join stream");
        for (source, keys, opted_in) in [
            (1u8, &grouped, true),
            (2, &outsider, true),
            (3, &member, false),
        ] {
            let subscription = serde_json::json!([{
                "filter": {"kinds": [9]}, "class": "default",
                "groups": opted_in, "suppress": {"p_tags_max": 20},
            }]);
            assert_eq!(
                buzz_db::push::replace_active_lease(
                    state.db.pool(),
                    community,
                    &keys.public_key().to_bytes(),
                    "phone",
                    buzz_db::push::LeaseVersion {
                        source_event_id: &[source; 32],
                        source_created_at: 10,
                        generation: 1,
                        expires_at: i64::MAX / 2,
                    },
                    buzz_db::push::ActiveLease {
                        endpoint_hash: &keys.public_key().to_bytes(),
                        endpoint_grant: "opaque-grant",
                        max_class: "default",
                        subscriptions: &subscription,
                        groups: opted_in,
                        skip_aware: false,
                    },
                )
                .await
                .expect("activate lease"),
                buzz_db::push::ReplaceLeaseOutcome::Accepted
            );
        }
        // The message tags the group; the stream is listed, so a group member
        // outside it is woken, and only through the group read.
        let event = EventBuilder::new(Kind::Custom(9), "hello team")
            .tag(Tag::parse(["h", &stream.to_string()]).unwrap())
            .tag(Tag::parse(["g", &team.to_string()]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        let ingested = ingest_event(&state, &tenant, event.clone(), http_auth(&owner))
            .await
            .expect("ingest");
        assert!(ingested.accepted, "{}", ingested.message);
        // A real DM between the owner and `member`, with its own message: a
        // wake there is authorized by DM membership and needs no group check.
        let dm = create_channel(
            &state,
            &tenant,
            &owner,
            &[
                &["channel_type", "dm"],
                &["p", &member.public_key().to_hex()],
            ],
        )
        .await;
        let dm_message = EventBuilder::new(Kind::Custom(9), "hello in private")
            .tag(Tag::parse(["h", &dm.to_string()]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        let ingested = ingest_event(&state, &tenant, dm_message.clone(), http_auth(&owner))
            .await
            .expect("ingest DM message");
        assert!(ingested.accepted, "{}", ingested.message);
        Self {
            state,
            community,
            event_id: event.id.as_bytes().to_vec(),
            dm_event_id: dm_message.id.as_bytes().to_vec(),
            grouped: grouped.public_key().to_bytes().to_vec(),
            outsider: outsider.public_key().to_bytes().to_vec(),
            member: member.public_key().to_bytes().to_vec(),
            received,
            server,
        }
    }

    /// Queue a wake for `author` on the group-tagging stream message.
    async fn queue(&self, author: &[u8]) -> uuid::Uuid {
        self.queue_for(author, &self.event_id).await
    }

    /// Queue a wake for `member` on the message in their DM.
    async fn queue_dm(&self) -> uuid::Uuid {
        self.queue_for(&self.member, &self.dm_event_id).await
    }

    async fn queue_for(&self, author: &[u8], event_id: &[u8]) -> uuid::Uuid {
        sqlx::query_scalar(
            "INSERT INTO push_wake_outbox (community_id, author, installation_id, \
                 lease_generation, endpoint_hash, event_id, class, expires_at) \
             VALUES ($1, $2, 'phone', 1, $2, $3, 'default', $4) RETURNING id",
        )
        .bind(self.community.as_uuid())
        .bind(author)
        .bind(event_id)
        .bind(i64::MAX / 2)
        .fetch_one(self.state.db.pool())
        .await
        .expect("queue wake")
    }

    async fn claim(&self, limit: i64, lease: TimeDelta) -> Vec<buzz_db::push::ClaimedWake> {
        self.state
            .db
            .claim_due_push_wakes(Scope::Community(self.community), limit, Utc::now() + lease)
            .await
            .expect("claim wakes")
    }

    async fn state_of(&self, wake: uuid::Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM push_wake_outbox WHERE id = $1")
            .bind(wake)
            .fetch_one(self.state.db.pool())
            .await
            .expect("wake state")
    }

    fn stall_group_checks(&self, stall: Option<std::time::Duration>) {
        let mut stalls = GROUP_CHECK_STALLS.lock().unwrap();
        let stalls = stalls.get_or_insert_with(Default::default);
        match stall {
            Some(stall) => stalls.insert(self.community, stall),
            None => stalls.remove(&self.community),
        };
    }

    fn sent(&mut self) -> Vec<uuid::Uuid> {
        std::iter::from_fn(|| self.received.try_recv().ok()).collect()
    }
}

impl Drop for GroupDelivery {
    fn drop(&mut self) {
        self.stall_group_checks(None);
        self.server.abort();
    }
}

/// One claim covers a whole batch, so a DM behind group wakes can find the
/// claim already expired when its turn comes, at the first check, without any
/// single check being slow. It must not be failed as suppressed: the next claim
/// takes it and it is delivered. Expired claims count as attempts but do not
/// stop a wake from being reclaimed: the DM is delivered even with its count
/// past the limit.
/// Mutation: fail the wake on suppression whatever its claim's state, by
/// dropping the `lease_until` guard from `suppress_unsent_wake` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_dm_behind_group_wakes_whose_claim_expired_is_reclaimed_and_delivered() {
    let mut fixture = GroupDelivery::new().await;
    let http = reqwest::Client::new();
    let group_wake = fixture.queue(&fixture.grouped).await;
    let dm = fixture.queue_dm().await;
    let mut claimed = fixture.claim(16, TimeDelta::milliseconds(400)).await;
    // The claim returns its rows in no fixed order; deliver in queue order.
    claimed.sort_by_key(|wake| wake.queued_at);
    assert_eq!(
        claimed.iter().map(|wake| wake.id).collect::<Vec<_>>(),
        vec![group_wake, dm]
    );
    let channel_type: String = sqlx::query_scalar(
        "SELECT channel_type::text FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(fixture.community.as_uuid())
    .bind(claimed[1].channel_id.expect("the DM message has a channel"))
    .fetch_one(fixture.state.db.pool())
    .await
    .expect("DM channel");
    assert_eq!(channel_type, "dm");

    // The group wake ahead of it uses up the shared claim.
    fixture.stall_group_checks(Some(std::time::Duration::from_millis(700)));
    for wake in claimed {
        deliver_one(&fixture.state, &http, wake).await;
    }
    fixture.stall_group_checks(None);
    assert!(fixture.sent().is_empty(), "an expired claim sends nothing");
    assert_eq!(fixture.state_of(dm).await, "sending", "not failed");

    sqlx::query("UPDATE push_wake_outbox SET attempts = $2 WHERE id = $1")
        .bind(dm)
        .bind(MAX_ATTEMPTS)
        .execute(fixture.state.db.pool())
        .await
        .expect("earlier expired claims");
    for wake in fixture.claim(16, TimeDelta::seconds(30)).await {
        deliver_one(&fixture.state, &http, wake).await;
    }
    let mut sent = fixture.sent();
    sent.sort();
    let mut both = vec![group_wake, dm];
    both.sort();
    assert_eq!(sent, both, "each is delivered exactly once");
    assert_eq!(fixture.state_of(dm).await, "delivered");
}

/// A claim that expires while the worker is inside the group check must leave
/// the wake retryable, whether the check then admits the reader or not: the
/// row stays `sending` with an expired lease and another worker reclaims it.
/// Mutations: fail the wake with `fail_push_wake` on suppression, or drop the
/// `lease_until` guard from `suppress_unsent_wake` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_claim_that_expires_during_the_group_check_stays_retryable() {
    let mut fixture = GroupDelivery::new().await;
    let http = reqwest::Client::new();
    fixture.stall_group_checks(Some(std::time::Duration::from_millis(700)));

    // The check admits the reader, but the 400 ms claim is gone by then.
    let admitted = fixture.queue(&fixture.grouped).await;
    for wake in fixture.claim(1, TimeDelta::milliseconds(400)).await {
        deliver_one(&fixture.state, &http, wake).await;
    }
    assert!(fixture.sent().is_empty(), "an expired claim sends nothing");
    assert_eq!(fixture.state_of(admitted).await, "sending");
    fixture.stall_group_checks(None);
    for wake in fixture.claim(1, TimeDelta::seconds(30)).await {
        assert_eq!(wake.id, admitted, "another worker reclaims it");
        deliver_one(&fixture.state, &http, wake).await;
    }
    assert_eq!(fixture.sent(), vec![admitted]);
    assert_eq!(fixture.state_of(admitted).await, "delivered");

    // The check refuses the reader (not in the group), and the claim expires
    // while it runs: still not failed. Reclaimed with a live claim it is.
    fixture.stall_group_checks(Some(std::time::Duration::from_millis(700)));
    let refused = fixture.queue(&fixture.outsider).await;
    for wake in fixture.claim(1, TimeDelta::milliseconds(400)).await {
        deliver_one(&fixture.state, &http, wake).await;
    }
    assert!(fixture.sent().is_empty());
    assert_eq!(fixture.state_of(refused).await, "sending");
    fixture.stall_group_checks(None);
    for wake in fixture.claim(1, TimeDelta::seconds(30)).await {
        assert_eq!(wake.id, refused);
        deliver_one(&fixture.state, &http, wake).await;
    }
    assert!(fixture.sent().is_empty(), "the reader is still refused");
    assert_eq!(fixture.state_of(refused).await, "failed");
}
