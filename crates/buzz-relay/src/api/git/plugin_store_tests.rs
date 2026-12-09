//! Tests for the community plugin store. The pure contract tests need no
//! services; the rest drive the production gates (ingest, the git read gate,
//! the push hook, deletion) against Postgres, and the ones that seed a Git
//! manifest pointer also need the object store.

use super::*;
use buzz_core::git_perms::{evaluate_push, RefUpdate, UpdateKind};

fn owner_hex() -> String {
    "a".repeat(64)
}

fn rules_for(tags: &[Vec<String>]) -> Vec<ProtectionRule> {
    parse_protection_tags(tags)
        .expect("plugin store tags parse")
        .rules
}

fn update(ref_name: &str, kind: UpdateKind) -> RefUpdate {
    RefUpdate {
        ref_name: ref_name.to_owned(),
        kind,
        old_oid: "1".repeat(40),
        new_oid: "2".repeat(40),
    }
}

fn signed(keys: &nostr::Keys, kind: u16, d: &str) -> Event {
    EventBuilder::new(Kind::Custom(kind), "")
        .tags([Tag::parse(["d", d]).expect("d tag")])
        .sign_with_keys(keys)
        .expect("sign")
}

#[test]
fn announcement_tags_are_the_published_contract() {
    let owner = owner_hex();
    let tags = announcement_tags(std::slice::from_ref(&owner));
    let expect = |values: &[&str]| values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        tags,
        vec![
            expect(&["d", "plugin-store"]),
            expect(&["name", "Plugin store"]),
            expect(&["description", PLUGIN_STORE_DESCRIPTION]),
            expect(&["maintainers", &owner]),
            expect(&[
                "buzz-protect",
                "refs/heads/main",
                "push:owner",
                "no-force-push",
                "no-delete"
            ]),
        ]
    );
    assert!(
        tags.iter().all(|tag| tag[0] != "buzz-channel"),
        "the plugin store is channel-less"
    );
    assert!(
        tags.iter().all(|tag| tag[0] != "actor" && tag[0] != "p"),
        "an actor or p tag would make that pubkey the store's deletion authority"
    );
    assert!(
        announcement_tags(&[])
            .iter()
            .all(|tag| tag[0] != "maintainers"),
        "a community without an owner names no maintainer"
    );
}

#[test]
fn only_a_relay_signed_plugin_store_announcement_is_the_store() {
    let relay = nostr::Keys::generate();
    let member = nostr::Keys::generate();
    let relay_pk = relay.public_key();
    assert!(is_plugin_store(
        &signed(&relay, 30617, PLUGIN_STORE_REPO_ID),
        &relay_pk
    ));
    for (event, why) in [
        (
            signed(&member, 30617, PLUGIN_STORE_REPO_ID),
            "a member's announcement of the name",
        ),
        (signed(&relay, 30617, "other"), "another relay repository"),
        (
            signed(&relay, 30618, PLUGIN_STORE_REPO_ID),
            "the store's ref state",
        ),
    ] {
        assert!(!is_plugin_store(&event, &relay_pk), "{why}");
    }
}

#[test]
fn client_announcements_cannot_claim_the_reserved_name() {
    let member = nostr::Keys::generate();
    assert_eq!(
        check_client_announcement(&signed(&member, 30617, PLUGIN_STORE_REPO_ID)),
        Err(RESERVED_NAME_REJECTION)
    );
    assert_eq!(
        check_client_announcement(&signed(&member, 30617, "my-plugin")),
        Ok(())
    );
    assert_eq!(
        check_client_announcement(&signed(&member, 30618, PLUGIN_STORE_REPO_ID)),
        Ok(()),
        "only the announcement kind reserves the name"
    );
}

/// A member's first submission to an empty store must not become the default
/// branch: the default branch is what the owner approved.
#[test]
fn a_push_never_moves_the_default_branch() {
    let head = |repo, parent| published_head(repo, parent);
    assert_eq!(
        head("plugin-store", "refs/heads/main").as_deref(),
        Some("refs/heads/main")
    );
    assert_eq!(
        head("plugin-store.git", "refs/heads/approved").as_deref(),
        Some("refs/heads/approved")
    );
    assert_eq!(
        head("plugin-store.git", "").as_deref(),
        Some("refs/heads/main")
    );
    // Every other repository keeps following its branches.
    assert_eq!(head("my-plugin", "refs/heads/main"), None);
}

#[test]
fn community_roles_map_to_push_roles() {
    assert_eq!(role_for_community_role("owner"), MemberRole::Owner);
    assert_eq!(role_for_community_role("admin"), MemberRole::Member);
    assert_eq!(role_for_community_role("member"), MemberRole::Member);
}

/// Members propose on their own branches; only the owner moves `main` or
/// the approved default branch, and nobody rewrites or deletes them.
#[test]
fn members_propose_and_only_the_owner_moves_approved_branches() {
    let mut rules = rules_for(&announcement_tags(&[owner_hex()]));
    rules.push(owner_only_rule("refs/heads/approved".to_owned()).expect("head rule"));
    let allowed = |role, update: RefUpdate| evaluate_push(&[update], role, &rules).is_ok();

    assert!(allowed(
        MemberRole::Member,
        update("refs/heads/my-plugin", UpdateKind::Create)
    ));
    assert!(allowed(
        MemberRole::Member,
        update("refs/heads/my-plugin", UpdateKind::FastForward)
    ));
    for approved in ["refs/heads/main", "refs/heads/approved"] {
        assert!(!allowed(
            MemberRole::Member,
            update(approved, UpdateKind::Create)
        ));
        assert!(!allowed(
            MemberRole::Member,
            update(approved, UpdateKind::FastForward)
        ));
        assert!(allowed(
            MemberRole::Owner,
            update(approved, UpdateKind::FastForward)
        ));
        assert!(!allowed(
            MemberRole::Owner,
            update(approved, UpdateKind::NonFastForward)
        ));
        assert!(!allowed(
            MemberRole::Owner,
            update(approved, UpdateKind::Delete)
        ));
    }
}

mod postgres_tests {
    use super::*;
    use crate::handlers::group_state_postgres_tests::{community, state};
    use crate::handlers::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    fn auth(keys: &nostr::Keys) -> IngestAuth {
        IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![
                buzz_auth::Scope::ReposWrite,
                buzz_auth::Scope::MessagesWrite,
            ],
            auth_method: HttpAuthMethod::Nip98,
        }
    }

    /// The store's announcement as the relay would sign it, stored directly.
    async fn store_announcement(
        state: &AppState,
        tenant: &TenantContext,
        owners: &[String],
    ) -> Event {
        let tags = announcement_tags(owners)
            .into_iter()
            .map(|tag| Tag::parse(tag).expect("tag"));
        let event = EventBuilder::new(Kind::Custom(30617), "")
            .tags(tags)
            .sign_with_keys(&state.relay_keypair)
            .expect("sign store");
        state
            .db
            .insert_event(Scope::Home(tenant.community()), &event)
            .await
            .expect("insert store");
        event
    }

    pub(super) async fn live_store(state: &AppState, tenant: &TenantContext) -> Option<Event> {
        let query = EventQuery {
            kinds: Some(vec![30617]),
            pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
            d_tag: Some(PLUGIN_STORE_REPO_ID.to_owned()),
            global_only: true,
            limit: Some(1),
            ..EventQuery::for_community(tenant.community())
        };
        state
            .db
            .query_events(query.scope(), &query)
            .await
            .expect("query store")
            .pop()
            .map(|stored| stored.event)
    }

    pub(super) async fn set_owner(state: &AppState, tenant: &TenantContext, owner: &nostr::Keys) {
        state
            .db
            .bootstrap_owner(
                Scope::Home(tenant.community()),
                &owner.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .map(|write| write.outcome)
            .expect("bootstrap owner");
    }

    /// Record `agent` as a managed agent of `owner`.
    async fn make_agent_of(
        state: &AppState,
        community: buzz_core::CommunityId,
        agent: &nostr::Keys,
        owner: &nostr::Keys,
    ) {
        for keys in [agent, owner] {
            state
                .db
                .ensure_user(Scope::Home(community), keys.public_key().as_bytes())
                .await
                .expect("user");
        }
        state
            .db
            .set_agent_owner(
                Scope::Home(community),
                agent.public_key().as_bytes(),
                owner.public_key().as_bytes(),
            )
            .await
            .expect("agent owner");
    }

    fn rejection(result: Result<crate::handlers::ingest::IngestResult, IngestError>) -> String {
        match result {
            Err(IngestError::Rejected(message)) => message,
            Err(other) => panic!("expected a rejection, got {other:?}"),
            Ok(result) => panic!(
                "expected a rejection, got accepted={} {}",
                result.accepted, result.message
            ),
        }
    }

    /// The read gate admits community members, in no channel, to the
    /// relay-signed store only. On a membership relay a key without its own
    /// `relay_members` row is refused, an agent whose owner is a member
    /// included; an open relay admits everyone. The same `d` from another
    /// key, or a store judged against a different relay key, stays channel
    /// gated (generic 404 for a non-author).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_admits_community_members_only_for_the_relay_store() {
        let state = state().await;
        let tenant = community(&state, "plugin-store-read").await;
        let community = tenant.community();
        let relay = state.relay_keypair.public_key();
        store_announcement(&state, &tenant, &[]).await;
        let [member, agent, stranger] = std::array::from_fn(|_| nostr::Keys::generate());
        state
            .db
            .add_relay_member(
                Scope::Home(community),
                &member.public_key().to_hex(),
                "member",
                None,
                &state.relay_keypair,
            )
            .await
            .map(|write| write.outcome)
            .expect("add member");
        make_agent_of(&state, community, &agent, &member).await;

        let read = |relay_key: nostr::PublicKey,
                    open_relay: bool,
                    caller: nostr::PublicKey,
                    owner: String| {
            let state = Arc::clone(&state);
            async move {
                super::super::super::transport::authorize_git_read(
                    &state.db,
                    &relay_key,
                    open_relay,
                    community,
                    &caller,
                    &owner,
                    PLUGIN_STORE_REPO_ID,
                )
                .await
                .map(|_| ())
                .map_err(|response| response.into_response().status())
            }
        };
        let store = relay.to_hex();
        assert_eq!(
            read(relay, false, member.public_key(), store.clone()).await,
            Ok(())
        );
        for caller in [&agent, &stranger] {
            assert_eq!(
                read(relay, false, caller.public_key(), store.clone()).await,
                Err(StatusCode::NOT_FOUND)
            );
        }
        assert_eq!(
            read(relay, true, stranger.public_key(), store.clone()).await,
            Ok(())
        );
        assert_eq!(
            read(
                nostr::Keys::generate().public_key(),
                true,
                member.public_key(),
                store
            )
            .await,
            Err(StatusCode::NOT_FOUND)
        );

        // An announcement of the name by a member, as a pre-upgrade relay
        // could have stored it, is an ordinary unbound repository.
        let squatter = nostr::Keys::generate();
        state
            .db
            .insert_event(
                Scope::Home(community),
                &signed(&squatter, 30617, PLUGIN_STORE_REPO_ID),
            )
            .await
            .expect("insert member announcement");
        assert_eq!(
            read(
                relay,
                true,
                member.public_key(),
                squatter.public_key().to_hex()
            )
            .await,
            Err(StatusCode::NOT_FOUND)
        );
    }

    /// The store's announcement is an ordinary global event: a member who is
    /// in no channel finds it through `POST /query`, the app's listing path.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn members_find_the_store_through_query() {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("bridge test state");
        let tenant = community(&state, "plugin-store-query").await;
        let store = store_announcement(&state, &tenant, &[]).await;
        let filter = serde_json::json!([{
            "kinds": [30617],
            "authors": [state.relay_keypair.public_key().to_hex()],
            "#d": [PLUGIN_STORE_REPO_ID],
        }]);
        let response = crate::router::build_router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/query")
                    .header(header::HOST, tenant.host())
                    .header("x-pubkey", nostr::Keys::generate().public_key().to_hex())
                    .header("content-type", "application/json")
                    .body(Body::from(filter.to_string()))
                    .expect("request"),
            )
            .await
            .expect("router");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let events: Vec<serde_json::Value> = serde_json::from_slice(&body).expect("events");
        assert_eq!(
            events
                .iter()
                .filter_map(|event| event["id"].as_str())
                .collect::<Vec<_>>(),
            vec![store.id.to_hex()]
        );
    }

    /// Ingest refuses a client kind:30617 for the reserved name before
    /// storing or reserving anything.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ingest_rejects_a_client_plugin_store_announcement() {
        let state = state().await;
        let tenant = community(&state, "plugin-store-reserved").await;
        let member = nostr::Keys::generate();
        let event = signed(&member, 30617, PLUGIN_STORE_REPO_ID);
        assert_eq!(
            rejection(ingest_event(&state, &tenant, event, auth(&member)).await),
            RESERVED_NAME_REJECTION
        );
        assert_eq!(
            state
                .db
                .repo_name_owner(Scope::Home(tenant.community()), PLUGIN_STORE_REPO_ID)
                .await
                .expect("name owner"),
            None
        );
    }

    /// Neither a member nor the community owner can delete the relay's
    /// announcement, by coordinate or by id.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn nobody_but_the_relay_can_delete_the_store_announcement() {
        let state = state().await;
        let tenant = community(&state, "plugin-store-delete").await;
        let owner = nostr::Keys::generate();
        set_owner(&state, &tenant, &owner).await;
        let store = store_announcement(&state, &tenant, &[owner.public_key().to_hex()]).await;
        let coordinate = format!("30617:{}:{PLUGIN_STORE_REPO_ID}", store.pubkey.to_hex());

        for keys in [&owner, &nostr::Keys::generate()] {
            for target in [["a", coordinate.as_str()], ["e", &store.id.to_hex()]] {
                let deletion = EventBuilder::new(Kind::Custom(5), "")
                    .tags([Tag::parse(target).expect("target tag")])
                    .sign_with_keys(keys)
                    .expect("sign deletion");
                let message = rejection(ingest_event(&state, &tenant, deletion, auth(keys)).await);
                assert!(
                    message.contains(crate::handlers::side_effects::DELETION_TARGET_DENIED),
                    "{target:?}: {message}"
                );
            }
        }
        assert_eq!(
            live_store(&state, &tenant).await.map(|event| event.id),
            Some(store.id)
        );
    }

    /// Community roles, not channels, decide plugin store pushes on a relay
    /// that requires membership: owner, admin and member rows push; an agent
    /// of a member without a row of its own, and a stranger, do not.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn push_roles_follow_community_membership() {
        let open = state().await;
        let mut restricted = (*open).clone();
        let mut config = (*restricted.config).clone();
        config.require_relay_membership = true;
        restricted.config = Arc::new(config);
        let tenant = community(&restricted, "plugin-store-roles").await;
        let community = tenant.community();
        let owner = nostr::Keys::generate();
        set_owner(&restricted, &tenant, &owner).await;
        let [admin, member, agent, stranger] = std::array::from_fn(|_| nostr::Keys::generate());
        for (keys, role) in [(&admin, "admin"), (&member, "member")] {
            restricted
                .db
                .add_relay_member(
                    Scope::Home(community),
                    &keys.public_key().to_hex(),
                    role,
                    None,
                    &restricted.relay_keypair,
                )
                .await
                .map(|write| write.outcome)
                .expect("add member");
        }
        make_agent_of(&restricted, community, &agent, &member).await;

        for (keys, expected) in [
            (&owner, Some(MemberRole::Owner)),
            (&admin, Some(MemberRole::Member)),
            (&member, Some(MemberRole::Member)),
            // Its own membership, never its owner's.
            (&agent, None),
            (&stranger, None),
        ] {
            assert_eq!(
                push_role(&restricted, community, &keys.public_key().to_hex())
                    .await
                    .expect("push role"),
                expected
            );
        }
        // An open relay admits everyone the transport admitted.
        assert_eq!(
            push_role(&open, community, &stranger.public_key().to_hex())
                .await
                .expect("open push role"),
            Some(MemberRole::Member)
        );
    }

    /// The hook callback maps a plugin store push through community roles and
    /// skips the channel binding: the owner may fast-forward `main`, but not
    /// force-push it, and a stranger on a membership relay is refused.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn hook_decides_plugin_store_pushes_by_community_role() {
        use super::super::super::policy::{
            generate_hook_hmac, hook_policy_check, HookCallbackRequest, HookRefUpdate,
        };
        let open = state().await;
        let mut restricted = (*open).clone();
        let mut config = (*restricted.config).clone();
        config.require_relay_membership = true;
        restricted.config = Arc::new(config);
        let state = Arc::new(restricted);
        let tenant = community(&state, "plugin-store-hook").await;
        let owner = nostr::Keys::generate();
        set_owner(&state, &tenant, &owner).await;
        store_announcement(&state, &tenant, &[owner.public_key().to_hex()]).await;
        let relay_hex = state.relay_keypair.public_key().to_hex();

        let push = |pusher: &nostr::Keys, is_ancestor: bool| {
            let state = Arc::clone(&state);
            let community = tenant.community().as_uuid().to_string();
            let pusher = pusher.public_key().to_hex();
            let relay_hex = relay_hex.clone();
            async move {
                let ref_updates = vec![HookRefUpdate {
                    old_oid: "1".repeat(40),
                    new_oid: "2".repeat(40),
                    ref_name: "refs/heads/main".to_owned(),
                    is_ancestor,
                }];
                let timestamp = nostr::Timestamp::now().as_secs();
                let signature = generate_hook_hmac(
                    state.config.git_hook_hmac_secret.as_bytes(),
                    PLUGIN_STORE_REPO_ID,
                    &relay_hex,
                    &community,
                    &pusher,
                    &ref_updates,
                    timestamp,
                );
                let request = HookCallbackRequest {
                    repo_id: PLUGIN_STORE_REPO_ID.to_owned(),
                    repo_owner: relay_hex,
                    community_id: community,
                    pusher_pubkey: pusher,
                    ref_updates,
                    timestamp,
                    signature,
                };
                let response =
                    hook_policy_check(axum::extract::State(state), axum::Json(request)).await;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("body");
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };

        let (status, body) = push(&owner, true).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"allowed\":true"), "{body}");
        let (status, body) = push(&owner, false).await;
        assert!(!body.contains("\"allowed\":true"), "{status} {body}");
        let (status, body) = push(&nostr::Keys::generate(), true).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::FORBIDDEN, "not a community member")
        );
    }

    /// A name a member already holds is never shadowed by a relay
    /// announcement.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ensure_skips_a_name_a_member_holds() {
        let state = state().await;
        let tenant = community(&state, "plugin-store-taken").await;
        state
            .db
            .reserve_repo_name(
                Scope::Home(tenant.community()),
                PLUGIN_STORE_REPO_ID,
                &nostr::Keys::generate().public_key().to_hex(),
            )
            .await
            .expect("member reservation");
        assert_eq!(
            ensure_plugin_store(&state, &tenant).await.expect("ensure"),
            EnsureOutcome::NameTaken
        );
        assert!(live_store(&state, &tenant).await.is_none());
    }
}

mod external_infra {
    use super::postgres_tests::{live_store, set_owner};
    use super::*;
    use crate::handlers::group_state_postgres_tests::{community, state};

    /// Bootstrap, then transfer: the store is created once, reserved for the
    /// relay, re-signed so `maintainers` names the new owner, and a second
    /// ensure is a no-op. Needs the object store for the manifest pointer.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn ensure_creates_once_and_resigns_on_transfer() {
        let state = state().await;
        let tenant = community(&state, "plugin-store-ensure").await;
        let first = nostr::Keys::generate();
        let second = nostr::Keys::generate();
        set_owner(&state, &tenant, &first).await;

        assert_eq!(
            ensure_plugin_store(&state, &tenant).await.expect("create"),
            EnsureOutcome::Published
        );
        let created = live_store(&state, &tenant).await.expect("store exists");
        assert_eq!(
            tag_values(&created),
            announcement_tags(&[first.public_key().to_hex()])
        );
        assert_eq!(
            state
                .db
                .repo_name_owner(Scope::Home(tenant.community()), PLUGIN_STORE_REPO_ID)
                .await
                .expect("name owner"),
            Some(state.relay_keypair.public_key().to_hex())
        );
        assert_eq!(
            ensure_plugin_store(&state, &tenant).await.expect("again"),
            EnsureOutcome::Unchanged
        );

        state
            .db
            .transfer_ownership(
                Scope::Home(tenant.community()),
                &second.public_key().to_hex(),
                &first.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .map(|write| write.outcome)
            .expect("transfer");
        assert_eq!(
            ensure_plugin_store(&state, &tenant).await.expect("resign"),
            EnsureOutcome::Published
        );
        let resigned = live_store(&state, &tenant).await.expect("store exists");
        assert_eq!(
            tag_values(&resigned),
            announcement_tags(&[second.public_key().to_hex()])
        );
        assert!(resigned.created_at > created.created_at);
    }
}
