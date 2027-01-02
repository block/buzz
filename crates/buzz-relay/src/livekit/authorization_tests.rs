//! Authorization inherited from the retired audio transport, through real HTTP.
use super::{
    postgres_tests::{proof, request_with_tag},
    test_support::Mock,
};
use axum::http::StatusCode;
use buzz_core::{CommunityId, TenantContext};
use nostr::Keys;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

struct Fixture {
    state: Arc<crate::state::AppState>,
    mock: Mock,
    host: String,
    community: CommunityId,
    creator: Keys,
    actor: Keys,
    parent: Uuid,
    child: Uuid,
}
impl Fixture {
    async fn new() -> Self {
        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mut state = (*base).clone();
        Arc::make_mut(&mut state.config).require_relay_membership = false;
        Arc::make_mut(&mut state.config).allow_nip_oa_auth = true;
        let mock = Mock::start().await;
        state.livekit = Arc::new(mock.control.clone().into());
        let host = format!("auth-{}.local", Uuid::new_v4());
        let community = state
            .db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let creator = Keys::generate();
        let actor = Keys::generate();
        let mut channels = Vec::new();
        for ttl in [None, Some(600)] {
            channels.push(
                state
                    .db
                    .create_channel(
                        buzz_db::Scope::Home(community),
                        "auth-huddle",
                        buzz_db::channel::ChannelType::Stream,
                        buzz_db::channel::ChannelVisibility::Private,
                        None,
                        &creator.public_key().to_bytes(),
                        ttl,
                    )
                    .await
                    .unwrap()
                    .id,
            );
        }
        let (parent, child) = (channels[0], channels[1]);
        let content = json!({"ephemeral_channel_id":child.to_string()}).to_string();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(48100), &content)
            .tags([nostr::Tag::parse(["h", &parent.to_string()]).unwrap()])
            .sign_with_keys(&creator)
            .unwrap();
        sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,channel_id) VALUES ($1,$2,$3,NOW(),48100,$4,$5,$6,$7)")
            .bind(community.as_uuid()).bind(event.id.to_bytes().to_vec())
            .bind(creator.public_key().to_bytes().to_vec()).bind(serde_json::to_value(&event.tags).unwrap())
            .bind(content).bind(hex::decode(event.sig.to_string()).unwrap()).bind(parent)
            .execute(state.db.pool()).await.unwrap();
        Self {
            state: Arc::new(state),
            mock,
            host,
            community,
            creator,
            actor,
            parent,
            child,
        }
    }
    async fn role(&self, channel: Uuid, key: &Keys, role: Option<&str>) {
        sqlx::query(
            "DELETE FROM channel_members WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(key.public_key().to_bytes().to_vec())
        .execute(self.state.db.pool())
        .await
        .unwrap();
        if let Some(role) = role {
            sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role,invited_by) VALUES ($1,$2,$3,$4::member_role,$5)")
                .bind(self.community.as_uuid()).bind(channel).bind(key.public_key().to_bytes().to_vec())
                .bind(role).bind(self.creator.public_key().to_bytes().to_vec())
                .execute(self.state.db.pool()).await.unwrap();
        }
        self.state.invalidate_membership(
            &TenantContext::resolved(self.community, self.host.clone()),
            channel,
            &key.public_key().to_bytes(),
        );
    }
    async fn join(
        &self,
        channel: Uuid,
        parent: Option<Uuid>,
        key: &Keys,
        tag: Option<&str>,
    ) -> (StatusCode, Value) {
        let path = format!("/huddle/{channel}");
        let body = serde_json::to_vec(&json!({"op":"join", "parent_channel_id":parent})).unwrap();
        let signed = proof(key, &self.host, &path, &body);
        request_with_tag(self.state.clone(), &self.host, &path, &signed, &body, tag).await
    }
    async fn member(&self) -> bool {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_members WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3)")
            .bind(self.community.as_uuid()).bind(self.child).bind(self.actor.public_key().to_bytes().to_vec())
            .fetch_one(self.state.db.pool()).await.unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.mock.server.abort();
    }
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_huddle_authority_requires_both_scopes_and_commits_auto_add_only_on_success() {
    let f = Fixture::new().await;
    for (parent, child, allowed) in [
        (Some("member"), None, true),
        (Some("member"), Some("member"), true),
        (Some("member"), Some("guest"), false),
        // A writer may post chat only, never speak.
        (Some("member"), Some("writer"), false),
        (Some("writer"), None, false),
        (Some("writer"), Some("member"), false),
        (Some("guest"), None, false),
        (Some("guest"), Some("member"), false),
        (None, Some("member"), false),
        (None, None, false),
    ] {
        f.role(f.parent, &f.actor, parent).await;
        f.role(f.child, &f.actor, child).await;
        f.mock.control.trace_steps.lock().unwrap().clear();
        let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
        assert_eq!(
            status,
            if allowed {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "parent={parent:?}, child={child:?}: {response}"
        );
        assert_eq!(f.member().await, child.is_some() || allowed);
        assert_eq!(
            f.mock.control.trace_steps.lock().unwrap().len(),
            usize::from(allowed)
        );
    }
    // A client-supplied parent hint cannot create a link, including for an existing member.
    f.role(f.parent, &f.actor, Some("member")).await;
    f.role(f.child, &f.actor, Some("member")).await;
    for parent in [None, Some(Uuid::new_v4())] {
        assert_eq!(
            f.join(f.child, parent, &f.actor, None).await.0,
            StatusCode::FORBIDDEN
        );
    }
    // Announce parents deny a nonmember, even if they already belong to the huddle.
    sqlx::query(
        "UPDATE channels SET visibility='open',join_role='guest' WHERE community_id=$1 AND id=$2",
    )
    .bind(f.community.as_uuid())
    .bind(f.parent)
    .execute(f.state.db.pool())
    .await
    .unwrap();
    f.role(f.parent, &f.actor, None).await;
    assert_eq!(
        f.join(f.child, Some(f.parent), &f.actor, None).await.0,
        StatusCode::FORBIDDEN
    );
    f.role(f.parent, &f.actor, Some("member")).await;
    assert_eq!(
        f.join(f.child, Some(f.parent), &f.actor, None).await.0,
        StatusCode::OK
    );

    // Prechecks cannot authorize a commit after either scope changes. The same
    // HTTP request crosses the barrier; no test calls the transaction directly.
    for (scope, change) in [
        (f.child, "recreate"),
        (f.parent, "guest"),
        (f.child, "guest"),
        // The auto-add must not promote a writer added since the pre-check.
        (f.child, "writer"),
        (f.parent, "archive"),
        (f.child, "archive"),
        (f.child, "admin_adds"),
        // Last: the link stays deleted.
        (f.parent, "unlink"),
    ] {
        f.role(f.parent, &f.actor, Some("member")).await;
        f.role(f.child, &f.actor, None).await;
        sqlx::query("UPDATE channels SET archived_at=NULL,admin_adds=false,created_by=$3 WHERE community_id=$1 AND id=ANY($2)")
            .bind(f.community.as_uuid())
            .bind(vec![f.parent, f.child])
            .bind(f.creator.public_key().to_bytes().to_vec())
            .execute(f.state.db.pool())
            .await
            .unwrap();
        let (arrived, release) =
            crate::nip_fi_test_hooks::huddle_membership_lock_hook::arm(f.community);
        let path = format!("/huddle/{}", f.child);
        let body = serde_json::to_vec(&json!({"op":"join","parent_channel_id":f.parent})).unwrap();
        let signed = proof(&f.actor, &f.host, &path, &body);
        let state = f.state.clone();
        let host = f.host.clone();
        let joining = tokio::spawn(async move {
            request_with_tag(state, &host, &path, &signed, &body, None).await
        });
        tokio::time::timeout(Duration::from_secs(10), arrived)
            .await
            .unwrap()
            .unwrap();
        match change {
            "guest" | "writer" => f.role(scope, &f.actor, Some(change)).await,
            "archive" => {
                sqlx::query(
                    "UPDATE channels SET archived_at=NOW() WHERE community_id=$1 AND id=$2",
                )
                .bind(f.community.as_uuid())
                .bind(scope)
                .execute(f.state.db.pool())
                .await
                .unwrap();
            }
            "unlink" => {
                sqlx::query("UPDATE events SET deleted_at=NOW() WHERE community_id=$1 AND channel_id=$2 AND kind=48100")
                .bind(f.community.as_uuid()).bind(f.parent).execute(f.state.db.pool()).await.unwrap();
            }
            // Only the huddle's owners and admins add anyone now.
            "admin_adds" => {
                sqlx::query("UPDATE channels SET admin_adds=true WHERE community_id=$1 AND id=$2")
                    .bind(f.community.as_uuid())
                    .bind(scope)
                    .execute(f.state.db.pool())
                    .await
                    .unwrap();
            }
            // The huddle UUID now names a row with another creator: only the
            // locked row's creator may select the link.
            "recreate" => {
                sqlx::query("UPDATE channels SET created_by=$3 WHERE community_id=$1 AND id=$2")
                    .bind(f.community.as_uuid())
                    .bind(scope)
                    .bind(Keys::generate().public_key().to_bytes().to_vec())
                    .execute(f.state.db.pool())
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let before = f.mock.control.trace_steps.lock().unwrap().len();
        release.notify_one();
        let (status, response) = tokio::time::timeout(Duration::from_secs(10), joining)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{scope} {change}: {response}"
        );
        assert_eq!(
            f.mock.control.trace_steps.lock().unwrap().len(),
            before,
            "refusal must mint nothing"
        );
        assert_eq!(
            f.member().await,
            scope == f.child && matches!(change, "guest" | "writer"),
            "failed auto-add must roll back, preserving an external writer"
        );
    }
    let joins: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE community_id=$1 AND kind=48101")
            .bind(f.community.as_uuid())
            .fetch_one(f.state.db.pool())
            .await
            .unwrap();
    assert_eq!(
        joins, 0,
        "issuing a grant is not a verified participant join"
    );
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_full_room_adds_no_member_and_a_join_is_visible_to_chat_at_once() {
    let f = Fixture::new().await;
    f.role(f.parent, &f.actor, Some("member")).await;
    let room = buzz_huddle_gate::room_name(
        "buzz-http-test",
        buzz_huddle_gate::Name::Main {
            community: f.community.as_uuid().as_u128(),
            huddle: f.child.as_u128(),
        },
    );
    f.mock.rooms.lock().unwrap().insert(
        room,
        vec![livekit_protocol::ParticipantInfo {
            identity: "seated".into(),
            ..Default::default()
        }],
    );
    let cap = |seats| {
        f.mock
            .cap
            .store(seats, std::sync::atomic::Ordering::Relaxed)
    };
    cap(1);
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(response["error"]["code"], "huddle_full");
    assert!(!f.member().await, "a refused join must add no member");

    cap(2);
    let sweeps = || std::mem::take(&mut *f.mock.control.wanted.lock().unwrap());
    sweeps();
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(f.member().await);
    assert!(sweeps().is_empty(), "the join webhook asks, not the grant");
    // Admission cached "not a member" a moment ago; chat reads this cache.
    assert!(f
        .state
        .is_member_cached(f.community, f.child, &f.actor.public_key().to_bytes())
        .await
        .unwrap());

    // Someone who is already a member gains nothing here, so LiveKit decides.
    cap(1);
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(status, StatusCode::OK, "{response}");
}

/// An invitation nobody can accept must not be posted.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_start_is_refused_unless_someone_could_join() {
    let f = Fixture::new().await;
    let post = |state: &crate::state::AppState, kind: u16, media: bool| {
        let mut tags = vec![nostr::Tag::parse(["h", &f.parent.to_string()]).unwrap()];
        if media {
            tags.push(nostr::Tag::parse(["media", "livekit"]).unwrap());
        }
        let content = json!({"ephemeral_channel_id":f.child.to_string()}).to_string();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), content)
            .tags(tags)
            .sign_with_keys(&f.creator)
            .unwrap();
        let body = serde_json::to_vec(&event).unwrap();
        let signed = proof(&f.creator, &f.host, "/events", &body);
        let state = Arc::new(state.clone());
        let host = f.host.clone();
        async move { request_with_tag(state, &host, "/events", &signed, &body, None).await }
    };
    let mut state = (*f.state).clone();
    Arc::make_mut(&mut state.config).ephemeral_ttl_override = Some(600);
    Arc::make_mut(&mut state.config).livekit = None;
    let (status, body) = post(&state, 48100, true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        "invalid: Huddles are not available on this relay"
    );

    Arc::make_mut(&mut state.config).livekit = Some(f.mock.control.config.clone());
    let (status, body) = post(&state, 48100, false).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid: update Buzz to start a Huddle");

    f.mock
        .fail_probes
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(f.mock.control.reprobe().await.is_err());
    let (status, body) = post(&state, 48100, true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body,
        json!({"error":"error: Huddles are unavailable right now, try again","sent":false})
    );
    // An outage must not keep a huddle open.
    let (status, body) = post(&state, 48103, false).await;
    assert_eq!(
        (status, &body["accepted"]),
        (StatusCode::OK, &json!(true)),
        "{body}"
    );

    f.mock
        .fail_probes
        .store(false, std::sync::atomic::Ordering::Relaxed);
    f.mock.control.reprobe().await.unwrap();
    let (status, body) = post(&state, 48100, true).await;
    assert_eq!(
        (status, &body["accepted"]),
        (StatusCode::OK, &json!(true)),
        "{body}"
    );
}

/// Mutation: dropping the readiness check before commit leaves a member row
/// behind the 503.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_join_without_revocation_adds_no_member() {
    let f = Fixture::new().await;
    f.role(f.parent, &f.actor, Some("member")).await;
    for (failing, expected) in [
        (true, StatusCode::SERVICE_UNAVAILABLE),
        (false, StatusCode::OK),
    ] {
        f.mock
            .fail_probes
            .store(failing, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(f.mock.control.reprobe().await.is_err(), failing);
        let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
        assert_eq!(status, expected, "failing={failing}: {response}");
        assert_eq!(f.member().await, !failing);
    }
}

// Only the external issuer verifier is replaced. Pairing, deny-map evaluation,
// owner linking, DB authority, transaction fences and token minting stay real.
struct Assertion(buzz_auth::VerifiedAssertion);
impl buzz_auth::VerifyAssertion for Assertion {
    fn verify_assertion(
        &self,
        _: &str,
        _: &buzz_auth::CommunityBinding,
    ) -> Result<buzz_auth::VerifiedAssertion, buzz_auth::VerifierError> {
        Ok(self.0.clone())
    }
}
impl Fixture {
    fn fi(&mut self, assertion: buzz_auth::VerifiedAssertion) {
        let state = Arc::make_mut(&mut self.state);
        let config = Arc::make_mut(&mut state.config);
        config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
            &format!("https://{}", self.host),
            &["test-issuer"],
        );
        state.nip_fi_verifier = Some(Arc::new(Assertion(assertion)));
        state.nip_fi_deny_map = Some(Arc::new(buzz_auth::NipFiDenyMap::new(
            32,
            vec![buzz_auth::IssuerCapacity {
                issuer: "test-issuer".into(),
                capacity: 32,
            }],
        )));
    }
    async fn fi_join(
        state: Arc<crate::state::AppState>,
        host: String,
        channel: Uuid,
        parent: Uuid,
        key: Keys,
    ) -> (StatusCode, Value) {
        Self::fi_request(
            state,
            host,
            channel,
            key,
            json!({"op":"join","parent_channel_id":parent}),
            None,
        )
        .await
    }
    async fn fi_request(
        state: Arc<crate::state::AppState>,
        host: String,
        channel: Uuid,
        key: Keys,
        body: Value,
        tag: Option<&str>,
    ) -> (StatusCode, Value) {
        Self::evidence_request(state, host, channel, key, body, tag, "Bearer a.b.c").await
    }
    async fn evidence_request(
        state: Arc<crate::state::AppState>,
        host: String,
        channel: Uuid,
        key: Keys,
        body: Value,
        tag: Option<&str>,
        evidence: &str,
    ) -> (StatusCode, Value) {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let path = format!("/huddle/{channel}");
        let body = serde_json::to_vec(&body).unwrap();
        let signed = proof(&key, &host, &path, &body);
        let mut request = Request::post(path)
            .header("host", host)
            .header("authorization", signed)
            .header(buzz_auth::CLIENT_ATTACHED_HEADER, evidence);
        if let Some(tag) = tag {
            request = request.header("x-auth-tag", tag);
        }
        let response = crate::router::build_router(state)
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&body)
                .unwrap_or_else(|_| json!({"body": String::from_utf8_lossy(&body)})),
        )
    }
    /// Enforce NIP-FI with this community's allowlist as its only issuer.
    async fn allowlist(&mut self) {
        let config = Arc::make_mut(&mut Arc::make_mut(&mut self.state).config);
        config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        config.nip_fi.source = crate::nip_fi_config::CommunitySource::Database;
        assert!(config.nip_fi.is_virtual_only());
        let scope = buzz_db::Scope::Home(self.community);
        let _ = self
            .state
            .db
            .add_relay_member(
                scope.clone(),
                &self.creator.public_key().to_hex(),
                "admin",
                None,
                &self.creator,
            )
            .await
            .unwrap();
        self.state
            .db
            .set_nip_fi_allowlist_enabled(scope, &self.host, true)
            .await
            .unwrap()
            .expect("community host");
    }
    /// Add `key` to the allowlist, or remove it.
    async fn list(&self, key: &Keys, add: bool) {
        let (_, outcome) = self
            .state
            .db
            .mutate_nip_fi_allowlist(
                buzz_db::Scope::Home(self.community),
                &self.creator.public_key().to_bytes(),
                &key.public_key().to_bytes(),
                &Keys::generate().public_key().to_bytes(),
                chrono::Utc::now().timestamp() as u64,
                add,
            )
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Applied { .. }
        ));
    }
    /// Join as the actor on its own allowlist grant, or on `owner`'s.
    fn allowlisted_join(
        &self,
        owner: Option<&Keys>,
    ) -> impl std::future::Future<Output = (StatusCode, Value)> + Send + 'static {
        let audience = format!("https://{}", self.host);
        let now = chrono::Utc::now().timestamp() as u64;
        let event = match owner {
            None => {
                buzz_auth::build_self_virtual_assertion_event(&self.actor, &audience, now, now + 60)
            }
            Some(owner) => buzz_auth::build_delegated_virtual_assertion_event(
                &self.actor,
                owner,
                &audience,
                now,
                now + 60,
                &buzz_auth::default_delegation_conditions(now + 3600),
            ),
        }
        .unwrap();
        let evidence = buzz_auth::encode_virtual_assertion_header(&event).unwrap();
        let (state, host, key) = (self.state.clone(), self.host.clone(), self.actor.clone());
        let (parent, child) = (self.parent, self.child);
        async move {
            let body = json!({"op":"join","parent_channel_id":parent});
            Self::evidence_request(state, host, child, key, body, None, &evidence).await
        }
    }
    async fn with_fi(&self) -> (StatusCode, Value) {
        Self::fi_join(
            self.state.clone(),
            self.host.clone(),
            self.child,
            self.parent,
            self.actor.clone(),
        )
        .await
    }
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_agent_requires_its_token_owner_and_never_falls_back_to_human() {
    for case in [
        "member",
        "nonmember",
        "banned",
        "other-owner",
        "owner-guest",
        "late-owner-removal",
    ] {
        let mut f = Fixture::new().await;
        let owner = Keys::generate();
        Arc::make_mut(&mut Arc::make_mut(&mut f.state).config).allow_nip_oa_auth = false;
        f.role(f.parent, &f.actor, Some("member")).await;
        f.role(f.child, &f.actor, Some("member")).await;
        for channel in [f.parent, f.child] {
            f.role(
                channel,
                &owner,
                Some(if case == "owner-guest" {
                    "guest"
                } else {
                    "member"
                }),
            )
            .await;
        }
        Arc::make_mut(&mut Arc::make_mut(&mut f.state).config).require_relay_membership = true;
        if case != "nonmember" {
            let _ = f
                .state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &owner.public_key().to_hex(),
                    "member",
                    None,
                    &f.creator,
                )
                .await
                .unwrap();
        }
        if case == "banned" {
            let _ = f
                .state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &f.actor.public_key().to_hex(),
                    "member",
                    None,
                    &f.creator,
                )
                .await
                .unwrap();
            f.state
                .db
                .ban_community_member(
                    buzz_db::Scope::Home(f.community),
                    &owner.public_key().to_bytes(),
                    &f.creator.public_key().to_bytes(),
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        if case == "other-owner" {
            for key in [&f.actor, &f.creator] {
                f.state
                    .db
                    .ensure_user_for_authorization(
                        buzz_db::Scope::Home(f.community),
                        &key.public_key().to_bytes(),
                    )
                    .await
                    .unwrap();
            }
            assert!(f
                .state
                .db
                .set_agent_owner_for_authorization(
                    buzz_db::Scope::Home(f.community),
                    &f.actor.public_key().to_bytes(),
                    &f.creator.public_key().to_bytes()
                )
                .await
                .unwrap());
        }
        f.fi(buzz_auth::VerifiedAssertion::for_test(
            Some(f.actor.public_key()),
            vec![chrono::Utc::now() + chrono::Duration::minutes(5)],
        )
        .with_owner_for_test(owner.public_key()));
        let (status, response) = if case == "late-owner-removal" {
            let (arrived, release) =
                crate::nip_fi_test_hooks::huddle_membership_lock_hook::arm(f.community);
            let joining = tokio::spawn(Fixture::fi_join(
                f.state.clone(),
                f.host.clone(),
                f.child,
                f.parent,
                f.actor.clone(),
            ));
            tokio::time::timeout(Duration::from_secs(10), arrived)
                .await
                .unwrap()
                .unwrap();
            let _ = f
                .state
                .db
                .remove_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &owner.public_key().to_hex(),
                    &f.creator,
                )
                .await
                .unwrap();
            release.notify_one();
            joining.await.unwrap()
        } else {
            f.with_fi().await
        };
        assert_eq!(
            status,
            if case == "member" {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "{case}: {response}"
        );
        if case == "member" {
            let claims = jsonwebtoken::decode::<Value>(
                response["grant"]["token"].as_str().unwrap(),
                &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
                &jsonwebtoken::Validation::default(),
            )
            .unwrap()
            .claims;
            assert_eq!(claims["video"]["canSubscribe"], false);
            assert_eq!(
                claims["attributes"]["buzz.owner"],
                owner.public_key().to_hex()
            );
            assert!(f
                .state
                .db
                .is_agent_owner(
                    buzz_db::Scope::Home(f.community),
                    &f.actor.public_key().to_bytes(),
                    &owner.public_key().to_bytes()
                )
                .await
                .unwrap());
            // A protected seat is only cached authority: owner removal must evict it.
            let room = response["grant"]["room"].as_str().unwrap().to_owned();
            let identity = response["grant"]["identity"].as_str().unwrap().to_owned();
            let participant = livekit_protocol::ParticipantInfo {
                identity: identity.clone(),
                attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
                permission: Some(livekit_protocol::ParticipantPermission {
                    can_publish: true,
                    can_publish_sources: vec![livekit_protocol::TrackSource::Microphone as i32],
                    ..Default::default()
                }),
                ..Default::default()
            };
            f.mock
                .rooms
                .lock()
                .unwrap()
                .insert(room.clone(), vec![participant.clone()]);
            f.mock.control.sweep(&f.state).await.unwrap();
            assert!(
                f.mock.removed.lock().unwrap().is_empty(),
                "FI-delegated seat must survive with NIP-OA off"
            );
            // Renewal must refresh the complete FI evidence from the new assertion.
            let (status, renewed) = Fixture::fi_request(
                f.state.clone(),
                f.host.clone(),
                f.child,
                f.actor.clone(),
                json!({"op":"renew", "admission": response["grant"]["admission"]}),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{renewed}");
            assert_eq!(
                f.mock.updates.lock().unwrap()[0].attributes["buzz.fi"],
                participant.attributes["buzz.fi"]
            );
            f.mock.control.sweep(&f.state).await.unwrap();
            assert!(f.mock.removed.lock().unwrap().is_empty());
            let fi = participant.attributes["buzz.fi"].clone();
            let fields: Vec<_> = fi.split_whitespace().collect();
            assert_eq!(fields.len(), 3);
            assert_eq!(fields[2], owner.public_key().to_hex());
            // Equal-length wrong owner, noncanonical owner, extra field, old two-field
            // proof, and noncanonical time must not preserve delegated membership.
            for bad in [
                format!(
                    "{} {} {}",
                    fields[0],
                    fields[1],
                    f.creator.public_key().to_hex()
                ),
                format!("{} {} {}", fields[0], fields[1], fields[2].to_uppercase()),
                format!("{fi} extra"),
                format!(" {fi}"),
                format!("{fi} "),
                fi.replacen(' ', "  ", 1),
                fi.replacen(' ', "\t", 1),
                format!("{} {}", fields[0], fields[1]),
                format!("{} 0{} {}", fields[0], fields[1], fields[2]),
            ] {
                let mut invalid = participant.clone();
                invalid.attributes.insert("buzz.fi".into(), bad.clone());
                f.mock
                    .rooms
                    .lock()
                    .unwrap()
                    .insert(room.clone(), vec![invalid]);
                f.mock.control.sweep(&f.state).await.unwrap();
                assert_eq!(
                    std::mem::take(&mut *f.mock.removed.lock().unwrap()),
                    vec![(room.clone(), identity.clone())],
                    "invalid FI proof: {bad}"
                );
            }
            Arc::make_mut(&mut Arc::make_mut(&mut f.state).config)
                .nip_fi
                .mode = buzz_auth::NipFiMode::Off;
            f.mock
                .rooms
                .lock()
                .unwrap()
                .insert(room.clone(), vec![participant.clone()]);
            f.mock.control.sweep(&f.state).await.unwrap();
            assert_eq!(
                std::mem::take(&mut *f.mock.removed.lock().unwrap()),
                vec![(room.clone(), identity.clone())],
                "FI fallback must end when enforcement ends"
            );
            Arc::make_mut(&mut Arc::make_mut(&mut f.state).config)
                .nip_fi
                .mode = buzz_auth::NipFiMode::Enforce;
            f.mock
                .rooms
                .lock()
                .unwrap()
                .insert(room.clone(), vec![participant.clone()]);
            let _ = f
                .state
                .db
                .remove_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &owner.public_key().to_hex(),
                    &f.creator,
                )
                .await
                .unwrap();
            f.mock.control.sweep(&f.state).await.unwrap();
            assert_eq!(*f.mock.removed.lock().unwrap(), vec![(room, identity)]);
            // Restore authority for the independent missing-proof test below.
            let _ = f
                .state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &owner.public_key().to_hex(),
                    "member",
                    None,
                    &f.creator,
                )
                .await
                .unwrap();
            // Direct relay membership and FI-off must not turn a known agent into a human.
            let _ = f
                .state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &f.actor.public_key().to_hex(),
                    "member",
                    None,
                    &f.creator,
                )
                .await
                .unwrap();
            Arc::make_mut(&mut Arc::make_mut(&mut f.state).config)
                .nip_fi
                .mode = buzz_auth::NipFiMode::Off;
            assert_eq!(
                f.join(f.child, Some(f.parent), &f.actor, None).await.0,
                StatusCode::FORBIDDEN
            );
            // Self-assertion plus a side-binding tag is not FI delegation.
            f.fi(buzz_auth::VerifiedAssertion::for_test(
                Some(f.actor.public_key()),
                vec![chrono::Utc::now() + chrono::Duration::minutes(5)],
            ));
            let tag =
                buzz_sdk::nip_oa::compute_auth_tag(&owner, &f.actor.public_key(), "").unwrap();
            let body = json!({"op":"join", "parent_channel_id":f.parent});
            let (status, response) = Fixture::fi_request(
                f.state.clone(),
                f.host.clone(),
                f.child,
                f.actor.clone(),
                body.clone(),
                Some(&tag),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{response}");
            let claims = jsonwebtoken::decode::<Value>(
                response["grant"]["token"].as_str().unwrap(),
                &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
                &jsonwebtoken::Validation::default(),
            )
            .unwrap()
            .claims;
            let mut direct = participant.clone();
            direct.identity = response["grant"]["identity"].as_str().unwrap().into();
            direct.attributes = serde_json::from_value(claims["attributes"].clone()).unwrap();
            assert_eq!(direct.attributes["buzz.fi"].split_whitespace().count(), 2);
            assert_eq!(direct.attributes["buzz.owner"], owner.public_key().to_hex());
            let room = response["grant"]["room"].as_str().unwrap().to_owned();
            f.mock.removed.lock().unwrap().clear();
            f.mock
                .rooms
                .lock()
                .unwrap()
                .insert(room.clone(), vec![direct.clone()]);
            f.mock.control.sweep(&f.state).await.unwrap();
            assert!(f.mock.removed.lock().unwrap().is_empty());
            let _ = f
                .state
                .db
                .remove_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &f.actor.public_key().to_hex(),
                    &f.creator,
                )
                .await
                .unwrap();
            f.mock.control.sweep(&f.state).await.unwrap();
            assert_eq!(
                *f.mock.removed.lock().unwrap(),
                vec![(room, direct.identity)]
            );
            assert_eq!(
                Fixture::fi_request(
                    f.state.clone(),
                    f.host.clone(),
                    f.child,
                    f.actor.clone(),
                    body,
                    Some(&tag)
                )
                .await
                .0,
                StatusCode::FORBIDDEN
            );
        } else {
            assert!(response.get("grant").is_none());
            assert!(f.mock.control.trace_steps.lock().unwrap().is_empty());
        }
        if case == "banned" {
            assert!(!f
                .state
                .db
                .is_agent_owner(
                    buzz_db::Scope::Home(f.community),
                    &f.actor.public_key().to_bytes(),
                    &owner.public_key().to_bytes()
                )
                .await
                .unwrap());
        }
    }
}

/// A seat admitted by the community allowlist stands on that exact grant: the
/// signer's own, or the delegating owner's for an agent.
/// Mutations: dropping `lock_current` from the mint admits the raced removal;
/// dropping the sweep's grant read keeps the removed and regranted seats.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_allowlist_removal_refuses_the_mint_and_evicts_the_seat() {
    for delegated in [false, true] {
        let mut f = Fixture::new().await;
        let owner = Keys::generate();
        let listed = if delegated { &owner } else { &f.actor }.clone();
        let delegator = delegated.then_some(&owner);
        for channel in [f.parent, f.child] {
            f.role(channel, &f.actor, Some("member")).await;
            f.role(channel, &owner, Some("member")).await;
        }
        f.allowlist().await;
        assert_eq!(
            f.allowlisted_join(delegator).await.0,
            StatusCode::FORBIDDEN,
            "delegated={delegated}: unlisted"
        );
        f.list(&listed, true).await;
        let (status, response) = f.allowlisted_join(delegator).await;
        assert_eq!(status, StatusCode::OK, "delegated={delegated}: {response}");
        let claims = jsonwebtoken::decode::<Value>(
            response["grant"]["token"].as_str().unwrap(),
            &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
            &jsonwebtoken::Validation::default(),
        )
        .unwrap()
        .claims;
        let room = response["grant"]["room"].as_str().unwrap().to_owned();
        let seat = livekit_protocol::ParticipantInfo {
            identity: response["grant"]["identity"].as_str().unwrap().into(),
            attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
            permission: Some(livekit_protocol::ParticipantPermission::default()),
            ..Default::default()
        };
        let evicted = async |fi: &str| {
            let mut seat = seat.clone();
            seat.attributes.insert("buzz.fi".into(), fi.into());
            f.mock
                .rooms
                .lock()
                .unwrap()
                .insert(room.clone(), vec![seat]);
            f.mock.control.sweep(&f.state).await.unwrap();
            !std::mem::take(&mut *f.mock.removed.lock().unwrap()).is_empty()
        };
        let fi = seat.attributes["buzz.fi"].clone();
        let (ungranted, generation) = fi.rsplit_once(" grant:").expect("grant field");
        assert_eq!(
            ungranted.split(' ').count(),
            2 + usize::from(delegated),
            "{fi}"
        );
        assert!(!evicted(&fi).await, "delegated={delegated}: current grant");
        for bad in [
            ungranted.to_owned(),
            format!("{ungranted} grant:"),
            format!("{ungranted} grant:0{generation}"),
            format!("{ungranted} {generation}"),
            format!("{fi} extra"),
            format!("{fi} grant:{generation}"),
            // A grant never vouches for a JWT issuer's seat.
            fi.replacen(fi.split(' ').next().unwrap(), "test-issuer", 1),
            // This pod trusts no JWT issuer, so it can't vouch for one's seat.
            ungranted.replacen(fi.split(' ').next().unwrap(), "test-issuer", 1),
        ] {
            assert!(evicted(&bad).await, "delegated={delegated}: {bad}");
        }

        // The list drops the key after admission, before the mint commits.
        let (arrived, release) =
            crate::nip_fi_test_hooks::huddle_membership_lock_hook::arm(f.community);
        let joining = tokio::spawn(f.allowlisted_join(delegator));
        tokio::time::timeout(Duration::from_secs(10), arrived)
            .await
            .unwrap()
            .unwrap();
        let before = f.mock.control.trace_steps.lock().unwrap().len();
        f.list(&listed, false).await;
        release.notify_one();
        let (status, response) = tokio::time::timeout(Duration::from_secs(10), joining)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "delegated={delegated}: {response}"
        );
        assert_eq!(
            f.mock.control.trace_steps.lock().unwrap().len(),
            before,
            "refusal must mint nothing"
        );

        assert!(evicted(&fi).await, "delegated={delegated}: removed grant");
        f.list(&listed, true).await;
        assert!(
            evicted(&fi).await,
            "delegated={delegated}: a regrant never revives the old seat"
        );
        assert_eq!(f.allowlisted_join(delegator).await.0, StatusCode::OK);
    }
}

/// A disconnect whose `until` is already past leaves no deny, yet still ends
/// every seat admitted before it or within `CLOCK_SKEW` after it, and only
/// those: the same key may come back. Mutations: a bare sweep request keeps and
/// renews the old seat; forgetting a close once it ends a seat keeps one that
/// reconnects; trusting a seat with no admission time keeps it; ignoring that
/// time evicts the rejoin; no clock allowance keeps the seat a faster pod
/// stamped; rounding the issue time down puts it before its assertion.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_past_fi_disconnect_ends_only_earlier_seats() {
    for delegated in [false, true] {
        let mut f = Fixture::new().await;
        let owner = Keys::generate();
        for channel in [f.parent, f.child] {
            f.role(channel, &f.actor, Some("member")).await;
            f.role(channel, &owner, Some("member")).await;
        }
        let expires = chrono::Utc::now() + chrono::Duration::minutes(5);
        let mut assertion =
            buzz_auth::VerifiedAssertion::for_test(Some(f.actor.public_key()), vec![expires]);
        if delegated {
            assertion = assertion.with_owner_for_test(owner.public_key());
        }
        let issued = assertion.issued_at();
        f.fi(assertion);
        let config = Arc::make_mut(&mut Arc::make_mut(&mut f.state).config);
        config
            .nip_fi
            .registry
            .insert(crate::api::nip_fi::route_integration_tests::issuer_policy(
                "test-issuer",
            ));

        let seat = |grant: &Value| {
            let claims = jsonwebtoken::decode::<Value>(
                grant["token"].as_str().unwrap(),
                &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
                &jsonwebtoken::Validation::default(),
            )
            .unwrap()
            .claims;
            livekit_protocol::ParticipantInfo {
                identity: grant["identity"].as_str().unwrap().into(),
                attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
                permission: Some(livekit_protocol::ParticipantPermission::default()),
                ..Default::default()
            }
        };
        let renew = |grant: &Value| {
            let body = json!({"op":"renew","admission":grant["admission"]});
            let (state, host) = (f.state.clone(), f.host.clone());
            Fixture::fi_request(state, host, f.child, f.actor.clone(), body, None)
        };
        // Runs one pass over these seats and returns who it removed.
        let pass = async |seats: Vec<livekit_protocol::ParticipantInfo>, room: &Value| {
            let room = room.as_str().unwrap().to_owned();
            *f.mock.rooms.lock().unwrap() = [(room, seats)].into();
            f.mock.control.sweep(&f.state).await.unwrap();
            std::mem::take(&mut *f.mock.removed.lock().unwrap())
                .into_iter()
                .map(|(_, identity)| identity)
                .collect::<Vec<_>>()
        };

        let (status, response) = f.with_fi().await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let old = &response["grant"];
        let room = &old["room"];
        // Whole seconds, never before the assertion: no cutoff just short of
        // it may cover the seat.
        let fi = &seat(old).attributes["buzz.fi"];
        let whole = fi.split(' ').nth(1).unwrap().parse().unwrap();
        assert!(chrono::DateTime::from_timestamp(whole, 0).unwrap() >= issued);
        assert!(pass(vec![seat(old)], room).await.is_empty());
        assert_eq!(renew(old).await.0, StatusCode::OK);

        let target = if delegated { &owner } else { &f.actor }.public_key();
        let message = buzz_pubsub::NipFiDisconnect {
            issuer: "test-issuer".into(),
            pubkey_bytes: target.to_bytes().to_vec(),
            until_unix: chrono::Utc::now().timestamp() - 1,
            until_unix_nanos: 0,
            revoke_through: None,
            virtual_generation: None,
            virtual_through: None,
        };
        // It arrives while this pod has yet to reach LiveKit.
        let mut starting = (*f.state).clone();
        starting.livekit = Default::default();
        crate::api::nip_fi::apply_nip_fi_disconnect(&starting, &message, chrono::Utc::now);
        let deny = f.state.nip_fi_deny_map.as_ref().unwrap();
        assert!(!deny.is_denied("test-issuer", &target, chrono::Utc::now()));

        let (status, response) = f.with_fi().await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let new = &response["grant"];
        // Admitted right after the close, as a faster pod stamps an old seat.
        let ahead = seat(new);
        let admitted = ahead.attributes[super::presence::ADMITTED]
            .parse::<i64>()
            .unwrap();
        let mut later = ahead.clone();
        later.attributes.insert(
            super::presence::ADMITTED.into(),
            (admitted + 6_000).to_string(),
        );

        // The old seat's client is reconnecting, so the first pass misses it.
        assert!(pass(vec![later.clone()], room).await.is_empty());
        let mut unstamped = seat(new);
        unstamped
            .attributes
            .remove(super::presence::ADMITTED)
            .unwrap();
        for mut covered in [seat(old), seat(old), unstamped, ahead] {
            covered.identity = old["identity"].as_str().unwrap().into();
            assert_eq!(
                pass(vec![covered, later.clone()], room).await,
                [old["identity"].as_str().unwrap()],
                "delegated={delegated}"
            );
        }
        assert_eq!(renew(old).await.0, StatusCode::FORBIDDEN);
        assert_eq!(renew(new).await.0, StatusCode::OK);
    }
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_fi_refusal_and_expiry_cannot_commit_membership_or_mint() {
    for case in [
        "allowed",
        "mismatch",
        "expired",
        "denied",
        "restoring",
        "late-deny",
        "late-expiry",
        "commit-expiry",
        "late-ban",
    ] {
        let mut f = Fixture::new().await;
        f.role(f.parent, &f.actor, Some("member")).await;
        let deadline = chrono::Utc::now()
            + chrono::Duration::seconds(if case == "expired" {
                -1
            } else if matches!(case, "late-expiry" | "commit-expiry") {
                3
            } else {
                60
            });
        let key = if case == "mismatch" {
            Keys::generate().public_key()
        } else {
            f.actor.public_key()
        };
        f.fi(buzz_auth::VerifiedAssertion::for_test(
            Some(key),
            vec![deadline],
        ));
        let deny = f.state.nip_fi_deny_map.as_ref().unwrap().clone();
        if case == "denied" {
            deny.merge_cross_pod_deny(
                "test-issuer",
                &f.actor.public_key(),
                chrono::Utc::now() + chrono::Duration::minutes(1),
                chrono::Utc::now,
            );
        }
        if case == "restoring" {
            deny.begin_restore();
        }
        let (status, response) = if case.starts_with("late-") || case == "commit-expiry" {
            let (arrived, release) = if case == "commit-expiry" {
                crate::nip_fi_test_hooks::huddle_participant_commit_hook::arm(f.community)
            } else {
                crate::nip_fi_test_hooks::huddle_membership_lock_hook::arm(f.community)
            };
            let joining = tokio::spawn(Fixture::fi_join(
                f.state.clone(),
                f.host.clone(),
                f.child,
                f.parent,
                f.actor.clone(),
            ));
            tokio::time::timeout(Duration::from_secs(10), arrived)
                .await
                .unwrap()
                .unwrap();
            if case == "late-deny" {
                deny.merge_cross_pod_deny(
                    "test-issuer",
                    &f.actor.public_key(),
                    chrono::Utc::now() + chrono::Duration::minutes(1),
                    chrono::Utc::now,
                );
            } else if case == "late-ban" {
                f.state
                    .db
                    .ban_community_member(
                        buzz_db::Scope::Home(f.community),
                        &f.actor.public_key().to_bytes(),
                        &f.creator.public_key().to_bytes(),
                        None,
                        None,
                    )
                    .await
                    .unwrap();
            } else {
                let remaining = (deadline - chrono::Utc::now()).to_std().unwrap_or_default();
                tokio::time::sleep(remaining + Duration::from_millis(10)).await;
            }
            release.notify_one();
            tokio::time::timeout(Duration::from_secs(10), joining)
                .await
                .unwrap()
                .unwrap()
        } else {
            f.with_fi().await
        };
        assert_eq!(
            status,
            match case {
                "allowed" => StatusCode::OK,
                "restoring" => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::FORBIDDEN,
            },
            "{case}: {response}"
        );
        assert_eq!(
            f.member().await,
            case == "allowed",
            "{case}: denied admission persisted auto-add"
        );
        assert_eq!(
            f.mock.control.trace_steps.lock().unwrap().len(),
            usize::from(case == "allowed")
        );
        if case == "allowed" {
            assert!(response["grant"]["deadline"].as_i64().unwrap() <= deadline.timestamp());
            let claims = jsonwebtoken::decode::<Value>(
                response["grant"]["token"].as_str().unwrap(),
                &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
                &jsonwebtoken::Validation::default(),
            )
            .unwrap()
            .claims;
            let room = response["grant"]["room"].as_str().unwrap().to_owned();
            let mut human = livekit_protocol::ParticipantInfo {
                identity: response["grant"]["identity"].as_str().unwrap().into(),
                attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
                permission: Some(livekit_protocol::ParticipantPermission::default()),
                ..Default::default()
            };
            assert!(!human.attributes.contains_key("buzz.owner"));
            f.mock
                .rooms
                .lock()
                .unwrap()
                .insert(room.clone(), vec![human.clone()]);
            f.mock.control.sweep(&f.state).await.unwrap();
            assert!(f.mock.removed.lock().unwrap().is_empty());
            let fi = format!(
                "{} {}",
                human.attributes["buzz.fi"],
                f.creator.public_key().to_hex()
            );
            human.attributes.insert("buzz.fi".into(), fi);
            f.mock
                .rooms
                .lock()
                .unwrap()
                .insert(room.clone(), vec![human.clone()]);
            f.mock.control.sweep(&f.state).await.unwrap();
            assert_eq!(
                *f.mock.removed.lock().unwrap(),
                vec![(room, human.identity)],
                "human FI proof cannot carry an owner"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn quiescing_community_refuses_http_join_without_waiting_for_channel_lock() {
    let f = Fixture::new().await;
    f.role(f.parent, &f.actor, Some("member")).await;
    f.role(f.child, &f.actor, Some("member")).await;
    let mut tx = f.state.db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('buzz.deletion_executor_community', $1, true), set_config('buzz.deletion_fence_generation', (SELECT deletion_fence_generation::text FROM communities WHERE id=$2), true)")
        .bind(f.community.to_string()).bind(f.community.as_uuid()).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE communities SET deletion_state='quiescing' WHERE id=$1")
        .bind(f.community.as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut held = f.state.db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM channels WHERE community_id=$1 AND id=$2 FOR UPDATE")
        .bind(f.community.as_uuid())
        .bind(f.child)
        .execute(&mut *held)
        .await
        .unwrap();
    let (status, response) = tokio::time::timeout(
        Duration::from_secs(2),
        f.join(f.child, Some(f.parent), &f.actor, None),
    )
    .await
    .expect("quiescing admission waited for channel row lock");
    assert!(!status.is_success(), "{status}: {response}");
    assert!(f.mock.control.trace_steps.lock().unwrap().is_empty());
    held.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn concurrent_http_joins_need_only_one_pool_connection_each() {
    for (pool_size, agent) in [(1, false), (4, false), (1, true), (4, true)] {
        let mut f = Fixture::new().await;
        f.role(f.parent, &f.actor, Some("member")).await;
        f.role(f.child, &f.actor, Some("member")).await;
        if agent {
            let owner = Keys::generate();
            for scope in [f.parent, f.child] {
                f.role(scope, &owner, Some("member")).await;
            }
            let _ = f
                .state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(f.community),
                    &owner.public_key().to_hex(),
                    "member",
                    None,
                    &f.creator,
                )
                .await
                .unwrap();
            Arc::make_mut(&mut Arc::make_mut(&mut f.state).config).require_relay_membership = true;
            f.fi(buzz_auth::VerifiedAssertion::for_test(
                Some(f.actor.public_key()),
                vec![chrono::Utc::now() + chrono::Duration::minutes(5)],
            )
            .with_owner_for_test(owner.public_key()));
        }
        let options = f.state.db.pool().connect_options().as_ref().clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(pool_size)
            .acquire_timeout(Duration::from_secs(3))
            .connect_with(options.application_name("livekit-single-connection-test"))
            .await
            .unwrap();
        Arc::make_mut(&mut f.state).db = buzz_db::Db::from_pool(pool);
        let requests = (0..8).map(|_| {
            Fixture::fi_join(
                f.state.clone(),
                f.host.clone(),
                f.child,
                f.parent,
                f.actor.clone(),
            )
        });
        let results = tokio::time::timeout(
            Duration::from_secs(15),
            futures_util::future::join_all(requests),
        )
        .await
        .expect("joins stalled while holding pooled connections");
        for (status, response) in results {
            assert_eq!(status, StatusCode::OK, "pool {pool_size}: {response}");
        }
    }
}

/// Mint is a raise: it must judge relay membership and restrictions from one
/// snapshot. Removing a timed-out member and then lifting their timeout must
/// never mint a microphone, because no committed state allowed one.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_mint_reads_relay_membership_and_restrictions_from_one_snapshot() {
    let mut f = Fixture::new().await;
    f.role(f.parent, &f.actor, Some("member")).await;
    f.role(f.child, &f.actor, Some("member")).await;
    Arc::make_mut(&mut Arc::make_mut(&mut f.state).config).require_relay_membership = true;
    let actor_hex = f.actor.public_key().to_hex();
    let _ = f
        .state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(f.community),
            &actor_hex,
            "member",
            None,
            &f.creator,
        )
        .await
        .unwrap();
    f.state
        .db
        .timeout_community_member(
            buzz_db::Scope::Home(f.community),
            &f.actor.public_key().to_bytes(),
            &f.creator.public_key().to_bytes(),
            chrono::Utc::now() + chrono::Duration::minutes(5),
            None,
        )
        .await
        .unwrap();
    let can_publish = |response: &Value| {
        jsonwebtoken::decode::<Value>(
            response["grant"]["token"].as_str().unwrap(),
            &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
            &jsonwebtoken::Validation::default(),
        )
        .unwrap()
        .claims["video"]["canPublish"]
            .clone()
    };
    // Pre-control: the timed-out member is admitted listen-only.
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(can_publish(&response), false);

    let (arrived, release) = crate::nip_fi_test_hooks::huddle_mint_authority_hook::arm(f.community);
    let joining = {
        let (state, host, child, parent, actor) = (
            f.state.clone(),
            f.host.clone(),
            f.child,
            f.parent,
            f.actor.clone(),
        );
        tokio::spawn(async move {
            let path = format!("/huddle/{child}");
            let body =
                serde_json::to_vec(&json!({"op":"join", "parent_channel_id":parent})).unwrap();
            let signed = proof(&actor, &host, &path, &body);
            request_with_tag(state, &host, &path, &signed, &body, None).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    // Two production writes land between the mint's reads: the member is
    // removed, then their timeout is lifted. At no instant was the actor both
    // a relay member and free to publish.
    let _ = f
        .state
        .db
        .remove_relay_member(buzz_db::Scope::Home(f.community), &actor_hex, &f.creator)
        .await
        .unwrap();
    assert!(f
        .state
        .db
        .untimeout_community_member(
            buzz_db::Scope::Home(f.community),
            &f.actor.public_key().to_bytes(),
            &f.creator.public_key().to_bytes(),
        )
        .await
        .unwrap());
    release.notify_one();
    let (status, response) = joining.await.unwrap();
    assert!(
        status == StatusCode::FORBIDDEN
            || (status == StatusCode::OK && can_publish(&response) == false),
        "mint granted a microphone no committed state allowed: {status} {response}"
    );
}

/// Rules main added to channel writes hold for a huddle join: a group takes
/// no huddle, `admin_adds` auto-adds nobody into a private huddle, and a
/// community's own members-only setting is read in the mint's snapshot.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_join_honors_groups_admin_adds_and_community_members_only() {
    let f = Fixture::new().await;
    let set = |sql: &'static str, id: Uuid| {
        let (pool, community) = (f.state.db.pool().clone(), f.community);
        async move {
            sqlx::query(sql)
                .bind(community.as_uuid())
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    f.role(f.parent, &f.actor, Some("member")).await;
    f.role(f.child, &f.actor, None).await;

    set(
        "UPDATE channels SET admin_adds=true WHERE community_id=$1 AND id=$2",
        f.child,
    )
    .await;
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "admin_adds auto-added: {response}"
    );
    assert!(!f.member().await);
    set(
        "UPDATE channels SET admin_adds=false WHERE community_id=$1 AND id=$2",
        f.child,
    )
    .await;
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(status, StatusCode::OK, "control: auto-add: {response}");
    assert!(f.member().await);

    set(
        "UPDATE channels SET channel_type='group',admin_adds=true WHERE community_id=$1 AND id=$2",
        f.parent,
    )
    .await;
    f.role(f.parent, &f.actor, Some("member")).await;
    for (channel, parent) in [(f.child, Some(f.parent)), (f.parent, None)] {
        let (status, response) = f.join(channel, parent, &f.actor, None).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a group took a huddle: {response}"
        );
    }
    set(
        "UPDATE channels SET channel_type='stream',admin_adds=false WHERE community_id=$1 AND id=$2",
        f.parent,
    )
    .await;
    f.role(f.parent, &f.actor, Some("member")).await;

    // The actor is no relay member and the deployment floor is off. The
    // community closes after the HTTP admission checks, before the mint's
    // authority read: the mint must see it.
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "control: open community: {response}"
    );
    let (arrived, release) = crate::nip_fi_test_hooks::huddle_mint_authority_hook::arm(f.community);
    let joining = {
        let (state, host, child, parent, actor) = (
            f.state.clone(),
            f.host.clone(),
            f.child,
            f.parent,
            f.actor.clone(),
        );
        tokio::spawn(async move {
            let path = format!("/huddle/{child}");
            let body =
                serde_json::to_vec(&json!({"op":"join", "parent_channel_id":parent})).unwrap();
            let signed = proof(&actor, &host, &path, &body);
            request_with_tag(state, &host, &path, &signed, &body, None).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE communities SET require_relay_membership=true WHERE id=$1")
        .bind(f.community.as_uuid())
        .execute(f.state.db.pool())
        .await
        .unwrap();
    release.notify_one();
    let (status, response) = joining.await.unwrap();
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "mint ignored the community's members-only setting: {response}"
    );
}

/// An agent key bound to an owner between the early policy check and the
/// mint's authority snapshot must not mint a human grant without owner proof.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_mint_refuses_agent_bound_before_authority_snapshot() {
    let f = Fixture::new().await;
    f.role(f.parent, &f.actor, Some("member")).await;
    f.role(f.child, &f.actor, Some("member")).await;
    let owner = Keys::generate();
    for key in [&f.actor, &owner] {
        f.state
            .db
            .ensure_user_for_authorization(
                buzz_db::Scope::Home(f.community),
                &key.public_key().to_bytes(),
            )
            .await
            .unwrap();
    }
    // Control: while unbound, a direct human join succeeds.
    let (status, response) = f.join(f.child, Some(f.parent), &f.actor, None).await;
    assert_eq!(status, StatusCode::OK, "control: unbound actor: {response}");

    let (arrived, release) = crate::nip_fi_test_hooks::huddle_mint_authority_hook::arm(f.community);
    let joining = {
        let (state, host, child, parent, actor) = (
            f.state.clone(),
            f.host.clone(),
            f.child,
            f.parent,
            f.actor.clone(),
        );
        tokio::spawn(async move {
            let path = format!("/huddle/{child}");
            let body =
                serde_json::to_vec(&json!({"op":"join", "parent_channel_id":parent})).unwrap();
            let signed = proof(&actor, &host, &path, &body);
            request_with_tag(state, &host, &path, &signed, &body, None).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    assert!(f
        .state
        .db
        .set_agent_owner_for_authorization(
            buzz_db::Scope::Home(f.community),
            &f.actor.public_key().to_bytes(),
            &owner.public_key().to_bytes(),
        )
        .await
        .unwrap());
    release.notify_one();
    let (status, response) = joining.await.unwrap();
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "mint issued a human grant after agent owner bound: {response}"
    );
}

/// A concurrent TTL change between admission's pre-check and the commit locks
/// must neither auto-add a parent member into a now-permanent private channel
/// nor mint a self-parented grant for a now-ephemeral channel.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_join_rechecks_channel_ttl_under_lock() {
    // 1. Ephemeral child turned permanent before lock: must refuse without auto-adding.
    let f = Fixture::new().await;
    f.role(f.parent, &f.actor, Some("member")).await;
    assert!(!f.member().await);
    let (arrived, release) =
        crate::nip_fi_test_hooks::huddle_membership_lock_hook::arm(f.community);
    let joining = {
        let (state, host, child, parent, actor) = (
            f.state.clone(),
            f.host.clone(),
            f.child,
            f.parent,
            f.actor.clone(),
        );
        tokio::spawn(async move {
            let path = format!("/huddle/{child}");
            let body =
                serde_json::to_vec(&json!({"op":"join", "parent_channel_id":parent})).unwrap();
            let signed = proof(&actor, &host, &path, &body);
            request_with_tag(state, &host, &path, &signed, &body, None).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    f.state
        .db
        .update_channel(
            buzz_db::Scope::Channel(f.community, f.child),
            buzz_db::channel::ChannelUpdate {
                ttl_seconds: Some(None),
                ..Default::default()
            },
            &f.creator.public_key().to_bytes(),
        )
        .await
        .unwrap();
    release.notify_one();
    let (status, response) = joining.await.unwrap();
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "join minted after ephemeral child became permanent: {response}"
    );
    assert!(
        !f.member().await,
        "join committed auto-added membership into now-permanent private channel"
    );

    // 2. Permanent channel turned ephemeral before lock: must refuse self-parented join.
    let f2 = Fixture::new().await;
    f2.role(f2.parent, &f2.actor, Some("member")).await;
    let (arrived, release) =
        crate::nip_fi_test_hooks::huddle_membership_lock_hook::arm(f2.community);
    let joining = {
        let (state, host, parent, actor) = (
            f2.state.clone(),
            f2.host.clone(),
            f2.parent,
            f2.actor.clone(),
        );
        tokio::spawn(async move {
            let path = format!("/huddle/{parent}");
            let body = serde_json::to_vec(&json!({"op":"join"})).unwrap();
            let signed = proof(&actor, &host, &path, &body);
            request_with_tag(state, &host, &path, &signed, &body, None).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    f2.state
        .db
        .update_channel(
            buzz_db::Scope::Channel(f2.community, f2.parent),
            buzz_db::channel::ChannelUpdate {
                ttl_seconds: Some(Some(600)),
                ..Default::default()
            },
            &f2.creator.public_key().to_bytes(),
        )
        .await
        .unwrap();
    release.notify_one();
    let (status, response) = joining.await.unwrap();
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "join minted self-parented grant after permanent channel became ephemeral: {response}"
    );
}

/// An agent bind that commits before the join's owner lock refuses the join and
/// rolls back its new member; one that arrives after waits for the join. Both
/// hold with and without an existing `users` row.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_join_serializes_with_concurrent_agent_bind_and_leaves_no_member() {
    for seeded_user_row in [true, false] {
        // Interleaving 1: bind commits after the unlocked authority read and
        // virtual grant lock, before the `FOR SHARE` lock on `users`.
        {
            let mut f = Fixture::new().await;
            let owner = Keys::generate();
            let scope = buzz_db::Scope::Home(f.community);
            f.role(f.parent, &f.actor, Some("member")).await;
            f.role(f.parent, &owner, Some("member")).await;
            f.role(f.child, &owner, Some("member")).await;
            f.allowlist().await;
            f.list(&f.actor, true).await;
            f.state
                .db
                .ensure_user_for_authorization(scope.clone(), &owner.public_key().to_bytes())
                .await
                .unwrap();
            if seeded_user_row {
                f.state
                    .db
                    .ensure_user_for_authorization(scope.clone(), &f.actor.public_key().to_bytes())
                    .await
                    .unwrap();
            }

            let (arrived, release) =
                crate::nip_fi_test_hooks::huddle_owner_lock_hook::arm(f.community);
            let joining = tokio::spawn(f.allowlisted_join(None));
            tokio::time::timeout(Duration::from_secs(10), arrived)
                .await
                .unwrap()
                .unwrap();

            let before = f.mock.control.trace_steps.lock().unwrap().len();
            f.state
                .db
                .ensure_user_for_authorization(scope.clone(), &f.actor.public_key().to_bytes())
                .await
                .unwrap();
            assert!(f
                .state
                .db
                .set_agent_owner_for_authorization(
                    scope,
                    &f.actor.public_key().to_bytes(),
                    &owner.public_key().to_bytes(),
                )
                .await
                .unwrap());

            release.notify_one();
            let (status, response) = tokio::time::timeout(Duration::from_secs(10), joining)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "seeded={seeded_user_row}: bind committed before lock must refuse join: {response}"
            );
            assert_eq!(
                f.mock.control.trace_steps.lock().unwrap().len(),
                before,
                "seeded={seeded_user_row}: refused join must mint nothing"
            );
            assert!(
                !f.member().await,
                "seeded={seeded_user_row}: refused join must roll back auto-added membership"
            );
        }

        // Interleaving 2: join acquires `FOR SHARE` on `users` first; a
        // concurrent `set_agent_owner` (`FOR NO KEY UPDATE`) must block until
        // the join transaction commits.
        {
            let mut f = Fixture::new().await;
            let owner = Keys::generate();
            let scope = buzz_db::Scope::Home(f.community);
            f.role(f.parent, &f.actor, Some("member")).await;
            f.role(f.parent, &owner, Some("member")).await;
            f.role(f.child, &owner, Some("member")).await;
            f.allowlist().await;
            f.list(&f.actor, true).await;
            f.state
                .db
                .ensure_user_for_authorization(scope.clone(), &owner.public_key().to_bytes())
                .await
                .unwrap();
            if seeded_user_row {
                f.state
                    .db
                    .ensure_user_for_authorization(scope.clone(), &f.actor.public_key().to_bytes())
                    .await
                    .unwrap();
            }

            let (arrived, release) =
                crate::nip_fi_test_hooks::huddle_participant_commit_hook::arm(f.community);
            let joining = tokio::spawn(f.allowlisted_join(None));
            tokio::time::timeout(Duration::from_secs(10), arrived)
                .await
                .unwrap()
                .unwrap();

            let db = f.state.db.clone();
            let actor_bytes = f.actor.public_key().to_bytes();
            let owner_bytes = owner.public_key().to_bytes();
            let mut bind = tokio::spawn(async move {
                db.ensure_user_for_authorization(scope.clone(), &actor_bytes)
                    .await
                    .unwrap();
                db.set_agent_owner_for_authorization(scope, &actor_bytes, &owner_bytes)
                    .await
                    .unwrap()
            });

            assert!(
                tokio::time::timeout(Duration::from_millis(250), &mut bind)
                    .await
                    .is_err(),
                "seeded={seeded_user_row}: set_agent_owner must block on FOR SHARE until join commits"
            );
            release.notify_one();
            let (status, response) = tokio::time::timeout(Duration::from_secs(10), joining)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                status,
                StatusCode::OK,
                "seeded={seeded_user_row}: join holding FOR SHARE commits cleanly first: {response}"
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(10), bind)
                    .await
                    .unwrap()
                    .unwrap(),
                "seeded={seeded_user_row}: blocked bind must complete once join releases FOR SHARE"
            );
        }
    }
}
