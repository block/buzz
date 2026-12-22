use super::*;
use crate::settings::{
    flags::{FixedValues, Value},
    provider::FeatureFlags,
};
use buzz_db::Db;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};

/// A token owner's membership is independent of the NIP-OA feature flag.
/// Drive the production final admission check and live mode switch with the same facts.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn token_owner_admission_survives_scan_with_nip_oa_disabled_until_owner_removal() {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect to isolated database");
    let mut state =
        (*crate::state::tests::test_state_with_database_pool(pool.clone()).await).clone();
    let mut config = (*state.config).clone();
    config.require_relay_membership = true;
    config.allow_nip_oa_auth = false;
    state.config = Arc::new(config);
    let flags = Arc::new(FixedValues::default());
    state.feature_flags = Arc::new(FeatureFlags::from_evaluator("test", flags.clone()));
    let tenant = state
        .db
        .ensure_configured_community(
            buzz_db::Scope::Fleet,
            &format!("token-owner-revalidation-{}.example", Uuid::new_v4()),
        )
        .await
        .expect("create community")
        .id;
    let owner = nostr::Keys::generate();
    let agent = nostr::Keys::generate();
    let owner_bytes = owner.public_key().to_bytes();
    let agent_bytes = agent.public_key().to_bytes();
    for key in [owner_bytes, agent_bytes] {
        state
            .db
            .ensure_user_for_authorization(buzz_db::Scope::Home(tenant), &key)
            .await
            .expect("create user");
    }
    state
        .db
        .set_agent_owner_for_authorization(buzz_db::Scope::Home(tenant), &agent_bytes, &owner_bytes)
        .await
        .expect("record verified owner");
    let write = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant),
            &owner.public_key().to_hex(),
            "member",
            None,
            &state.relay_keypair,
        )
        .await
        .expect("add owner");
    assert!(write.outcome);

    let admitted = crate::handlers::auth::final_admission_check(
        &state,
        tenant,
        agent.public_key(),
        None,
        None,
        Some(owner.public_key()),
        Some(owner_bytes),
    )
    .await
    .map_err(|denial| denial.reason)
    .expect("valid token owner");
    let grant = admitted.owner_grant(Some(owner.public_key()), Some(owner.public_key()));
    assert_eq!(grant, OwnerGrant::Token);
    let without_token = crate::handlers::auth::final_admission_check(
        &state,
        tenant,
        agent.public_key(),
        None,
        None,
        None,
        Some(owner_bytes),
    )
    .await;
    assert!(without_token.is_err(), "NIP-OA remains disabled");
    let sessions = [
        crate::nip_fi_session::NipFiWsRoute::Root,
        crate::nip_fi_session::NipFiWsRoute::Audio,
    ]
    .map(|route| {
        register_live_connection_with_owner_membership(
            &state.community_connections,
            &state.conn_manager,
            tenant,
            agent_bytes,
            Some(owner_bytes),
            admitted.owner_was_relay_member_at_admission,
            grant != OwnerGrant::None,
            route,
            true,
        )
    });
    assert_eq!(state.revalidate_live_authorizations().await, 0);
    assert!(sessions
        .iter()
        .all(|session| !session.cancel.is_cancelled()));

    let removed = state
        .db
        .remove_relay_member(
            buzz_db::Scope::Home(tenant),
            &owner.public_key().to_hex(),
            &state.relay_keypair,
        )
        .await
        .expect("remove owner without Redis delivery");
    assert_eq!(
        removed.outcome,
        buzz_db::relay_members::RemoveResult::Removed
    );
    // Only the scan lookup fails; the committed owner removal remains durable.
    let before = sessions.each_ref().map(|session| {
        session
            .control
            .live_authorization()
            .unwrap()
            .last_checked_at
    });
    sqlx::query("ALTER TABLE community_bans RENAME TO unavailable_community_bans")
        .execute(&pool)
        .await
        .unwrap();
    let closed = state.revalidate_live_authorizations().await;
    sqlx::query("ALTER TABLE unavailable_community_bans RENAME TO community_bans")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(closed, 0);
    for (session, checked_at) in sessions.iter().zip(before) {
        assert!(!session.cancel.is_cancelled());
        assert_eq!(
            session
                .control
                .live_authorization()
                .unwrap()
                .last_checked_at,
            checked_at
        );
    }
    flags.set(LIVE_AUTHORIZATION_MODE.key, Some(Value::Int(0)));
    assert_eq!(
        state.revalidate_live_authorizations().await,
        0,
        "off must not enforce a pending revocation"
    );
    assert!(sessions
        .iter()
        .all(|session| !session.cancel.is_cancelled()));

    let recorder = DebuggingRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    flags.set(LIVE_AUTHORIZATION_MODE.key, Some(Value::Int(1)));
    assert_eq!(state.revalidate_live_authorizations().await, 0);
    assert!(sessions
        .iter()
        .all(|session| !session.cancel.is_cancelled()));
    assert!(
        recorder
            .snapshotter()
            .snapshot()
            .into_vec()
            .into_iter()
            .any(|(key, _, _, value)| {
                key.key().name() == "buzz_live_authorization_would_close_sessions_total"
                    && matches!(value, DebugValue::Counter(2))
            }),
        "log-only reports both pending closes"
    );

    flags.set(LIVE_AUTHORIZATION_MODE.key, Some(Value::Int(2)));
    assert_eq!(state.revalidate_live_authorizations().await, 2);
    assert!(sessions.iter().all(|session| session.cancel.is_cancelled()));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn lifecycle_retains_the_cross_pod_roster_backstop_in_every_mode() {
    use crate::nip_fi_session::NipFiWsRoute::{Audio, Root};

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let mut state =
        (*crate::state::tests::test_state_with_database_pool(pool.clone()).await).clone();
    let flags = Arc::new(FixedValues::default());
    state.feature_flags = Arc::new(FeatureFlags::from_evaluator("test", flags.clone()));
    for mode in [2, 0, 1] {
        flags.set(LIVE_AUTHORIZATION_MODE.key, Some(Value::Int(mode)));
        let tenant = state
            .db
            .ensure_configured_community(
                buzz_db::Scope::Fleet,
                &format!("lifecycle-roster-{}.example", Uuid::new_v4()),
            )
            .await
            .unwrap()
            .id;
        let sessions = [Root, Audio].map(|route| {
            register_live_connection(
                &state.community_connections,
                &state.conn_manager,
                tenant,
                [0x57; 32],
                None,
                false,
                route,
                false,
            )
        });
        // Emulate a writer commit on another pod: do not run the local
        // operator disconnect or publish any invalidation to this registry.
        sqlx::query("UPDATE communities SET require_relay_membership = true WHERE id = $1")
            .bind(tenant.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        // In enforce mode, hold the lock through both the failed authorization
        // lookup and the independent lifecycle sweep.
        let users_lock = if mode == 2 {
            let mut lock = pool.begin().await.unwrap();
            sqlx::query("LOCK TABLE users IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *lock)
                .await
                .unwrap();
            let error = state
                .db
                .live_authorization_state_batch(&[buzz_db::LiveAuthorizationTarget {
                    community_id: tenant,
                    pubkey: [0x57; 32],
                    session_owner_pubkey: None,
                }])
                .await
                .expect_err("the periodic authorization query cannot read locked users");
            assert!(
                error.is_statement_cancelled(),
                "expected a statement timeout on users: {error:?}"
            );
            Some(lock)
        } else {
            None
        };
        let closed = state.revalidate_live_communities().await;
        assert!(closed > 0, "lifecycle must sweep the roster in mode {mode}");
        for session in sessions {
            assert!(session.cancel.is_cancelled(), "socket in mode {mode}");
        }
        if let Some(lock) = users_lock {
            lock.rollback().await.unwrap();
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn missed_member_owner_ban_and_first_owner_link_revoke_root_audio_sessions() {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect to disposable PostgreSQL test database");
    let db = Db::from_pool(pool);
    let relay_keypair = nostr::Keys::generate();
    let host = format!("live-authorization-{}.example", Uuid::new_v4().simple());
    let tenant = db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .expect("create test community")
        .id;
    let direct_member = nostr::Keys::generate().public_key().to_bytes();
    let removed_agent = nostr::Keys::generate().public_key().to_bytes();
    let banned_agent = nostr::Keys::generate().public_key().to_bytes();
    let removed_owner = nostr::Keys::generate().public_key().to_bytes();
    let banned_owner = nostr::Keys::generate().public_key().to_bytes();
    let current_owner = nostr::Keys::generate().public_key().to_bytes();
    let late_link_agent = nostr::Keys::generate().public_key().to_bytes();
    let stable_agent = nostr::Keys::generate().public_key().to_bytes();
    let actor = nostr::Keys::generate().public_key().to_bytes();
    for key in [
        direct_member,
        removed_agent,
        banned_agent,
        removed_owner,
        banned_owner,
        current_owner,
        late_link_agent,
        stable_agent,
        actor,
    ] {
        db.ensure_user_for_authorization(buzz_db::Scope::Home(tenant), &key)
            .await
            .expect("create disposable authorization user");
    }
    for key in [
        direct_member,
        removed_agent,
        banned_agent,
        removed_owner,
        banned_owner,
        current_owner,
        late_link_agent,
        stable_agent,
    ] {
        assert!(
            db.add_relay_member(
                buzz_db::Scope::Home(tenant),
                &hex::encode(key),
                "member",
                None,
                &relay_keypair
            )
            .await
            .expect("add disposable roster member")
            .outcome
        );
    }
    db.set_agent_owner_for_authorization(
        buzz_db::Scope::Home(tenant),
        &removed_agent,
        &removed_owner,
    )
    .await
    .expect("record removed agent owner before admission");
    db.set_agent_owner_for_authorization(
        buzz_db::Scope::Home(tenant),
        &banned_agent,
        &banned_owner,
    )
    .await
    .expect("record banned agent owner before admission");

    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let root = register_live_connection(
        &registry,
        &manager,
        tenant,
        direct_member,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let audio = register_live_connection(
        &registry,
        &manager,
        tenant,
        direct_member,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let removed_owner_root = register_live_connection_with_owner_membership(
        &registry,
        &manager,
        tenant,
        removed_agent,
        Some(removed_owner),
        true,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let removed_owner_audio = register_live_connection_with_owner_membership(
        &registry,
        &manager,
        tenant,
        removed_agent,
        Some(removed_owner),
        true,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let banned_owner_root = register_live_connection_with_owner_membership(
        &registry,
        &manager,
        tenant,
        banned_agent,
        Some(banned_owner),
        true,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let banned_owner_audio = register_live_connection_with_owner_membership(
        &registry,
        &manager,
        tenant,
        banned_agent,
        Some(banned_owner),
        true,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let late_link_root = register_live_connection(
        &registry,
        &manager,
        tenant,
        late_link_agent,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let late_link_audio = register_live_connection(
        &registry,
        &manager,
        tenant,
        late_link_agent,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let stable_member_root = register_live_connection(
        &registry,
        &manager,
        tenant,
        stable_agent,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let stable_member_audio = register_live_connection(
        &registry,
        &manager,
        tenant,
        stable_agent,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );

    db.set_agent_owner_for_authorization(
        buzz_db::Scope::Home(tenant),
        &late_link_agent,
        &current_owner,
    )
    .await
    .expect("commit first stored owner link after admission");
    assert_eq!(
        db.remove_relay_member(
            buzz_db::Scope::Home(tenant),
            &hex::encode(direct_member),
            &relay_keypair
        )
        .await
        .expect("commit direct member removal")
        .outcome,
        buzz_db::relay_members::RemoveResult::Removed
    );
    assert_eq!(
        db.remove_relay_member(
            buzz_db::Scope::Home(tenant),
            &hex::encode(removed_owner),
            &relay_keypair
        )
        .await
        .expect("commit captured owner removal")
        .outcome,
        buzz_db::relay_members::RemoveResult::Removed
    );
    db.ban_community_member(
        buzz_db::Scope::Home(tenant),
        &banned_owner,
        &actor,
        None,
        None,
    )
    .await
    .expect("commit captured owner ban");
    // Deliberately send no registry disconnect or Redis command. The
    // sockets remain live until the production scan reads the writer.
    assert!(!root.cancel.is_cancelled());
    assert!(!audio.cancel.is_cancelled());
    assert!(!removed_owner_root.cancel.is_cancelled());
    assert!(!removed_owner_audio.cancel.is_cancelled());
    assert!(!banned_owner_root.cancel.is_cancelled());
    assert!(!banned_owner_audio.cancel.is_cancelled());
    assert!(!late_link_root.cancel.is_cancelled());
    assert!(!late_link_audio.cancel.is_cancelled());
    let committed_at = std::time::Instant::now();

    let lookup: LiveAuthorizationBatchLookup = Arc::new({
        let db = db.clone();
        move |targets| {
            let db = db.clone();
            Box::pin(async move { db.live_authorization_state_batch(&targets).await })
        }
    });
    let report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        LiveAuthorizationMode::Enforce,
        lookup,
    )
    .await;
    let elapsed = committed_at.elapsed();

    assert_eq!(report.checked_targets, 5);
    assert_eq!(report.closed_sessions, 8);
    assert!(root.cancel.is_cancelled());
    assert!(audio.cancel.is_cancelled());
    assert!(removed_owner_root.cancel.is_cancelled());
    assert!(removed_owner_audio.cancel.is_cancelled());
    assert!(banned_owner_root.cancel.is_cancelled());
    assert!(banned_owner_audio.cancel.is_cancelled());
    assert!(
        late_link_root.cancel.is_cancelled() && late_link_audio.cancel.is_cancelled(),
        "sessions admitted ownerless are revoked when a stored owner link is later added"
    );
    assert!(
        !stable_member_root.cancel.is_cancelled() && !stable_member_audio.cancel.is_cancelled(),
        "a stable direct member with no owner link remains authorized"
    );
    assert!(elapsed < LIVE_AUTHORIZATION_SCAN_TIMEOUT);
    eprintln!(
        "observed committed-removal, ban, or owner-link change to root/audio-revocation latency: {} ms",
        elapsed.as_millis(),
    );
}
