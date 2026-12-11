//! Renewal and independent sweep retry through the external service boundary.
use super::{
    postgres_tests::{proof, request_with_tag},
    renew::RenewalBarrier,
    test_support::Mock,
};
use axum::http::StatusCode;
use buzz_conformance::livekit::{check_log, HuddleAction};
use livekit_protocol::{ParticipantInfo, ParticipantPermission, TrackSource};
use nostr::Keys;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

fn take_updates(
    mock: &Mock,
    cursor: &mut usize,
) -> Vec<livekit_protocol::UpdateParticipantRequest> {
    let sent = std::mem::take(&mut *mock.updates.lock().unwrap());
    let steps = mock.control.trace_steps.lock().unwrap();
    let recorded: Vec<_> = steps[*cursor..]
        .iter()
        .filter_map(|step| match &step.action {
            HuddleAction::Update {
                room,
                identity,
                deadline_s,
                ..
            } => Some((room.clone(), identity.clone(), *deadline_s)),
            _ => None,
        })
        .collect();
    let actual: Vec<_> = sent
        .iter()
        .map(|update| {
            (
                update.room.clone(),
                update.identity.clone(),
                // An agent renewal writes only the agent lease on its owner's seat.
                update
                    .attributes
                    .get("buzz.deadline")
                    .or(update.attributes.get("buzz.agent.deadline"))
                    .unwrap()
                    .parse::<u64>()
                    .unwrap(),
            )
        })
        .collect();
    assert_eq!(
        recorded, actual,
        "every attempted update, including failures, must be traced exactly"
    );
    check_log("buzz-http-test", &steps).unwrap();
    *cursor = steps.len();
    sent
}

pub(super) async fn router_renewal(
    state: Arc<crate::state::AppState>,
    mock: &Mock,
    endpoint: (&str, &str),
    keys: (&Keys, &Keys),
    mains: &[ParticipantInfo],
    grants: &[Value],
    admission: &str,
) {
    let mut trace_cursor = mock.control.trace_steps.lock().unwrap().len();
    let mut state = (*state).clone();
    state.nip_fi_deny_map = Some(Arc::new(buzz_auth::NipFiDenyMap::new(
        32,
        ["issuer-a", "issuer-b"]
            .into_iter()
            .map(|issuer| buzz_auth::IssuerCapacity {
                issuer: issuer.into(),
                capacity: 16,
            })
            .collect(),
    )));
    let state = Arc::new(state);
    let (host, path) = endpoint;
    let (owner, agent) = keys;
    for grant in grants {
        let claims = jsonwebtoken::decode::<Value>(
            grant["token"].as_str().unwrap(),
            &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
            &jsonwebtoken::Validation::default(),
        )
        .unwrap()
        .claims;
        mock.rooms.lock().unwrap().insert(
            grant["room"].as_str().unwrap().into(),
            vec![ParticipantInfo {
                identity: mains[0].identity.clone(),
                attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
                permission: Some(ParticipantPermission {
                    can_publish: true,
                    can_publish_sources: vec![TrackSource::Microphone as i32],
                    ..Default::default()
                }),
                ..Default::default()
            }],
        );
    }
    // Unrelated occupants must not add authority reads to a renewal.
    let main_room = mock
        .rooms
        .lock()
        .unwrap()
        .iter()
        .find(|(_, infos)| infos.iter().any(|info| info.identity == mains[1].identity))
        .unwrap()
        .0
        .clone();
    let mut counts = Vec::new();
    for unrelated in [0, 32] {
        let mut infos = mains.to_vec();
        for _ in 0..unrelated {
            let mut info = mains[0].clone();
            info.identity = buzz_huddle_gate::identity(
                buzz_huddle_gate::Key::from_bytes(Keys::generate().public_key().to_bytes()),
                1,
            );
            infos.push(info);
        }
        mock.rooms.lock().unwrap().insert(main_room.clone(), infos);
        mock.control
            .renewal_checks
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let body = serde_json::to_vec(&json!({"op":"renew","admission":admission})).unwrap();
        let signed = proof(owner, host, path, &body);
        let (status, response) =
            request_with_tag(state.clone(), host, path, &signed, &body, None).await;
        assert_eq!(status, StatusCode::OK, "{response:?}");
        counts.push(
            mock.control
                .renewal_checks
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        take_updates(mock, &mut trace_cursor);
    }
    assert_eq!(
        counts,
        vec![mains.len(), mains.len()],
        "unrelated participants added renewal authority checks"
    );
    // Drop the unrelated occupants but keep the renewed mains: the sides
    // now carry the owner's renewed lease, which a stale main would refuse.
    mock.rooms
        .lock()
        .unwrap()
        .get_mut(&main_room)
        .unwrap()
        .truncate(mains.len());
    // Renewal must not depend on a global room enumeration.
    mock.fail_rooms
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (barrier, arrived) = RenewalBarrier::arm();
    *mock.control.renewal_barrier.lock().unwrap() = Some(barrier.clone());
    let body = serde_json::to_vec(&json!({"op":"renew","admission":admission})).unwrap();
    let signed = proof(owner, host, path, &body);
    let request_state = state.clone();
    let request_host = host.to_string();
    let request_path = path.to_string();
    let renewing = tokio::spawn(async move {
        request_with_tag(
            request_state,
            &request_host,
            &request_path,
            &signed,
            &body,
            None,
        )
        .await
    });
    let snapshot = tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.updates.len(),
        3,
        "owner renewal must include both side seats"
    );
    // Each seat gets the caller's own deadline; the agent's stays its own.
    for (_, _, deadline) in &snapshot.updates {
        assert_eq!(*deadline, snapshot.decided_at + 20);
    }
    assert!(mock.updates.lock().unwrap().is_empty());
    {
        let steps = mock.control.trace_steps.lock().unwrap();
        let HuddleAction::Renew { seats, .. } = &steps.last().unwrap().action else {
            panic!("missing frozen renewal before apply")
        };
        let recorded: Vec<_> = seats
            .iter()
            .map(|seat| (seat.room.clone(), seat.identity.clone(), seat.deadline_s))
            .collect();
        assert_eq!(recorded, snapshot.updates);
        check_log("buzz-http-test", &steps).unwrap();
    }
    // Hold longer than the five-second tick so send-time stamping violates the bound.
    tokio::time::sleep(Duration::from_millis(5100)).await;
    barrier.release.notify_one();
    let (status, response) = renewing.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{response:?}");
    assert_eq!(response["deadline"], snapshot.decided_at + 20);
    let sent = take_updates(mock, &mut trace_cursor);
    for (update, expected) in sent.iter().zip(&snapshot.updates) {
        assert_eq!((&update.room, &update.identity), (&expected.0, &expected.1));
        assert_eq!(update.attributes["buzz.deadline"], expected.2.to_string());
        assert!(update.permission.is_none());
    }
    assert_eq!(sent.len(), 3);
    {
        let mut rooms = mock.rooms.lock().unwrap();
        rooms.get_mut(&sent[0].room).unwrap()[0].attributes.insert(
            "buzz.fi".into(),
            format!("issuer-a {}", snapshot.decided_at),
        );
        for grant in grants {
            rooms.get_mut(grant["room"].as_str().unwrap()).unwrap()[0]
                .attributes
                .insert(
                    "buzz.fi".into(),
                    format!("issuer-b {}", snapshot.decided_at),
                );
        }
    }
    // Renewing the agent extends its owner's dependent seat without touching
    // the owner's main admission or the agent's other device admission.
    let body = serde_json::to_vec(&json!({"op":"renew","admission":format!("{:032x}",7)})).unwrap();
    let tag = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
    let signed = proof(agent, host, path, &body);
    let (status, response) =
        request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag)).await;
    assert_eq!(status, StatusCode::OK, "{response:?}");
    let sent = take_updates(mock, &mut trace_cursor);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].identity, mains[1].identity);
    assert_eq!(sent[1].identity, mains[0].identity);
    assert_eq!(
        sent[1].attributes,
        std::collections::HashMap::from([(
            "buzz.agent.deadline".to_string(),
            response["deadline"].to_string()
        )]),
        "an agent renewal writes only its own deadline on the owner's seat"
    );
    assert_eq!(
        mock.rooms.lock().unwrap()[&sent[1].room][0].attributes["buzz.fi"],
        format!("issuer-b {}", snapshot.decided_at),
        "the owner's proof on its side seat is the owner's to write"
    );
    assert_eq!(sent[0].attributes["buzz.fi"], "");
    // The agent may renew itself while a dependent has lost authority. Neither
    // a bad side permission nor a rejected holder main may enter the plan.
    for invalid_main in [false, true] {
        let room = if invalid_main {
            &sent[0].room
        } else {
            &sent[1].room
        };
        let original = {
            let mut rooms = mock.rooms.lock().unwrap();
            let info = rooms
                .get_mut(room)
                .unwrap()
                .iter_mut()
                .find(|info| info.identity == mains[0].identity)
                .unwrap();
            let original = info.permission.clone();
            info.permission.as_mut().unwrap().can_publish_data = true;
            original
        };
        let signed = proof(agent, host, path, &body);
        let (status, response) =
            request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag)).await;
        assert_eq!(status, StatusCode::OK, "{response:?}");
        let updates = take_updates(mock, &mut trace_cursor);
        assert_eq!(
            updates.len(),
            1,
            "invalid dependent must not be refreshed (invalid_main={invalid_main})"
        );
        assert_eq!(
            (&updates[0].room, &updates[0].identity),
            (&sent[0].room, &sent[0].identity)
        );
        mock.rooms
            .lock()
            .unwrap()
            .get_mut(room)
            .unwrap()
            .iter_mut()
            .find(|info| info.identity == mains[0].identity)
            .unwrap()
            .permission = original;
    }
    let main_key = (sent[0].room.clone(), sent[0].identity.clone());
    mock.fail_updates.lock().unwrap().insert(main_key);
    let signed = proof(agent, host, path, &body);
    assert_eq!(
        request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        mock.updates.lock().unwrap().len(),
        1,
        "main failure must stop fanout"
    );
    mock.fail_updates.lock().unwrap().clear();
    take_updates(mock, &mut trace_cursor);
    let side_key = (sent[1].room.clone(), sent[1].identity.clone());
    let previous =
        mock.rooms.lock().unwrap()[&side_key.0][0].attributes["buzz.agent.deadline"].clone();
    mock.fail_updates.lock().unwrap().insert(side_key.clone());
    let signed = proof(agent, host, path, &body);
    assert_eq!(
        request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        mock.rooms.lock().unwrap()[&side_key.0][0].attributes["buzz.agent.deadline"],
        previous
    );
    assert_eq!(mock.updates.lock().unwrap().len(), 2);
    mock.fail_updates.lock().unwrap().clear();
    take_updates(mock, &mut trace_cursor);
    // A successful empty listing is harmless; an unreadable side is not empty.
    let side = mock.rooms.lock().unwrap().remove(&side_key.0).unwrap();
    let signed = proof(agent, host, path, &body);
    assert_eq!(
        request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(mock.updates.lock().unwrap().len(), 1);
    take_updates(mock, &mut trace_cursor);
    mock.fail_lists.lock().unwrap().insert(side_key.0.clone());
    let signed = proof(agent, host, path, &body);
    assert_eq!(
        request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(mock.updates.lock().unwrap().is_empty());
    mock.fail_lists.lock().unwrap().clear();
    mock.rooms.lock().unwrap().insert(side_key.0.clone(), side);
    mock.fail_rooms
        .store(false, std::sync::atomic::Ordering::Relaxed);
    // Owner and agent renew concurrently: each decides before the other's
    // main write lands. The owner's side seat must then stay valid until both
    // new deadlines, not fall back to the older one (soak run, 2026-12-02).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let agent_old = mock.rooms.lock().unwrap()[&sent[0].room][1].attributes["buzz.deadline"]
        .parse::<u64>()
        .unwrap();
    let (barrier, arrived) = RenewalBarrier::arm();
    *mock.control.renewal_barrier.lock().unwrap() = Some(barrier.clone());
    let owner_body = serde_json::to_vec(&json!({"op":"renew","admission":admission})).unwrap();
    let owner_signed = proof(owner, host, path, &owner_body);
    let (request_state, request_host, request_path) =
        (state.clone(), host.to_string(), path.to_string());
    let owner_renew = tokio::spawn(async move {
        request_with_tag(
            request_state,
            &request_host,
            &request_path,
            &owner_signed,
            &owner_body,
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    let signed = proof(agent, host, path, &body);
    let (status, agent_response) =
        request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag)).await;
    assert_eq!(status, StatusCode::OK, "{agent_response:?}");
    barrier.release.notify_one();
    let (status, owner_response) = owner_renew.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{owner_response:?}");
    take_updates(mock, &mut trace_cursor);
    let both = owner_response["deadline"]
        .as_u64()
        .unwrap()
        .min(agent_response["deadline"].as_u64().unwrap());
    assert!(agent_old < both, "renewals landed in the same second");
    let owner_side = mock.rooms.lock().unwrap()[&side_key.0]
        .iter()
        .find(|info| info.identity == side_key.1)
        .unwrap()
        .clone();
    assert!(
        super::presence::seat(&owner_side, 0, agent_old, true).is_some(),
        "concurrent renewals left the owner's side seat at the agent's old deadline {agent_old}, not {both}"
    );
    mock.rooms.lock().unwrap().get_mut(&sent[0].room).unwrap()[1]
        .attributes
        .insert("buzz.deadline".into(), "1".into());
    let signed = proof(agent, host, path, &body);
    assert_eq!(
        request_with_tag(state.clone(), host, path, &signed, &body, Some(&tag))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(
        mock.updates.lock().unwrap().is_empty(),
        "expired admissions cannot decide renew"
    );
    take_updates(mock, &mut trace_cursor);
    let encoded = serde_json::to_string(&*mock.control.trace_steps.lock().unwrap()).unwrap();
    assert!(!encoded.contains("buzz.fi"));
    assert!(!encoded.contains("issuer-a"));
    assert!(!encoded.contains("issuer-b"));
    // Restore the surrounding journey's original presence snapshot.
    let mut rooms = mock.rooms.lock().unwrap();
    for grant in grants {
        rooms.remove(grant["room"].as_str().unwrap());
    }
    rooms.insert(sent[0].room.clone(), mains.to_vec());
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn failed_seat_is_retried_without_starving_other_seats() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mock = Mock::start().await;
    let room = "buzz-http-test:malformed".to_string();
    let seats: Vec<_> = (0..17)
        .map(|i| ParticipantInfo {
            identity: format!("invalid-{i}"),
            ..Default::default()
        })
        .collect();
    mock.rooms
        .lock()
        .unwrap()
        .insert(room.clone(), seats.clone());
    let failed = (room.clone(), seats[0].identity.clone());
    mock.fail_removals.lock().unwrap().insert(failed.clone());
    assert!(mock.control.sweep(&state).await.is_err());
    let attempted = std::mem::take(&mut *mock.removed.lock().unwrap());
    assert_eq!(attempted.len(), 17, "failure must not stop later batches");
    for seat in &seats {
        assert!(attempted.contains(&(room.clone(), seat.identity.clone())));
    }
    // Successful removals disappear; the failed participant remains listed.
    mock.rooms
        .lock()
        .unwrap()
        .insert(room, vec![seats[0].clone()]);
    mock.fail_removals.lock().unwrap().clear();
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(*mock.removed.lock().unwrap(), vec![failed]);
    mock.server.abort();
}
