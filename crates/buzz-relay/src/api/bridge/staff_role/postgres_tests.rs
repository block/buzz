use super::*;
use crate::{
    api::bridge::membership_snapshot::postgres_tests::{post, proof, setup},
    config::AdminConfig,
};
use axum::{body::Body, http::Request};
use nostr::{Keys, Kind};
use std::sync::Arc;
use tower::ServiceExt;

struct Relay {
    state: Arc<AppState>,
    host: String,
}

impl Relay {
    async fn new(auth: Option<AdminAuth>) -> Self {
        let (state, host, ..) = setup().await;
        let mut state = (*state).clone();
        let config = Arc::make_mut(&mut state.config);
        config.admin = auth.map(|auth| AdminConfig {
            host: "admin.example".to_owned(),
            auth,
            web_dir: None,
        });
        // Off by default; `setup` turns it on.
        config.membership_snapshot_enabled = false;
        Self {
            state: Arc::new(state),
            host,
        }
    }

    async fn signed(&self, viewer: &Keys, filters: Value) -> (StatusCode, Value) {
        let (auth, _) = proof(viewer, &self.host, &filters, true);
        post(self.state.clone(), &self.host, filters, Some(auth), None).await
    }

    /// The signed answer to `viewer` asking about itself, checked and parsed.
    async fn role(&self, viewer: &Keys) -> Value {
        let (status, body) = self.signed(viewer, filter(viewer)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let [event]: [nostr::Event; 1] = serde_json::from_value(body).unwrap();
        event.verify().unwrap();
        assert_eq!(event.pubkey, self.state.relay_keypair.public_key());
        assert_eq!(event.kind, Kind::Custom(39012));
        let viewer = viewer.public_key().to_hex();
        let tags: Vec<_> = event.tags.iter().map(|tag| tag.as_slice()).collect();
        assert_eq!(tags, [["d", &viewer], ["p", &viewer]]);
        serde_json::from_str(&event.content).unwrap()
    }

    async fn grant(&self, key: &Keys, role: &str) {
        self.state
            .db
            .control_plane()
            .upsert_relay_operator(key.public_key().as_bytes(), role, &[1; 32], true)
            .await
            .unwrap();
    }
}

fn filter(viewer: &Keys) -> Value {
    json!([{"kinds": [39012], "#p": [viewer.public_key().to_hex()]}])
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn staff_role_answers_each_key_with_its_current_role() {
    let relay = Relay::new(Some(AdminAuth::Nip98)).await;
    let (moderator, operator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    relay.grant(&moderator, "moderator").await;
    relay.grant(&operator, "operator").await;

    assert_eq!(relay.role(&moderator).await, json!({"role": "moderator"}));
    assert_eq!(relay.role(&operator).await, json!({"role": "operator"}));
    assert_eq!(relay.role(&member).await, json!({"role": null}));
    let itself = relay.state.relay_keypair.clone();
    assert!(relay.role(&itself).await.get("role").is_some());

    relay.grant(&member, "moderator").await;
    assert_eq!(relay.role(&member).await, json!({"role": "moderator"}));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn staff_role_refuses_every_other_subject_and_filter() {
    let relay = Relay::new(Some(AdminAuth::Nip98)).await;
    let (viewer, moderator) = (Keys::generate(), Keys::generate());
    relay.grant(&moderator, "moderator").await;
    let own = viewer.public_key().to_hex();
    let other = moderator.public_key().to_hex();

    let limited = json!([{"kinds": [39012], "#p": [own], "limit": 1}]);
    assert_eq!(relay.signed(&viewer, limited).await.0, StatusCode::OK);
    for filters in [
        filter(&moderator),
        json!([{"kinds": [39012]}]),
        json!([{"kinds": [39012], "#p": [own, other]}]),
        json!([{"kinds": [39012, 9], "#p": [own]}]),
        json!([{"kinds": [39012], "#p": [own], "since": 1}]),
        json!([{"kinds": [39012], "#p": [own]}, {"kinds": [9]}]),
        json!([
            {"kinds": [39012], "#p": [own]},
            {"kinds": [39008], "#p": [own], "#t": ["stream"], "membership_snapshot": 1},
        ]),
    ] {
        let (status, body) = relay.signed(&viewer, filters.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{filters}: {body}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn staff_role_needs_a_signature_even_where_other_reads_do_not() {
    let relay = Relay::new(Some(AdminAuth::Nip98)).await;
    let moderator = Keys::generate();
    relay.grant(&moderator, "moderator").await;
    let send = |filters: Value| {
        let request = Request::post("/query")
            .header("host", &relay.host)
            .header("x-pubkey", moderator.public_key().to_hex())
            .body(Body::from(filters.to_string()))
            .unwrap();
        crate::router::build_router(relay.state.clone()).oneshot(request)
    };

    let ordinary = send(json!([{"kinds": [9], "limit": 1}])).await.unwrap();
    assert_eq!(ordinary.status(), StatusCode::OK);
    let role = send(filter(&moderator)).await.unwrap();
    assert_eq!(role.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn staff_role_is_null_for_everyone_unless_the_admin_api_checks_keys() {
    let moderator = Keys::generate();
    for (auth, answer) in [
        (None, json!({"role": null})),
        (
            Some(AdminAuth::Disabled),
            json!({"role": null, "open_reads": true}),
        ),
    ] {
        let relay = Relay::new(auth).await;
        relay.grant(&moderator, "moderator").await;
        assert_eq!(relay.role(&moderator).await, answer);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn staff_role_lookup_failure_is_not_a_missing_role() {
    let relay = Relay::new(Some(AdminAuth::Nip98)).await;
    let viewer = Keys::generate();
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    sqlx::query("ALTER TABLE relay_operators RENAME TO relay_operators_gone")
        .execute(&pool)
        .await
        .unwrap();
    let (status, _) = relay.signed(&viewer, filter(&viewer)).await;
    sqlx::query("ALTER TABLE relay_operators_gone RENAME TO relay_operators")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

/// A key admitted only as a channel's named membership authority (NIP-MA)
/// reads that channel's authority kinds and nothing else: its staff role
/// query is refused before it is answered, even for a key that is staff.
/// Mutation: move the authority-only gate in `query_member_events` below the
/// staff role query → RED (it is answered).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn staff_role_is_refused_to_an_authority_only_key() {
    let relay = Relay::new(Some(AdminAuth::Nip98)).await;
    let authority = Keys::generate();
    relay.grant(&authority, "operator").await;
    let community = relay
        .state
        .db
        .lookup_community_by_host(buzz_db::Scope::Fleet, &relay.host)
        .await
        .unwrap()
        .expect("the test community");
    let tenant = buzz_core::TenantContext::resolved(community.id, relay.host.clone());
    let body = serde_json::to_vec(&filter(&authority)).unwrap();

    let caller = crate::api::bridge::admitted_authority_caller(authority.public_key()).unwrap();
    let (status, Json(body_refused)) =
        crate::api::bridge::query_member_events(&relay.state, &tenant, &body, &caller)
            .await
            .expect_err("an authority-only key has no staff role read");
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body_refused["error"],
        crate::handlers::membership_authority::AUTHORITY_READS_PLAIN_ONLY
    );

    // The same filter answers the same key admitted as itself.
    let caller = crate::api::bridge::admitted_caller(authority.public_key()).unwrap();
    let Json(answer) =
        crate::api::bridge::query_member_events(&relay.state, &tenant, &body, &caller)
            .await
            .expect("a member's own staff role");
    assert_eq!(answer[0]["kind"], 39012);
}
