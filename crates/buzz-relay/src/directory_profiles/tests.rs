use super::*;

#[tokio::test]
async fn off_policy_never_spawns_or_acquires_a_database_connection() {
    let base = crate::state::tests::test_state_with_unreachable_database_url(
        "postgres://127.0.0.1:1/none",
    )
    .await;
    let mut state = (*base).clone();
    let mut config = (*state.config).clone();
    config.relay_private_key = Some(state.relay_keypair.secret_key().to_secret_hex());
    config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
    config.nip_fi.profile_policies = vec![buzz_db::verified_profiles::ProfilePolicy {
        issuer: "test-issuer".into(),
        label: None,
        refresh_seconds: 3600,
        directory_fields: vec![],
        directory_community_fields: Default::default(),
    }];
    state.config = Arc::new(config);
    let state = Arc::new(state);
    let key = nostr::Keys::generate();
    let assertion = VerifiedAssertion::for_test(
        Some(key.public_key()),
        vec![chrono::Utc::now() + chrono::Duration::hours(1)],
    );
    let tenant = TenantContext::resolved(
        buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4()),
        "test.local",
    );
    let before = state.db.pool_stats();
    assert!(admitted(&state, &tenant, Some(&assertion)).is_none());
    assert_eq!(state.db.pool_stats().active(), before.active());
    assert_eq!(state.db.pool_stats().size, before.size);
}
