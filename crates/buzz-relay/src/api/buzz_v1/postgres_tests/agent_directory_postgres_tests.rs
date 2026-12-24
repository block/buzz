use super::{proof, request};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use buzz_db::Scope;
use nostr::Keys;
use serde_json::json;
use std::sync::Arc;
use tower::ServiceExt;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn owner_linked_agent_directory_uses_the_community_allowlist_policy() {
    use crate::nip_fi_core::tests::postgres_tests::Fixture;

    let relay = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("requires Postgres and Redis");
    let fixture = Fixture::new(relay.db.pool().clone()).await;
    let mut state = (*relay).clone();
    let config = Arc::make_mut(&mut state.config);
    config.allow_nip_oa_auth = false;
    config.require_relay_membership = true;
    config.buzz_v1_enabled = true;
    config.nip_fi.mode = buzz_auth::NipFiMode::Off;
    let state = Arc::new(state);

    fixture.edit(&fixture.owner, true).await;
    let agent = Keys::generate();
    let host = fixture.host();
    let admission_path = "/buzz/v1/me/mentions";
    let mut admission = Request::get(admission_path)
        .header("host", host)
        .header(
            "authorization",
            proof(&agent, host, admission_path, "GET", None),
        )
        .body(Body::empty())
        .unwrap();
    admission
        .headers_mut()
        .extend(fixture.carrier(&agent, Some(&fixture.owner)));
    let admitted = crate::router::build_router(state.clone())
        .oneshot(admission)
        .await
        .unwrap();
    assert_eq!(admitted.status(), StatusCode::OK);

    let path = "/buzz/v1/community/agents";
    let auth = proof(&fixture.owner, host, path, "GET", None);
    let (status, page) = request(state.clone(), host, path, "GET", Some(&auth), b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["agents"].as_array().unwrap().len(), 1);
    assert_eq!(page["agents"][0]["pubkey"], agent.public_key().to_hex());
    assert_eq!(
        page["agents"][0]["owner_pubkey"],
        fixture.owner.public_key().to_hex()
    );

    fixture.edit(&fixture.owner, false).await;
    let auth = proof(&fixture.owner, host, path, "GET", None);
    let (status, page) = request(state.clone(), host, path, "GET", Some(&auth), b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["agents"], json!([]));

    fixture.edit(&fixture.owner, true).await;
    fixture.set_enabled(host, false).await;
    let auth = proof(&fixture.owner, host, path, "GET", None);
    let (status, page) = request(state, host, path, "GET", Some(&auth), b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["agents"], json!([]));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn owner_linked_agent_directory_enforces_current_community_authority() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("requires Postgres and Redis");
    let mut state = (*fixture).clone();
    let config = Arc::make_mut(&mut state.config);
    config.allow_nip_oa_auth = true;
    config.require_relay_membership = true;
    config.buzz_v1_enabled = true;
    let state = Arc::new(state);

    let admin = Keys::generate();
    let owner = Keys::generate();
    let agent_a = Keys::generate();
    let second_agent_a = Keys::generate();
    let agent_b = Keys::generate();
    let member = Keys::generate();
    let host_a = format!("agents-a-{}.local", uuid::Uuid::new_v4());
    let host_b = format!("agents-b-{}.local", uuid::Uuid::new_v4());
    let mut communities = Vec::new();
    for (host, agents) in [
        (&host_a, vec![&agent_a, &second_agent_a]),
        (&host_b, vec![&agent_b]),
    ] {
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, host)
            .await
            .unwrap()
            .id;
        communities.push(community);
        for (key, role) in [(&admin, "admin"), (&owner, "member"), (&member, "member")] {
            let write = state
                .db
                .add_relay_member(
                    Scope::Home(community),
                    &key.public_key().to_hex(),
                    role,
                    None,
                    &state.relay_keypair,
                )
                .await
                .unwrap();
            assert!(write.outcome);
        }
        for agent in agents {
            // Drive verified NIP-OA owner admission through the real HTTP
            // router, creating the same link the directory reads.
            let path = "/buzz/v1/me/mentions";
            let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
            let response = crate::router::build_router(state.clone())
                .oneshot(
                    Request::get(path)
                        .header("host", host)
                        .header("authorization", proof(agent, host, path, "GET", None))
                        .header("x-auth-tag", tag)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!state
                .db
                .is_relay_member_writer(Scope::Home(community), &agent.public_key().to_hex())
                .await
                .unwrap());
        }
    }
    let [community_a, community_b] = communities.try_into().unwrap();
    let path = "/buzz/v1/community/agents";
    let get = |state, host, path, key| async move {
        let auth = proof(key, host, path, "GET", None);
        request(state, host, path, "GET", Some(&auth), b"").await
    };
    assert_eq!(
        request(state.clone(), &host_a, path, "GET", None, b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(state.clone(), &host_a, path, &member).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(state.clone(), &host_a, path, &agent_a).await.0,
        StatusCode::FORBIDDEN
    );

    let page_path = format!("{path}?limit=1");
    let (status, first_page) = get(state.clone(), &host_a, &page_path, &admin).await;
    assert_eq!(status, StatusCode::OK);
    let first_agent = &first_page["agents"][0];
    assert_eq!(first_page["agents"].as_array().unwrap().len(), 1);
    assert_eq!(first_agent["owner_pubkey"], owner.public_key().to_hex());
    assert!(first_agent["profile_created_at"].is_string());
    assert!(first_agent["profile_updated_at"].is_string());
    assert_eq!(first_page["next_cursor"], first_agent["pubkey"]);

    let cursor = first_page["next_cursor"].as_str().unwrap();
    let next_path = format!("{page_path}&after={cursor}");
    let (status, next_page) = get(state.clone(), &host_a, &next_path, &admin).await;
    assert_eq!(status, StatusCode::OK);
    let mut expected = [
        agent_a.public_key().to_hex(),
        second_agent_a.public_key().to_hex(),
    ];
    expected.sort();
    assert_eq!(cursor, expected[0]);
    assert_eq!(next_page["agents"].as_array().unwrap().len(), 1);
    assert_eq!(next_page["agents"][0]["pubkey"], expected[1]);
    assert!(next_page["next_cursor"].is_null());

    let (status, page_b) = get(state.clone(), &host_b, path, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page_b["agents"].as_array().unwrap().len(), 1);
    assert_eq!(page_b["agents"][0]["pubkey"], agent_b.public_key().to_hex());

    // A linked agent subsequently added to the roster appears only there.
    let direct = state
        .db
        .add_relay_member(
            Scope::Home(community_a),
            &agent_a.public_key().to_hex(),
            "member",
            None,
            &state.relay_keypair,
        )
        .await
        .unwrap();
    assert!(direct.outcome);
    let (_, page) = get(state.clone(), &host_a, path, &admin).await;
    assert_eq!(page["agents"].as_array().unwrap().len(), 1);
    assert_eq!(
        page["agents"][0]["pubkey"],
        second_agent_a.public_key().to_hex()
    );
    let restored = state
        .db
        .remove_relay_member(
            Scope::Home(community_a),
            &agent_a.public_key().to_hex(),
            &state.relay_keypair,
        )
        .await
        .unwrap();
    assert!(matches!(
        restored.outcome,
        buzz_db::relay_members::RemoveResult::Removed
    ));

    // Disabling both owner admission mechanisms yields an empty inventory.
    let mut no_delegation = (*state).clone();
    Arc::make_mut(&mut no_delegation.config).allow_nip_oa_auth = false;
    let (status, disabled) = get(Arc::new(no_delegation), &host_a, path, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(disabled["agents"], json!([]));

    let mut open = (*state).clone();
    Arc::make_mut(&mut open.config).require_relay_membership = false;
    let (status, open) = get(Arc::new(open), &host_a, path, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(open["agents"], json!([]));

    // An agent-specific ban excludes just that row. An owner's ban excludes
    // its other agents in this community but has no effect in another.
    for (target, expected_len) in [(&agent_a, 1), (&owner, 0)] {
        sqlx::query(
            "INSERT INTO community_bans (community_id, pubkey, actor_pubkey, banned)
             VALUES ($1, $2, $3, true)",
        )
        .bind(community_a.as_uuid())
        .bind(target.public_key().as_bytes())
        .bind(admin.public_key().as_bytes())
        .execute(state.db.pool())
        .await
        .unwrap();
        let (status, page) = get(state.clone(), &host_a, path, &admin).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["agents"].as_array().unwrap().len(), expected_len);
    }
    assert_eq!(get(state.clone(), &host_b, path, &admin).await.1, page_b);

    // Expired bans do not suppress reads. Owner revocation then takes effect
    // even though the verified links are still recorded.
    sqlx::query("UPDATE community_bans SET ban_expires_at = now() WHERE community_id = $1")
        .bind(community_a.as_uuid())
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        get(state.clone(), &host_a, path, &admin).await.1["agents"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let removal = state
        .db
        .remove_relay_member(
            Scope::Home(community_a),
            &owner.public_key().to_hex(),
            &state.relay_keypair,
        )
        .await
        .unwrap();
    assert!(matches!(
        removal.outcome,
        buzz_db::relay_members::RemoveResult::Removed
    ));
    assert_eq!(
        get(state.clone(), &host_a, path, &admin).await.1["agents"],
        json!([])
    );
    assert_eq!(get(state.clone(), &host_b, path, &admin).await.1, page_b);

    // An administrator in A has no directory authority in B after demotion.
    sqlx::query("UPDATE relay_members SET role = 'member' WHERE community_id = $1 AND pubkey = $2")
        .bind(community_b.as_uuid())
        .bind(admin.public_key().to_hex())
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        get(state, &host_b, path, &admin).await.0,
        StatusCode::FORBIDDEN
    );
}
