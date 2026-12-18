use super::*;
use crate::nip_fi_core::NipFiSession;
use crate::state::{CommunityConnectionGuard, CommunityDisconnectReason};
use axum::extract::ws::Message as WsMessage;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{mpsc, watch};
use tokio::sync::{Barrier, Mutex};

const TEST_ISSUER: &str = "https://issuer.example";

struct LiveConnectionFixture {
    control: CommunityConnectionControl,
    cancel: CancellationToken,
    terminal_rx: mpsc::Receiver<WsMessage>,
    reason_rx: watch::Receiver<Option<CommunityDisconnectReason>>,
    _guard: CommunityConnectionGuard,
}

fn community(value: u128) -> CommunityId {
    CommunityId::from_uuid(Uuid::from_u128(value))
}

fn access_state(
    target: buzz_db::LiveAuthorizationTarget,
    owner: Option<[u8; 32]>,
    relay_member: bool,
    owner_is_relay_member: bool,
    banned: bool,
) -> buzz_db::LiveAuthorizationState {
    buzz_db::LiveAuthorizationState {
        community_id: target.community_id,
        pubkey: target.pubkey,
        session_owner_pubkey: target.session_owner_pubkey,
        session_owner_is_relay_member: target.session_owner_pubkey == owner
            && owner_is_relay_member,
        agent_owner_pubkey: owner,
        require_relay_membership: false,
        relay_member,
        banned,
    }
}

#[allow(clippy::too_many_arguments)] // Mirrors the distinct socket admission facts.
fn register_live_connection(
    registry: &CommunityConnectionRegistry,
    conn_manager: &ConnectionManager,
    community_id: CommunityId,
    pubkey: [u8; 32],
    owner_pubkey: Option<[u8; 32]>,
    membership_via_owner: bool,
    route: crate::nip_fi_session::NipFiWsRoute,
    nip_fi: bool,
) -> LiveConnectionFixture {
    register_live_connection_with_owner_membership(
        registry,
        conn_manager,
        community_id,
        pubkey,
        owner_pubkey,
        membership_via_owner,
        membership_via_owner,
        route,
        nip_fi,
    )
}

#[allow(clippy::too_many_arguments)] // Mirrors the distinct socket admission facts.
fn register_live_connection_with_owner_membership(
    registry: &CommunityConnectionRegistry,
    conn_manager: &ConnectionManager,
    community_id: CommunityId,
    pubkey: [u8; 32],
    owner_pubkey: Option<[u8; 32]>,
    owner_was_relay_member_at_admission: bool,
    membership_via_owner: bool,
    route: crate::nip_fi_session::NipFiWsRoute,
    nip_fi: bool,
) -> LiveConnectionFixture {
    let connection_id = Uuid::new_v4();
    let cancel = CancellationToken::new();
    let control = CommunityConnectionControl::new(cancel.clone());
    control.bind_pubkey(pubkey);
    if let Some(owner) = owner_pubkey {
        control.bind_owner(owner);
    }
    let reason_rx = control.disconnect_reason();
    let (terminal_tx, terminal_rx) = mpsc::channel(1);
    let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);

    if route == crate::nip_fi_session::NipFiWsRoute::Audio {
        control.set_proven_identity(
            pubkey.to_vec(),
            nip_fi.then(|| NipFiSession::new(TEST_ISSUER, owner_pubkey)),
        );
        control.set_terminal_frame_sender(terminal_tx.clone());
    }
    control.mark_live_authorized(
        pubkey,
        owner_pubkey,
        owner_was_relay_member_at_admission,
        match (membership_via_owner, nip_fi) {
            (false, _) => OwnerGrant::None,
            (true, false) => OwnerGrant::Tag,
            (true, true) => OwnerGrant::Token,
        },
        route,
        TokioInstant::now(),
    );
    let guard = registry.register(connection_id, community_id, control.clone());

    if route == crate::nip_fi_session::NipFiWsRoute::Root {
        let (tx, _rx) = mpsc::channel(8);
        conn_manager.register(
            connection_id,
            tx,
            ctrl_tx,
            terminal_tx,
            None,
            cancel.clone(),
            community_id,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            control.clone(),
        );
        conn_manager.set_authenticated_identity(
            connection_id,
            pubkey.to_vec(),
            nip_fi.then(|| NipFiSession::new(TEST_ISSUER, owner_pubkey)),
        );
        if let Some(owner) = owner_pubkey {
            conn_manager.set_admitted_owner(connection_id, owner);
        }
        conn_manager.mark_admitted(connection_id);
    } else {
        drop(ctrl_tx);
    }

    LiveConnectionFixture {
        control,
        cancel,
        terminal_rx,
        reason_rx,
        _guard: guard,
    }
}

fn register_audio_authorization_session_at(
    registry: &CommunityConnectionRegistry,
    community_id: CommunityId,
    connection_id: Uuid,
    pubkey: [u8; 32],
    checked_at: TokioInstant,
) -> (CommunityConnectionGuard, CancellationToken) {
    let cancel = CancellationToken::new();
    let control = CommunityConnectionControl::new(cancel.clone());
    control.mark_live_authorized(
        pubkey,
        None,
        false,
        OwnerGrant::None,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        checked_at,
    );
    let guard = registry.register(connection_id, community_id, control);
    (guard, cancel)
}

fn database_failure_lookup() -> LiveAuthorizationBatchLookup {
    Arc::new(|_| Box::pin(async { Err(buzz_db::DbError::from(sqlx::Error::PoolClosed)) }))
}

#[test]
fn poisoned_authorization_record_remains_visible_to_the_revalidator() {
    let registry = CommunityConnectionRegistry::new();
    let tenant = community(0x270f);
    let control = CommunityConnectionControl::new(CancellationToken::new());
    let poison = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _slot = control.live_authorization.lock().expect("initial lock");
        panic!("simulate a panic while the authorization record is locked");
    }));
    assert!(poison.is_err());

    control.mark_live_authorized(
        [0x10; 32],
        None,
        false,
        OwnerGrant::None,
        crate::nip_fi_session::NipFiWsRoute::Root,
        TokioInstant::now(),
    );
    let _guard = registry.register(Uuid::new_v4(), tenant, control);
    assert_eq!(registry.live_authorization_sessions().len(), 1);
}

#[test]
fn policy_preserves_direct_access_and_fences_delegation_or_stale_owner_links() {
    let tenant = community(0x2710);
    let principal = [0x11; 32];
    let old_owner = [0x22; 32];
    let new_owner = [0x33; 32];
    let target = buzz_db::LiveAuthorizationTarget {
        community_id: tenant,
        pubkey: principal,
        session_owner_pubkey: Some(old_owner),
    };
    let direct = LiveAuthorizationSession {
        connection_id: Uuid::new_v4(),
        community_id: tenant,
        admission: LiveAuthorizationRecord {
            route: crate::nip_fi_session::NipFiWsRoute::Root,
            pubkey: principal,
            owner_pubkey: Some(old_owner),
            owner_was_relay_member_at_admission: false,
            owner_grant: OwnerGrant::None,
            last_checked_at: TokioInstant::now(),
        },
    };
    let mut owner_derived = direct.clone();
    owner_derived.admission.owner_grant = OwnerGrant::Tag;

    let mut nonmember = access_state(target, Some(old_owner), false, false, false);
    assert!(live_authorization_allowed(&direct, &nonmember, false, true));
    nonmember.require_relay_membership = true;
    assert!(!live_authorization_allowed(
        &direct, &nonmember, false, true
    ));

    let direct_member = access_state(target, Some(old_owner), true, false, false);
    assert!(live_authorization_allowed(
        &direct,
        &direct_member,
        true,
        true,
    ));
    assert!(!live_authorization_allowed(
        &owner_derived,
        &access_state(target, Some(new_owner), true, false, false),
        true,
        true,
    ));

    let mut ownerless_at_admission = direct.clone();
    ownerless_at_admission.admission.owner_pubkey = None;
    assert!(!live_authorization_allowed(
        &ownerless_at_admission,
        &access_state(
            buzz_db::LiveAuthorizationTarget {
                session_owner_pubkey: None,
                ..target
            },
            Some(new_owner),
            true,
            false,
            false,
        ),
        true,
        true,
    ));

    let open_nonmember = access_state(
        buzz_db::LiveAuthorizationTarget {
            session_owner_pubkey: None,
            ..target
        },
        None,
        false,
        false,
        false,
    );
    assert!(live_authorization_allowed(
        &ownerless_at_admission,
        &open_nonmember,
        false,
        false,
    ));
    assert!(!live_authorization_allowed(
        &owner_derived,
        &access_state(target, Some(old_owner), false, true, true),
        true,
        true,
    ));
}

#[tokio::test]
async fn owner_derived_sessions_revalidate_owner_membership_and_identity() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2717);
    let old_owner = [0x81; 32];
    let new_owner = [0x82; 32];
    let lost_owner_member = [0x71; 32];
    let changed_owner = [0x72; 32];
    let direct_member = [0x73; 32];
    let owner_root = register_live_connection(
        &registry,
        &manager,
        tenant,
        lost_owner_member,
        Some(old_owner),
        true,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let owner_audio = register_live_connection(
        &registry,
        &manager,
        tenant,
        lost_owner_member,
        Some(old_owner),
        true,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let changed_owner_audio = register_live_connection(
        &registry,
        &manager,
        tenant,
        changed_owner,
        Some(old_owner),
        true,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let _direct_member = register_live_connection(
        &registry,
        &manager,
        tenant,
        direct_member,
        Some(old_owner),
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );

    let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| match target.pubkey {
                    key if key == lost_owner_member => {
                        access_state(target, Some(old_owner), false, false, false)
                    }
                    key if key == changed_owner => {
                        access_state(target, Some(new_owner), false, false, false)
                    }
                    _ => access_state(target, Some(new_owner), true, false, false),
                })
                .collect())
        })
    });
    let report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        lookup,
    )
    .await;

    assert_eq!(report.checked_targets, 3);
    assert_eq!(report.closed_sessions, 3);
    assert!(owner_root.cancel.is_cancelled());
    assert!(owner_audio.cancel.is_cancelled());
    assert!(changed_owner_audio.cancel.is_cancelled());
    assert!(!_direct_member.cancel.is_cancelled());
}

#[tokio::test]
async fn captured_owner_removal_and_ban_revoke_only_the_owned_sessions() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2719);
    let old_owner = [0x91; 32];
    let new_owner = [0x92; 32];
    let removed_agent = [0x93; 32];
    let banned_agent = [0x94; 32];

    let removed_session = register_live_connection_with_owner_membership(
        &registry,
        &manager,
        tenant,
        removed_agent,
        Some(old_owner),
        true,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let removed_agent_direct = register_live_connection(
        &registry,
        &manager,
        tenant,
        removed_agent,
        Some(new_owner),
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let banned_session = register_live_connection_with_owner_membership(
        &registry,
        &manager,
        tenant,
        banned_agent,
        Some(old_owner),
        true,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let banned_agent_direct = register_live_connection(
        &registry,
        &manager,
        tenant,
        banned_agent,
        Some(new_owner),
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );

    let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| {
                    access_state(
                        target,
                        Some(new_owner),
                        true,
                        false,
                        target.pubkey == banned_agent
                            && target.session_owner_pubkey == Some(old_owner),
                    )
                })
                .collect())
        })
    });
    let report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        lookup,
    )
    .await;

    assert_eq!(report.closed_sessions, 2);
    assert!(removed_session.cancel.is_cancelled());
    assert!(banned_session.cancel.is_cancelled());
    assert!(
        !removed_agent_direct.cancel.is_cancelled(),
        "the directly admitted principal remains a member after owner removal"
    );
    assert!(
        !banned_agent_direct.cancel.is_cancelled(),
        "an owner ban does not ban the direct principal"
    );
}

#[tokio::test]
async fn revalidation_is_tenant_scoped_for_root_and_audio_sessions() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let community_a = community(0x2711);
    let community_b = community(0x2712);
    let pubkey = [0x44; 32];
    let removed_root = register_live_connection(
        &registry,
        &manager,
        community_a,
        pubkey,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let _member_audio = register_live_connection(
        &registry,
        &manager,
        community_b,
        pubkey,
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );

    let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| {
                    access_state(
                        target,
                        None,
                        target.community_id == community_b,
                        false,
                        false,
                    )
                })
                .collect())
        })
    });
    let report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        lookup,
    )
    .await;

    assert_eq!(report.checked_targets, 2);
    assert_eq!(report.closed_sessions, 1);
    assert!(removed_root.cancel.is_cancelled());
    assert_eq!(
        *removed_root.reason_rx.borrow(),
        Some(CommunityDisconnectReason::AccessRevoked)
    );
    assert_eq!(
        *_member_audio.reason_rx.borrow(),
        None,
        "same key remains authorized in its own community"
    );

    let ban_lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| {
                    access_state(
                        target,
                        None,
                        true,
                        false,
                        target.community_id == community_b,
                    )
                })
                .collect())
        })
    });
    let report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        ban_lookup,
    )
    .await;
    assert_eq!(report.closed_sessions, 1);
    assert!(
        _member_audio.cancel.is_cancelled(),
        "a community ban applies only in community B"
    );
}

#[tokio::test(start_paused = true)]
async fn outage_closes_are_spread_across_scans_within_revocation_budget() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2722);
    let checked_at = TokioInstant::now();
    // Same target and successful snapshot, but three different socket cutoffs.
    let sessions = [0, 5000, 8999].map(|offset| {
        register_audio_authorization_session_at(
            &registry,
            tenant,
            Uuid::from_u128(9000 + offset),
            [0x49; 32],
            checked_at,
        )
    });
    let mut closes = Vec::new();
    for _ in 0..3 {
        tokio::time::advance(LIVE_AUTHORIZATION_REVALIDATION_INTERVAL).await;
        let report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            database_failure_lookup(),
        )
        .await;
        closes.push(report.closed_for_db_failure);
    }
    assert_eq!(
        closes,
        [1, 1, 1],
        "outage does not close all sibling sockets in one sweep"
    );
    assert!(sessions.iter().all(|(_, cancel)| cancel.is_cancelled()));
    assert!(checked_at.elapsed() <= LIVE_AUTHORIZATION_MAX_STALENESS);
    assert!(
        LIVE_AUTHORIZATION_WORST_CASE_STALENESS_SECS <= LIVE_AUTHORIZATION_MAX_STALENESS.as_secs()
    );
}

#[test]
fn a_batch_must_match_the_requested_identities_not_just_the_row_count() {
    let target = |n| buzz_db::LiveAuthorizationTarget {
        community_id: community(n),
        pubkey: [42; 32],
        session_owner_pubkey: None,
    };
    let [a, b, other] = [1, 2, 3].map(target);
    let row = |t| access_state(t, None, true, false, false);
    assert!(complete_batch(&[a, b], vec![row(b), row(a)]).is_some());
    assert!(complete_batch(&[a, b], vec![row(a), row(a)]).is_none());
    assert!(complete_batch(&[a, b], vec![row(a), row(other)]).is_none());
    assert!(complete_batch(&[a, b], vec![row(a), row(b), row(b)]).is_none());
}

#[tokio::test(start_paused = true)]
async fn incomplete_batch_does_not_refresh_any_target_authorization() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2720);
    let first = register_live_connection(
        &registry,
        &manager,
        tenant,
        [0x45; 32],
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Root,
        false,
    );
    let second = register_live_connection(
        &registry,
        &manager,
        tenant,
        [0x46; 32],
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let partial_lookup: LiveAuthorizationBatchLookup = Arc::new(|mut targets| {
        Box::pin(async move {
            Ok(targets
                .drain(..1)
                .map(|target| access_state(target, None, true, false, false))
                .collect())
        })
    });

    let grace = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        Arc::clone(&partial_lookup),
    )
    .await;
    assert_eq!(grace.checked_targets, 0);
    assert_eq!(grace.failed_targets, 2);
    assert_eq!(grace.closed_sessions, 0);
    assert!(!first.cancel.is_cancelled());
    assert!(!second.cancel.is_cancelled());

    tokio::time::advance(LIVE_AUTHORIZATION_DB_FAILURE_GRACE + LIVE_AUTHORIZATION_OUTAGE_JITTER)
        .await;
    let expired = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        partial_lookup,
    )
    .await;
    assert_eq!(expired.closed_for_db_failure, 2);
    assert!(first.cancel.is_cancelled());
    assert!(second.cancel.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn scan_timeout_keeps_stale_sessions_oldest_for_the_next_bounded_scan() {
    const PEERS: usize = LIVE_AUTHORIZATION_BATCH_SIZE * LIVE_AUTHORIZATION_QUERY_CONCURRENCY * 5;
    const TARGETS: usize = PEERS + 1;

    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2721);
    let peers_checked_at = TokioInstant::now();
    let mut guards = Vec::with_capacity(TARGETS + 1);
    for index in 0..PEERS {
        let mut pubkey = [0; 32];
        pubkey[..8].copy_from_slice(&(index as u64).to_be_bytes());
        let (guard, _) = register_audio_authorization_session_at(
            &registry,
            tenant,
            Uuid::from_u128(index as u128 + 1),
            pubkey,
            peers_checked_at,
        );
        guards.push(guard);
    }

    tokio::time::advance(std::time::Duration::from_millis(500)).await;
    let tail_pubkey = [0xff; 32];
    let tail_checked_at = TokioInstant::now();
    let tail_target = buzz_db::LiveAuthorizationTarget {
        community_id: tenant,
        pubkey: tail_pubkey,
        session_owner_pubkey: None,
    };
    let (tail_old_guard, tail_old_cancel) = register_audio_authorization_session_at(
        &registry,
        tenant,
        Uuid::from_u128(PEERS as u128 + 1),
        tail_pubkey,
        tail_checked_at,
    );
    guards.push(tail_old_guard);

    tokio::time::advance(std::time::Duration::from_millis(500)).await;
    let tail_new_checked_at = TokioInstant::now();
    let (tail_new_guard, tail_new_cancel) = register_audio_authorization_session_at(
        &registry,
        tenant,
        Uuid::from_u128(PEERS as u128 + 2),
        tail_pubkey,
        tail_new_checked_at,
    );
    guards.push(tail_new_guard);

    let first_batch = Arc::new(std::sync::Mutex::new(None));
    let delayed_success: LiveAuthorizationBatchLookup = Arc::new({
        let first_batch = Arc::clone(&first_batch);
        move |targets| {
            let mut recorded = first_batch.lock().expect("first scan batch lock");
            if recorded.is_none() {
                *recorded = Some(targets.clone());
            }
            drop(recorded);
            Box::pin(async move {
                // Five waves finish just under the shared deadline; the
                // final tail batch is still running when ScanTimeout fires.
                tokio::time::sleep(std::time::Duration::from_millis(990)).await;
                Ok(targets
                    .into_iter()
                    .map(|target| access_state(target, None, false, false, false))
                    .collect())
            })
        }
    });

    let first_report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        false,
        false,
        &CancellationToken::new(),
        delayed_success,
    )
    .await;

    assert!(first_report.scan_timed_out);
    assert_eq!(first_report.checked_targets, PEERS);
    assert_eq!(first_report.failed_targets, 1);
    assert_eq!(first_report.closed_sessions, 0);
    assert!(!tail_old_cancel.is_cancelled());
    assert!(!tail_new_cancel.is_cancelled());
    let first_batch = first_batch
        .lock()
        .expect("first scan batch lock")
        .clone()
        .expect("scan should start at least one batch");
    assert_eq!(first_batch.len(), LIVE_AUTHORIZATION_BATCH_SIZE);
    assert_eq!(first_batch[0].pubkey, [0; 32]);
    assert_eq!(first_batch[1].pubkey[..8], 1_u64.to_be_bytes());
    let unrefreshed = registry
        .live_authorization_sessions()
        .into_iter()
        .filter(|session| session.admission.pubkey == tail_pubkey)
        .collect::<Vec<_>>();
    assert_eq!(unrefreshed.len(), 2);
    let unrefreshed_checks = unrefreshed
        .iter()
        .map(|session| session.admission.last_checked_at)
        .collect::<Vec<_>>();
    assert!(unrefreshed_checks.contains(&tail_checked_at));
    assert!(unrefreshed_checks.contains(&tail_new_checked_at));

    let first_retry_batch = Arc::new(std::sync::Mutex::new(None));
    let retry_failure: LiveAuthorizationBatchLookup = Arc::new({
        let first_retry_batch = Arc::clone(&first_retry_batch);
        move |targets| {
            let mut recorded = first_retry_batch.lock().expect("retry scan batch lock");
            if recorded.is_none() {
                *recorded = Some(targets.clone());
            }
            drop(recorded);
            Box::pin(async move {
                std::future::pending::<buzz_db::Result<Vec<buzz_db::LiveAuthorizationState>>>()
                    .await
            })
        }
    });
    let retry_report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        false,
        false,
        &CancellationToken::new(),
        retry_failure,
    )
    .await;

    assert!(retry_report.scan_timed_out);
    assert_eq!(retry_report.failed_targets, TARGETS);
    let first_retry_batch = first_retry_batch
        .lock()
        .expect("retry scan batch lock")
        .clone()
        .expect("retry scan should start at least one batch");
    assert_eq!(first_retry_batch[0], tail_target);
    assert!(tail_old_cancel.is_cancelled());
    assert!(tail_new_cancel.is_cancelled());
    drop(guards);
}

#[tokio::test]
async fn revalidation_preserves_denial_semantics_for_root_audio_and_nip_fi() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2713);
    let cases = [
        (crate::nip_fi_session::NipFiWsRoute::Root, false),
        (crate::nip_fi_session::NipFiWsRoute::Root, true),
        (crate::nip_fi_session::NipFiWsRoute::Audio, false),
        (crate::nip_fi_session::NipFiWsRoute::Audio, true),
    ];
    let mut sessions = cases
        .iter()
        .enumerate()
        .map(|(index, (route, nip_fi))| {
            register_live_connection(
                &registry,
                &manager,
                tenant,
                [index as u8 + 1; 32],
                None,
                false,
                *route,
                *nip_fi,
            )
        })
        .collect::<Vec<_>>();

    let lookup: LiveAuthorizationBatchLookup = Arc::new(|targets| {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| access_state(target, None, false, false, false))
                .collect())
        })
    });
    let report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        false,
        &CancellationToken::new(),
        lookup,
    )
    .await;

    assert_eq!(report.closed_sessions, 4);
    for session in &sessions {
        assert!(session.cancel.is_cancelled());
    }
    assert_eq!(
        *sessions[0].reason_rx.borrow(),
        Some(CommunityDisconnectReason::AccessRevoked)
    );
    let root_fi = sessions[1]
        .terminal_rx
        .try_recv()
        .expect("NIP-FI root terminal denial");
    let WsMessage::Text(root_fi) = root_fi else {
        panic!("expected NIP-FI root denial frame");
    };
    assert!(root_fi.contains("authorization denied"));
    assert_eq!(
        *sessions[2].reason_rx.borrow(),
        Some(CommunityDisconnectReason::AccessRevoked)
    );
    let audio_fi = sessions[3]
        .terminal_rx
        .try_recv()
        .expect("NIP-FI audio terminal denial");
    let WsMessage::Text(audio_fi) = audio_fi else {
        panic!("expected NIP-FI audio denial frame");
    };
    assert!(audio_fi.contains("authorization denied"));
}

#[tokio::test(start_paused = true)]
async fn database_failure_grace_is_bounded_and_success_resets_it() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2714);
    let pubkey = [0x55; 32];
    let mut sessions = [
        register_live_connection(
            &registry,
            &manager,
            tenant,
            pubkey,
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            false,
        ),
        register_live_connection(
            &registry,
            &manager,
            tenant,
            pubkey,
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            true,
        ),
        register_live_connection(
            &registry,
            &manager,
            tenant,
            pubkey,
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        ),
        register_live_connection(
            &registry,
            &manager,
            tenant,
            pubkey,
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            true,
        ),
    ];
    let failure = database_failure_lookup();
    let first = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        Arc::clone(&failure),
    )
    .await;
    assert_eq!(first.closed_sessions, 0);
    assert_eq!(first.failed_targets, 1);

    tokio::time::advance(LIVE_AUTHORIZATION_DB_FAILURE_GRACE - std::time::Duration::from_secs(1))
        .await;
    let recovered: LiveAuthorizationBatchLookup = Arc::new(|targets| {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| access_state(target, None, true, false, false))
                .collect())
        })
    });
    let success = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        recovered,
    )
    .await;
    assert_eq!(success.checked_targets, 1);
    assert!(sessions
        .iter()
        .all(|session| !session.cancel.is_cancelled()));

    tokio::time::advance(LIVE_AUTHORIZATION_DB_FAILURE_GRACE - std::time::Duration::from_secs(1))
        .await;
    let repeated_failure = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        Arc::clone(&failure),
    )
    .await;
    assert_eq!(repeated_failure.closed_sessions, 0);
    tokio::time::advance(LIVE_AUTHORIZATION_OUTAGE_JITTER + std::time::Duration::from_secs(1))
        .await;
    let expired_grace = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        failure,
    )
    .await;
    assert_eq!(expired_grace.closed_for_db_failure, 4);
    assert!(sessions.iter().all(|session| session.cancel.is_cancelled()));

    // The same terminal chosen by revalidation must reach access logging,
    // rather than falling back to the generic cancellation reason.
    let state = crate::state::tests::test_state().await;
    let (mut conn, _rx) = crate::connection::tests::test_conn_with_auth(
        crate::connection::tests::authenticated_state(),
    );
    Arc::get_mut(&mut conn)
        .expect("sole fixture owner")
        .community_control = sessions[0].control.clone();
    assert_eq!(
        crate::connection::server_close_reason(&state, &conn),
        Some("authorization_unavailable")
    );

    assert_eq!(
        *sessions[0].reason_rx.borrow(),
        Some(CommunityDisconnectReason::AuthorizationUnavailable)
    );
    for index in [1, 3] {
        let frame = sessions[index]
            .terminal_rx
            .try_recv()
            .expect("NIP-FI unavailable terminal frame");
        let WsMessage::Text(frame) = frame else {
            panic!("expected NIP-FI unavailable frame");
        };
        assert!(frame.contains("authorization unavailable"));
    }
    assert_eq!(
        *sessions[2].reason_rx.borrow(),
        Some(CommunityDisconnectReason::AuthorizationUnavailable)
    );
}

#[tokio::test(start_paused = true)]
async fn query_timeout_does_not_extend_the_authorization_grace() {
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let session = register_live_connection(
        &registry,
        &manager,
        community(0x2718),
        [0x56; 32],
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let timeout_lookup: LiveAuthorizationBatchLookup = Arc::new(|_| {
        Box::pin(async {
            std::future::pending::<buzz_db::Result<Vec<buzz_db::LiveAuthorizationState>>>().await
        })
    });

    let first = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        Arc::clone(&timeout_lookup),
    )
    .await;
    assert_eq!(first.failed_targets, 1);
    assert_eq!(first.closed_sessions, 0);
    tokio::time::advance(
        LIVE_AUTHORIZATION_DB_FAILURE_GRACE + LIVE_AUTHORIZATION_OUTAGE_JITTER
            - LIVE_AUTHORIZATION_QUERY_TIMEOUT.saturating_mul(2),
    )
    .await;
    let expired = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        timeout_lookup,
    )
    .await;

    assert_eq!(expired.closed_for_db_failure, 1);
    assert_eq!(
        *session.reason_rx.borrow(),
        Some(CommunityDisconnectReason::AuthorizationUnavailable)
    );
    assert!(session.cancel.is_cancelled());
}

#[tokio::test]
async fn admission_added_during_a_scan_is_checked_on_the_next_scan() {
    let registry = Arc::new(CommunityConnectionRegistry::new());
    let manager = Arc::new(ConnectionManager::new());
    let tenant = community(0x2715);
    let _first = register_live_connection(
        &registry,
        &manager,
        tenant,
        [0x61; 32],
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let lookup: LiveAuthorizationBatchLookup = Arc::new({
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        move |targets| {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            Box::pin(async move {
                started.wait().await;
                release.wait().await;
                Ok(targets
                    .into_iter()
                    .map(|target| access_state(target, None, true, false, false))
                    .collect())
            })
        }
    });
    let scan_registry = Arc::clone(&registry);
    let scan_manager = Arc::clone(&manager);
    let scan = tokio::spawn(async move {
        revalidate_live_authorization_sessions(
            &scan_registry,
            &scan_manager,
            true,
            true,
            &CancellationToken::new(),
            lookup,
        )
        .await
    });

    started.wait().await;
    let admitted_during_scan = register_live_connection(
        &registry,
        &manager,
        tenant,
        [0x62; 32],
        None,
        false,
        crate::nip_fi_session::NipFiWsRoute::Audio,
        false,
    );
    release.wait().await;
    let first_report = scan.await.expect("first revalidation task");
    assert_eq!(first_report.checked_targets, 1);
    assert!(!admitted_during_scan.cancel.is_cancelled());

    let next_lookup: LiveAuthorizationBatchLookup = Arc::new(|targets| {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| access_state(target, None, target.pubkey == [0x61; 32], false, false))
                .collect())
        })
    });
    let next_report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        true,
        true,
        &CancellationToken::new(),
        next_lookup,
    )
    .await;
    assert_eq!(next_report.closed_sessions, 1);
    assert!(admitted_during_scan.cancel.is_cancelled());
}

struct InFlightQuery(Arc<AtomicUsize>);

impl Drop for InFlightQuery {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn ten_thousand_sessions_use_bounded_batches_and_query_concurrency() {
    const PRINCIPALS: usize = 10_000;
    let registry = CommunityConnectionRegistry::new();
    let manager = ConnectionManager::new();
    let tenant = community(0x2716);
    let mut guards = Vec::with_capacity(PRINCIPALS);
    for index in 0..PRINCIPALS {
        let mut pubkey = [0; 32];
        pubkey[..8].copy_from_slice(&(index as u64).to_be_bytes());
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        control.mark_live_authorized(
            pubkey,
            None,
            false,
            OwnerGrant::None,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            TokioInstant::now(),
        );
        guards.push(registry.register(Uuid::new_v4(), tenant, control));
    }

    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let max_batch = Arc::new(AtomicUsize::new(0));
    let total_targets = Arc::new(AtomicUsize::new(0));
    let lookup: LiveAuthorizationBatchLookup = Arc::new({
        let in_flight = Arc::clone(&in_flight);
        let max_in_flight = Arc::clone(&max_in_flight);
        let max_batch = Arc::clone(&max_batch);
        let total_targets = Arc::clone(&total_targets);
        move |targets| {
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            let max_batch = Arc::clone(&max_batch);
            let total_targets = Arc::clone(&total_targets);
            Box::pin(async move {
                let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(active, Ordering::SeqCst);
                max_batch.fetch_max(targets.len(), Ordering::SeqCst);
                total_targets.fetch_add(targets.len(), Ordering::SeqCst);
                let _in_flight = InFlightQuery(in_flight);
                tokio::task::yield_now().await;
                Ok(targets
                    .into_iter()
                    .map(|target| access_state(target, None, false, false, false))
                    .collect())
            })
        }
    });

    let started_at = std::time::Instant::now();
    let report = revalidate_live_authorization_sessions(
        &registry,
        &manager,
        false,
        false,
        &CancellationToken::new(),
        lookup,
    )
    .await;
    let elapsed = started_at.elapsed();

    assert_eq!(report.checked_targets, PRINCIPALS);
    assert_eq!(report.closed_sessions, 0);
    assert_eq!(
        max_batch.load(Ordering::SeqCst),
        LIVE_AUTHORIZATION_BATCH_SIZE
    );
    assert_eq!(total_targets.load(Ordering::SeqCst), PRINCIPALS);
    assert!(max_in_flight.load(Ordering::SeqCst) <= LIVE_AUTHORIZATION_QUERY_CONCURRENCY);
    assert!(max_in_flight.load(Ordering::SeqCst) > 1);
    eprintln!(
        "10k-session scan: {PRINCIPALS} targets, batch {}, max {} concurrent lookups, {} ms",
        max_batch.load(Ordering::SeqCst),
        max_in_flight.load(Ordering::SeqCst),
        elapsed.as_millis(),
    );
    drop(guards);
}

mod postgres_tests;
