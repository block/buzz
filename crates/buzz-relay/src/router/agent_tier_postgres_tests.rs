//! The agent rate tier admin routes through the production router.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use nostr::Keys;
use serde_json::{json, Value};

use super::migration_postgres_tests::{request_json, signed_request, ADMIN_HOST};
use crate::{
    admission::agent_tier,
    config::{AdminAuth, AdminConfig, Config},
    state::tests::build_test_state,
};

async fn tier(
    app: &axum::Router,
    method: Method,
    keys: Option<&Keys>,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let body = body.map_or_else(Vec::new, |body| body.to_string().into_bytes());
    let (status, _, body) =
        request_json(app, signed_request(ADMIN_HOST, method, path, keys, body)).await;
    (status, body)
}

/// An operator sets an agent's tier on one relay instance, and every instance
/// then reads it and applies its limit.
/// Mutation: let a moderator set tiers → RED (403 expected). Store the tier
/// per instance → RED (instance B still reads standard). Stop passing the PUT
/// body to NIP-98 verification → RED (the swapped body sets the tier).
#[tokio::test]
#[ignore = "requires Postgres and Redis — runs in postgres-ci nextest lane"]
async fn an_operator_sets_an_agents_rate_tier_for_every_relay_instance() {
    let operator = Keys::generate();
    let moderator = Keys::generate();
    let agent = Keys::generate().public_key();
    let mut config = Config::for_test();
    config.require_relay_membership = false;
    config.relay_operator_pubkeys = vec![operator.public_key().to_hex()];
    config.admin = Some(AdminConfig {
        host: ADMIN_HOST.into(),
        auth: AdminAuth::Nip98,
        web_dir: None,
    });
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let state_a = build_test_state(config.clone(), pool.clone()).await;
    let state_b = build_test_state(config, pool).await;
    state_a
        .db
        .control_plane()
        .upsert_relay_operator(
            moderator.public_key().as_bytes(),
            "moderator",
            operator.public_key().as_bytes(),
            true,
        )
        .await
        .unwrap();
    let app_a = super::build_router(Arc::clone(&state_a));
    let app_b = super::build_router(Arc::clone(&state_b));
    let path = format!("/api/admin/v1/agents/{}/rate-tier", agent.to_hex());
    let elevated = Some(json!({"tier": "elevated"}));
    let flags = &state_a.feature_flags;
    let standard_limit =
        flags.deployment_default(&crate::settings::AGENT_STANDARD_MESSAGES_PER_MIN);
    let elevated_limit =
        flags.deployment_default(&crate::settings::AGENT_ELEVATED_MESSAGES_PER_MIN);
    let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());

    assert_eq!(
        tier(&app_a, Method::GET, None, &path, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        tier(
            &app_a,
            Method::PUT,
            Some(&moderator),
            &path,
            elevated.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        tier(&app_a, Method::GET, Some(&moderator), &path, None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for body in [json!({"tier": "gold"}), json!({"tier": "elevated", "x": 1})] {
        assert_eq!(
            tier(&app_a, Method::PUT, Some(&operator), &path, Some(body))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        tier(
            &app_a,
            Method::PUT,
            Some(&operator),
            "/api/admin/v1/agents/not-a-key/rate-tier",
            elevated.clone()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    // The operator signs one body and the request carries another.
    let signed = json!({"tier": "standard"}).to_string().into_bytes();
    let (parts, _) =
        signed_request(ADMIN_HOST, Method::PUT, &path, Some(&operator), signed).into_parts();
    let swapped = axum::http::Request::from_parts(
        parts,
        axum::body::Body::from(json!({"tier": "platform"}).to_string()),
    );
    assert_eq!(
        request_json(&app_a, swapped).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        tier(&app_b, Method::GET, Some(&operator), &path, None).await,
        (
            StatusCode::OK,
            json!({
                "pubkey": agent.to_hex(),
                "tier": "standard",
                "messagesPerMinute": standard_limit,
            })
        )
    );

    let set = json!({
        "pubkey": agent.to_hex(),
        "tier": "elevated",
        "messagesPerMinute": elevated_limit,
    });
    assert_eq!(
        tier(&app_a, Method::PUT, Some(&operator), &path, elevated).await,
        (StatusCode::OK, set.clone())
    );
    assert_eq!(
        tier(&app_b, Method::GET, Some(&operator), &path, None).await,
        (StatusCode::OK, set)
    );
    assert_eq!(
        agent_tier::agent_messages_per_min(&state_b, community, &agent).await,
        Ok(elevated_limit)
    );

    let reset = Some(json!({"tier": "standard"}));
    assert_eq!(
        tier(&app_b, Method::PUT, Some(&operator), &path, reset)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        agent_tier::agent_messages_per_min(&state_a, community, &agent).await,
        Ok(standard_limit)
    );
}
