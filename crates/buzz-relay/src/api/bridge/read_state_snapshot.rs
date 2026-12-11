//! Opt-in atomic full-state query extension. Ordinary query arrays cannot
//! accidentally satisfy this envelope, even on relays that ignore extensions.

use axum::{http::StatusCode, Json};
use buzz_core::TenantContext;
use buzz_db::Scope;
use serde_json::{json, Value};

use crate::{api::api_error, state::AppState};

/// Stable error for a stored event the relay cannot read back.
const UNREADABLE: &str = "read_state_snapshot_unreadable";

pub(super) fn requested(filters: &[Value]) -> bool {
    filters
        .iter()
        .any(|f| f.get("read_state_snapshot").is_some())
}

pub(super) async fn query(
    state: &AppState,
    tenant: &TenantContext,
    author: &nostr::PublicKey,
    filters: &[Value],
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Exact raw shape: never silently drop constraints or unknown versions.
    let received_after = match filters {
        [filter] => delta_cursor(filter, author),
        _ => None,
    };
    let Some(received_after) = received_after else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "read_state_snapshot requires one exact version-1 own-author kind-30078 filter",
        ));
    };
    let snapshot = state
        .db
        .read_state_snapshot(Scope::User(tenant.community(), *author), received_after)
        .await
        .map_err(|error| match error {
            buzz_db::DbError::ReadStateSnapshotTooLarge => api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "read_state_snapshot exceeds event or byte limit; cannot prove complete",
            ),
            // A stored event that cannot be read back fails every retry;
            // clients may stop waiting for it, unlike a storage failure.
            buzz_db::DbError::InvalidData(_) => {
                tracing::error!(%error, "read-state snapshot unreadable");
                api_error(StatusCode::SERVICE_UNAVAILABLE, UNREADABLE)
            }
            _ => {
                tracing::error!(%error, "read-state snapshot failed");
                api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "read_state_snapshot unavailable; cannot prove complete",
                )
            }
        })?;
    let mut envelope = json!({
        "read_state_snapshot": 1,
        "community_id": tenant.community().as_uuid(),
        "pubkey": author.to_hex(),
        "cursor": snapshot.cursor,
        "events": snapshot.events,
    });
    // A delta never claims completeness: it omits deletions and every write
    // received before its cursor.
    if received_after.is_some() {
        envelope["delta"] = json!(true);
    } else {
        envelope["complete"] = json!(true);
        envelope["snapshot_id"] = json!(snapshot.snapshot_id);
    }
    Ok(Json(envelope))
}

/// The request's delta cursor: `Some(None)` for a full snapshot,
/// `Some(Some(cursor))` for a delta, `None` for any other filter.
fn delta_cursor(filter: &Value, author: &nostr::PublicKey) -> Option<Option<i64>> {
    let expected = json!({
        "kinds": [buzz_core::kind::KIND_READ_STATE],
        "authors": [author.to_hex()],
        "read_state_snapshot": 1,
    });
    if *filter == expected {
        return Some(None);
    }
    let mut rest = filter.as_object()?.clone();
    let cursor = rest
        .remove("received_after")?
        .as_i64()
        .filter(|c| *c >= 0)?;
    (Value::Object(rest) == expected).then_some(Some(cursor))
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use buzz_db::Scope;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use std::sync::Arc;
    use tower::ServiceExt;

    async fn request(
        state: Arc<AppState>,
        host: &str,
        key: Option<&Keys>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri("/query")
            .header("host", host);
        if let Some(key) = key {
            req = req.header("x-pubkey", key.public_key().to_hex());
        }
        let response = crate::router::build_router(state)
            .oneshot(
                req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 10 * 1024 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn filter(key: &Keys) -> Value {
        json!([{"kinds":[30078], "authors":[key.public_key().to_hex()], "read_state_snapshot":1}])
    }

    async fn setup() -> (Arc<AppState>, String, buzz_core::CommunityId, Keys) {
        let state = super::super::postgres_tests::bridge_handler_test_state()
            .await
            .expect("isolated Postgres/Redis fixture");
        let host = format!("snapshot-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        (state, host, community, Keys::generate())
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_state_snapshot_router_real_auth_membership_and_replay() {
        use base64::Engine;
        use sha2::{Digest, Sha256};

        let (fixture, host, community, key) = setup().await;
        let mut state = (*fixture).clone();
        let config = Arc::make_mut(&mut state.config);
        config.require_auth_token = true;
        config.require_relay_membership = true;
        // Restore the production Redis guard; never accept every replay in this test.
        state.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
            state.redis_pool.clone(),
        ));
        let state = Arc::new(state);
        let body = serde_json::to_vec(&filter(&key)).unwrap();
        let proof = |signed_host: &str| {
            let auth = EventBuilder::new(Kind::Custom(27235), "")
                .tags([
                    Tag::parse(["u", &format!("https://{signed_host}/query")]).unwrap(),
                    Tag::parse(["method", "POST"]).unwrap(),
                    Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
                    Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
                ])
                .sign_with_keys(&key)
                .unwrap();
            format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&auth).unwrap())
            )
        };
        let post = |authorization: String, bytes: Vec<u8>| {
            let router = crate::router::build_router(state.clone());
            let req = Request::builder()
                .method("POST")
                .uri("/query")
                .header("host", &host)
                .header("authorization", authorization)
                .body(Body::from(bytes))
                .unwrap();
            async move {
                let response = router.oneshot(req).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };
        let denied = post(proof(&host), body.clone()).await;
        assert_eq!(denied.0, StatusCode::FORBIDDEN, "{}", denied.1);
        assert_eq!(denied.1["error"], "relay_membership_required");
        assert_ne!(denied.1["complete"], true);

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
        // Dev headers must not bypass real auth even for an admitted member.
        assert_eq!(
            request(state.clone(), &host, Some(&key), filter(&key))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(proof("wrong-host.invalid"), body.clone()).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(proof(&host), b"[]".to_vec()).await.0,
            StatusCode::UNAUTHORIZED
        );

        let auth = proof(&host);
        let accepted = post(auth.clone(), body.clone()).await;
        assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
        assert_eq!(accepted.1["complete"], true);
        assert_eq!(accepted.1["community_id"], community.as_uuid().to_string());
        let replay = post(auth, body.clone()).await;
        assert_eq!(replay.0, StatusCode::UNAUTHORIZED, "{}", replay.1);
        assert_ne!(replay.1["complete"], true);
        assert_eq!(post(proof(&host), body).await.0, StatusCode::OK);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_state_snapshot_router_scope_discovery_and_strict_contract() {
        let (state, host, community, key) = setup().await;
        let other = Keys::generate();
        let other_host = format!("other-{}.local", uuid::Uuid::new_v4().simple());
        let other_community = state
            .db
            .ensure_configured_community(Scope::Fleet, &other_host)
            .await
            .unwrap()
            .id;
        let event = EventBuilder::new(Kind::Custom(30078), "encrypted")
            .tags([Tag::identifier("unrelated-app-without-t-tag")])
            .sign_with_keys(&key)
            .unwrap();
        state
            .db
            .replace_parameterized_event(
                Scope::Home(community),
                &event,
                "unrelated-app-without-t-tag",
            )
            .await
            .unwrap();
        let other_event = EventBuilder::new(Kind::Custom(30078), "other-author")
            .tags([Tag::identifier("other")])
            .sign_with_keys(&other)
            .unwrap();
        state
            .db
            .replace_parameterized_event(Scope::Home(community), &other_event, "other")
            .await
            .unwrap();
        state
            .db
            .replace_parameterized_event(
                Scope::Home(other_community),
                &event,
                "unrelated-app-without-t-tag",
            )
            .await
            .unwrap();

        let (status, body) = request(state.clone(), &host, Some(&key), filter(&key)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["complete"], true);
        assert_eq!(body["read_state_snapshot"], 1);
        assert_eq!(body["community_id"], community.as_uuid().to_string());
        assert_eq!(body["pubkey"], key.public_key().to_hex());
        assert_eq!(body["events"], json!([event]));
        let cursor = body["cursor"]
            .as_i64()
            .expect("full snapshot carries a cursor");
        let mut delta = filter(&key);
        delta[0]["received_after"] = json!(cursor);
        let (status, delta_body) = request(state.clone(), &host, Some(&key), delta).await;
        assert_eq!(status, StatusCode::OK, "{delta_body}");
        assert_eq!(delta_body["delta"], true);
        assert_ne!(delta_body["complete"], true);
        assert!(delta_body.get("snapshot_id").is_none());
        // Inside the cursor overlap, so the delta re-reads it.
        assert_eq!(delta_body["events"], json!([event]));
        assert!(delta_body["cursor"].as_i64().unwrap() >= cursor);
        let mut later = filter(&key);
        later[0]["received_after"] =
            json!(cursor + 2 * buzz_db::read_state::SNAPSHOT_CURSOR_OVERLAP_MS);
        let (_, later_body) = request(state.clone(), &host, Some(&key), later).await;
        assert_eq!(later_body["events"], json!([]));
        let info = crate::nip11::nip11_document(&state, &host).await.unwrap();
        assert_eq!(info.read_state_snapshot.as_ref().unwrap()["delta"], 1);
        assert_eq!(
            info.read_state_snapshot.as_ref().unwrap()["community_id"],
            body["community_id"]
        );
        assert!(crate::nip11::nip11_document(&state, "unmapped.invalid")
            .await
            .is_err());
        let (_, other_body) = request(state.clone(), &other_host, Some(&key), filter(&key)).await;
        assert_eq!(
            other_body["community_id"],
            other_community.as_uuid().to_string()
        );
        assert_ne!(other_body["snapshot_id"], body["snapshot_id"]);
        let (status, _) = request(state.clone(), &host, None, filter(&key)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) =
            request(state.clone(), "unmapped.invalid", Some(&key), filter(&key)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = request(state.clone(), &host, Some(&other), filter(&key)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        for (name, value) in [
            ("since", json!(0)),
            ("limit", json!(1)),
            ("#t", json!(["read-state"])),
            ("read_state_snapshot", json!(2)),
            ("read_state_snapshot", json!(false)),
            ("read_state_snapshot", Value::Null),
            ("received_after", json!(-1)),
            ("received_after", json!("1")),
            ("received_after", json!(1.5)),
            ("received_after", Value::Null),
        ] {
            let mut bad = filter(&key);
            bad[0][name] = value;
            let (status, body) = request(state.clone(), &host, Some(&key), bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
            assert_ne!(body["complete"], true);
        }
        let mut delta_since = filter(&key);
        delta_since[0]["received_after"] = json!(cursor);
        delta_since[0]["since"] = json!(0);
        assert_eq!(
            request(state.clone(), &host, Some(&key), delta_since)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        let mut mixed = filter(&key);
        mixed.as_array_mut().unwrap().push(json!({"kinds":[0]}));
        assert_eq!(
            request(state.clone(), &host, Some(&key), mixed).await.0,
            StatusCode::BAD_REQUEST
        );
        let ordinary = json!([{"kinds":[30078], "authors":[key.public_key().to_hex()]}]);
        let (status, body) = request(state, &host, Some(&key), ordinary).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_array());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_state_snapshot_router_corruption_and_storage_failure_are_not_complete() {
        let (state, host, community, key) = setup().await;
        let event = EventBuilder::new(Kind::Custom(30078), "payload")
            .tags([Tag::identifier("fixture")])
            .sign_with_keys(&key)
            .unwrap();
        state
            .db
            .replace_parameterized_event(Scope::Home(community), &event, "fixture")
            .await
            .unwrap();
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        for malformed in [json!(42), json!([["d", "fixture"]])] {
            sqlx::query(
                "UPDATE events SET tags=$1, content='corrupt' WHERE community_id=$2 AND id=$3",
            )
            .bind(malformed)
            .bind(community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .execute(&pool)
            .await
            .unwrap();
            let (status, body) = request(state.clone(), &host, Some(&key), filter(&key)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(body["error"], UNREADABLE);
            assert_ne!(body["complete"], true);
            assert!(body.get("events").is_none());
        }
        // Real DB error, not a mocked empty query: lock out the relation in this
        // isolated per-test DB, while tenant/auth lookups remain usable.
        sqlx::query("ALTER TABLE events RENAME TO snapshot_unavailable_events")
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = request(state, &host, Some(&key), filter(&key)).await;
        sqlx::query("ALTER TABLE snapshot_unavailable_events RENAME TO events")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        // A storage failure may pass, so it stays distinct from corruption.
        assert_eq!(
            body["error"],
            "read_state_snapshot unavailable; cannot prove complete"
        );
        assert_ne!(body["complete"], true);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_state_snapshot_router_advertised_event_array_byte_boundary() {
        let (state, host, community, key) = setup().await;
        let info = crate::nip11::nip11_document(&state, &host).await.unwrap();
        let descriptor = info.read_state_snapshot.unwrap();
        let budget = descriptor["max_event_array_bytes"].as_u64().unwrap() as usize;
        assert_eq!(budget, buzz_db::read_state::MAX_SNAPSHOT_BYTES);
        assert!(descriptor.get("max_bytes").is_none());

        // ASCII content adds exactly one encoded byte per character; timestamp,
        // event id and signature widths stay fixed across these signed events.
        let make = |content: String, timestamp| {
            EventBuilder::new(Kind::Custom(30078), content)
                .tags([Tag::identifier("byte-boundary")])
                .custom_created_at(nostr::Timestamp::from(timestamp))
                .sign_with_keys(&key)
                .unwrap()
        };
        let overhead = serde_json::to_vec(&json!([make(String::new(), 1789090000)]))
            .unwrap()
            .len();
        for extra in 0..=1 {
            let event = make(
                "x".repeat(budget - overhead + extra),
                1789090001 + extra as u64,
            );
            assert_eq!(
                serde_json::to_vec(&json!([event])).unwrap().len(),
                budget + extra
            );
            state
                .db
                .replace_parameterized_event(Scope::Home(community), &event, "byte-boundary")
                .await
                .unwrap();
            let (status, body) = request(state.clone(), &host, Some(&key), filter(&key)).await;
            if extra == 0 {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["complete"], true);
                assert_eq!(serde_json::to_vec(&body["events"]).unwrap().len(), budget);
                // Discovery bounds the array, not the larger success envelope.
                assert!(serde_json::to_vec(&body).unwrap().len() > budget);
            } else {
                assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
                assert_ne!(body["complete"], true);
                assert!(body.get("events").is_none());
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_state_snapshot_router_beyond_page_cap_and_overflow() {
        let (state, host, community, key) = setup().await;
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        // Same-second plateau > ordinary 1,000 cap, including unrelated data.
        for n in 0..1001 {
            let event = EventBuilder::new(Kind::Custom(30078), "payload")
                .custom_created_at(nostr::Timestamp::from(1789090000))
                .tags([Tag::identifier(format!("fixture-{n}"))])
                .sign_with_keys(&key)
                .unwrap();
            state
                .db
                .insert_event(Scope::Home(community), &event)
                .await
                .unwrap();
        }
        let (status, body) = request(state.clone(), &host, Some(&key), filter(&key)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["events"].as_array().unwrap().len(), 1001);
        // Stored byte preflight must reject before decoding these corrupt rows.
        sqlx::query("UPDATE events SET content=repeat('x', 9000) WHERE community_id=$1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = request(state.clone(), &host, Some(&key), filter(&key)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_ne!(body["complete"], true);
        sqlx::query("DELETE FROM events WHERE community_id=$1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        // Count overflow must not masquerade as a capped complete response.
        sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig)
            SELECT $1, decode(md5(n::text)||md5(n::text),'hex'),$2,to_timestamp(1789090000),30078,'[]','',decode(repeat('00',64),'hex')
            FROM generate_series(1,4097) n")
            .bind(community.as_uuid()).bind(key.public_key().to_bytes().to_vec()).execute(&pool).await.unwrap();
        let (status, body) = request(state, &host, Some(&key), filter(&key)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_ne!(body["complete"], true);
    }
}
