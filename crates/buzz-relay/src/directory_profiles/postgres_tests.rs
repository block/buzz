use super::*;
use buzz_auth::{nip_fi::directory::DirectoryClaim, VerifiedAssertion};
use buzz_core::CommunityId;
use nostr::Keys;

pub(crate) async fn fixture() -> (Arc<AppState>, TenantContext, Keys, VerifiedAssertion) {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let base = crate::state::tests::test_state_with_database_pool(pool.clone()).await;
    let mut state = (*base).clone();
    let mut config = (*state.config).clone();
    config.relay_private_key = Some(state.relay_keypair.secret_key().to_secret_hex());
    config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
    config.nip_fi.profile_policies = vec![buzz_db::verified_profiles::ProfilePolicy {
        issuer: "test-issuer".into(),
        label: None,
        refresh_seconds: 3600,
        directory_fields: vec!["title".into()],
        directory_community_fields: Default::default(),
    }];
    state.config = Arc::new(config);
    state.nip_fi_deny_map = Some(Arc::new(buzz_auth::NipFiDenyMap::new(
        16,
        vec![buzz_auth::IssuerCapacity {
            issuer: "test-issuer".into(),
            capacity: 16,
        }],
    )));
    let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
    sqlx::query("INSERT INTO communities(id,host,require_relay_membership) VALUES($1,$2,false)")
        .bind(community.as_uuid())
        .bind(format!("directory-admission-{}.test", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();
    let tenant = TenantContext::resolved(community, "test.local");
    let key = Keys::generate();
    let assertion=VerifiedAssertion::for_test(Some(key.public_key()),vec![chrono::Utc::now()+chrono::Duration::hours(1)])
        .with_directory_for_test(DirectoryClaim::from_value(&serde_json::json!({"title":"Engineer","email":"private@example.org","x-example-team":"Private team"})));
    (Arc::new(state), tenant, key, assertion)
}

pub(crate) async fn head(
    state: &AppState,
    tenant: &TenantContext,
    key: &Keys,
) -> Option<serde_json::Value> {
    sqlx::query_scalar(
        "SELECT event FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(tenant.community().as_uuid())
    .bind(key.public_key().to_hex())
    .fetch_optional(state.db.pool())
    .await
    .unwrap()
    .flatten()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn seeded_admission_preserves_a_claimless_reconnect() {
    let (state, tenant, key, _) = fixture().await;
    let now = chrono::Utc::now();
    let fields = std::collections::BTreeMap::from([("title".into(), "Synthetic".into())]);
    state
        .db
        .seed_directory_profile(
            Scope::Home(tenant.community()),
            DirectoryAdmission {
                issuer: "test-issuer",
                pubkey: &key.public_key().to_hex(),
                issued_at: now,
                admitted_at: now,
                fields: &fields,
                membership_required: false,
                enabled: true,
            },
            &state.relay_keypair,
        )
        .await
        .unwrap()
        .unwrap();
    let absent = VerifiedAssertion::for_test(
        Some(key.public_key()),
        vec![now + chrono::Duration::hours(1)],
    )
    .with_issued_at_for_test(now + chrono::Duration::seconds(1));
    admitted(&state, &tenant, Some(&absent))
        .unwrap()
        .await
        .unwrap();
    let current = head(&state, &tenant, &key).await.unwrap();
    assert!(current["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tag| tag[0] == "title" && tag[1] == "Synthetic"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn admission_applies_allowlist_to_real_projection() {
    let (state, tenant, key, assertion) = fixture().await;
    admitted(&state, &tenant, Some(&assertion))
        .unwrap()
        .await
        .unwrap();
    let event = head(&state, &tenant, &key).await.unwrap();
    assert_eq!(
        event["tags"],
        serde_json::json!([["d", key.public_key().to_hex()], ["title", "Engineer"]])
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn admission_unlisted_host_and_agent_never_start_work_or_create_head() {
    let (base, tenant, key, assertion) = fixture().await;
    let mut state = (*base).clone();
    let mut config = (*state.config).clone();
    config.nip_fi.profile_policies[0].directory_community_fields =
        std::collections::BTreeMap::from([("different.example".into(), vec!["title".into()])]);
    state.config = Arc::new(config);
    let state = Arc::new(state);
    assert!(admitted(&state, &tenant, Some(&assertion)).is_none());
    assert!(head(&state, &tenant, &key).await.is_none());
    let agent = assertion.with_owner_for_test(Keys::generate().public_key());
    assert!(admitted(&base, &tenant, Some(&agent)).is_none());
    assert!(head(&base, &tenant, &key).await.is_none());
}
