use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use base64::Engine;
use buzz_db::Scope;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;

fn proof(key: &Keys, host: &str, path: &str, method: &str, body: Option<&[u8]>) -> String {
    let mut tags = vec![
        Tag::parse(["u", &format!("https://{host}{path}")]).unwrap(),
        Tag::parse(["method", method]).unwrap(),
        Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
    ];
    if let Some(body) = body {
        tags.push(Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .sign_with_keys(key)
        .unwrap();
    format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
    )
}

async fn request(
    state: Arc<crate::state::AppState>,
    host: &str,
    path: &str,
    method: &str,
    auth: Option<&str>,
    body: &[u8],
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host);
    if let Some(auth) = auth {
        req = req.header("authorization", auth);
    }
    let response = crate::router::build_router(state)
        .oneshot(req.body(Body::from(body.to_vec())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(
        response.headers().get("cache-control").unwrap(),
        "private, no-store"
    );
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Start a reader's account before any fixture arrival. Nothing counts as
/// unread until an account starts.
async fn start_before_everything(
    state: &crate::state::AppState,
    community: buzz_core::CommunityId,
    key: &Keys,
) {
    sqlx::query(
        "INSERT INTO personal_read_accounts (community_id,actor,started_at)
         VALUES ($1,$2,'1900-01-01T00:00:00Z')",
    )
    .bind(community.as_uuid())
    .bind(key.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_router_signed_url_body_replay_and_actor_boundary() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let config = Arc::make_mut(&mut state.config);
    config.require_auth_token = true;
    config.require_relay_membership = true;
    config.buzz_v1_enabled = true;
    // As `main` does: the API's routes and its background writer.
    buzz_db::activity::set_writer_enabled(true);
    state.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
        state.redis_pool.clone(),
    ));
    let state = Arc::new(state);
    let host = format!("bff-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let other = Keys::generate();
    let path = "/buzz/v1/me/activity?limit=1";
    let auth = proof(&actor, &host, path, "GET", None);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&auth), b"")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for key in [&actor, &other] {
        state
            .db
            .add_relay_member(
                Scope::Home(community),
                &key.public_key().to_hex(),
                "member",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .unwrap();
    }
    assert_eq!(
        request(state.clone(), &host, path, "GET", None, b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let wrong_query = proof(&actor, &host, "/buzz/v1/me/activity?limit=2", "GET", None);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&wrong_query), b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let wrong_host = proof(&actor, "other.invalid", path, "GET", None);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&wrong_host), b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let auth = proof(&actor, &host, path, "GET", None);
    let accepted = request(state.clone(), &host, path, "GET", Some(&auth), b"").await;
    assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&auth), b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    // Parameters are strict: the ones this version does not have are
    // rejected, and `since` is exclusive with paging.
    let id = uuid::Uuid::new_v4();
    for (query, status) in [
        (format!("ids={id}"), StatusCode::BAD_REQUEST),
        ("unread=true".to_owned(), StatusCode::BAD_REQUEST),
        ("since=0.1&limit=1".into(), StatusCode::BAD_REQUEST),
        ("since=0.1&before=abc".into(), StatusCode::BAD_REQUEST),
        ("before=not-a-cursor".into(), StatusCode::BAD_REQUEST),
        ("since=not-a-marker".into(), StatusCode::BAD_REQUEST),
        ("kinds=sidebar".into(), StatusCode::BAD_REQUEST),
        ("limit=501".into(), StatusCode::BAD_REQUEST),
        ("kinds=thread,dm&limit=500".into(), StatusCode::OK),
        ("kinds=mention".into(), StatusCode::BAD_REQUEST),
    ] {
        let path = format!("/buzz/v1/me/activity?{query}");
        let auth = proof(&actor, &host, &path, "GET", None);
        let (got, body) = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(got, status, "{query}: {body}");
        if status == StatusCode::OK {
            assert_eq!(body["rows"], json!([]), "an unjoined id is simply absent");
            assert!(body["next"].is_null());
            assert_eq!(body["reset"], false);
        }
    }
    // The mention feed is its own resource: rows and where they continue.
    for (query, status) in [
        ("", StatusCode::OK),
        ("?limit=500&unread=true", StatusCode::OK),
        ("?since=0.1", StatusCode::BAD_REQUEST),
        ("?kinds=mention", StatusCode::BAD_REQUEST),
        ("?before=not-a-cursor", StatusCode::BAD_REQUEST),
        ("?limit=501", StatusCode::BAD_REQUEST),
    ] {
        let path = format!("/buzz/v1/me/mentions{query}");
        let auth = proof(&actor, &host, &path, "GET", None);
        let (got, body) = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(got, status, "{query}: {body}");
        if status == StatusCode::OK {
            assert_eq!(body, json!({"rows": [], "next": null}));
        }
    }
    let channel = state
        .db
        .create_channel(
            Scope::Home(community),
            "boundary",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &actor.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let event = EventBuilder::new(Kind::Custom(9), "read by one signer only")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    state
        .db
        .insert_event(Scope::Channel(community, channel), &event)
        .await
        .unwrap();
    state
        .db
        .add_member(
            Scope::Channel(community, channel),
            &other.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Member,
            None,
        )
        .await
        .unwrap();
    let write_path = "/buzz/v1/me/read-state";
    let body = serde_json::to_vec(&json!({"intents":[{"type":"mark_through",
        "target":{"channel_id":channel},"message_id":event.id.to_hex()}]}))
    .unwrap();
    let missing_hash = proof(&actor, &host, write_path, "POST", None);
    assert_eq!(
        request(
            state.clone(),
            &host,
            write_path,
            "POST",
            Some(&missing_hash),
            &body
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let wrong_hash = proof(&actor, &host, write_path, "POST", Some(b"{}"));
    assert_eq!(
        request(
            state.clone(),
            &host,
            write_path,
            "POST",
            Some(&wrong_hash),
            &body
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let auth = proof(&actor, &host, write_path, "POST", Some(&body));
    let applied = request(state.clone(), &host, write_path, "POST", Some(&auth), &body).await;
    assert_eq!(applied.0, StatusCode::OK, "{}", applied.1);
    assert_eq!(applied.1["outcomes"][0]["status"], "applied");
    // The frontier belongs to the signer alone.
    let path = "/buzz/v1/me/activity?kinds=channel".to_owned();
    start_before_everything(&state, community, &other).await;
    for (key, unread) in [(&actor, false), (&other, true)] {
        let auth = proof(key, &host, &path, "GET", None);
        let page = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(page.0, StatusCode::OK, "{}", page.1);
        assert_eq!(page.1["rows"][0]["channel_id"], channel.to_string());
        assert_eq!(page.1["rows"][0]["unread"], unread, "{}", page.1);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_batch_outcomes_are_independent_and_return_applied_rows() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).buzz_v1_enabled = true;
    buzz_db::activity::set_writer_enabled(true);
    let state = Arc::new(state);
    let host = format!("bff-batch-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let create = |name: &'static str, owner: &Keys| {
        let (state, owner) = (state.clone(), owner.public_key().to_bytes());
        async move {
            state
                .db
                .create_channel(
                    Scope::Home(community),
                    name,
                    buzz_db::channel::ChannelType::Stream,
                    buzz_db::channel::ChannelVisibility::Open,
                    None,
                    &owner,
                    None,
                )
                .await
                .unwrap()
                .id
        }
    };
    let channel = create("joined", &actor).await;
    // Open, so marking it applies, but never joined.
    let unjoined = create("open, not joined", &Keys::generate()).await;
    let post = |channel| {
        let state = state.clone();
        async move {
            let event = EventBuilder::new(Kind::Custom(9), "read state")
                .sign_with_keys(&Keys::generate())
                .unwrap();
            state
                .db
                .insert_event(Scope::Channel(community, channel), &event)
                .await
                .unwrap();
            (
                event.id.to_hex(),
                event.pubkey.to_hex(),
                event.created_at.as_secs(),
            )
        }
    };
    let ((event, author, created_at), (elsewhere, ..)) =
        (post(channel).await, post(unjoined).await);
    // Arrival time is the relay's clock: read it back rather than guess it.
    let result_at = |body: &Value| body["rows"][0]["at"].clone();
    start_before_everything(&state, community, &actor).await;
    let path = "/buzz/v1/me/activity?kinds=channel".to_owned();
    let auth = proof(&actor, &host, &path, "GET", None);
    let result = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    // The whole row: nothing else is sent. Unread, it is read through the
    // account's start; read, through the message marked.
    let row = |unread: bool| {
        let read_through = if unread {
            json!({"id":null,"at":-2_208_988_800_i64})
        } else {
            json!({"id":event,"at":result_at(&result.1)})
        };
        json!({"kind":"channel","id":channel,"channel_id":channel,
            "at":result_at(&result.1),
            "preview":{"id":event,"pubkey":author,"created_at":created_at,
                "text":"read state"},
            "unread":unread,"state":"default",
            "read_through":read_through,"unread_from":null})
    };
    assert_eq!(result.1["rows"], json!([row(true)]));
    assert_eq!(result.1["removed"], json!([]));
    assert_eq!(
        result.1["totals"],
        json!({"channel":1,"dm":0,"solo":0,"thread":0,"mention":0})
    );
    assert!(result.1["marker"].is_string());
    let write_path = "/buzz/v1/me/read-state";
    let body = serde_json::to_vec(&json!({"intents":[
        {"type":"unknown"},
        {"type":"mark_through","target":{"channel_id":uuid::Uuid::new_v4()},"message_id":event},
        {"type":"mark_through","target":{"channel_id":channel},"message_id":event},
        {"type":"mark_through","target":{"channel_id":channel},"message_id":"not an event id"},
        {"type":"mark_through","target":{"channel_id":channel},"message_id":event},
        {"type":"mark_through","target":{"channel_id":unjoined},"message_id":elsewhere}
    ]}))
    .unwrap();
    let auth = proof(&actor, &host, write_path, "POST", Some(&body));
    let result = request(state.clone(), &host, write_path, "POST", Some(&auth), &body).await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    assert_eq!(
        result.1["outcomes"],
        json!([{"status":"invalid"},{"status":"blocked"},{"status":"applied"},
            {"status":"invalid"},{"status":"applied"},{"status":"applied"}])
    );
    // One updated row per applied channel; the blocked and the unjoined
    // channels have none.
    assert_eq!(result.1["rows"], json!([row(false)]));

    // The other intents: a manual unread, then muting.
    for (intent, unread, state_name) in [
        (
            json!({"type":"mark_unread","target":{"channel_id":channel}}),
            true,
            "default",
        ),
        (
            json!({"type":"set_state","target":{"channel_id":channel},"state":"muted"}),
            false,
            "muted",
        ),
        (
            json!({"type":"set_state","target":{"channel_id":channel},"state":"loud"}),
            false,
            "",
        ),
        // A malformed root is invalid, not blocked, and takes no lock.
        (
            json!({"type":"mark_unread","target":{"channel_id":channel,"root_id":"not a root"}}),
            false,
            "",
        ),
    ] {
        let seq = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT seq FROM personal_read_accounts WHERE community_id=$1 AND actor=$2",
            )
            .bind(community.as_uuid())
            .bind(actor.public_key().to_bytes().as_slice())
            .fetch_one(state.db.pool())
            .await
            .unwrap()
        };
        let before = seq().await;
        let body = serde_json::to_vec(&json!({ "intents": [intent] })).unwrap();
        let auth = proof(&actor, &host, write_path, "POST", Some(&body));
        let result = request(state.clone(), &host, write_path, "POST", Some(&auth), &body).await;
        assert_eq!(result.0, StatusCode::OK, "{}", result.1);
        if state_name.is_empty() {
            assert_eq!(result.1["outcomes"], json!([{"status":"invalid"}]));
            assert_eq!(result.1["rows"], json!([]));
            assert_eq!(seq().await, before, "an invalid intent changes nothing");
            continue;
        }
        assert_eq!(result.1["outcomes"], json!([{"status":"applied"}]));
        assert_eq!(result.1["rows"][0]["unread"], unread, "{}", result.1);
        assert_eq!(result.1["rows"][0]["state"], state_name, "{}", result.1);
    }

    // The removed context read is not served, however well signed.
    let targets = json!([{"target":{"channel_id":channel},"message_ids":[event]}]);
    let targets: String = targets
        .to_string()
        .bytes()
        .map(|b| format!("%{b:02X}"))
        .collect();
    let path = format!("/buzz/v1/me/read-state?targets={targets}");
    let response = crate::router::build_router(state.clone())
        .oneshot(
            Request::builder()
                .uri(&path)
                .header("host", &host)
                .header("authorization", proof(&actor, &host, &path, "GET", None))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::OK);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_write_revocation_is_terminal_before_persistence() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let config = Arc::make_mut(&mut state.config);
    config.buzz_v1_enabled = true;
    buzz_db::activity::set_writer_enabled(true);
    config.require_relay_membership = true;
    let state = Arc::new(state);
    let host = format!("bff-revocation-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    state
        .db
        .add_relay_member(
            Scope::Home(community),
            &actor.public_key().to_hex(),
            "member",
            None,
            &nostr::Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .unwrap();
    let channel = state
        .db
        .create_channel(
            Scope::Home(community),
            "revocation",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &actor.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let event = EventBuilder::new(Kind::Custom(9), "markable before revoke")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    state
        .db
        .insert_event(Scope::Channel(community, channel), &event)
        .await
        .unwrap();
    let intent = buzz_db::personal_read::ReadIntent::MarkThrough {
        target: buzz_db::personal_read::ReadTarget {
            channel_id: channel,
            root_id: None,
        },
        message_id: event.id.to_hex(),
    };
    let path = "/buzz/v1/me/read-state";
    let body = &serde_json::to_vec(&json!({"intents":[intent]})).unwrap()[..];
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("host", host.parse().unwrap());
    headers.insert(
        "authorization",
        proof(&actor, &host, path, "POST", Some(body))
            .parse()
            .unwrap(),
    );
    let principal = super::auth::authorize(
        &state,
        &crate::access::AccessSlot::default(),
        &headers,
        &path.parse().unwrap(),
        "POST",
        Some(body),
    )
    .await
    .ok()
    .expect("admitted before revoke");
    state
        .db
        .remove_relay_member(
            Scope::Home(community),
            &actor.public_key().to_hex(),
            &nostr::Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .unwrap();
    // Exercise the same per-item function the batch handler uses after admission.
    let result = super::handlers::write_intent(&state, &headers, &principal, &intent).await;
    assert_eq!(result, (json!({"status":"blocked"}), false, false));
    // The message's author gets a row of their own from the background
    // writer; only the denied actor's matters here.
    let persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_accounts WHERE community_id=$1 AND actor=$2",
    )
    .bind(community.as_uuid())
    .bind(actor.public_key().to_bytes().as_slice())
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(persisted, 0, "denied intent must not persist");
}

/// The `buzz-v1-` names in a NIP-11 document's `supported_extensions`.
fn buzz_v1_extensions(doc: &Value) -> Vec<&str> {
    doc["supported_extensions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| name.starts_with("buzz-v1-"))
        .collect()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_discovery_is_host_bound_and_opt_in() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let host = format!("bff-discovery-{}.local", uuid::Uuid::new_v4());
    fixture
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap();
    // The signal is listed only where `buzz_v1` is served, and only once its
    // own flag is on. `(false, true)` cannot come from the environment (the
    // flag is ignored while v1 is off); it pins that the listing sits inside
    // the served block rather than trusting the flag alone.
    for (enabled, signal) in [(false, false), (true, false), (true, true), (false, true)] {
        let mut state = (*fixture).clone();
        let config = Arc::make_mut(&mut state.config);
        config.buzz_v1_enabled = enabled;
        config.buzz_v1_read_state_signal_enabled = signal;
        config.buzz_v1_retention_seconds = 1234;
        let state = Arc::new(state);
        for known_host in [true, false] {
            let request_host = if known_host {
                host.as_str()
            } else {
                "unknown.invalid"
            };
            for path in ["/", "/info"] {
                let response = crate::router::build_router(state.clone())
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header("host", request_host)
                            .header("accept", "application/nostr+json")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                if !known_host {
                    assert_eq!(response.status(), StatusCode::NOT_FOUND);
                    assert_eq!(
                        response.headers()[axum::http::header::CACHE_CONTROL],
                        "no-store"
                    );
                    continue;
                }
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                let doc: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    doc.get("buzz_v1").is_some(),
                    enabled && known_host,
                    "enabled={enabled} known_host={known_host} path={path}"
                );
                // A `buzz-v1-` extension names an addition to version 2, so it
                // is listed only where `buzz_v1` is served. Thread follows are
                // listed wherever it is; the read-state signal also needs its
                // own flag.
                let mut expected = Vec::new();
                if enabled {
                    expected.push("buzz-v1-thread-follow");
                    expected.push("buzz-v1-carry-state");
                    expected.push("buzz-v1-follow-sync");
                }
                if enabled && signal {
                    expected.push("buzz-v1-read-state-signal");
                }
                assert_eq!(
                    buzz_v1_extensions(&doc),
                    expected,
                    "enabled={enabled} signal={signal} path={path}"
                );
                if enabled && known_host {
                    // Exactly these fields: context and thread-cap limits are
                    // gone. Additions to version 2 are named in
                    // `supported_extensions`, not in this object.
                    assert_eq!(
                        doc["buzz_v1"],
                        json!({"version":2,"base_path":"/buzz/v1","retention_seconds":1234,
                            "max_rows":500,"max_intents":100,
                            "eligible_kinds":[9, 40002, 45001, 45003]})
                    );
                }
            }
        }
        // Disabled means unmounted: indistinguishable from a path that never existed.
        let mut statuses = Vec::new();
        for path in ["/buzz/v1/me/activity", "/buzz/v1-never-existed"] {
            let request = Request::builder().uri(path).header("host", host.as_str());
            let response = crate::router::build_router(state.clone())
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            statuses.push(response.status());
        }
        assert_eq!(statuses[0] == statuses[1], !enabled, "{statuses:?}");
    }
}

// Pins Off parity under NIP-FI Shadow. These error bodies carry a per-request
// id, so they cannot ride the router's byte-for-byte Shadow rows: Shadow keeps
// Off's status and code and leaves exactly one verdict.
// Mutation: binding the tenant without `bind_tenant` leaves the unseeded row
// with no record; answering a failed proof with the NIP-FI response whenever
// the mode is not Off changes the seeded row's code.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_shadow_matches_off() {
    use crate::nip_fi_core::tests::ScriptedVerifier;
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    for (seeded, status, code) in [
        (false, StatusCode::NOT_FOUND, "not_found"),
        (true, StatusCode::UNAUTHORIZED, "unauthorized"),
    ] {
        let host = format!("bff-shadow-{}.local", uuid::Uuid::new_v4());
        if seeded {
            fixture
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .unwrap();
        }
        for (mode, records) in [
            (buzz_auth::NipFiMode::Off, 0),
            (buzz_auth::NipFiMode::Shadow, 1),
        ] {
            let mut state = (*fixture).clone();
            let config = Arc::make_mut(&mut state.config);
            config.buzz_v1_enabled = true;
            buzz_db::activity::set_writer_enabled(true);
            config.nip_fi.mode = mode;
            config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
                &format!("https://{host}"),
                &["https://issuer.test"],
            );
            state.nip_fi_verifier = Some(Arc::new(ScriptedVerifier::new(Ok(Some(
                Keys::generate().public_key(),
            )))));
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            // An assertion the guard accepts, and no NIP-98 proof.
            let req = Request::get("/buzz/v1/me/activity")
                .header("host", &host)
                .header(buzz_auth::CLIENT_ATTACHED_HEADER, "Bearer a.b.c")
                .body(Body::empty())
                .unwrap();
            let response = crate::router::build_router(Arc::new(state))
                .oneshot(req)
                .await
                .unwrap();
            let got = response.status();
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let recorded: u64 = snapshotter
                .snapshot()
                .into_vec()
                .iter()
                .filter(|(key, ..)| key.key().name() == "buzz_nip_fi_shadow_total")
                .map(|(.., value)| match value {
                    metrics_util::debugging::DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum();
            assert_eq!(
                (got, &body["error"]["code"], recorded),
                (status, &json!(code), records),
                "seeded={seeded} {mode:?}"
            );
        }
    }
}

// Exercise the real signed HTTP ingest path, including deletion side effects,
// rather than directly tombstoning an event in the database.
async fn signed_activity_deletion(deletion_kind: u16) {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let config = Arc::make_mut(&mut state.config);
    config.require_auth_token = true;
    config.require_relay_membership = true;
    config.buzz_v1_enabled = true;
    buzz_db::activity::set_writer_enabled(true);
    let state = Arc::new(state);
    let host = format!("bff-deletion-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let admin = Keys::generate();
    let author = Keys::generate();
    let reader = Keys::generate();
    for key in [&admin, &author, &reader] {
        state
            .db
            .add_relay_member(
                Scope::Home(community),
                &key.public_key().to_hex(),
                "member",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .unwrap();
    }
    let channel = state
        .db
        .create_channel(
            Scope::Home(community),
            "deletion",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &admin.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    for key in [&author, &reader] {
        state
            .db
            .add_member(
                Scope::Channel(community, channel),
                &key.public_key().to_bytes(),
                buzz_db::channel::MemberRole::Member,
                None,
            )
            .await
            .unwrap();
    }
    // Addressed to the reader, so its mention count pins the exact number.
    let message = EventBuilder::new(Kind::Custom(9), "unread message to delete")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(reader.public_key()),
        ])
        .sign_with_keys(&author)
        .unwrap();
    let mut tags = vec![Tag::parse(["e", &message.id.to_hex()]).unwrap()];
    let signer = if deletion_kind == 5 {
        &author
    } else {
        tags.push(Tag::parse(["h", &channel.to_string()]).unwrap());
        &admin
    };
    let deletion = EventBuilder::new(Kind::Custom(deletion_kind), "")
        .tags(tags)
        .sign_with_keys(signer)
        .unwrap();
    let path = "/buzz/v1/me/activity?kinds=channel".to_owned();
    start_before_everything(&state, community, &reader).await;
    for (event, key, count) in [(&message, &author, 1), (&deletion, signer, 0)] {
        let body = serde_json::to_vec(event).unwrap();
        let auth = proof(key, &host, "/events", "POST", Some(&body));
        // /events has a different response contract from the accessory helper.
        let response = crate::router::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/events")
                    .header("host", &host)
                    .header("authorization", auth)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["accepted"], true, "{result}");
        assert_eq!(result["event_id"], event.id.to_hex(), "{result}");

        // This distinct member never writes a frontier. Reads alone must not
        // erase unread state; only the accepted signed deletion changes it.
        let auth = proof(&reader, &host, &path, "GET", None);
        let (status, activity) =
            request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(status, StatusCode::OK, "{activity}");
        let channels = activity["rows"].as_array().unwrap();
        assert_eq!(channels.len(), 1, "{activity}");
        assert_eq!(channels[0]["channel_id"], channel.to_string());
        assert_eq!(
            (&channels[0]["unread"], &activity["totals"]["mention"]),
            (&json!(count == 1), &json!(count)),
            "kind {deletion_kind}, after kind {}: {activity}",
            event.kind.as_u16()
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_signed_kind5_deletion_clears_another_readers_unread_count() {
    signed_activity_deletion(5).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_signed_kind9005_deletion_clears_another_readers_unread_count() {
    signed_activity_deletion(9005).await;
}

/// A reply for agents only earns no attention, end to end: signed messages
/// go in through `POST /events` (ingest, thread metadata, mentions and the
/// background writer), and the person reads `/buzz/v1` over HTTP. The thread
/// row stays on the answer, and the quiet tag is no mention.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_a_reply_for_agents_only_earns_no_attention() {
    let f = Accessory::new().await;
    start_before_everything(&f.state, f.community, &f.actor).await;
    f.join(&f.other).await;
    let h = Tag::parse(["h", &f.channel.to_string()]).unwrap();
    let root = EventBuilder::new(Kind::Custom(9), "a question")
        .tag(h.clone())
        .sign_with_keys(&f.actor)
        .unwrap();
    f.publish(&root, &f.actor).await;
    // Replies from another member that answer the root and tag the person.
    let reply = |text: &str, quiet: bool| {
        let mut builder = EventBuilder::new(Kind::Custom(9), text)
            .tag(h.clone())
            .tag(Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap())
            .tag(Tag::public_key(f.actor.public_key()));
        if quiet {
            builder = builder.tag(Tag::parse(["audience", "agents"]).unwrap());
        }
        builder.sign_with_keys(&f.other).unwrap()
    };
    let answer = reply("an answer", false);
    f.publish(&answer, &f.other).await;
    f.publish(&reply("agent status", true), &f.other).await;

    let thread = |page: &Value| {
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == root.id.to_hex())
            .cloned()
            .unwrap_or_else(|| panic!("thread row: {page}"))
    };
    let page = f.get("/buzz/v1/me/activity?kinds=thread").await;
    assert_eq!(thread(&page)["preview"]["text"], "an answer", "{page}");
    // The answer tagged me; the quiet reply did too, and is no mention.
    assert_eq!(page["totals"]["mention"], 1, "{page}");
    assert_eq!(f.unread_mentions().await, [answer.id.to_hex()]);
}

/// Following a thread over the wire: `set_follow` lists a thread the person
/// never took part in, and its row says `follow: "followed"` beside state
/// `default`; unfollowed it shows `muted` and no `follow`. A channel target
/// or an unknown follow is invalid, and changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_set_follow_round_trip() {
    let f = Accessory::new().await;
    start_before_everything(&f.state, f.community, &f.actor).await;
    f.join(&f.other).await;
    let h = Tag::parse(["h", &f.channel.to_string()]).unwrap();
    let root = EventBuilder::new(Kind::Custom(9), "their topic")
        .tag(h.clone())
        .sign_with_keys(&f.other)
        .unwrap();
    f.publish(&root, &f.other).await;
    let aside = EventBuilder::new(Kind::Custom(9), "thinking aloud")
        .tag(h)
        .tag(Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap())
        .sign_with_keys(&f.other)
        .unwrap();
    f.publish(&aside, &f.other).await;
    let threads = || f.get("/buzz/v1/me/activity?kinds=thread");
    assert_eq!(threads().await["rows"], json!([]));

    let target = json!({"channel_id": f.channel, "root_id": root.id.to_hex()});
    let follow = |follow: &str| json!({"type":"set_follow","target":target,"follow":follow});
    let result = f
        .write(json!([
            follow("followed"),
            {"type":"set_follow","target":{"channel_id": f.channel},"follow":"followed"},
            follow("loud"),
        ]))
        .await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"},{"status":"invalid"},{"status":"invalid"}]),
        "{result}"
    );
    let page = threads().await;
    let row = &page["rows"][0];
    assert_eq!(row["id"], root.id.to_hex(), "{page}");
    assert_eq!(
        (&row["unread"], &row["state"], &row["follow"]),
        (&json!(true), &json!("default"), &json!("followed")),
        "{page}"
    );
    assert_eq!(page["totals"]["thread"], 1, "{page}");

    let result = f.write(json!([follow("unfollowed")])).await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"}]),
        "{result}"
    );
    let page = threads().await;
    let row = &page["rows"][0];
    assert_eq!(
        (&row["unread"], &row["state"]),
        (&json!(false), &json!("muted"))
    );
    assert!(row.get("follow").is_none(), "{page}");
}

/// `buzz-v1-follow-sync` over the wire: a dated follow of a message with no
/// reply is answered with what the thread is now, and read back by
/// `GET /me/follows`, whose `next` continues; an older choice changes nothing
/// and says so.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_dated_follows_read_back() {
    let f = Accessory::new().await;
    f.join(&f.other).await;
    let root = f.post("no reply yet", 10, false).await;
    let empty = f.get("/buzz/v1/me/follows").await;
    assert_eq!(
        empty,
        json!({"follows":[],"next":0,"more":false,"reset":false})
    );
    let target = json!({"channel_id": f.channel, "root_id": root});
    let follow = |follow: &str, at: u64| json!({"type":"set_follow","target":target,"follow":follow,"at":at});
    let stands = |follow: &str, at: u64| json!([{"channel_id": f.channel, "root_id": root, "follow": follow, "at": at}]);
    let (older, newer) = (f.base, f.base + 20);
    let result = f.write(json!([follow("unfollowed", newer)])).await;
    assert_eq!(result["rows"], json!([]), "{result}");
    assert_eq!(result["follows"], stands("unfollowed", newer), "{result}");
    let result = f.write(json!([follow("followed", older)])).await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(result["follows"], stands("unfollowed", newer), "{result}");

    let page = f.get("/buzz/v1/me/follows").await;
    assert_eq!(page["follows"], stands("unfollowed", newer), "{page}");
    let next = page["next"].as_i64().expect("next");
    let path = format!("/buzz/v1/me/follows?after={next}&limit=1");
    assert_eq!(f.get(&path).await["follows"], json!([]));
    sqlx::query(
        "UPDATE channel_members SET sync_modified_at = sync_modified_at - interval '1 hour' \
         WHERE community_id = $1",
    )
    .bind(f.community.as_uuid())
    .execute(f.state.db.pool())
    .await
    .expect("age membership");
    let activity = f.get("/buzz/v1/me/activity").await;
    assert!(activity.get("follow_changes").is_none(), "{activity}");
    let m0 = activity["marker"].as_str().expect("marker");
    let result = f.write(json!([follow("followed", newer + 1)])).await;
    assert_eq!(result["follows"], stands("followed", newer + 1), "{result}");
    let s1 = f.get(&format!("/buzz/v1/me/activity?since={m0}")).await;
    assert_eq!(s1["follow_changes"]["changed"], json!(true), "{s1}");
    assert_eq!(s1["follow_changes"]["after"], json!(next), "{s1}");
    assert_eq!(f.get(&path).await["follows"], stands("followed", newer + 1));
    assert_eq!(
        f.get("/buzz/v1/me/follows?after=999999").await["reset"],
        true
    );

    // Other writes carry no follows, leave `follow_changes.changed` false, and
    // a bad query is refused.
    let m1 = s1["marker"].as_str().expect("m1");
    let mark = json!({"type":"mark_through","target":{"channel_id": f.channel},"message_id":root});
    assert!(f.write(json!([mark])).await.get("follows").is_none());
    let s2 = f.get(&format!("/buzz/v1/me/activity?since={m1}")).await;
    assert_eq!(s2["follow_changes"]["changed"], json!(false), "{s2}");
    assert!(
        s2["follow_changes"]["next"].as_i64() > s2["follow_changes"]["after"].as_i64(),
        "{s2}"
    );
    for query in ["after=-1", "limit=0", "limit=501", "roots=a"] {
        let path = format!("/buzz/v1/me/follows?{query}");
        let auth = proof(&f.actor, &f.host, &path, "GET", None);
        let (status, _) = request(f.state.clone(), &f.host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
}

/// Reading a reply broadcast to the channel in its thread reads the
/// conversation it heads, and the write returns the conversation row too.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_a_thread_read_returns_the_conversation_it_read() {
    let f = Accessory::new().await;
    start_before_everything(&f.state, f.community, &f.actor).await;
    f.join(&f.other).await;
    let h = Tag::parse(["h", &f.channel.to_string()]).unwrap();
    let root = EventBuilder::new(Kind::Custom(9), "topic")
        .tag(h.clone())
        .sign_with_keys(&f.other)
        .unwrap();
    f.publish(&root, &f.other).await;
    let also = EventBuilder::new(Kind::Custom(9), "also to channel")
        .tag(h)
        .tag(Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap())
        .tag(Tag::parse(["broadcast", "1"]).unwrap())
        .sign_with_keys(&f.other)
        .unwrap();
    f.publish(&also, &f.other).await;
    let channel = f.channel.to_string();
    let conversation = |body: &Value| {
        body["rows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == channel).cloned())
    };
    let list = f.get("/buzz/v1/me/activity").await;
    assert_eq!(
        conversation(&list).expect("listed")["unread"],
        true,
        "{list}"
    );

    let target = json!({"channel_id": f.channel, "root_id": root.id.to_hex()});
    let result = f
        .write(json!([{"type":"mark_through","target":target,"message_id":also.id.to_hex()}]))
        .await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"}]),
        "{result}"
    );
    let row = conversation(&result).expect("conversation returned");
    assert_eq!(row["preview"]["id"], also.id.to_hex(), "{result}");
    assert_eq!(row["unread"], false, "{result}");
}

/// In a DM an unfollow is `invalid` over the wire: it would be stored as a
/// mute, and an unfollow never silences a DM. A follow is still applied.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_set_follow_refuses_a_dm_unfollow() {
    let f = Accessory::new().await;
    start_before_everything(&f.state, f.community, &f.actor).await;
    let db = &f.state.db;
    let dm = db
        .create_channel(
            Scope::Home(f.community),
            "a dm",
            buzz_db::channel::ChannelType::Dm,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &f.actor.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let asked = EventBuilder::new(Kind::Custom(9), "a question")
        .tag(Tag::parse(["h", &dm.to_string()]).unwrap())
        .sign_with_keys(&f.actor)
        .unwrap();
    db.insert_event(Scope::Channel(f.community, dm), &asked)
        .await
        .unwrap();
    let target = json!({"channel_id": dm, "root_id": asked.id.to_hex()});
    let result = f
        .write(json!([
            {"type":"set_follow","target":target,"follow":"unfollowed"},
            {"type":"set_follow","target":target,"follow":"followed"},
        ]))
        .await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"invalid"},{"status":"applied"}]),
        "{result}"
    );
}

/// Pages continue from `next`, a `since` read returns what changed after its
/// marker, and the mention feed pages and narrows to unread, all through the
/// signed HTTP routes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_cursors_markers_and_the_mention_feed_round_trip() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).buzz_v1_enabled = true;
    buzz_db::activity::set_writer_enabled(true);
    let state = Arc::new(state);
    let host = format!("bff-pages-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let other = Keys::generate();
    let mut channels = Vec::new();
    for name in ["first", "second", "third"] {
        let channel = state
            .db
            .create_channel(
                Scope::Home(community),
                name,
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                &actor.public_key().to_bytes(),
                None,
            )
            .await
            .unwrap()
            .id;
        channels.push(channel);
    }
    start_before_everything(&state, community, &actor).await;
    let base = nostr::Timestamp::now().as_secs() - 600;
    let mut offset = 0;
    let mut post = |channel: uuid::Uuid, tagged: bool| {
        offset += 1;
        let state = state.clone();
        let mut tags = vec![Tag::parse(["h", &channel.to_string()]).unwrap()];
        if tagged {
            tags.push(Tag::public_key(actor.public_key()));
        }
        let event = EventBuilder::new(Kind::Custom(9), "page")
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(base + offset))
            .sign_with_keys(&other)
            .unwrap();
        async move {
            state
                .db
                .insert_event(Scope::Channel(community, channel), &event)
                .await
                .unwrap();
            state
                .db
                .insert_mentions(Scope::Channel(community, channel), &event)
                .await
                .unwrap();
            event.id.to_hex()
        }
    };
    // One message per channel, oldest first, the last two tagging the actor.
    let mut tagged = Vec::new();
    for (i, &channel) in channels.iter().enumerate() {
        let id = post(channel, i > 0).await;
        if i > 0 {
            tagged.push(id);
        }
    }
    let get = |path: String| {
        let (state, host, auth) = (
            state.clone(),
            host.clone(),
            proof(&actor, &host, &path, "GET", None),
        );
        async move {
            let (status, body) = request(state, &host, &path, "GET", Some(&auth), b"").await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            body
        }
    };
    let ids = |body: &Value| -> Vec<String> {
        body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let channel_ids: Vec<String> = channels.iter().rev().map(|c| c.to_string()).collect();

    // Two pages of the list, newest first, joined by `next`.
    let first = get("/buzz/v1/me/activity?kinds=channel&limit=2".into()).await;
    assert_eq!(ids(&first), channel_ids[..2]);
    let next = first["next"].as_str().unwrap();
    let second = get(format!(
        "/buzz/v1/me/activity?kinds=channel&limit=2&before={next}"
    ))
    .await;
    assert_eq!(ids(&second), channel_ids[2..]);
    assert!(second["next"].is_null(), "{second}");
    assert!(second["totals"].is_null(), "only a first page has totals");

    // A `since` read returns the conversation that changed, now first, with
    // its new preview and fresh totals. (Rows changed within 30 seconds of
    // the marker may come again.)
    let marker = first["marker"].as_str().unwrap();
    let newest = post(channels[0], false).await;
    let since = get(format!("/buzz/v1/me/activity?kinds=channel&since={marker}")).await;
    assert_eq!(since["rows"][0]["id"], channels[0].to_string(), "{since}");
    assert_eq!(since["rows"][0]["preview"]["id"], newest, "{since}");
    assert_eq!(since["totals"]["channel"], 3, "{since}");
    assert_eq!(since["reset"], false, "{since}");
    assert!(since["marker"].is_string() && since["marker"] != first["marker"]);

    // The mention feed, one row a page, then unread only.
    let newest_first: Vec<String> = tagged.iter().rev().cloned().collect();
    let feed = get("/buzz/v1/me/mentions?limit=1".into()).await;
    assert_eq!(ids(&feed), newest_first[..1]);
    let next = feed["next"].as_str().unwrap();
    let rest = get(format!("/buzz/v1/me/mentions?limit=1&before={next}")).await;
    assert_eq!(ids(&rest), newest_first[1..]);
    let unread = get("/buzz/v1/me/mentions?unread=true".into()).await;
    assert_eq!(ids(&unread), newest_first);
    // A cursor of the full feed does not continue the unread one.
    let path = format!("/buzz/v1/me/mentions?unread=true&before={next}");
    let auth = proof(&actor, &host, &path, "GET", None);
    let (status, _) = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Marking the newest tagged channel read takes its mention off the unread feed.
    let write_path = "/buzz/v1/me/read-state";
    let body = serde_json::to_vec(&json!({"intents":[{"type":"mark_through",
        "target":{"channel_id":channels[2]},"message_id":tagged[1]}]}))
    .unwrap();
    let auth = proof(&actor, &host, write_path, "POST", Some(&body));
    let (status, result) =
        request(state.clone(), &host, write_path, "POST", Some(&auth), &body).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(result["rows"][0]["unread"], false, "{result}");
    let unread = get("/buzz/v1/me/mentions?unread=true".into()).await;
    assert_eq!(ids(&unread), newest_first[1..]);
}

/// One person's open channel behind the /buzz/v1 router, with the writer
/// on, for the message intent and carryover round trips.
struct Accessory {
    state: Arc<crate::state::AppState>,
    host: String,
    community: buzz_core::CommunityId,
    channel: uuid::Uuid,
    actor: Keys,
    other: Keys,
    base: u64,
}

impl Accessory {
    async fn new() -> Self {
        Self::with_signal(false).await
    }

    /// As [`Self::new`], with the read-state signal turned `signal`.
    async fn with_signal(signal: bool) -> Self {
        Self::with_options(signal, false).await
    }

    /// As [`Self::new`], with the relay's `mentionable_groups` switch turned
    /// `groups`.
    async fn with_groups(groups: bool) -> Self {
        Self::with_options(false, groups).await
    }

    async fn with_options(signal: bool, groups: bool) -> Self {
        let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mut state = (*fixture).clone();
        let config = Arc::make_mut(&mut state.config);
        config.buzz_v1_enabled = true;
        config.buzz_v1_read_state_signal_enabled = signal;
        config.mentionable_groups = groups;
        buzz_db::activity::set_writer_enabled(true);
        let state = Arc::new(state);
        let host = format!("bff-message-{}.local", uuid::Uuid::new_v4());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let actor = Keys::generate();
        let channel = state
            .db
            .create_channel(
                Scope::Home(community),
                "messages",
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                &actor.public_key().to_bytes(),
                None,
            )
            .await
            .unwrap()
            .id;
        Self {
            state,
            host,
            community,
            channel,
            actor,
            other: Keys::generate(),
            base: nostr::Timestamp::now().as_secs() - 600,
        }
    }

    /// Another member's message, `offset` seconds after the base, tagging
    /// the person when `tagged`. Its id.
    async fn post(&self, text: &str, offset: u64, tagged: bool) -> String {
        let mut tags = vec![Tag::parse(["h", &self.channel.to_string()]).unwrap()];
        if tagged {
            tags.push(Tag::public_key(self.actor.public_key()));
        }
        let event = EventBuilder::new(Kind::Custom(9), text)
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(self.base + offset))
            .sign_with_keys(&self.other)
            .unwrap();
        let db = &self.state.db;
        db.insert_event(Scope::Channel(self.community, self.channel), &event)
            .await
            .unwrap();
        db.insert_mentions(Scope::Channel(self.community, self.channel), &event)
            .await
            .unwrap();
        event.id.to_hex()
    }

    /// Make `key` a member of the channel.
    async fn join(&self, key: &Keys) {
        self.state
            .db
            .add_member(
                Scope::Channel(self.community, self.channel),
                &key.public_key().to_bytes(),
                buzz_db::channel::MemberRole::Member,
                None,
            )
            .await
            .unwrap();
    }

    /// Send a signed event through `POST /events`, as `key`, and wait for
    /// the background activity writer.
    async fn publish(&self, event: &nostr::Event, key: &Keys) {
        let (status, result) = self.submit(event, key).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["accepted"], true, "{result}");
        // The writer is process-wide, shared with other tests: this waits for
        // everything submitted so far, this event included.
        assert!(buzz_db::activity::flush_pending(std::time::Duration::from_secs(5)).await);
    }

    /// Send a signed event through `POST /events`, as `key`: the status and
    /// the answer.
    async fn submit(&self, event: &nostr::Event, key: &Keys) -> (StatusCode, Value) {
        let body = serde_json::to_vec(event).unwrap();
        let auth = proof(key, &self.host, "/events", "POST", Some(&body));
        // /events has a different response contract from the accessory helper.
        let response = crate::router::build_router(self.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/events")
                    .header("host", &self.host)
                    .header("authorization", auth)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn get(&self, path: &str) -> Value {
        let auth = proof(&self.actor, &self.host, path, "GET", None);
        let (status, body) = request(
            self.state.clone(),
            &self.host,
            path,
            "GET",
            Some(&auth),
            b"",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    async fn write(&self, intents: Value) -> Value {
        let path = "/buzz/v1/me/read-state";
        let body = serde_json::to_vec(&json!({ "intents": intents })).unwrap();
        let auth = proof(&self.actor, &self.host, path, "POST", Some(&body));
        let (status, result) = request(
            self.state.clone(),
            &self.host,
            path,
            "POST",
            Some(&auth),
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result
    }

    async fn unread_mentions(&self) -> Vec<String> {
        self.get("/buzz/v1/me/mentions?unread=true").await["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    }
}

/// The NIP-RS carryover over the wire: it flags a conversation the floor
/// made read, names no message, and after a mark in the same batch changes
/// nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_the_carryover_round_trip() {
    let f = Accessory::new().await;
    let old = f.post("before the account", 1, false).await;
    let target = json!({ "channel_id": f.channel });
    let carry = json!({"type":"carry_unread","target":target});

    // The account starts now: what came before is read by the floor.
    let list = f.get("/buzz/v1/me/activity?kinds=channel").await;
    assert_eq!(list["rows"][0]["unread"], false, "{list}");
    assert!(f.unread_mentions().await.is_empty());

    // The carryover flags it, and a retry is harmless. It names no message.
    let result = f
        .write(json!([
            carry,
            carry,
            {"type":"carry_unread","target":target,"message_id":old}
        ]))
        .await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"},{"status":"applied"},{"status":"invalid"}])
    );
    assert_eq!(result["rows"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["rows"][0]["unread"], true, "{result}");
    // A mark later in the same batch closes the carryover: the carry after
    // it is applied and changes nothing, and the row returned is the one
    // after all three.
    let result = f
        .write(json!([
            carry,
            {"type":"mark_through","target":target,"message_id":old},
            carry
        ]))
        .await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"},{"status":"applied"},{"status":"applied"}])
    );
    assert_eq!(result["rows"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["rows"][0]["unread"], false, "{result}");
}

/// The intents a message names over the wire: a mention read with the
/// conversation, unread from a message, and read on its own.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_message_intents_round_trip() {
    let f = Accessory::new().await;
    // The account starts before the messages, so they are unread.
    f.get("/buzz/v1/me/activity?kinds=channel").await;
    let target = json!({ "channel_id": f.channel });

    // A mention, read with the conversation.
    let ping = f.post("for you", 2, true).await;
    let later = f.post("later", 3, false).await;
    assert_eq!(f.unread_mentions().await, [ping.as_str()]);
    let result = f
        .write(json!([
            {"type":"mark_through","target":target,"message_id":later}
        ]))
        .await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert!(f.unread_mentions().await.is_empty());
    // Mark unread from the mention: the conversation and the mention are
    // unread again.
    let result = f
        .write(json!([
            {"type":"mark_unread","target":target,"message_id":ping}
        ]))
        .await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(result["rows"][0]["unread"], true, "{result}");
    assert_eq!(f.unread_mentions().await, [ping.as_str()]);
    // Reading the mention on its own leaves the conversation unread.
    let result = f
        .write(json!([
            {"type":"mark_read","target":target,"message_id":ping}
        ]))
        .await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(result["rows"][0]["unread"], true, "{result}");
    assert!(f.unread_mentions().await.is_empty());
    // mark_read names a message.
    let result = f.write(json!([{"type":"mark_read","target":target}])).await;
    assert_eq!(result["outcomes"], json!([{"status":"invalid"}]));
}

/// One live connection: what the relay sends on it arrives on `rx`.
struct Live {
    conn: Arc<crate::connection::ConnectionState>,
    rx: tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
}

impl Live {
    fn open(f: &Accessory, reader: &Keys) -> Self {
        let tenant = buzz_core::TenantContext::resolved(f.community, &f.host);
        let (conn, rx) =
            crate::handlers::group_state_postgres_tests::live_test_conn(&f.state, &tenant, reader);
        Self { conn, rx }
    }

    /// As [`Self::open`], on another community the relay serves.
    async fn open_elsewhere(f: &Accessory, reader: &Keys) -> Self {
        let host = format!("bff-elsewhere-{}.local", uuid::Uuid::new_v4());
        let community = f
            .state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let (conn, rx) =
            crate::handlers::group_state_postgres_tests::live_test_conn(&f.state, &tenant, reader);
        Self { conn, rx }
    }

    /// The next frame, as soon as it arrives. The bound only fails a test
    /// whose frame never comes; it is not a wait that a passing test spends.
    async fn next(&mut self) -> Value {
        loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(10), self.rx.recv())
                .await
                .expect("a frame within 10s")
                .expect("connection open");
            if let axum::extract::ws::Message::Text(text) = frame {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    /// REQ for read-state signals naming `p`: `Ok` at EOSE, the reason when
    /// the relay closes it.
    async fn subscribe(&mut self, f: &Accessory, p: &Keys) -> Result<(), String> {
        let p = p.public_key().to_hex();
        self.req(f, json!({"kinds":[24260],"#p":[p],"limit":0}))
            .await
    }

    async fn req(&mut self, f: &Accessory, filter: Value) -> Result<(), String> {
        crate::handlers::req::handle_req(
            "signal".into(),
            vec![serde_json::from_value(filter).unwrap()],
            vec![None],
            self.conn.clone(),
            f.state.clone(),
        )
        .await;
        let answer = self.next().await;
        match answer[0].as_str() {
            Some("EOSE") => Ok(()),
            _ => Err(answer[2].as_str().unwrap_or_default().to_owned()),
        }
    }

    /// The events delivered so far. Call it once the sends that could reach
    /// this connection have finished ([`Accessory::signals_sent`]), so the
    /// count is exact and nothing waits for quiet.
    fn delivered(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(frame) = self.rx.try_recv() {
            if let axum::extract::ws::Message::Text(text) = frame {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame[0] == "EVENT" {
                    events.push(frame[2].clone());
                }
            }
        }
        events
    }
}

impl Accessory {
    /// Wait until every signal the relay has spawned so far has been sent.
    async fn signals_sent(&self) {
        let tasks = &self.state.read_state_signal_tasks;
        tasks.close();
        tokio::time::timeout(std::time::Duration::from_secs(10), tasks.wait())
            .await
            .expect("spawned signals did not finish within 10s");
        tasks.reopen();
    }

    /// The signals `live` got, once the sends so far have finished.
    async fn signals(&self, live: &mut Live) -> Vec<Value> {
        self.signals_sent().await;
        live.delivered()
    }
}

/// An unread mention is released only to a current member of its channel,
/// though no row of the page is in it: the person may have been removed since
/// the read. Mutation: recheck only the rows' channels → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn accessory_unread_mentions_are_released_only_to_a_member() {
    use buzz_db::activity::{Page, UnreadMentions};
    let f = Accessory::new().await;
    let principal = super::auth::Principal {
        tenant: buzz_core::TenantContext::resolved(f.community, &f.host),
        actor: f.other.public_key(),
        signed_at: None,
        token_owner: None,
    };
    let release = async || {
        let page = Page {
            unread_mentions: Some(UnreadMentions {
                ids: vec!["ab".repeat(32)],
                after: 0,
                channels: [f.channel].into(),
            }),
            ..Page::default()
        };
        super::handlers::release(&f.state, &Default::default(), &principal, page).await
    };
    assert!(release().await.is_err(), "not a member");
    f.join(&f.other).await;
    assert!(release().await.is_ok(), "a member");
}

/// With the signal flag off, as on every relay until the whole fleet runs the
/// signal code, a committed write publishes nothing, even to a connection that
/// subscribed to it. Mutation: skip the flag check in `signal::spawn` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn accessory_write_signals_no_one_until_the_operator_turns_it_on() {
    let f = Accessory::new().await;
    let mut phone = Live::open(&f, &f.actor);
    phone.subscribe(&f, &f.actor).await.expect("my own signal");
    let message = f.post("hello", 1, false).await;
    let target = json!({ "channel_id": f.channel });
    let mark = json!({"type":"mark_through","target":target,"message_id":message});
    let result = f.write(json!([mark])).await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert!(result.get("signal").is_none(), "none to skip: {result}");
    assert!(f.signals(&mut phone).await.is_empty(), "the flag is off");
}

fn assert_restricted(refused: Result<(), String>, why: &str) {
    assert!(
        refused
            .as_ref()
            .is_err_and(|reason| reason.starts_with("restricted:")),
        "{why}: {refused:?}"
    );
}

/// A write that changes read state sends one read-state signal to each of the
/// writer's connections that asked for it, and to no one else, not even their
/// own connection to another community; a write that
/// commits nothing sends none (and one that commits no change sends none:
/// [`accessory_a_write_that_changes_nothing_signals_no_one`]). Only the person
/// may subscribe to their signal, and a client cannot publish one over the
/// WebSocket or `POST /events`. Mutations:
/// send the signal whatever was submitted → RED (the invalid write signals);
/// take the kind out of `P_GATED_KINDS` → RED (the other person subscribes to
/// it), or out of `RESULT_GATED_KINDS`
/// → RED (an `ids` REQ skips the `#p` check); drop the WebSocket relay-only
/// reject → RED (the forged signal is accepted); send other content than the
/// response named → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn accessory_write_signals_the_writers_own_connections() {
    let f = Accessory::with_signal(true).await;
    let [mut phone, mut laptop, mut quiet] = [0; 3].map(|_| Live::open(&f, &f.actor));
    let mut other = Live::open(&f, &f.other);
    for live in [&mut phone, &mut laptop] {
        live.subscribe(&f, &f.actor).await.expect("my own signal");
    }
    assert_restricted(other.subscribe(&f, &f.actor).await, "their signal");
    let by_id = other.req(&f, json!({"kinds":[24260],"ids":["00".repeat(32)]}));
    assert_restricted(by_id.await, "knowing an id is not enough");
    other
        .subscribe(&f, &f.other)
        .await
        .expect("their own signal");
    let mut elsewhere = Live::open_elsewhere(&f, &f.actor).await;
    elsewhere
        .subscribe(&f, &f.actor)
        .await
        .expect("my own signal elsewhere");

    let target = json!({ "channel_id": f.channel });
    let message = f.post("hello", 1, false).await;
    let result = f.write(json!([{"type":"mark_read","target":target}])).await;
    assert_eq!(result["outcomes"], json!([{"status":"invalid"}]));
    assert!(result.get("signal").is_none(), "{result}");
    assert!(f.signals(&mut phone).await.is_empty(), "nothing committed");

    let mark = json!({"type":"mark_through","target":target,"message_id":message});
    let result = f.write(json!([mark, mark])).await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"},{"status":"applied"}])
    );
    f.signals_sent().await;
    // A second request that changes something, once the first one's signal
    // is out, almost always in the same second.
    let unread = f
        .write(json!([{"type":"mark_unread","target":target}]))
        .await;
    let relay = f.state.relay_keypair.public_key().to_hex();
    let me = f.actor.public_key().to_hex();
    f.signals_sent().await;
    for live in [&mut phone, &mut laptop] {
        let events = live.delivered();
        // Each names the content the request's response did.
        let contents: Vec<&Value> = events.iter().map(|event| &event["content"]).collect();
        assert_eq!(contents, [&result["signal"], &unread["signal"]]);
        for signal in &events {
            assert_eq!(
                (&signal["kind"], &signal["pubkey"], &signal["tags"]),
                (&json!(24260), &json!(relay), &json!([["p", me]])),
            );
        }
        assert_ne!(contents[0], contents[1], "a repeat would be dropped");
    }
    assert!(quiet.delivered().is_empty(), "no REQ, no signal");
    assert!(other.delivered().is_empty(), "not theirs");
    assert!(elsewhere.delivered().is_empty(), "another community");

    let forged = EventBuilder::new(Kind::Custom(24260), "")
        .tag(Tag::public_key(f.other.public_key()))
        .sign_with_keys(&f.actor)
        .unwrap();
    let (recorder, metrics) = crate::metrics::readiness_test_recorder();
    let counting = metrics::set_default_local_recorder(&recorder);
    crate::handlers::event::handle_event(forged.clone(), phone.conn.clone(), f.state.clone()).await;
    drop(counting);
    let refused = "buzz_events_rejected_total{transport=\"ws\",reason=\"restricted\"} 1";
    let scrape = metrics.render();
    assert!(scrape.contains(refused), "{scrape}");
    let ack = phone.next().await;
    assert_eq!((&ack[0], &ack[2]), (&json!("OK"), &json!(false)), "{ack}");
    assert!(ack[3].as_str().unwrap().contains("relay-only"), "{ack}");
    let (status, result) = f.submit(&forged, &f.actor).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
    assert!(result.to_string().contains("relay-only"), "{result}");
    assert!(
        f.signals(&mut other).await.is_empty(),
        "a forged signal reaches no one"
    );
}

/// Writes of one person close together share one signal, sent after the last.
/// Only the first is told a content, and joining it changes that content, so
/// the first writer still reads for the second's change. Another person's
/// write is not joined to it. Mutations: keep the first content on a join →
/// RED; hand the join its content → RED; key the pending signal by community
/// alone → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn accessory_writes_close_together_share_one_signal() {
    let f = Accessory::with_signal(true).await;
    let [mut mine, mut theirs] = [&f.actor, &f.other].map(|person| Live::open(&f, person));
    mine.subscribe(&f, &f.actor).await.expect("my signal");
    theirs.subscribe(&f, &f.other).await.expect("their signal");
    let tenant = buzz_core::TenantContext::resolved(f.community, &f.host);
    let spawn = |person: &Keys| super::signal::spawn(&f.state, &tenant, person.public_key());

    let first = spawn(&f.actor).expect("a signal of its own");
    let other = spawn(&f.other).expect("another person's own signal");
    assert_eq!(spawn(&f.actor), None, "joined the pending signal");

    let signals = f.signals(&mut mine).await;
    assert_eq!(signals.len(), 1, "{signals:?}");
    assert_ne!(signals[0]["content"], first, "it covers another write too");
    let signals = f.signals(&mut theirs).await;
    assert_eq!(signals.len(), 1, "{signals:?}");
    assert_eq!(signals[0]["content"], other);

    // Once it is out, the next write starts its own.
    let next = spawn(&f.actor).expect("a new signal");
    assert_eq!(f.signals(&mut mine).await[0]["content"], next);
    assert!(f.state.read_state_signals_pending.is_empty());
}

/// A request signals only when something changed: a repeated `mark_through`,
/// a `mark_read` of a mention already read, on its own or by the read
/// position, and a `carry_unread` after the
/// carryover closed are `applied` on the wire and signal no one, alone or
/// together in a batch; a real change signals once, after a request that
/// changed nothing too. Every count is exact: the test waits for the sends
/// to finish, not for quiet.
/// Mutations: signal when any intent is `applied` (the old gate) → RED on the
/// repeats; report every write as changed in buzz-db → RED likewise; count a
/// mention the position covers as unread → RED on the mention read by
/// position.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn accessory_a_write_that_changes_nothing_signals_no_one() {
    let f = Accessory::with_signal(true).await;
    let mut phone = Live::open(&f, &f.actor);
    phone.subscribe(&f, &f.actor).await.expect("my own signal");
    // The account starts before the messages, so they are unread.
    f.get("/buzz/v1/me/activity?kinds=channel").await;
    let ping = f.post("for you", 1, true).await;
    let later = f.post("later", 2, false).await;
    let target = json!({ "channel_id": f.channel });
    let through = json!({"type":"mark_through","target":target,"message_id":later});
    let read = json!({"type":"mark_read","target":target,"message_id":ping});
    let carry = json!({"type":"carry_unread","target":target});
    let flag = json!({"type":"mark_unread","target":target});
    let applied = |n: usize| json!(vec![json!({"status":"applied"}); n]);

    // Each write below is `applied` on the wire; the count of signals after
    // it is what the person's other devices see.
    let mut signals_after = async |intents: Value| {
        let n = intents.as_array().unwrap().len();
        let result = f.write(intents).await;
        assert_eq!(result["outcomes"], applied(n), "{result}");
        f.signals(&mut phone).await.len()
    };
    assert_eq!(signals_after(json!([through])).await, 1, "first mark");
    assert_eq!(signals_after(json!([through])).await, 0, "repeated mark");
    assert_eq!(
        signals_after(json!([read])).await,
        0,
        "mention read by position"
    );
    assert_eq!(
        signals_after(json!([read])).await,
        0,
        "mention already read"
    );
    assert_eq!(signals_after(json!([carry])).await, 0, "carry after close");
    assert_eq!(
        signals_after(json!([through, read, carry])).await,
        0,
        "a batch of no-ops"
    );
    // A change among no-ops, and a change after a request of none: one each.
    assert_eq!(signals_after(json!([through, flag, carry])).await, 1);
    assert_eq!(signals_after(json!([read])).await, 0);
    assert_eq!(signals_after(json!([through])).await, 1, "clears the flag");
    let fresh = f.post("for you again", 3, true).await;
    let read_fresh = json!({"type":"mark_read","target":target,"message_id":fresh});
    assert_eq!(
        signals_after(json!([read_fresh])).await,
        1,
        "an unread mention"
    );
    assert_eq!(
        signals_after(json!([read_fresh])).await,
        0,
        "that mention read again"
    );
}

// Regression for #10436: pre-0118 mentions may never be backfilled.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn accessory_legacy_mention_read_and_retry() {
    let f = Accessory::with_signal(true).await;
    let mut phone = Live::open(&f, &f.actor);
    phone.subscribe(&f, &f.actor).await.unwrap();
    let id = f.post("before migration", 1, true).await;
    let pool = f.state.db.pool();
    sqlx::query(
        "UPDATE event_mentions SET received_at = NULL
         WHERE community_id = $1 AND event_id = decode($2, 'hex')",
    )
    .bind(f.community.as_uuid())
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();

    let intent = json!({"type":"mark_read","target":{"channel_id":f.channel},"message_id":id});
    let mut attempts = Vec::new();
    for _ in 0..2 {
        let result = f.write(json!([intent])).await;
        let stamped: bool = sqlx::query_scalar(
            "SELECT read_at IS NOT NULL FROM event_mentions
             WHERE community_id = $1 AND event_id = decode($2, 'hex') AND received_at IS NULL",
        )
        .bind(f.community.as_uuid())
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
        attempts.push((
            result["outcomes"].clone(),
            stamped,
            f.signals(&mut phone).await.len(),
        ));
    }
    assert_eq!(attempts, vec![(json!([{"status":"applied"}]), true, 0); 2]);
}

/// HTTP contract for `carry_state`: applies on an unset channel, yields to
/// explicit `set_state` mute/unmute without signalling, rejects invalid state
/// without advancing `seq`, and returns `blocked` for an inaccessible channel.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn accessory_carry_state_guards_explicit_mutes_and_signals_only_changes() {
    let f = Accessory::with_signal(true).await;
    let mut phone = Live::open(&f, &f.actor);
    phone.subscribe(&f, &f.actor).await.expect("my own signal");
    f.get("/buzz/v1/me/activity?kinds=channel").await;
    let target = json!({ "channel_id": f.channel });
    let carry = |state: &str| json!({"type":"carry_state","target":target,"state":state});
    let set = |state: &str| json!({"type":"set_state","target":target,"state":state});

    // Fresh channel: carry_state(muted) applies and signals once.
    let res = f.write(json!([carry("muted")])).await;
    assert_eq!(res["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(res["rows"][0]["state"], json!("muted"));
    assert_eq!(f.signals(&mut phone).await.len(), 1);

    // Repeat carry_state(muted): applied, no-op, zero signals.
    let res = f.write(json!([carry("muted")])).await;
    assert_eq!(res["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(res["rows"][0]["state"], json!("muted"));
    assert_eq!(f.signals(&mut phone).await.len(), 0);

    // Explicit set_state(default) unmutes and signals once.
    let res = f.write(json!([set("default")])).await;
    assert_eq!(res["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(res["rows"][0]["state"], json!("default"));
    assert_eq!(f.signals(&mut phone).await.len(), 1);

    // Late carry_state(muted) after set_state(default): applied, no-op, stays default, zero signals.
    let res = f.write(json!([carry("muted")])).await;
    assert_eq!(res["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(res["rows"][0]["state"], json!("default"));
    assert_eq!(f.signals(&mut phone).await.len(), 0);

    // Invalid state and inaccessible channel return invalid/blocked without advancing seq.
    let seq = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT seq FROM personal_read_accounts WHERE community_id=$1 AND actor=$2",
        )
        .bind(f.community.as_uuid())
        .bind(f.actor.public_key().to_bytes().as_slice())
        .fetch_one(f.state.db.pool())
        .await
        .unwrap()
    };
    let before = seq().await;
    let res = f
        .write(json!([
            carry("loud"),
            {"type":"carry_state","target":{"channel_id":uuid::Uuid::new_v4()},"state":"muted"}
        ]))
        .await;
    assert_eq!(
        res["outcomes"],
        json!([{"status":"invalid"}, {"status":"blocked"}])
    );
    assert_eq!(res["rows"], json!([]));
    assert_eq!(seq().await, before);
    assert_eq!(f.signals(&mut phone).await.len(), 0);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_are_bound_to_signer_installation_and_current_state() {
    use buzz_db::push::{self, ActiveLease, LeaseVersion, ReplaceLeaseOutcome};
    let mut room = Accessory::new().await;
    let config = Arc::make_mut(&mut Arc::make_mut(&mut room.state).config);
    config.push_enabled = true;
    // A node draining existing leases still handles their signed lookups.
    config.push_lease_v2_advertised = false;
    let author = room.actor.public_key().to_bytes();
    let pool = room.state.db.pool();
    let mention = room.post("mention", 1, true).await;
    let plain = room.post("newer", 2, false).await;
    let unseen = room.post("never woke", 3, true).await;
    let version = |generation| LeaseVersion {
        source_event_id: &[1; 32],
        source_created_at: 1,
        generation,
        expires_at: i64::MAX / 2,
    };
    let lease = ActiveLease {
        endpoint_hash: &[42; 32],
        endpoint_grant: "grant",
        max_class: "default",
        subscriptions: &json!([{"filter":{"kinds":[9],"#h":[room.channel]},"class":"default"}]),
        skip_aware: true,
        groups: false,
    };
    let outcome =
        push::replace_active_lease(pool, room.community, &author, "phone", version(1), lease)
            .await
            .unwrap();
    assert_eq!(outcome, ReplaceLeaseOutcome::Accepted);
    for id in [&mention, &plain] {
        let wake = push::NewWake {
            lease_generation: 1,
            event_id: &hex::decode(id).unwrap(),
            class: "default",
            expires_at: i64::MAX / 2,
        };
        push::enqueue_wake(pool, room.community, &author, "phone", wake)
            .await
            .unwrap();
    }
    let path = "/buzz/v1/push/eligible";
    assert_eq!(
        request(room.state.clone(), &room.host, path, "POST", None, b"{}")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let body = |installation: &str| {
        serde_json::to_vec(
            &json!({"installation_id":installation,"event_ids":[unseen,plain,mention]}),
        )
        .unwrap()
    };
    let lookup = |key: &Keys, bytes: Vec<u8>| {
        let auth = proof(key, &room.host, path, "POST", Some(&bytes));
        let host = &room.host;
        let state = room.state.clone();
        async move {
            let (status, result) = request(state, host, path, "POST", Some(&auth), &bytes).await;
            assert_eq!(status, StatusCode::OK, "{result}");
            result
        }
    };
    let empty = json!({"eligible_event_ids":[]});
    // Queued work alone does not authorize a preview.
    assert_eq!(lookup(&room.actor, body("phone")).await, empty);
    let deadline = chrono::Utc::now() + chrono::Duration::minutes(1);
    let claims = push::claim_due_wakes(pool, room.community, 2, deadline)
        .await
        .unwrap();
    assert_eq!(claims.len(), 2);
    // Claiming a batch precedes individual sends.
    assert_eq!(lookup(&room.actor, body("phone")).await, empty);
    for claim in claims {
        assert!(
            push::complete_wake(pool, room.community, claim.id, claim.claim_id)
                .await
                .unwrap()
        );
    }
    let ids = [hex::decode(&plain).unwrap()];
    let scope = Scope::User(room.community, room.actor.public_key());
    assert_eq!(
        room.state
            .db
            .push_preview_candidates(scope, "phone", &ids, &[], 32)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        lookup(&room.actor, body("phone")).await,
        json!({"eligible_event_ids":[plain,mention]})
    );
    assert_eq!(lookup(&room.other, body("phone")).await, empty);
    assert_eq!(lookup(&room.actor, body("other")).await, empty);
    // Force expiry between the two reads without racing a wall clock.
    let reader = Scope::User(room.community, room.actor.public_key());
    assert!(room
        .state
        .db
        .push_author_admitted(
            reader.clone(),
            crate::push_runtime::push_admission(&room.state),
        )
        .await
        .unwrap());
    let set_expiry = |expires: i64| {
        sqlx::query(
        "UPDATE push_leases SET expires_at=$3 WHERE community_id=$1 AND author=$2 AND installation_id='phone'"
    ).bind(room.community.as_uuid()).bind(author.as_slice()).bind(expires).execute(pool)
    };
    assert_eq!(set_expiry(2).await.unwrap().rows_affected(), 1);
    assert!(room
        .state
        .db
        .push_preview_candidates(reader, "phone", &ids, &[], 32)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        set_expiry(version(1).expires_at)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_eq!(
        lookup(&room.actor, body("phone")).await,
        json!({"eligible_event_ids":[plain,mention]})
    );
    let wrong = proof(&room.actor, &room.host, path, "POST", Some(&body("other")));
    assert_eq!(
        request(
            room.state.clone(),
            &room.host,
            path,
            "POST",
            Some(&wrong),
            &body("phone")
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        push::revoke_lease(
            pool,
            room.community,
            &author,
            "phone",
            LeaseVersion {
                source_event_id: &[2; 32],
                source_created_at: 2,
                ..version(2)
            }
        )
        .await
        .unwrap(),
        ReplaceLeaseOutcome::Accepted
    );
    assert_eq!(lookup(&room.actor, body("phone")).await, empty);
}

/// Exercise the full request limit with 16 MiB of bodies and over 1 MiB of
/// tags. Only an exact mention admits a listed-channel nonmember. The agents-only
/// exception also recognizes upper-case tags, but ignores workflow attribution.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_project_reader_facts_for_a_full_batch() {
    use buzz_db::push::{self, ActiveLease, LeaseVersion, ReplaceLeaseOutcome};
    let mut room = Accessory::new().await;
    let config = Arc::make_mut(&mut Arc::make_mut(&mut room.state).config);
    config.push_enabled = true;
    let reader = room.actor.public_key();
    let author = reader.to_bytes();
    let pool = room.state.db.pool();
    let expires_at = chrono::Utc::now().timestamp() + 1800;
    let lease = ActiveLease {
        endpoint_hash: &[42; 32],
        endpoint_grant: "grant",
        max_class: "default",
        subscriptions: &json!([{"filter":{"kinds":[9],"#h":[room.channel]},"class":"default"}]),
        skip_aware: true,
        groups: false,
    };
    assert_eq!(
        push::replace_active_lease(
            pool,
            room.community,
            &author,
            "phone",
            LeaseVersion {
                source_event_id: &[1; 32],
                source_created_at: 1,
                generation: 1,
                expires_at
            },
            lease
        )
        .await
        .unwrap(),
        ReplaceLeaseOutcome::Accepted
    );
    let content = " ".repeat(256 * 1024);
    let padding = "x".repeat(16 * 1024);
    let mut wakes = Vec::new();
    for index in 0..64 {
        let mut tags = vec![
            Tag::parse(["h", &room.channel.to_string()]).unwrap(),
            Tag::parse(["padding", &padding]).unwrap(),
            Tag::parse(["audience", "agents"]).unwrap(),
        ];
        match index % 4 {
            0 => tags.push(Tag::public_key(reader)),
            1 => tags.push(Tag::parse(["p", &reader.to_hex().to_uppercase()]).unwrap()),
            2 if index == 2 => {} // Plain agents-only reply without a mention.
            2 => {
                // Distinct relay hints keep the owner tags separate. Put the
                // workflow marker last to exercise the whole tag list.
                for hint in 0..64 {
                    let relay = format!("wss://relay-{hint}.example");
                    tags.push(Tag::parse(["p", &reader.to_hex(), &relay, "owner"]).unwrap());
                }
                tags.push(Tag::parse(["buzz:workflow", "true"]).unwrap());
            }
            _ => {
                tags.push(Tag::public_key(reader));
                tags.push(Tag::parse(["thread-title", "1"]).unwrap());
            }
        }
        // A real reply remains a mention even with a title tag. A malformed
        // reply target leaves the event a top-level title, as at ingest.
        if index == 4 {
            tags.push(Tag::parse(["thread-title", "1"]).unwrap());
            tags.push(Tag::parse(["e", &"AB".repeat(32), "", "reply"]).unwrap());
        } else if index == 3 {
            tags.push(Tag::parse(["e", "bad", "", "reply"]).unwrap());
        }
        let event = EventBuilder::new(Kind::Custom(9), content.clone())
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(room.base + index))
            .sign_with_keys(&room.other)
            .unwrap();
        room.state
            .db
            .insert_event(Scope::Channel(room.community, room.channel), &event)
            .await
            .unwrap();
        wakes.push(push::WakeRequest {
            author: author.to_vec(),
            installation_id: "phone".into(),
            lease_generation: 1,
            event_id: event.id.as_bytes().to_vec(),
            class: "default".into(),
            expires_at,
        });
    }
    push::enqueue_wakes(pool, room.community, &wakes)
        .await
        .unwrap();
    let claims = push::claim_due_wakes(
        pool,
        room.community,
        64,
        chrono::Utc::now() + chrono::Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(claims.len(), 64);
    for claim in claims {
        assert!(
            push::complete_wake(pool, room.community, claim.id, claim.claim_id)
                .await
                .unwrap()
        );
    }
    let ids: Vec<_> = wakes.into_iter().map(|wake| wake.event_id).collect();
    let rows = room
        .state
        .db
        .push_preview_candidates(Scope::User(room.community, reader), "phone", &ids, &[], 32)
        .await
        .unwrap();
    assert_eq!(rows.len(), 64);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.id, ids[index]);
        assert_eq!(row.mentioned, matches!(index % 4, 0 | 3));
        assert_eq!(row.tagged, index % 4 != 2);
        assert_eq!(row.reader_tag, index != 2 && index % 4 != 1);
        assert_eq!(row.title, index % 4 == 3);
        assert!(row.agents_only);
    }
    let path = "/buzz/v1/push/eligible";
    let candidates: Vec<_> = ids.iter().map(hex::encode).collect();
    let bytes =
        serde_json::to_vec(&json!({"installation_id":"phone", "event_ids":candidates})).unwrap();
    // Identical completed wakes must reach the handler in both modes.
    // With suppression on, only direct mentions (including uppercase keys)
    // qualify. In particular, a tagged agents-only title stays quiet.
    let mentions: Vec<_> = candidates
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|chunk| &chunk[..2])
        .cloned()
        .collect();
    for (enabled, expected) in [(true, &mentions), (false, &candidates)] {
        Arc::make_mut(&mut Arc::make_mut(&mut room.state).config).push_skip_agents_only_enabled =
            enabled;
        let auth = proof(&room.actor, &room.host, path, "POST", Some(&bytes));
        let (status, result) = request(
            room.state.clone(),
            &room.host,
            path,
            "POST",
            Some(&auth),
            &bytes,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result, json!({"eligible_event_ids":expected}));
    }
}

/// Fixtures for the group-mention rules of `/push/eligible`: leases of the
/// four kinds (skip-aware or not, opted into groups or not), messages that
/// tag a group or nobody, and a lookup signed by the reader.
struct GroupPreview {
    room: Accessory,
    /// A group the room's two people are in.
    group: uuid::Uuid,
}

impl GroupPreview {
    async fn new(groups_switch: bool) -> Self {
        let mut room = Accessory::new().await;
        let config = Arc::make_mut(&mut Arc::make_mut(&mut room.state).config);
        config.push_enabled = true;
        config.push_skip_agents_only_enabled = true;
        config.mentionable_groups = groups_switch;
        let mut fx = Self {
            room,
            group: uuid::Uuid::nil(),
        };
        fx.group = fx.make_group().await;
        fx.join(fx.group, &fx.room.actor).await;
        fx.join(fx.group, &fx.room.other).await;
        fx
    }

    /// A group with no one but its creator, who is no one else in the test.
    async fn make_group(&self) -> uuid::Uuid {
        self.room
            .state
            .db
            .create_channel(
                Scope::Home(self.room.community),
                &format!("group-{}", uuid::Uuid::new_v4().simple()),
                buzz_db::channel::ChannelType::Group,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                &Keys::generate().public_key().to_bytes(),
                None,
            )
            .await
            .unwrap()
            .id
    }

    /// Make `who` a member of a channel or group from an hour ago, before
    /// every message here. Messages are dated by the relay's clock and
    /// memberships by the database's, so the tests keep them an hour apart.
    async fn join(&self, channel: uuid::Uuid, who: &Keys) {
        self.join_from(channel, who, -1).await;
    }

    /// Make `who` a member from `hours` from now.
    async fn join_from(&self, channel: uuid::Uuid, who: &Keys, hours: i32) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role, joined_at)
             VALUES ($1, $2, $3, 'member', clock_timestamp() + make_interval(hours => $4))",
        )
        .bind(self.room.community.as_uuid())
        .bind(channel)
        .bind(who.public_key().to_bytes().as_slice())
        .bind(hours)
        .execute(self.room.state.db.pool())
        .await
        .unwrap();
    }

    /// Remove `who` from a channel or group, dated an hour ahead: after every
    /// message here.
    async fn leave(&self, channel: uuid::Uuid, who: &Keys) {
        let removed = sqlx::query(
            "UPDATE channel_members SET removed_at = clock_timestamp() + interval '1 hour'
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(self.room.community.as_uuid())
        .bind(channel)
        .bind(who.public_key().to_bytes().as_slice())
        .execute(self.room.state.db.pool())
        .await
        .unwrap();
        assert_eq!(removed.rows_affected(), 1);
    }

    /// Turn the channel into one of `kind` and `visibility`.
    async fn set_channel(&self, kind: &str, visibility: &str) {
        let changed = sqlx::query(
            "UPDATE channels SET channel_type = $3::channel_type,
                    visibility = $4::channel_visibility
             WHERE community_id = $1 AND id = $2",
        )
        .bind(self.room.community.as_uuid())
        .bind(self.room.channel)
        .bind(kind)
        .bind(visibility)
        .execute(self.room.state.db.pool())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
    }

    /// A tag that mentions the group both people are in.
    fn group_tag(&self) -> Tag {
        g_tag(self.group)
    }

    /// A lease of `who`: `kind` is `(skip_aware, groups)`.
    async fn lease(&self, who: &Keys, installation: &str, kind: (bool, bool), generation: i64) {
        use buzz_db::push::{self, ActiveLease, LeaseVersion, ReplaceLeaseOutcome};
        let digest = |what: &str| -> [u8; 32] {
            Sha256::digest(format!(
                "{what}/{installation}/{}/{generation}",
                who.public_key()
            ))
            .into()
        };
        let outcome = push::replace_active_lease(
            self.room.state.db.pool(),
            self.room.community,
            &who.public_key().to_bytes(),
            installation,
            LeaseVersion {
                source_event_id: &digest("source"),
                source_created_at: generation,
                generation,
                expires_at: i64::MAX / 2,
            },
            ActiveLease {
                endpoint_hash: &digest("endpoint"),
                endpoint_grant: "grant",
                max_class: "default",
                subscriptions: &json!([{"filter":{"kinds":[9],"#h":[self.room.channel]},"class":"default"}]),
                skip_aware: kind.0,
                groups: kind.1,
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome, ReplaceLeaseOutcome::Accepted, "{installation}");
    }

    /// A message of `kind` by `signer` in the channel with `extra` tags. Its id.
    async fn post(&self, signer: &Keys, kind: u16, offset: u64, extra: Vec<Tag>) -> String {
        let mut tags = vec![Tag::parse(["h", &self.room.channel.to_string()]).unwrap()];
        tags.extend(extra);
        let event = EventBuilder::new(Kind::Custom(kind), "text")
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(self.room.base + offset))
            .sign_with_keys(signer)
            .unwrap();
        self.room
            .state
            .db
            .insert_event(
                Scope::Channel(self.room.community, self.room.channel),
                &event,
            )
            .await
            .unwrap();
        event.id.to_hex()
    }

    /// Queue a wake for the installation's lease at `generation`.
    async fn wake(&self, who: &Keys, installation: &str, generation: i64, event: &str) {
        let wake = buzz_db::push::NewWake {
            lease_generation: generation,
            event_id: &hex::decode(event).unwrap(),
            class: "default",
            expires_at: i64::MAX / 2,
        };
        buzz_db::push::enqueue_wake(
            self.room.state.db.pool(),
            self.room.community,
            &who.public_key().to_bytes(),
            installation,
            wake,
        )
        .await
        .unwrap();
    }

    /// Complete every queued wake: only a completed one qualifies.
    async fn deliver_all(&self) {
        use buzz_db::push::{claim_due_wakes, complete_wake};
        let (pool, community) = (self.room.state.db.pool(), self.room.community);
        let until = chrono::Utc::now() + chrono::Duration::minutes(5);
        for claim in claim_due_wakes(pool, community, 64, until).await.unwrap() {
            assert!(complete_wake(pool, community, claim.id, claim.claim_id)
                .await
                .unwrap());
        }
    }

    /// The ids `/buzz/v1/push/eligible` returns for `reader`'s installation.
    async fn eligible(&self, reader: &Keys, installation: &str, ids: &[&String]) -> Vec<String> {
        let path = "/buzz/v1/push/eligible";
        let body =
            serde_json::to_vec(&json!({"installation_id":installation,"event_ids":ids})).unwrap();
        let auth = proof(reader, &self.room.host, path, "POST", Some(&body));
        let (status, result) = request(
            self.room.state.clone(),
            &self.room.host,
            path,
            "POST",
            Some(&auth),
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result["eligible_event_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect()
    }
}

fn g_tag(group: uuid::Uuid) -> Tag {
    Tag::parse(["g", &group.to_string()]).unwrap()
}

/// A lease that opted into groups accepts a `g` mention as a mention (for a
/// listed channel the reader is not in) and as a tag (through the agents-only
/// rule), for everyone but the author. A lease that is not skip-aware accepts
/// only such candidates, and the agents-only rule never applies to it.
/// Mutations, each RED: drop `groups.mentioned` from `mentioned`, from `tagged`,
/// or from the lease admission; drop `e.pubkey <> l.author`, the
/// `groups_generation` fence, the kind list or the channel check; apply the
/// agents-only rule to leases that are not skip-aware.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_count_group_mentions_by_lease_kind() {
    let fx = GroupPreview::new(true).await;
    let (member, outsider, writer) = (&fx.room.actor, &fx.room.other, Keys::generate());
    // Outsider: not in the channel, which is listed. Leases: skip-aware plus
    // groups, groups only, skip-aware only, neither.
    for (name, kind) in [
        ("sa-groups", (true, true)),
        ("plain-groups", (false, true)),
        ("sa", (true, false)),
        ("plain", (false, false)),
    ] {
        fx.lease(outsider, name, kind, 1).await;
        fx.lease(member, name, kind, 1).await;
    }
    // Group-only messages by the member (outsider's view) and by someone else.
    let by_member = fx.post(member, 9, 1, vec![fx.group_tag()]).await;
    let by_writer = fx.post(&writer, 9, 2, vec![fx.group_tag()]).await;
    // The outsider's own group message, and others that must not count.
    let own = fx.post(outsider, 9, 3, vec![fx.group_tag()]).await;
    let uppercase = fx
        .post(
            member,
            9,
            4,
            vec![Tag::parse(["g", &fx.group.to_string().to_uppercase()]).unwrap()],
        )
        .await;
    let other_kind = fx.post(member, 7, 5, vec![fx.group_tag()]).await;
    let nobody = fx.post(member, 9, 6, vec![]).await;
    let direct = fx
        .post(member, 9, 7, vec![Tag::public_key(outsider.public_key())])
        .await;
    let all = [
        &by_member,
        &by_writer,
        &own,
        &uppercase,
        &other_kind,
        &nobody,
        &direct,
    ];
    for name in ["sa-groups", "plain-groups", "sa", "plain"] {
        for event in all {
            fx.wake(outsider, name, 1, event).await;
        }
    }
    fx.deliver_all().await;
    let want = |ids: &[&String]| ids.iter().map(|id| (*id).clone()).collect::<Vec<_>>();
    // Outsider: a group mention is a mention only for an opted-in lease, and
    // never for the author. A direct mention keeps working for a skip-aware
    // lease; a lease that is not skip-aware has nothing to ask about it.
    assert_eq!(
        fx.eligible(outsider, "sa-groups", &all).await,
        want(&[&by_member, &by_writer, &direct]),
        "skip-aware + groups"
    );
    assert_eq!(
        fx.eligible(outsider, "plain-groups", &all).await,
        want(&[&by_member, &by_writer]),
        "groups only: group candidates alone"
    );
    assert_eq!(
        fx.eligible(outsider, "sa", &all).await,
        want(&[&direct]),
        "skip-aware without groups: today's rules"
    );
    assert!(fx.eligible(outsider, "plain", &all).await.is_empty());
    // Member: the channel's messages, tagged and not, agents-only and not.
    let plain_msg = fx.post(&writer, 9, 8, vec![]).await;
    let agents_group = fx
        .post(
            &writer,
            9,
            9,
            vec![fx.group_tag(), Tag::parse(["audience", "agents"]).unwrap()],
        )
        .await;
    let agents_plain = fx
        .post(
            &writer,
            9,
            10,
            vec![Tag::parse(["audience", "agents"]).unwrap()],
        )
        .await;
    // An agents-only thread title stays quiet for a skip-aware lease even when
    // tagged, as for a `p`; a lease that is not skip-aware has no such rule.
    let agents_title = fx
        .post(
            &writer,
            9,
            11,
            vec![
                fx.group_tag(),
                Tag::parse(["audience", "agents"]).unwrap(),
                Tag::parse(["thread-title", "1"]).unwrap(),
            ],
        )
        .await;
    let member_ids = [
        &by_writer,
        &plain_msg,
        &agents_group,
        &agents_plain,
        &agents_title,
    ];
    for name in ["sa-groups", "plain-groups", "sa", "plain"] {
        for event in member_ids {
            fx.wake(member, name, 1, event).await;
        }
    }
    fx.deliver_all().await;
    let member_eligible = |name: &'static str| {
        let fx = &fx;
        async move { fx.eligible(&fx.room.actor, name, &member_ids).await }
    };
    // The agents-only rule holds back an agents-only message
    // from a skip-aware lease; a group mention is a tag and gets through it.
    assert_eq!(
        member_eligible("sa-groups").await,
        want(&[&by_writer, &plain_msg, &agents_group]),
        "skip-aware + groups"
    );
    assert_eq!(
        member_eligible("plain-groups").await,
        want(&[&by_writer, &agents_group, &agents_title]),
        "groups only: group candidates, even agents-only ones"
    );
    assert_eq!(
        member_eligible("sa").await,
        want(&[&by_writer, &plain_msg]),
        "skip-aware without groups: a member sees the tag-less messages"
    );
    assert!(member_eligible("plain").await.is_empty());
    // A `g` on an event with no channel mentions nobody, as push reads it:
    // the agents-only rule still holds this one back.
    let orphan = EventBuilder::new(Kind::Custom(9), "text")
        .tags([fx.group_tag(), Tag::parse(["audience", "agents"]).unwrap()])
        .custom_created_at(nostr::Timestamp::from(fx.room.base + 12))
        .sign_with_keys(&writer)
        .unwrap();
    fx.room
        .state
        .db
        .insert_event(Scope::Home(fx.room.community), &orphan)
        .await
        .unwrap();
    let orphan = orphan.id.to_hex();
    fx.wake(member, "sa-groups", 1, &orphan).await;
    fx.deliver_all().await;
    assert!(
        fx.eligible(member, "sa-groups", &[&orphan])
            .await
            .is_empty(),
        "no channel, no group mention"
    );
}

/// The opt-in counts only while it is the lease's current generation, and
/// only while the relay's switch is on.
/// Mutations: compare `groups_generation` to nothing (always opted in) →
/// rewritten and stale RED; ignore the switch (pass the kinds always) →
/// switch RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_drop_group_mentions_without_a_current_opt_in() {
    let fx = GroupPreview::new(true).await;
    let (writer, outsider) = (fx.room.actor.clone(), fx.room.other.clone());
    let pool = fx.room.state.db.pool();
    // Generation 1 opted in; the phone renews at 2 without the opt-in.
    fx.lease(&outsider, "phone", (true, true), 1).await;
    let first = fx.post(&writer, 9, 1, vec![fx.group_tag()]).await;
    fx.wake(&outsider, "phone", 1, &first).await;
    fx.deliver_all().await;
    assert_eq!(
        fx.eligible(&outsider, "phone", &[&first]).await,
        vec![first.clone()]
    );
    fx.lease(&outsider, "phone", (true, false), 2).await;
    let second = fx.post(&writer, 9, 2, vec![fx.group_tag()]).await;
    fx.wake(&outsider, "phone", 2, &second).await;
    fx.deliver_all().await;
    assert!(
        fx.eligible(&outsider, "phone", &[&second]).await.is_empty(),
        "a lease that no longer opts in"
    );
    // An older relay renews the lease and bumps the generation without
    // touching the column: the opt-in is stale, not current.
    fx.lease(&outsider, "phone", (true, true), 3).await;
    let third = fx.post(&writer, 9, 3, vec![fx.group_tag()]).await;
    fx.wake(&outsider, "phone", 3, &third).await;
    fx.deliver_all().await;
    assert_eq!(
        fx.eligible(&outsider, "phone", &[&third]).await,
        vec![third.clone()]
    );
    sqlx::query(
        "UPDATE push_leases SET groups_generation = 2 WHERE community_id=$1 AND installation_id='phone'",
    )
    .bind(fx.room.community.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    assert!(
        fx.eligible(&outsider, "phone", &[&third]).await.is_empty(),
        "a stale generation is no opt-in"
    );
    // The same opt-in with the relay's switch off counts nothing.
    let off = GroupPreview::new(false).await;
    let (writer, outsider) = (off.room.actor.clone(), off.room.other.clone());
    off.lease(&outsider, "phone", (true, true), 1).await;
    let event = off.post(&writer, 9, 1, vec![off.group_tag()]).await;
    off.wake(&outsider, "phone", 1, &event).await;
    off.deliver_all().await;
    assert!(off.eligible(&outsider, "phone", &[&event]).await.is_empty());
}

/// The SQL reads a `g` tag exactly as push does: the same spellings count.
/// Mutation: loosen the regex (case-insensitive or no hyphens) → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_read_g_tags_as_push_does() {
    let fx = GroupPreview::new(true).await;
    let (writer, outsider) = (fx.room.actor.clone(), fx.room.other.clone());
    fx.lease(&outsider, "phone", (false, true), 1).await;
    let id = fx.group;
    let spellings = [
        id.to_string(),
        id.to_string().to_uppercase(),
        id.simple().to_string(),
        id.braced().to_string(),
        id.urn().to_string(),
        format!("{id} "),
        "not-a-group".to_owned(),
        String::new(),
    ];
    let mut events = Vec::new();
    for (index, value) in spellings.iter().enumerate() {
        let tag = Tag::parse(["g", value.as_str()]).unwrap();
        let event = fx.post(&writer, 9, index as u64 + 1, vec![tag]).await;
        fx.wake(&outsider, "phone", 1, &event).await;
        events.push((value.clone(), event));
    }
    let bare = fx
        .post(&writer, 9, 20, vec![Tag::parse(["g"]).unwrap()])
        .await;
    fx.wake(&outsider, "phone", 1, &bare).await;
    events.push(("(no value)".into(), bare));
    fx.deliver_all().await;
    let ids: Vec<&String> = events.iter().map(|(_, id)| id).collect();
    let eligible = fx.eligible(&outsider, "phone", &ids).await;
    for (value, event) in &events {
        let hex = hex::decode(event).unwrap();
        let stored = fx
            .room
            .state
            .db
            .get_event_by_id(Scope::Channel(fx.room.community, fx.room.channel), &hex)
            .await
            .unwrap()
            .unwrap();
        let push_reads = !crate::handlers::groups::mentioned_groups_lenient(&stored).is_empty();
        assert_eq!(eligible.contains(event), push_reads, "g value {value:?}");
    }
    assert_eq!(eligible.len(), 1, "only the canonical spelling counts");
}

/// A `g` tag counts only for a group the reader was in when the relay received
/// the message, as delivery reads it. The completed wake does not show that:
/// here a broad filter woke the reader for every message.
/// Mutations, each RED: count any canonical `g` tag; drop the start, removal,
/// role or `channel_type` condition of `member_of_any_at_sql!`; drop the
/// `LIMIT`; count a repeated tag twice against it; drop the `visibility` or
/// the `channel_type` condition of the listed-channel check.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_count_only_groups_the_reader_was_in() {
    let mut fx = GroupPreview::new(true).await;
    let (reader, writer) = (Keys::generate(), fx.room.actor.clone());
    let (channel, stranger) = (fx.room.channel, fx.make_group().await);
    let (late, left, writers) = (
        fx.make_group().await,
        fx.make_group().await,
        fx.make_group().await,
    );
    for group in [channel, fx.group, left, writers] {
        fx.join(group, &reader).await;
    }
    sqlx::query(
        "UPDATE channel_members SET role = 'writer'
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(fx.room.community.as_uuid())
    .bind(writers)
    .bind(reader.public_key().to_bytes().as_slice())
    .execute(fx.room.state.db.pool())
    .await
    .unwrap();
    for (name, kind) in [("sa-groups", (true, true)), ("plain-groups", (false, true))] {
        fx.lease(&reader, name, kind, 1).await;
    }
    let agents = || Tag::parse(["audience", "agents"]).unwrap();
    let many = |first: usize| {
        let mut tags: Vec<Tag> = (0..first).map(|_| g_tag(uuid::Uuid::new_v4())).collect();
        tags.push(fx.group_tag());
        tags
    };
    let mine = fx.post(&writer, 9, 1, vec![fx.group_tag()]).await;
    let theirs = fx.post(&writer, 9, 2, vec![g_tag(stranger)]).await;
    let both = fx
        .post(&writer, 9, 3, vec![g_tag(stranger), fx.group_tag()])
        .await;
    let early = fx.post(&writer, 9, 4, vec![g_tag(late)]).await;
    let kept = fx.post(&writer, 9, 5, vec![g_tag(left)]).await;
    let as_writer = fx.post(&writer, 9, 6, vec![g_tag(writers)]).await;
    let stream = fx.post(&writer, 9, 7, vec![g_tag(channel)]).await;
    let last_read = fx.post(&writer, 9, 8, many(31)).await;
    let past_cap = fx.post(&writer, 9, 9, many(32)).await;
    // 33 tags naming 32 groups: a repeat takes no place under the limit.
    let mut repeated = many(31);
    repeated.insert(0, repeated[0].clone());
    let repeated = fx.post(&writer, 9, 12, repeated).await;
    let mine_agents = fx
        .post(&writer, 9, 10, vec![fx.group_tag(), agents()])
        .await;
    let theirs_agents = fx
        .post(&writer, 9, 11, vec![g_tag(stranger), agents()])
        .await;
    fx.join_from(late, &reader, 1).await;
    fx.leave(left, &reader).await;
    let all = [
        &mine,
        &theirs,
        &both,
        &early,
        &kept,
        &as_writer,
        &stream,
        &last_read,
        &past_cap,
        &repeated,
        &mine_agents,
        &theirs_agents,
    ];
    for name in ["sa-groups", "plain-groups"] {
        for event in all {
            fx.wake(&reader, name, 1, event).await;
        }
    }
    fx.deliver_all().await;
    let want = |ids: &[&String]| ids.iter().map(|id| (*id).clone()).collect::<Vec<_>>();
    let counted = want(&[&mine, &both, &kept, &last_read, &repeated, &mine_agents]);
    // A member of the channel: a skip-aware lease sees every message, less the
    // agents-only one that mentions someone else's group.
    assert_eq!(
        fx.eligible(&reader, "sa-groups", &all).await,
        want(&all[..11]),
        "skip-aware member"
    );
    assert_eq!(
        fx.eligible(&reader, "plain-groups", &all).await,
        counted,
        "not skip-aware: group mentions alone"
    );
    // In a private channel or a DM a group mention counts while the reader is
    // in it, and shows them nothing once they have left.
    for kind in ["stream", "dm"] {
        fx.set_channel(kind, "private").await;
        let seen = fx.eligible(&reader, "plain-groups", &all).await;
        assert_eq!(seen, counted, "in a private {kind}");
    }
    fx.leave(channel, &reader).await;
    // `dm`, `open` is not a stored pair: it shows the type alone is enough.
    for (kind, visibility) in [("stream", "private"), ("dm", "private"), ("dm", "open")] {
        fx.set_channel(kind, visibility).await;
        for name in ["sa-groups", "plain-groups"] {
            let seen = fx.eligible(&reader, name, &all).await;
            assert!(
                seen.is_empty(),
                "{name}, left {visibility} {kind}: {seen:?}"
            );
        }
    }
    // No longer in a listed channel: only a mention lets a message through.
    fx.set_channel("stream", "open").await;
    for name in ["sa-groups", "plain-groups"] {
        assert_eq!(fx.eligible(&reader, name, &all).await, counted, "{name}");
    }
    // With the skip off, the agents-only message is an ordinary one, and still
    // no mention of the reader.
    Arc::make_mut(&mut Arc::make_mut(&mut fx.room.state).config).push_skip_agents_only_enabled =
        false;
    assert_eq!(fx.eligible(&reader, "sa-groups", &all).await, counted);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_release_the_writer_under_table_locks() {
    check_preview_locks("0").await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_report_unavailable_when_postgres_cancels_first() {
    check_preview_locks("250ms").await;
}

async fn check_preview_locks(statement_timeout: &'static str) {
    use tokio::time::{timeout, Duration};
    let mut room = Accessory::new().await;
    let pool = room.state.db.pool().clone();
    assert_preview_test_database(&pool).await;
    let writer = preview_writer(&pool, statement_timeout).await;
    sqlx::query(
        "INSERT INTO pubkey_allowlist (community_id,pubkey) VALUES ($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(room.community.as_uuid())
    .bind(room.actor.public_key().to_bytes().as_slice())
    .execute(&pool)
    .await
    .unwrap();
    let _ = room
        .state
        .db
        .add_relay_member(
            Scope::Home(room.community),
            &room.actor.public_key().to_hex(),
            "member",
            None,
            &nostr::Keys::generate(),
        )
        .await
        .unwrap();
    const HOST: &str = "LOCK TABLE communities IN ACCESS EXCLUSIVE MODE";
    const BANS: &str = "LOCK TABLE community_bans IN ACCESS EXCLUSIVE MODE";
    let mut failures = Vec::new();
    for (lock_sql, cold) in [
        (HOST, false),
        (BANS, true),
        (BANS, false),
        ("LOCK TABLE relay_members IN ACCESS EXCLUSIVE MODE", false),
        (
            "LOCK TABLE pubkey_allowlist IN ACCESS EXCLUSIVE MODE",
            false,
        ),
        ("LOCK TABLE events IN ACCESS EXCLUSIVE MODE", false),
    ] {
        let state = Arc::make_mut(&mut room.state);
        state.db = buzz_db::Db::from_pool(writer.clone());
        let config = Arc::make_mut(&mut state.config);
        config.push_enabled = true;
        config.pubkey_allowlist_enabled = true;
        config.require_relay_membership = true;
        let path = "/buzz/v1/push/eligible";
        let body =
            serde_json::to_vec(&json!({"installation_id":"phone","event_ids":["ab".repeat(32)]}))
                .unwrap();
        if lock_sql == HOST {
            let unknown = "unmapped.example.invalid";
            let auth = proof(&room.actor, unknown, path, "POST", Some(&body));
            assert_eq!(
                request(
                    room.state.clone(),
                    unknown,
                    path,
                    "POST",
                    Some(&auth),
                    &body
                )
                .await
                .0,
                StatusCode::NOT_FOUND
            );
        }
        let lookup = || {
            let auth = proof(&room.actor, &room.host, path, "POST", Some(&body));
            let state = room.state.clone();
            let host = &room.host;
            let bytes = &body;
            async move {
                request(state, host, path, "POST", Some(&auth), bytes)
                    .await
                    .0
            }
        };
        assert_eq!(lookup().await, StatusCode::OK);
        if lock_sql == HOST {
            room.state.tenant_host_cache.invalidate(&room.host);
        }
        if cold {
            // Force shared admission to read bans before the explicit check.
            room.state.invalidate_restrictions_local(room.community);
        }
        let mut lock = pool.begin().await.unwrap();
        sqlx::query(lock_sql).execute(&mut *lock).await.unwrap();
        let response = timeout(Duration::from_secs(4), lookup())
            .await
            .unwrap_or_else(|_| panic!("request exceeded its deadline under {lock_sql}"));
        if response != StatusCode::SERVICE_UNAVAILABLE {
            failures.push(format!("{lock_sql} (cold={cold}) returned {response}"));
        }
        timeout(
            Duration::from_secs(1),
            sqlx::query("SELECT 1").execute(&writer),
        )
        .await
        .unwrap_or_else(|_| {
            panic!("writer still busy after HTTP timeout under {lock_sql} (cold={cold})")
        })
        .unwrap();
        lock.rollback().await.unwrap();
        assert_eq!(lookup().await, StatusCode::OK, "retry after {lock_sql}");
    }
    // A later borrower must get the configured session timeout back.
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW statement_timeout")
            .fetch_one(&writer)
            .await
            .unwrap(),
        statement_timeout
    );
    assert!(failures.is_empty(), "{failures:?}");
    writer.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_recheck_a_delegated_owners_ban_after_selection() {
    use std::time::Duration;
    let mut room = Accessory::new().await;
    let pool = room.state.db.pool().clone();
    assert_preview_test_database(&pool).await;
    let writer = preview_writer(&pool, "0").await;
    Arc::make_mut(&mut room.state).db = buzz_db::Db::from_pool(writer.clone());
    let config = Arc::make_mut(&mut Arc::make_mut(&mut room.state).config);
    config.push_enabled = true;
    config.pubkey_allowlist_enabled = false;
    config.require_relay_membership = true;
    config.allow_nip_oa_auth = true;
    let owner = room.actor.public_key();
    let agent = Keys::generate();
    let _ = room
        .state
        .db
        .add_relay_member(
            Scope::Home(room.community),
            &owner.to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .unwrap();
    let tag = buzz_sdk::nip_oa::compute_auth_tag(&room.actor, &agent.public_key(), "").unwrap();
    let path = "/buzz/v1/push/eligible";
    let body =
        serde_json::to_vec(&json!({"installation_id":"phone","event_ids":["ab".repeat(32)]}))
            .unwrap();
    let lookup = || {
        let auth = proof(&agent, &room.host, path, "POST", Some(&body));
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", &room.host)
            .header("authorization", auth)
            .header("x-auth-tag", tag.as_str())
            .body(Body::from(body.clone()))
            .unwrap();
        crate::router::build_router(room.state.clone()).oneshot(req)
    };
    assert_eq!(lookup().await.unwrap().status(), StatusCode::OK);
    // Consume most of the budget before the last read. A fresh two seconds
    // for that read would strand the sole writer after the HTTP timeout.
    let (arrived, release) = crate::nip_fi_test_hooks::preview_recheck_hook::arm(room.community);
    let pending = tokio::spawn(lookup());
    tokio::time::timeout(Duration::from_secs(3), arrived)
        .await
        .unwrap()
        .unwrap();
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE community_bans IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1250)).await;
    release.notify_one();
    let response = tokio::time::timeout(Duration::from_millis(1400), pending)
        .await
        .expect("the final check restarted the request budget")
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    tokio::time::timeout(
        Duration::from_millis(800),
        sqlx::query("SELECT 1").execute(&writer),
    )
    .await
    .expect("the final check held the writer")
    .unwrap();
    lock.rollback().await.unwrap();
    assert_eq!(lookup().await.unwrap().status(), StatusCode::OK);
    let (arrived, release) = crate::nip_fi_test_hooks::preview_recheck_hook::arm(room.community);
    let pending = tokio::spawn(lookup());
    tokio::time::timeout(std::time::Duration::from_secs(3), arrived)
        .await
        .unwrap()
        .unwrap();
    room.state
        .db
        .ban_community_member(
            Scope::Home(room.community),
            owner.as_bytes(),
            owner.as_bytes(),
            None,
            None,
        )
        .await
        .unwrap();
    room.state.invalidate_restrictions_local(room.community);
    release.notify_one();
    assert_eq!(
        pending.await.unwrap().unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(lookup().await.unwrap().status(), StatusCode::FORBIDDEN);
}

async fn assert_preview_test_database(pool: &sqlx::PgPool) {
    // Only lock the database allocated to this test attempt.
    let identity = [
        "NEXTEST_RUN_ID",
        "NEXTEST_BINARY_ID",
        "NEXTEST_TEST_NAME",
        "NEXTEST_ATTEMPT_ID",
    ]
    .map(|key| std::env::var(key).expect("run with scripts/postgres-test-run.sh"))
    .join(":");
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        database,
        format!(
            "buzz_nt_{}",
            &hex::encode(Sha256::digest(identity.as_bytes()))[..24]
        )
    );
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_release_the_writer_when_first_owner_link_is_blocked() {
    for statement_timeout in ["0", "250ms"] {
        check_first_owner_lock(statement_timeout, None).await;
    }
}

async fn preview_writer(pool: &sqlx::PgPool, statement_timeout: &'static str) -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            Box::pin(async move {
                sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                    .bind(statement_timeout)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_bound_invite_revocation_after_owner_update() {
    check_first_owner_lock("0", Some(OwnerWrite::InviteRevocation)).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_bound_search_enqueue_after_invite_revocation() {
    check_first_owner_lock("0", Some(OwnerWrite::SearchEnqueue)).await;
}

enum OwnerWrite {
    InviteRevocation,
    SearchEnqueue,
}

async fn wait_for_owner_write(lock: &mut sqlx::PgConnection, statement: &str) {
    use tokio::time::{sleep, timeout, Duration};
    timeout(Duration::from_millis(700), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database()
             AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
        )
        .fetch_one(&mut *lock)
        .await
        .unwrap()
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no blocked write for {statement}"));
}

async fn check_first_owner_lock(statement_timeout: &'static str, second: Option<OwnerWrite>) {
    use tokio::time::{sleep, timeout, Duration};
    let mut room = Accessory::new().await;
    let pool = room.state.db.pool().clone();
    assert_preview_test_database(&pool).await;
    let writer = preview_writer(&pool, statement_timeout).await;
    Arc::make_mut(&mut room.state).db = buzz_db::Db::from_pool(writer.clone());
    let config = Arc::make_mut(&mut Arc::make_mut(&mut room.state).config);
    config.push_enabled = true;
    config.pubkey_allowlist_enabled = false;
    config.require_relay_membership = true;
    config.allow_nip_oa_auth = true;
    let owner = room.actor.public_key();
    let agent = Keys::generate();
    let _ = room
        .state
        .db
        .add_relay_member(
            Scope::Home(room.community),
            &owner.to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .unwrap();
    let tag = buzz_sdk::nip_oa::compute_auth_tag(&room.actor, &agent.public_key(), "").unwrap();
    let path = "/buzz/v1/push/eligible";
    let body =
        serde_json::to_vec(&json!({"installation_id":"phone","event_ids":["ab".repeat(32)]}))
            .unwrap();
    room.state
        .db
        .ensure_user_for_authorization(Scope::Home(room.community), agent.public_key().as_bytes())
        .await
        .unwrap();
    let lookup = || {
        let auth = proof(&agent, &room.host, path, "POST", Some(&body));
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", &room.host)
            .header("authorization", auth)
            .header("x-auth-tag", tag.as_str())
            .body(Body::from(body.clone()))
            .unwrap();
        crate::router::build_router(room.state.clone()).oneshot(req)
    };

    let mut lock = pool.begin().await.unwrap();
    if let Some(second) = second {
        let (first_sql, second_sql) = match second {
            OwnerWrite::InviteRevocation => {
                // A table lock on users can delay an earlier upsert. Pause
                // only the owner UPDATE, after its statement budget is set.
                sqlx::raw_sql(
                    "CREATE FUNCTION pause_owner_link() RETURNS trigger AS $$ BEGIN
                         PERFORM pg_advisory_xact_lock(10564, 1);
                         RETURN NEW; END $$ LANGUAGE plpgsql;
                     CREATE TRIGGER pause_owner_link BEFORE UPDATE OF agent_owner_pubkey ON users
                         FOR EACH ROW EXECUTE FUNCTION pause_owner_link();",
                )
                .execute(&pool)
                .await
                .unwrap();
                (
                    "SELECT pg_advisory_xact_lock(10564, 1)",
                    "LOCK TABLE relay_invites IN SHARE MODE",
                )
            }
            // Spend the invite budget before testing the search refresh.
            OwnerWrite::SearchEnqueue => (
                "LOCK TABLE relay_invites IN SHARE MODE",
                "LOCK TABLE search_outbox IN SHARE MODE",
            ),
        };
        room.state.db.enable_search_outbox().await.unwrap();
        sqlx::query(second_sql).execute(&mut *lock).await.unwrap();
        let mut first = pool.begin().await.unwrap();
        sqlx::query(first_sql).execute(&mut *first).await.unwrap();
        let pending = tokio::spawn(lookup());
        wait_for_owner_write(&mut first, first_sql).await;
        sleep(Duration::from_millis(1100)).await;
        first.rollback().await.unwrap();
        wait_for_owner_write(&mut lock, second_sql).await;
        assert!(!sqlx::query_scalar::<_, bool>(
            "SELECT pg_try_advisory_xact_lock(hashtextextended('invite-admission:' || $1::text, 0))"
        ).bind(room.community.as_uuid()).fetch_one(&mut *lock).await.unwrap());
        let response = timeout(Duration::from_millis(1200), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    } else {
        sqlx::query("SELECT 1 FROM users WHERE community_id = $1 AND pubkey = $2 FOR UPDATE")
            .bind(room.community.as_uuid())
            .bind(agent.public_key().to_bytes().as_slice())
            .fetch_one(&mut *lock)
            .await
            .unwrap();
        let response = timeout(Duration::from_secs(4), lookup())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    let reused = timeout(
        Duration::from_millis(750),
        sqlx::query("SELECT 1").execute(&writer),
    )
    .await;
    let released = sqlx::query_scalar::<_, bool>(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('invite-admission:' || $1::text, 0))",
    )
    .bind(room.community.as_uuid())
    .fetch_one(&mut *lock)
    .await
    .unwrap();
    assert!(
        matches!(reused, Ok(Ok(_))) && released,
        "writer {reused:?}, admission released {released}"
    );
    lock.rollback().await.unwrap();
    let stored_owner = || async {
        sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(room.community.as_uuid())
        .bind(agent.public_key().to_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(stored_owner().await, None);
    assert_eq!(lookup().await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        stored_owner().await.as_deref(),
        Some(owner.as_bytes().as_slice())
    );
    writer.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_bound_lifecycle_read_after_advisory_wait() {
    use tokio::time::{sleep, timeout, Duration, Instant};
    let room = Accessory::new().await;
    let pool = room.state.db.pool();
    assert_preview_test_database(pool).await;
    let writer = preview_writer(pool, "0").await;
    let db = buzz_db::Db::from_pool(writer.clone());
    let community = room.community;
    let key = buzz_db::deletion::community_deletion_lock_key(community);
    let mut first = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&key)
        .execute(&mut *first)
        .await
        .unwrap();
    let mut second = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE communities IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *second)
        .await
        .unwrap();
    let pending = tokio::spawn(async move {
        buzz_db::with_request_deadline(
            Instant::now() + Duration::from_secs(2),
            db.ensure_user_for_authorization(
                Scope::Home(community),
                Keys::generate().public_key().as_bytes(),
            ),
        )
        .await
    });
    sleep(Duration::from_millis(1250)).await;
    assert!(!pending.is_finished());
    first.rollback().await.unwrap();
    assert!(!matches!(pending.await.unwrap(), Ok(Ok(_))));
    timeout(
        Duration::from_millis(750),
        sqlx::query("SELECT 1").execute(&writer),
    )
    .await
    .expect("lifecycle read held writer")
    .unwrap();
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))"
    )
    .bind(key)
    .fetch_one(&mut *second)
    .await
    .unwrap());
    second.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn eligible_pushes_bound_cold_issuer_lookup() {
    use crate::nip_fi_resolver::{DatabaseResolver, ResolverBounds};
    use tokio::time::{timeout, Duration, Instant};
    let room = Accessory::new().await;
    let pool = room.state.db.pool();
    assert_preview_test_database(pool).await;
    let writer = preview_writer(pool, "0").await;
    let db = buzz_db::Db::from_pool(writer.clone());
    const ISS: &str = "https://app.builderlab.xyz/api/goose";
    let host = "preview.communities.buzz.xyz";
    let policy = buzz_auth::ProvisionBindingPolicy::parse(
        &json!({"host_suffix":"communities.buzz.xyz","authorized_issuers":[ISS]}).to_string(),
        &json!([{"issuer":ISS,"command_audiences":["https://communities.buzz.xyz"],"token_class":"nip-fi+jwt"}]).to_string()
    ).unwrap();
    db.ensure_configured_community_with_nip_fi_issuers(Scope::Fleet, host, &[ISS.to_owned()])
        .await
        .unwrap();
    let resolver = Arc::new(DatabaseResolver::new(
        Arc::new(db),
        policy,
        vec![ISS.to_owned()],
        ResolverBounds::default(),
    ));
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE community_nip_fi_issuers IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let start = Instant::now();
    assert!(
        buzz_db::with_request_deadline(start + Duration::from_secs(2), resolver.resolve(host))
            .await
            .unwrap()
            .is_err()
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    timeout(
        Duration::from_millis(750),
        sqlx::query("SELECT 1").execute(&writer),
    )
    .await
    .expect("issuer lookup held writer")
    .unwrap();
    lock.rollback().await.unwrap();
    assert!(resolver.resolve(host).await.is_ok());
}

/// A message that tags a group the person is in is a mention of them end to
/// end, through the relay's own switch: rows, the unread total and reading
/// one message. With the switch off the same data reads as before groups, and
/// reading it writes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_group_mentions_follow_the_switch() {
    use buzz_db::channel::{ChannelType, ChannelVisibility, MemberRole};
    for on in [false, true] {
        let f = Accessory::with_groups(on).await;
        start_before_everything(&f.state, f.community, &f.actor).await;
        f.join(&f.other).await;
        let db = &f.state.db;
        let group = db
            .create_channel(
                Scope::Home(f.community),
                "mentionable-group",
                ChannelType::Group,
                ChannelVisibility::Private,
                None,
                &f.other.public_key().to_bytes(),
                None,
            )
            .await
            .unwrap()
            .id;
        db.add_member(
            Scope::Channel(f.community, group),
            &f.actor.public_key().to_bytes(),
            MemberRole::Member,
            Some(&f.other.public_key().to_bytes()),
        )
        .await
        .unwrap();
        let event = EventBuilder::new(Kind::Custom(9), "hello group")
            .tags([
                Tag::parse(["h", &f.channel.to_string()]).unwrap(),
                Tag::parse(["g", &group.to_string()]).unwrap(),
            ])
            .custom_created_at(nostr::Timestamp::from(f.base + 10))
            .sign_with_keys(&f.other)
            .unwrap();
        db.insert_event(Scope::Channel(f.community, f.channel), &event)
            .await
            .unwrap();
        let id = event.id.to_hex();
        let ids = |page: &Value| -> Vec<String> {
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let want: Vec<String> = if on { vec![id.clone()] } else { vec![] };
        assert_eq!(
            ids(&f.get("/buzz/v1/me/mentions").await),
            want,
            "switch {on}"
        );
        let totals = f.get("/buzz/v1/me/activity?kinds=channel").await;
        assert_eq!(totals["totals"]["mention"], u32::from(on), "{totals}");

        // Reading it on its own: a marker only with the switch on.
        let result = f
            .write(json!([{"type":"mark_read","target":{"channel_id":f.channel},"message_id":id}]))
            .await;
        assert_eq!(
            result["outcomes"],
            json!([{"status":"applied"}]),
            "{result}"
        );
        let markers: i64 =
            sqlx::query_scalar("SELECT count(*) FROM group_mention_reads WHERE community_id = $1")
                .bind(f.community.as_uuid())
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(markers, i64::from(on), "switch {on}");
        assert!(f.unread_mentions().await.is_empty());
        let totals = f.get("/buzz/v1/me/activity?kinds=channel").await;
        assert_eq!(totals["totals"]["mention"], 0, "{totals}");
    }
}

/// The group source of the mention reads takes `g` tags from the eligible
/// kinds only, and ingest lets exactly the kinds that mention groups carry
/// them: every eligible kind must be one of those, or a counted `g` tag would
/// be one ingest never validated.
/// Mutation: drop a kind from `mentions_groups` → RED.
#[test]
fn every_eligible_activity_kind_may_mention_groups() {
    for kind in buzz_db::personal_read::ELIGIBLE_KINDS {
        assert!(
            crate::handlers::groups::mentions_groups(kind as u32),
            "kind {kind}"
        );
    }
}
