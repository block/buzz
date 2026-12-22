//! Read-time access to Git metadata through the relay's public request paths.

use std::sync::Arc;

use buzz_core::{StoredEvent, TenantContext};
use buzz_db::Scope;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use uuid::Uuid;

use super::group_state_postgres_tests::{
    community, create_channel, http_auth, req_event_ids, state, test_conn,
};
use super::ingest::{ingest_event, HttpAuthMethod, IngestAuth};
use crate::state::AppState;

fn signed(keys: &Keys, kind: u16, content: &str, tags: &[&[&str]], at: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        )
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(keys)
        .unwrap()
}

async fn announce(
    state: &AppState,
    tenant: &TenantContext,
    owner: &Keys,
    name: &str,
    binding: Option<Uuid>,
    at: u64,
) -> StoredEvent {
    let channel = binding.map(|id| id.to_string());
    let name_tag = ["d", name];
    let mut tags: Vec<&[&str]> = vec![&name_tag];
    let binding_tag = ["buzz-channel", channel.as_deref().unwrap_or_default()];
    if binding.is_some() {
        tags.push(&binding_tag);
    }
    let announcement = signed(owner, 30617, "", &tags, at);
    let announced = state
        .db
        .store_git_repo_announcement(
            tenant.community(),
            &announcement,
            name,
            binding,
            100,
            super::side_effects::initial_ref_state(state, tenant, &owner.public_key(), name),
        )
        .await
        .expect("store announcement");
    assert!(announced.inserted);
    announced.event
}

async fn count(state: &Arc<AppState>, tenant: &TenantContext, reader: &Keys, filter: Value) -> u64 {
    let (conn, mut rx) = test_conn(tenant, reader);
    super::count::handle_count(
        "c".into(),
        vec![serde_json::from_value(filter).unwrap()],
        conn,
        state.clone(),
    )
    .await;
    let axum::extract::ws::Message::Text(text) = rx.try_recv().expect("COUNT reply") else {
        panic!("expected a text frame");
    };
    let data: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(data[0], "COUNT");
    data[2]["count"].as_u64().expect("count")
}

async fn bridge(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    path: &str,
    filter: Value,
) -> Value {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let request = Request::post(path)
        .header("host", tenant.host())
        .header("x-pubkey", reader.public_key().to_hex())
        .header("content-type", "application/json")
        .body(Body::from(json!([filter]).to_string()))
        .unwrap();
    let response = crate::router::build_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 32_768)
        .await
        .unwrap();
    assert!(
        status.is_success(),
        "{status}: {}",
        String::from_utf8_lossy(&body)
    );
    serde_json::from_slice(&body).unwrap()
}

fn subscribe(
    state: &AppState,
    tenant: &TenantContext,
    reader: &Keys,
    event: &Event,
) -> tokio::sync::mpsc::Receiver<axum::extract::ws::Message> {
    let conn_id = Uuid::new_v4();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let cancel = tokio_util::sync::CancellationToken::new();
    state.conn_manager.register(
        conn_id,
        tx,
        tokio::sync::mpsc::channel(4).0,
        tokio::sync::mpsc::channel(1).0,
        None,
        cancel.clone(),
        tenant.community(),
        Arc::new(std::sync::atomic::AtomicU8::new(0)),
        Arc::new(tokio::sync::Mutex::new(Default::default())),
        3,
        crate::state::CommunityConnectionControl::new(cancel),
    );
    state
        .conn_manager
        .set_authenticated_pubkey(conn_id, reader.public_key().to_bytes().to_vec());
    state.sub_registry.register_scoped(
        tenant.community(),
        conn_id,
        "git".into(),
        vec![nostr::Filter::new().id(event.id)],
        None,
    );
    rx
}

fn expect_delivery(
    rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    event: &Event,
) {
    let axum::extract::ws::Message::Text(text) = rx.try_recv().expect("live event") else {
        panic!("expected a text frame");
    };
    let data: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(data[0], "EVENT");
    assert_eq!(data[2]["id"], event.id.to_hex());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip34_visibility_follows_current_binding() {
    let state = state_with_ingest_limits().await;
    let tenant = community(&state, "nip34-visibility").await;
    let owner = Keys::generate();
    let reader = Keys::generate();
    let outsider = Keys::generate();
    let private = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    let public = create_channel(&state, &tenant, &owner, &[]).await;
    let channel_scope = Scope::Channel(tenant.community(), private);
    let owner_bytes = owner.public_key().to_bytes();
    let reader_bytes = reader.public_key().to_bytes();
    state
        .db
        .put_member(
            channel_scope.clone(),
            &reader_bytes,
            Some(buzz_db::channel::MemberRole::Member),
            Some(&owner_bytes),
        )
        .await
        .unwrap();
    let at = Timestamp::now().as_secs() - 5;
    let coord = format!("30617:{}:private", owner.public_key().to_hex());
    let issue = signed(&outsider, 1621, "seamtoken", &[&["a", &coord]], at);
    let early_ack = ingest_event(&state, &tenant, issue.clone(), http_auth(&outsider))
        .await
        .unwrap();
    let issue_id = issue.id.to_hex();
    let filter = json!({"ids": [issue_id]});
    assert_eq!(
        req_event_ids(&state, &tenant, &outsider, filter.clone()).await,
        std::slice::from_ref(&issue_id)
    );

    let stored_issue = StoredEvent::new(issue.clone(), None);
    let mut outsider_rx = subscribe(&state, &tenant, &outsider, &issue);
    let mut reader_rx = subscribe(&state, &tenant, &reader, &issue);
    let mut owner_rx = subscribe(&state, &tenant, &owner, &issue);
    super::event::fan_out_event_to_local_subscribers(&state, tenant.community(), &stored_issue)
        .await;
    for rx in [&mut outsider_rx, &mut reader_rx, &mut owner_rx] {
        expect_delivery(rx, &issue);
    }

    let public_coord = format!("30617:{}:public", owner.public_key().to_hex());
    let public_issue = signed(
        &outsider,
        1621,
        "public control",
        &[&["a", &public_coord]],
        at,
    );
    let public_id = public_issue.id.to_hex();
    ingest_event(&state, &tenant, public_issue, http_auth(&outsider))
        .await
        .unwrap();
    assert_eq!(
        req_event_ids(&state, &tenant, &outsider, json!({"ids": [public_id]})).await,
        std::slice::from_ref(&public_id)
    );

    let private_announcement =
        announce(&state, &tenant, &owner, "private", Some(private), at + 2).await;
    let public_announcement =
        announce(&state, &tenant, &owner, "public", Some(public), at + 1).await;
    let unbound = announce(&state, &tenant, &owner, "unbound", None, at).await;
    let announcement_id = private_announcement.event.id.to_hex();
    assert!(
        req_event_ids(
            &state,
            &tenant,
            &outsider,
            json!({"ids": [announcement_id]})
        )
        .await
        .is_empty(),
        "private metadata requires an active repo channel membership"
    );
    assert!(
        req_event_ids(&state, &tenant, &outsider, filter.clone())
            .await
            .is_empty(),
        "the previously stored issue follows the private binding"
    );
    assert_eq!(
        req_event_ids(&state, &tenant, &reader, filter.clone()).await,
        std::slice::from_ref(&issue_id)
    );
    assert_eq!(
        count(&state, &tenant, &outsider, json!({"kinds": [1621]})).await,
        1
    );
    assert_eq!(
        count(&state, &tenant, &reader, json!({"kinds": [1621]})).await,
        2
    );
    assert_eq!(
        req_event_ids(&state, &tenant, &outsider, json!({"ids": [public_id]})).await,
        [public_id]
    );
    super::event::fan_out_event_to_local_subscribers(&state, tenant.community(), &stored_issue)
        .await;
    assert!(outsider_rx.try_recv().is_err());
    expect_delivery(&mut reader_rx, &issue);
    expect_delivery(&mut owner_rx, &issue);

    let status = signed(
        &owner,
        1630,
        "rooted status",
        &[&["e", &issue_id, "", "root"], &["a", &coord]],
        at,
    );
    let conflicting_status = signed(
        &owner,
        1630,
        "conflicting status",
        &[&["e", &issue_id, "", "root"], &["a", &public_coord]],
        at,
    );
    for event in [&status, &conflicting_status] {
        state
            .db
            .insert_event(Scope::Home(tenant.community()), event)
            .await
            .unwrap();
    }
    let status_filter = json!({"ids": [status.id.to_hex(), conflicting_status.id.to_hex()]});
    assert!(
        req_event_ids(&state, &tenant, &outsider, status_filter.clone())
            .await
            .is_empty()
    );
    assert_eq!(
        req_event_ids(&state, &tenant, &reader, status_filter).await,
        [status.id.to_hex()],
        "a member sees the consistent status and neither reader sees the conflicting status"
    );

    let relay_state = signed(&state.relay_keypair, 30618, "", &[&["d", "private"]], at);
    let relay_state_id = relay_state.id.to_hex();
    state
        .db
        .insert_event(Scope::Home(tenant.community()), &relay_state)
        .await
        .unwrap();
    let state_filter = json!({"ids": [relay_state_id]});
    assert!(
        req_event_ids(&state, &tenant, &outsider, state_filter.clone())
            .await
            .is_empty()
    );
    assert_eq!(
        req_event_ids(&state, &tenant, &reader, state_filter).await,
        [relay_state_id]
    );
    assert_eq!(
        bridge(&state, &tenant, &outsider, "/query", filter.clone()).await,
        json!([])
    );
    assert_eq!(
        bridge(&state, &tenant, &reader, "/query", filter.clone()).await,
        json!([issue])
    );
    assert_eq!(
        bridge(
            &state,
            &tenant,
            &outsider,
            "/count",
            json!({"kinds": [1621]})
        )
        .await,
        json!({"count": 1})
    );

    let visible_announcements = [
        public_announcement.event.id.to_hex(),
        unbound.event.id.to_hex(),
    ];
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &outsider,
            json!({"kinds": [30617], "limit": 2})
        )
        .await,
        visible_announcements
    );
    let foreign_coord = format!("30617:{}:foreign", owner.public_key().to_hex());
    let foreign = signed(&outsider, 1621, "seamtoken", &[&["a", &foreign_coord]], at);
    let foreign_id = foreign.id.to_hex();
    let foreign_ack = ingest_event(&state, &tenant, foreign, http_auth(&outsider))
        .await
        .unwrap();
    let private_issue = signed(&outsider, 1621, "seamtoken", &[&["a", &coord]], at + 1);
    let private_ack = ingest_event(&state, &tenant, private_issue, http_auth(&outsider))
        .await
        .unwrap();
    assert_eq!(
        (private_ack.accepted, &private_ack.message),
        (early_ack.accepted, &early_ack.message)
    );
    assert_eq!(
        (private_ack.accepted, &private_ack.message),
        (foreign_ack.accepted, &foreign_ack.message)
    );
    assert_eq!(
        req_event_ids(&state, &tenant, &outsider, json!({"ids": [foreign_id]})).await,
        std::slice::from_ref(&foreign_id)
    );
    // A full candidate page ranks ahead of the visible hit.
    for sequence in 0..100 {
        let ranked = signed(
            &owner,
            1621,
            &format!("seamtoken seamtoken seamtoken {sequence}"),
            &[&["a", &coord]],
            at + 2,
        );
        state
            .db
            .insert_event(Scope::Home(tenant.community()), &ranked)
            .await
            .unwrap();
    }
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &outsider,
            json!({"kinds": [1621], "search": "seamtoken", "limit": 1})
        )
        .await,
        std::slice::from_ref(&foreign_id)
    );

    let result = bridge(
        &state,
        &tenant,
        &outsider,
        "/query",
        json!({
            "kinds": [1621], "search": "seamtoken", "limit": 1,
        }),
    )
    .await;
    assert_eq!(result.as_array().unwrap().len(), 1);
    assert_eq!(result[0]["id"], foreign_id);

    state
        .db
        .remove_member(channel_scope, &reader_bytes, &owner_bytes)
        .await
        .unwrap();
    super::event::deliver_pubsub_event(
        &state,
        tenant.community(),
        &stored_issue,
        crate::subscription::FanoutRoute::Channel,
    )
    .await;
    assert!(reader_rx.try_recv().is_err());
    expect_delivery(&mut owner_rx, &issue);
    assert!(req_event_ids(&state, &tenant, &reader, filter.clone())
        .await
        .is_empty());
    assert_eq!(
        req_event_ids(&state, &tenant, &owner, filter).await,
        [issue_id]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip34_credential_scope_is_per_session() {
    use crate::connection::AuthState;

    let state = state().await;
    let tenant = community(&state, "nip34-credential-scope").await;
    let same_member = Keys::generate();
    let repo_channel =
        create_channel(&state, &tenant, &same_member, &[&["visibility", "private"]]).await;
    let other_channel =
        create_channel(&state, &tenant, &same_member, &[&["visibility", "private"]]).await;
    let announcement = announce(
        &state,
        &tenant,
        &same_member,
        "scoped",
        Some(repo_channel),
        Timestamp::now().as_secs(),
    )
    .await;
    let id = announcement.event.id;
    let filter = nostr::Filter::new().id(id);
    let mut sessions = Vec::new();
    for (channel, expect_visible) in [(repo_channel, true), (other_channel, false)] {
        let (conn, mut rx) = test_conn(&tenant, &same_member);
        if let AuthState::Authenticated(auth) = &mut *conn.auth_state.lock().unwrap() {
            auth.channel_ids = Some(vec![channel]);
        }
        state.conn_manager.register(
            conn.conn_id,
            conn.send_tx.clone(),
            conn.ctrl_tx.clone(),
            conn.terminal_ctrl_tx.clone(),
            None,
            conn.cancel.clone(),
            tenant.community(),
            conn.backpressure_count.clone(),
            conn.subscriptions.clone(),
            conn.grace_limit,
            conn.community_control.clone(),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn.conn_id, same_member.public_key().to_bytes().to_vec());
        super::req::handle_req(
            "git".into(),
            vec![filter.clone()],
            vec![None],
            conn.clone(),
            state.clone(),
        )
        .await;
        let mut delivered = false;
        loop {
            let axum::extract::ws::Message::Text(frame) = rx.try_recv().expect("history reply")
            else {
                panic!("expected a text frame");
            };
            let frame: Value = serde_json::from_str(&frame).unwrap();
            match frame[0].as_str() {
                Some("EVENT") => {
                    assert_eq!(frame[2]["id"], id.to_hex());
                    delivered = true;
                }
                Some("EOSE") => break,
                kind => panic!("unexpected history reply {kind:?}: {frame}"),
            }
        }
        assert_eq!(
            delivered, expect_visible,
            "history must follow the session credential"
        );

        super::count::handle_count("c".into(), vec![filter.clone()], conn, state.clone()).await;
        let axum::extract::ws::Message::Text(frame) = rx.try_recv().expect("COUNT reply") else {
            panic!("expected a text frame");
        };
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame[0], "COUNT");
        assert_eq!(frame[2]["count"], u64::from(expect_visible));
        sessions.push((rx, expect_visible));
    }

    super::event::fan_out_event_to_local_subscribers(&state, tenant.community(), &announcement)
        .await;
    for (rx, expect_visible) in &mut sessions {
        if *expect_visible {
            expect_delivery(rx, &announcement.event);
        } else {
            assert!(
                rx.try_recv().is_err(),
                "restricted session received private metadata"
            );
        }
    }
}

async fn state_with_ingest_limits() -> Arc<AppState> {
    let mut app = (*state().await).clone();
    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
    let redis = buzz_pubsub::redis_connection(&redis_url).expect("Redis pool");
    app.admission_rate_limiter = Arc::new(buzz_pubsub::rate_limiter::RedisRateLimiter::new(redis));
    Arc::new(app)
}

async fn publish(state: &Arc<AppState>, tenant: &TenantContext, author: &Keys, event: &Event) {
    let auth = IngestAuth::Http {
        pubkey: author.public_key(),
        scopes: vec![
            buzz_auth::Scope::ReposWrite,
            buzz_auth::Scope::MessagesWrite,
        ],
        auth_method: HttpAuthMethod::Nip98,
        issuer: None,
    };
    let result = ingest_event(state, tenant, event.clone(), auth)
        .await
        .expect("ingest signed event");
    assert!(result.accepted, "{}", result.message);
}

async fn assert_metadata_audience(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    member: &Keys,
    outsider: &Keys,
    event: &Event,
    search_term: Option<&str>,
) {
    let id = event.id.to_hex();
    let filter = json!({"ids": [id]});
    assert_eq!(
        req_event_ids(state, tenant, member, filter.clone()).await,
        std::slice::from_ref(&id)
    );
    assert!(req_event_ids(state, tenant, outsider, filter.clone())
        .await
        .is_empty());
    assert_eq!(count(state, tenant, member, filter.clone()).await, 1);
    assert_eq!(count(state, tenant, outsider, filter.clone()).await, 0);
    assert_eq!(
        bridge(state, tenant, member, "/query", filter.clone()).await,
        json!([event])
    );
    assert_eq!(
        bridge(state, tenant, outsider, "/query", filter).await,
        json!([])
    );

    if let Some(term) = search_term {
        let filter = json!({"kinds": [event.kind.as_u16()], "search": term});
        assert_eq!(
            req_event_ids(state, tenant, member, filter.clone()).await,
            std::slice::from_ref(&id)
        );
        assert!(req_event_ids(state, tenant, outsider, filter.clone())
            .await
            .is_empty());
        assert_eq!(
            bridge(state, tenant, member, "/query", filter.clone()).await,
            json!([event])
        );
        assert_eq!(
            bridge(state, tenant, outsider, "/query", filter).await,
            json!([])
        );
    }

    let mut member_rx = subscribe(state, tenant, member, event);
    let mut outsider_rx = subscribe(state, tenant, outsider, event);
    let stored = StoredEvent::new(event.clone(), None);
    super::event::fan_out_event_to_local_subscribers(state, tenant.community(), &stored).await;
    expect_delivery(&mut member_rx, event);
    assert!(outsider_rx.try_recv().is_err());
    super::event::deliver_pubsub_event(
        state,
        tenant.community(),
        &stored,
        crate::subscription::FanoutRoute::Channel,
    )
    .await;
    expect_delivery(&mut member_rx, event);
    assert!(outsider_rx.try_recv().is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip34_patch_series_inherits_repository_audience() {
    let state = state_with_ingest_limits().await;
    let tenant = community(&state, "nip34-series").await;
    let member = Keys::generate();
    let outsider = Keys::generate();
    let channel = create_channel(&state, &tenant, &member, &[&["visibility", "private"]]).await;
    let at = Timestamp::now().as_secs() - 30;
    let announcement = signed(
        &member,
        30617,
        "",
        &[&["d", "series"], &["buzz-channel", &channel.to_string()]],
        at,
    );
    publish(&state, &tenant, &member, &announcement).await;
    let coordinate = format!("30617:{}:series", member.public_key().to_hex());
    let root = signed(
        &member,
        1617,
        "fixture root",
        &[&["a", &coordinate]],
        at + 1,
    );
    publish(&state, &tenant, &member, &root).await;
    let review = signed(
        &member,
        1617,
        "fixture middle",
        &[&["e", &root.id.to_hex(), "", "reply"]],
        at + 2,
    );
    publish(&state, &tenant, &member, &review).await;
    let tip = signed(
        &member,
        1617,
        "seriesfixture",
        &[&["e", &review.id.to_hex(), "", "reply"]],
        at + 3,
    );
    publish(&state, &tenant, &member, &tip).await;
    assert_metadata_audience(
        &state,
        &tenant,
        &member,
        &outsider,
        &tip,
        Some("seriesfixture"),
    )
    .await;

    let missing = Keys::generate().public_key().to_hex();
    let unresolved = signed(
        &member,
        1617,
        "unresolved fixture",
        &[&["e", &missing]],
        at + 4,
    );
    publish(&state, &tenant, &member, &unresolved).await;
    assert!(
        req_event_ids(
            &state,
            &tenant,
            &member,
            json!({"ids": [unresolved.id.to_hex()]}),
        )
        .await
        .is_empty(),
        "a missing ancestor grants no visibility"
    );

    let ordinary = signed(&member, 1, "ordinaryvisibilityfixture", &[], at + 4);
    publish(&state, &tenant, &member, &ordinary).await;
    let id_filter = json!({"ids": [ordinary.id.to_hex()]});
    let search_filter = json!({"kinds": [1], "search": "ordinaryvisibilityfixture"});
    for reader in [&member, &outsider] {
        for filter in [&id_filter, &search_filter] {
            assert_eq!(
                req_event_ids(&state, &tenant, reader, filter.clone()).await,
                [ordinary.id.to_hex()]
            );
            assert_eq!(
                bridge(&state, &tenant, reader, "/query", filter.clone()).await,
                json!([ordinary])
            );
        }
        assert_eq!(count(&state, &tenant, reader, id_filter.clone()).await, 1);
    }
    let mut member_live = subscribe(&state, &tenant, &member, &ordinary);
    let mut outsider_live = subscribe(&state, &tenant, &outsider, &ordinary);
    let stored = StoredEvent::new(ordinary.clone(), None);
    super::event::fan_out_event_to_local_subscribers(&state, tenant.community(), &stored).await;
    expect_delivery(&mut member_live, &ordinary);
    expect_delivery(&mut outsider_live, &ordinary);
    super::event::deliver_pubsub_event(
        &state,
        tenant.community(),
        &stored,
        crate::subscription::FanoutRoute::Channel,
    )
    .await;
    expect_delivery(&mut member_live, &ordinary);
    expect_delivery(&mut outsider_live, &ordinary);

    let reply = signed(
        &member,
        1,
        "patchreplyvisibilityfixture",
        &[&["e", &tip.id.to_hex()]],
        at + 4,
    );
    publish(&state, &tenant, &member, &reply).await;
    assert_metadata_audience(
        &state,
        &tenant,
        &member,
        &outsider,
        &reply,
        Some("patchreplyvisibilityfixture"),
    )
    .await;

    // Use insert_event to extend the series without hitting the relay admission rate limiter.
    let mut series = vec![root.id, review.id, tip.id];
    while series.len() < 129 {
        let ancestor = series.last().unwrap();
        let patch = signed(
            &member,
            1617,
            "bounded fixture",
            &[&["e", &ancestor.to_hex(), "", "reply"]],
            at + 5,
        );
        assert!(
            state
                .db
                .insert_event(Scope::Home(tenant.community()), &patch)
                .await
                .unwrap()
                .1
        );
        series.push(patch.id);
    }

    let read = async |reader: &Keys, nodes: usize| {
        req_event_ids(
            &state,
            &tenant,
            reader,
            json!({"ids": [series[nodes - 1].to_hex()]}),
        )
        .await
    };
    assert_eq!(read(&member, 129).await, [series[128].to_hex()]);
    assert!(read(&outsider, 129).await.is_empty());

    // Simulate historical patches by clearing only this series' insert-time stamps.
    let clear_stamps = async |range: std::ops::Range<usize>| {
        let ids: Vec<_> = series[range]
            .iter()
            .map(|id| id.to_bytes().to_vec())
            .collect();
        let updated = sqlx::query(
            "UPDATE events SET repo_coordinate = NULL \
             WHERE community_id = $1 AND id = ANY($2) AND repo_coordinate = $3",
        )
        .bind(tenant.community().as_uuid())
        .bind(&ids)
        .bind(&coordinate)
        .execute(state.db.pool())
        .await
        .unwrap();
        assert_eq!(updated.rows_affected(), ids.len() as u64);
    };
    clear_stamps(3..129).await;
    // The walk stops at the stamped third patch after visiting 127 nodes.
    assert_eq!(read(&member, 129).await, [series[128].to_hex()]);

    clear_stamps(0..3).await;
    assert_eq!(read(&member, 128).await, [series[127].to_hex()]);
    assert!(read(&outsider, 128).await.is_empty());
    assert!(
        read(&member, 129).await.is_empty(),
        "129 unstamped patches exceed the ancestry budget"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip34_mixed_ancestry_waits_for_parents_and_retains_tombstones() {
    let state = state_with_ingest_limits().await;
    let tenant = community(&state, "nip34-mixed-ancestry").await;
    let member = Keys::generate();
    let outsider = Keys::generate();
    let channel = create_channel(&state, &tenant, &member, &[&["visibility", "private"]]).await;
    let at = Timestamp::now().as_secs() - 30;
    let announcement = signed(
        &member,
        30617,
        "",
        &[&["d", "mixed"], &["buzz-channel", &channel.to_string()]],
        at,
    );
    publish(&state, &tenant, &member, &announcement).await;
    let coordinate = format!("30617:{}:mixed", member.public_key().to_hex());
    let root = signed(&member, 1618, "", &[&["a", &coordinate]], at + 1);
    let update = signed(&member, 1619, "", &[&["E", &root.id.to_hex()]], at + 2);
    let status = signed(&member, 1630, "", &[&["e", &update.id.to_hex()]], at + 3);
    let applied = signed(&member, 1631, "", &[&["q", &status.id.to_hex()]], at + 4);
    let tip = signed(
        &member,
        1617,
        "mixedancestryfixture",
        &[&["e", &applied.id.to_hex()]],
        at + 5,
    );
    let mut member_live = subscribe(&state, &tenant, &member, &tip);
    let mut outsider_live = subscribe(&state, &tenant, &outsider, &tip);
    publish(&state, &tenant, &member, &tip).await;
    let stored = StoredEvent::new(tip.clone(), None);
    super::event::fan_out_event_to_local_subscribers(&state, tenant.community(), &stored).await;
    super::event::deliver_pubsub_event(
        &state,
        tenant.community(),
        &stored,
        crate::subscription::FanoutRoute::Channel,
    )
    .await;
    for (reader, live) in [(&member, &mut member_live), (&outsider, &mut outsider_live)] {
        let filter = json!({"ids": [tip.id.to_hex()]});
        assert!(
            live.try_recv().is_err(),
            "unresolved child was delivered live"
        );
        assert!(req_event_ids(&state, &tenant, reader, filter.clone())
            .await
            .is_empty());
        assert_eq!(count(&state, &tenant, reader, filter.clone()).await, 0);
        assert_eq!(
            bridge(&state, &tenant, reader, "/query", filter).await,
            json!([])
        );
    }
    for ancestor in [&applied, &status, &update, &root] {
        publish(&state, &tenant, &member, ancestor).await;
        super::event::fan_out_event_to_local_subscribers(&state, tenant.community(), &stored).await;
        assert!(outsider_live.try_recv().is_err());
        super::event::deliver_pubsub_event(
            &state,
            tenant.community(),
            &stored,
            crate::subscription::FanoutRoute::Channel,
        )
        .await;
        assert!(outsider_live.try_recv().is_err());
    }
    assert_metadata_audience(
        &state,
        &tenant,
        &member,
        &outsider,
        &tip,
        Some("mixedancestryfixture"),
    )
    .await;

    let scope = Scope::Home(tenant.community());
    assert!(state
        .db
        .soft_delete_event_and_update_thread(scope.clone(), root.id.as_bytes(), None, None)
        .await
        .unwrap());
    assert!(state
        .db
        .get_events_by_ids(scope, &[root.id.as_bytes()])
        .await
        .unwrap()
        .is_empty());
    assert_metadata_audience(
        &state,
        &tenant,
        &member,
        &outsider,
        &tip,
        Some("mixedancestryfixture"),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip34_ref_state_keeps_repository_audience_after_rotation() {
    let before = state_with_ingest_limits().await;
    let tenant = community(&before, "nip34-rekey").await;
    let member = Keys::generate();
    let outsider = Keys::generate();
    let private = create_channel(&before, &tenant, &member, &[&["visibility", "private"]]).await;
    let at = Timestamp::now().as_secs() - 30;
    let announcement = signed(
        &member,
        30617,
        "",
        &[&["d", "rotating"], &["buzz-channel", &private.to_string()]],
        at,
    );
    publish(&before, &tenant, &member, &announcement).await;
    let mut states = before
        .db
        .query_events(
            Scope::Home(tenant.community()),
            &buzz_db::EventQuery {
                kinds: Some(vec![30618]),
                d_tag: Some("rotating".into()),
                global_only: true,
                ..buzz_db::EventQuery::for_community(tenant.community())
            },
        )
        .await
        .unwrap();
    assert_eq!(states.len(), 1, "ingest emits one initial ref-state");
    let notice = states.pop().unwrap().event;
    assert_eq!(notice.pubkey, before.relay_keypair.public_key());

    let home = Scope::Home(tenant.community());
    before
        .db
        .reserve_repo_name(home.clone(), "rotating", &member.public_key().to_hex())
        .await
        .unwrap();
    let repo = buzz_core::governance::RepoCoordinate {
        owner: member.public_key().to_hex(),
        name: "rotating".into(),
    };
    assert_eq!(
        before
            .db
            .git_repo_channel(tenant.community(), &repo, Some(private))
            .await
            .unwrap(),
        Some(private)
    );
    // Each application state starts with a fresh signer on the same database.
    drop(before);
    let second = state_with_ingest_limits().await;
    let second_key = second.relay_keypair.public_key();
    assert_ne!(notice.pubkey, second_key);
    assert_metadata_audience(&second, &tenant, &member, &outsider, &notice, None).await;
    drop(second);

    let third = state_with_ingest_limits().await;
    assert_ne!(notice.pubkey, third.relay_keypair.public_key());
    assert_ne!(second_key, third.relay_keypair.public_key());
    assert_metadata_audience(&third, &tenant, &member, &outsider, &notice, None).await;

    // A failed cache seed can release the name after both events commit.
    assert_eq!(
        third
            .db
            .release_repo_name(home, "rotating", &member.public_key().to_hex())
            .await
            .unwrap(),
        1
    );
    assert_metadata_audience(&third, &tenant, &member, &outsider, &notice, None).await;
}
