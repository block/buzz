//! Process-level verification of the conformance-only NIP-FI runtime
//! breakpoint (`--features nip-fi-conformance-breakpoint`).
//!
//! - Without the feature (the normal/production binary), breakpoint env vars
//!   are ignored completely and pre-existing grants serve normally.
//! - With the feature armed (`BUZZ_NIP_FI_CONFORMANCE_BREAKPOINT=true`):
//!   - a valid closed-scenario lifecycle (HTTP, concurrent in-flight WS,
//!     pairing denial, huddle audio, removal, disable) keeps the relay alive;
//!   - restarting armed against pre-existing grants refuses startup cleanly
//!     (exit `1`, never a false invariant halt `86`);
//!   - a controlled synthetic invalid step (`admit_disabled` or `impl_bug`)
//!     halts the real `buzz-relay` binary immediately with exit code `86`.

use super::*;

async fn seed_preexisting_grant(community: &Community, client: &Keys) {
    let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
    let db = buzz_db::Db::from_pool(sqlx::PgPool::connect(&database_url).await.unwrap());
    db.set_nip_fi_allowlist_enabled(buzz_db::Scope::Home(community.id), community.host, true)
        .await
        .unwrap()
        .expect("enable allowlist in storage");
    let now = Timestamp::now().as_secs();
    db.mutate_nip_fi_allowlist(
        buzz_db::Scope::Home(community.id),
        community.owner.public_key().as_bytes(),
        client.public_key().as_bytes(),
        &[0x42; 32],
        now,
        true,
    )
    .await
    .unwrap();
}

/// Without `--features nip-fi-conformance-breakpoint`, the normal `buzz-relay`
/// binary is completely unchanged: it ignores breakpoint and synthetic-fault
/// env vars and serves legitimate pre-existing grants normally.
#[cfg(not(feature = "nip-fi-conformance-breakpoint"))]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn default_binary_ignores_conformance_breakpoint_env_vars() {
    let community = seed(A, false).await;
    let client = Keys::generate();
    seed_preexisting_grant(&community, &client).await;

    let mut env = VIRTUAL_ONLY.to_vec();
    env.push(("BUZZ_NIP_FI_CONFORMANCE_BREAKPOINT", "true"));
    env.push(("BUZZ_NIP_FI_CONFORMANCE_SYNTHETIC_FAULT", "admit_disabled"));
    let mut relay = Relay::start(&env);

    let evidence = self_evidence(&client, A);
    let (status, body) = relay.query(A, &client, &evidence).await;
    assert_eq!(status, StatusCode::OK, "default binary must serve: {body}");
    assert!(
        relay.process.try_wait().is_none(),
        "default binary must stay alive"
    );
    assert!(
        relay.probe_readiness().starts_with("HTTP/1.1 200"),
        "default binary must remain ready"
    );
}

#[cfg(feature = "nip-fi-conformance-breakpoint")]
fn armed_env(fault: Option<&'static str>) -> Vec<(&'static str, &'static str)> {
    let mut env = VIRTUAL_ONLY.to_vec();
    env.push(("BUZZ_NIP_FI_CONFORMANCE_BREAKPOINT", "true"));
    if let Some(fault) = fault {
        env.push(("BUZZ_NIP_FI_CONFORMANCE_SYNTHETIC_FAULT", fault));
    }
    env
}

/// Valid-trace control at real process level: an armed conformance relay
/// started on a closed empty-allowlist database must stay alive across a full
/// valid NIP-FI lifecycle, including concurrent in-flight WS verification
/// while HTTP completes, refused edits, pairing denial, huddle audio join,
/// removal, and disable.
#[cfg(feature = "nip-fi-conformance-breakpoint")]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn valid_nip_fi_lifecycle_does_not_stop_conformance_relay() {
    let mut relay = Relay::start(&armed_env(None));
    let community = seed(A, false).await;

    let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
    let db = buzz_db::Db::from_pool(sqlx::PgPool::connect(&database_url).await.unwrap());
    let channel = db
        .create_channel(
            buzz_db::Scope::Home(community.id),
            "huddle",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            community.owner.public_key().as_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;

    let client = Keys::generate();
    let stranger = Keys::generate();

    // 1. Operator enables allowlist.
    relay.set_enabled(&community, true).await;

    // 2. Non-member add refused (Grant { Deny }).
    let refused = edit_event(A, &stranger, ADD, &client);
    let (status, _) = relay.edit(A, &stranger, &refused).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 3. Owner adds client, then replays exact command (409).
    let add = edit_event(A, &community.owner, ADD, &client);
    relay.assert_edit_applied(&community, &add).await;
    let (status, _) = relay.edit(A, &community.owner, &add).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 4. HTTP admission succeeds.
    let evidence = self_evidence(&client, A);
    let (status, body) = relay.query(A, &client, &evidence).await;
    assert_eq!(status, StatusCode::OK, "HTTP query: {body}");

    // 5. Open root WS `/` (Verified is now IN-FLIGHT awaiting NIP-42 AUTH).
    let (mut ws, challenge) = relay
        .ws_upgrade(A, &evidence)
        .await
        .expect("root ws upgrade");

    // 6. Concurrent HTTP admission while WS `Verified` is STILL IN-FLIGHT.
    let (status, body) = relay.query(A, &client, &evidence).await;
    assert_eq!(status, StatusCode::OK, "HTTP while WS in-flight: {body}");

    // 7. Complete root WS AUTH and serve REQ -> EOSE.
    let ok = ws_answer(&mut ws, &challenge, A, &client).await;
    assert_eq!(ok[2], true, "WS AUTH must succeed: {ok}");
    assert_read_served(&mut ws).await;

    // 8. Pairing mismatch on a second WS denies cleanly without stopping relay.
    let (mut mis_ws, mis_challenge) = relay
        .ws_upgrade(A, &evidence)
        .await
        .expect("mispaired ws upgrade");
    let mis_reply = ws_answer(&mut mis_ws, &mis_challenge, A, &stranger).await;
    assert_ne!(mis_reply[2], true, "mispaired AUTH must deny: {mis_reply}");

    // 9. Huddle audio WS join succeeds (`Verified` + `Admit { Allow }` on Audio).
    let mut audio_req = format!("ws://{}/huddle/{channel}/audio", relay.addr)
        .into_client_request()
        .unwrap();
    audio_req.headers_mut().insert("host", A.parse().unwrap());
    audio_req
        .headers_mut()
        .insert(EVIDENCE_HEADER, evidence[0].parse().unwrap());
    let (mut audio_ws, _) = tokio::time::timeout(TIMEOUT, connect_async(audio_req))
        .await
        .expect("audio upgrade deadline")
        .expect("audio upgrade");
    let audio_challenge = ws_frame(&mut audio_ws, |f| f["type"] == "challenge").await;
    let audio_auth = EventBuilder::auth(
        audio_challenge["challenge"].as_str().unwrap(),
        format!("ws://{A}").parse().unwrap(),
    )
    .sign_with_keys(&client)
    .unwrap();
    send(
        &mut audio_ws,
        json!({"type": "auth", "event": audio_auth, "protocol_version": 1}),
    )
    .await;
    let joined = ws_frame(&mut audio_ws, |f| f["type"] == "joined").await;
    assert_eq!(joined["type"], "joined");

    // 10. Remove client -> HTTP 403 -> disable allowlist.
    relay.edit_key(&community, REMOVE, &client).await;
    let (status, _) = relay.query(A, &client, &evidence).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    relay.set_enabled(&community, false).await;

    // 11. Relay remains alive and ready.
    assert!(
        relay.process.try_wait().is_none(),
        "armed conformance relay must stay alive across a valid lifecycle"
    );
    assert!(
        relay.probe_readiness().starts_with("HTTP/1.1 200"),
        "armed conformance relay must remain ready"
    );

    let output = relay.process.terminate();
    let combined = format!(
        "{}
{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("NIP-FI conformance breakpoint armed"),
        "expected startup arming banner:
{combined}"
    );
    assert!(
        !combined.contains("nip-fi conformance breakpoint triggered"),
        "valid lifecycle must never trigger breakpoint:
{combined}"
    );
}

/// Restarting an armed conformance relay against pre-existing enabled
/// allowlists or grants MUST refuse startup cleanly (exit `1`) rather than
/// serving with missing prior history and falsely halting on a legitimate
/// grant with exit `86`.
#[cfg(feature = "nip-fi-conformance-breakpoint")]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn armed_restart_against_preexisting_grants_refuses_startup_without_false_halt() {
    use buzz_relay::conformance::NIP_FI_BREAKPOINT_EXIT_CODE;

    let community = seed(A, false).await;
    let client = Keys::generate();
    seed_preexisting_grant(&community, &client).await;

    let redis_url = std::env::var("REDIS_URL").expect("test Redis URL");
    let env = armed_env(None);
    let (process, _addr, _health_port, _operator) = Relay::spawn_process(&redis_url, &env);
    let output = process.wait(Duration::from_secs(10));
    let combined = format!(
        "{}
{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "non-empty startup must fail cleanly with exit 1 (not breakpoint exit {NIP_FI_BREAKPOINT_EXIT_CODE}), got {:?}
{combined}",
        output.status
    );
    assert!(
        combined.contains("requires a closed empty-allowlist start"),
        "expected startup guard diagnostic:
{combined}"
    );
    assert!(
        !combined.contains("nip-fi conformance breakpoint triggered"),
        "startup refusal must never report a model invariant halt:
{combined}"
    );
}

#[cfg(feature = "nip-fi-conformance-breakpoint")]
async fn assert_synthetic_fault_halts_relay(fault: &'static str, expected_detail: &str) {
    use buzz_relay::conformance::NIP_FI_BREAKPOINT_EXIT_CODE;

    let relay = Relay::start(&armed_env(Some(fault)));
    let community = seed(A, false).await;

    // First real operator switch request hits `fi_tracer`, injects the
    // controlled synthetic invalid step inside the Tokio request handler, and
    // halts the real `buzz-relay` process before returning 200 OK.
    let response = relay
        .try_http_request(
            Method::POST,
            OPERATOR,
            &relay.operator,
            &[],
            OPERATOR_PATH,
            Some(
                json!({
                    "community_id": community.id.as_uuid(),
                    "expected_host": community.host,
                    "enabled": true,
                })
                .to_string(),
            ),
        )
        .await;
    assert!(
        !matches!(response, Ok((StatusCode::OK, _))),
        "relay must halt before returning 200 OK on {fault}: {response:?}"
    );

    let output = relay.process.wait(Duration::from_secs(5));
    let combined = format!(
        "{}
{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.status.code(),
        Some(NIP_FI_BREAKPOINT_EXIT_CODE),
        "armed relay must halt with exit code {NIP_FI_BREAKPOINT_EXIT_CODE} on {fault}, got {:?}
{combined}",
        output.status
    );
    assert!(
        combined.contains("nip-fi conformance breakpoint triggered"),
        "expected breakpoint log for {fault}:
{combined}"
    );
    assert!(
        combined.contains(expected_detail),
        "expected {expected_detail} in logs for {fault}:
{combined}"
    );
}

/// Controlled synthetic model violation (`CommunityBound`) halts the real
/// conformance-built `buzz-relay` process with exit code `86`.
#[cfg(feature = "nip-fi-conformance-breakpoint")]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn controlled_synthetic_fault_stops_conformance_relay_with_exit_86() {
    assert_synthetic_fault_halts_relay("admit_disabled", "CommunityBound").await;
}

/// Controlled synthetic silent-seam breach (`ImplBug`) halts the real
/// conformance-built `buzz-relay` process with exit code `86`.
#[cfg(feature = "nip-fi-conformance-breakpoint")]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn controlled_synthetic_impl_bug_stops_conformance_relay_with_exit_86() {
    assert_synthetic_fault_halts_relay("impl_bug", "synthetic_conformance_fault").await;
}
