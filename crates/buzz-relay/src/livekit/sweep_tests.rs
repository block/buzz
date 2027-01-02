//! Real Buzz authority behind an injectable RoomService presence snapshot.
use super::test_support::Mock;
use buzz_huddle_gate::{Key, Party, Room};
use livekit_protocol::{ParticipantInfo, ParticipantPermission, TrackSource};
use nostr::Keys;
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

pub(super) fn participant(
    mock: &Mock,
    party: &Party,
    room: &Room,
    parent: Uuid,
    sources: Vec<i32>,
    subscribe: bool,
    deadline: u64,
) -> ParticipantInfo {
    let now = chrono::Utc::now().timestamp();
    let grant = mock
        .control
        .mint(
            &[1; 32],
            party,
            room,
            deadline,
            HashMap::from([
                ("buzz.parent".into(), parent.to_string()),
                ("buzz.fi".into(), format!("issuer-a {now}")),
            ]),
        )
        .unwrap();
    let claims = jsonwebtoken::decode::<serde_json::Value>(
        &grant.token,
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    ParticipantInfo {
        identity: grant.identity,
        attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
        permission: Some(ParticipantPermission {
            can_publish: !sources.is_empty(),
            can_subscribe: subscribe,
            can_publish_sources: sources,
            ..Default::default()
        }),
        ..Default::default()
    }
}
fn deny_map() -> Arc<buzz_auth::NipFiDenyMap> {
    Arc::new(buzz_auth::NipFiDenyMap::new(
        32,
        ["issuer-a", "issuer-b"]
            .into_iter()
            .map(|issuer| buzz_auth::IssuerCapacity {
                issuer: issuer.into(),
                capacity: 16,
            })
            .collect(),
    ))
}
struct StalledPolicy;
impl crate::nip_fi_policy::PolicySource for StalledPolicy {
    fn lookup<'a>(
        &'a self,
        _host: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<Option<buzz_db::community_auth::CommunityAuthPolicy>, ()>,
    > {
        Box::pin(std::future::pending())
    }
}
fn removals(mock: &Mock) -> Vec<(String, String)> {
    let mut result = std::mem::take(&mut *mock.removed.lock().unwrap());
    result.sort();
    result
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn sweep_requires_exact_main_dependencies_and_owner_fi_authority() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = true;
    Arc::make_mut(&mut state.config).allow_nip_oa_auth = true;
    Arc::make_mut(&mut state.config).nip_fi.mode = buzz_auth::NipFiMode::Enforce;
    state.nip_fi_deny_map = Some(deny_map());
    let mock = Mock::configured(super::test_support::TestConfig {
        lease: std::time::Duration::from_secs(120),
        tick: std::time::Duration::from_secs(1),
        ..Default::default()
    })
    .await;
    let host = format!("sweep-{}.local", Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let owner_key = Keys::generate();
    let agent_key = Keys::generate();
    state
        .db
        .ensure_user(
            buzz_db::Scope::Home(community),
            &owner_key.public_key().to_bytes(),
        )
        .await
        .unwrap();
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
            &owner_key.public_key().to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .unwrap();
    state
        .db
        .ensure_user(
            buzz_db::Scope::Home(community),
            &agent_key.public_key().to_bytes(),
        )
        .await
        .unwrap();
    assert!(state
        .db
        .set_agent_owner(
            buzz_db::Scope::Home(community),
            &agent_key.public_key().to_bytes(),
            &owner_key.public_key().to_bytes()
        )
        .await
        .unwrap());
    let huddle = state
        .db
        .create_channel(
            buzz_db::Scope::Home(community),
            "sweep",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &owner_key.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, huddle),
            &agent_key.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Member,
            Some(&owner_key.public_key().to_bytes()),
        )
        .await
        .unwrap();
    let deadline = (chrono::Utc::now().timestamp() + 120) as u64;
    let owner = Party {
        key: Key::from_bytes(owner_key.public_key().to_bytes()),
        admission: 1,
        community: community.as_uuid().as_u128(),
        owner: None,
        authorized: true,
        timed_out: false,
    };
    let agent = Party {
        key: Key::from_bytes(agent_key.public_key().to_bytes()),
        admission: 2,
        owner: Some(owner.key),
        ..owner
    };
    let main = Room::Main {
        community: owner.community,
        huddle: huddle.as_u128(),
    };
    let side = Room::Side {
        community: owner.community,
        huddle: huddle.as_u128(),
        agent,
    };
    let main_name = format!("buzz-http-test:{}:{huddle}", community.as_uuid());
    let side_name = format!(
        "{main_name}:agent:{}",
        buzz_huddle_gate::identity(agent.key, agent.admission)
    );
    let mic = vec![TrackSource::Microphone as i32];
    let owner_main = participant(&mock, &owner, &main, huddle, mic.clone(), true, deadline);
    let agent_main = participant(&mock, &agent, &main, huddle, mic.clone(), false, deadline);
    let owner_side = participant(&mock, &owner, &side, huddle, mic.clone(), false, deadline);
    let agent_side = participant(&mock, &agent, &side, huddle, vec![], true, deadline);
    let baseline = HashMap::from([
        (
            main_name.clone(),
            vec![owner_main.clone(), agent_main.clone()],
        ),
        (
            side_name.clone(),
            vec![owner_side.clone(), agent_side.clone()],
        ),
    ]);
    // Retain the exact successful gate inputs for the trace emitter. Both
    // side roles must preserve their own admission and the named agent.
    let mut mains = HashMap::new();
    for info in [&owner_main, &agent_main] {
        let seat = super::sweep::main_seat(&state, owner.community, huddle.as_u128(), info)
            .await
            .unwrap()
            .unwrap();
        mains.insert((main_name.clone(), info.identity.clone()), seat);
    }
    let parsed = buzz_huddle_gate::parse_room("buzz-http-test", &side_name);
    for (info, expected) in [(&owner_side, owner), (&agent_side, agent)] {
        let (holder, checked_room) = mock
            .control
            .side_decision(&state, &parsed, info, &mains)
            .await
            .unwrap()
            .unwrap();
        let fields = |p: Party| (p.key, p.admission, p.community, p.owner, p.authorized);
        assert_eq!(fields(holder), fields(expected));
        let Room::Side {
            community: checked_community,
            huddle: checked_huddle,
            agent: checked_agent,
        } = checked_room
        else {
            panic!("side decision returned main room");
        };
        assert_eq!(checked_community, owner.community);
        assert_eq!(checked_huddle, huddle.as_u128());
        assert_eq!(fields(checked_agent), fields(agent));
    }
    // A side snapshot must agree with the frozen main decision even when its
    // own current authority remains valid. Exercise each binding independently.
    let holder_key = (main_name.clone(), owner_side.identity.clone());
    for mismatch in ["deadline", "owner", "parent"] {
        let holder = mains.get_mut(&holder_key).unwrap();
        match mismatch {
            "deadline" => holder.deadline = deadline - 1,
            "owner" => holder.party.owner = Some(agent.key),
            "parent" => holder.parent = Uuid::new_v4(),
            _ => unreachable!(),
        }
        assert!(
            mock.control
                .side_decision(&state, &parsed, &owner_side, &mains)
                .await
                .unwrap()
                .is_none(),
            "accepted side/main {mismatch} mismatch"
        );
        mains.insert(
            holder_key.clone(),
            super::sweep::main_seat(&state, owner.community, huddle.as_u128(), &owner_main)
                .await
                .unwrap()
                .unwrap(),
        );
    }

    // A known owner main still bounds its side seat when the agent check is unavailable.
    let mut unavailable_state = state.clone();
    unavailable_state.livekit = Arc::new(mock.control.clone().into());
    *mock.control.unavailable_main.lock().unwrap() = Some(agent_main.identity.clone());
    for conflict in [false, true] {
        let mut rooms = baseline.clone();
        if conflict {
            rooms.get_mut(&side_name).unwrap()[0]
                .attributes
                .insert("buzz.deadline".into(), (deadline + 1).to_string());
        }
        *mock.rooms.lock().unwrap() = rooms;
        assert!(mock.control.sweep(&unavailable_state).await.is_err());
        assert_eq!(
            removals(&mock),
            if conflict {
                vec![(side_name.clone(), owner_side.identity.clone())]
            } else {
                vec![]
            },
            "known holder binding must precede unavailable agent deferral"
        );
    }
    // And a known agent main bounds the side seat's agent lease when the
    // holder check is unavailable.
    *mock.control.unavailable_main.lock().unwrap() = Some(owner_main.identity.clone());
    let mut rooms = baseline.clone();
    rooms.get_mut(&side_name).unwrap()[0]
        .attributes
        .insert("buzz.agent.deadline".into(), (deadline + 1).to_string());
    *mock.rooms.lock().unwrap() = rooms;
    assert!(mock.control.sweep(&unavailable_state).await.is_err());
    assert_eq!(
        removals(&mock),
        vec![(side_name.clone(), owner_side.identity.clone())],
        "known agent binding must precede unavailable holder deferral"
    );
    // An absent main dependency is known invalid, so it removes the side
    // seat even when the other dependency is unreadable in the same pass.
    for (absent, unreadable, expected) in [
        (
            &owner_main,
            &agent_main,
            vec![(side_name.clone(), owner_side.identity.clone())],
        ),
        (
            &agent_main,
            &owner_main,
            vec![
                (side_name.clone(), agent_side.identity.clone()),
                (side_name.clone(), owner_side.identity.clone()),
            ],
        ),
    ] {
        let mut rooms = baseline.clone();
        rooms
            .get_mut(&main_name)
            .unwrap()
            .retain(|info| info.identity != absent.identity);
        *mock.rooms.lock().unwrap() = rooms;
        *mock.control.unavailable_main.lock().unwrap() = Some(unreadable.identity.clone());
        assert!(mock.control.sweep(&unavailable_state).await.is_err());
        let mut expected = expected;
        expected.sort();
        assert_eq!(
            removals(&mock),
            expected,
            "known absent dependency must precede unreadable deferral"
        );
    }
    *mock.control.unavailable_main.lock().unwrap() = None;

    // Room listings are independent reads. A main listing taken before a
    // renewal or a join must not evict the side seat the later side listing
    // shows; only a fresh read of the exact main dependencies may remove it.
    let mut renewed = baseline.clone();
    for (room, who) in [(&main_name, &owner_main), (&side_name, &owner_side)] {
        let seat = renewed
            .get_mut(room)
            .unwrap()
            .iter_mut()
            .find(|p| p.identity == who.identity)
            .unwrap();
        seat.attributes
            .insert("buzz.deadline".into(), (deadline + 60).to_string());
    }
    let mut unjoined = baseline[&main_name].clone();
    unjoined.retain(|p| p.identity != owner_main.identity);
    let renewed_side = renewed[&side_name].clone();
    let side = baseline[&side_name].clone();
    for (stale_main, current_main, side, expected, case) in [
        (
            &baseline[&main_name],
            &renewed[&main_name],
            &renewed_side,
            vec![],
            "old main, renewed side",
        ),
        (
            &unjoined,
            &baseline[&main_name],
            &side,
            vec![],
            "main listed before its owner joined",
        ),
        (
            &baseline[&main_name],
            &baseline[&main_name],
            &renewed_side,
            vec![(side_name.clone(), owner_side.identity.clone())],
            "fresh main still predates the side deadline",
        ),
        (
            &unjoined,
            &unjoined,
            &side,
            vec![(side_name.clone(), owner_side.identity.clone())],
            "fresh main still lacks the owner",
        ),
    ] {
        let rooms = HashMap::from([
            (main_name.clone(), current_main.clone()),
            (side_name.clone(), side.clone()),
        ]);
        *mock.rooms.lock().unwrap() = rooms;
        mock.stale_lists
            .lock()
            .unwrap()
            .insert(main_name.clone(), stale_main.clone());
        mock.control.trace_steps.lock().unwrap().clear();
        mock.control.sweep(&state).await.unwrap();
        assert_eq!(removals(&mock), expected, "{case}");
        assert!(
            mock.stale_lists.lock().unwrap().is_empty(),
            "{case}: stale listing unused"
        );
        let steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
        buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();
    }
    // The side seat itself is re-read too: a side listing taken before its own
    // renewal, or before the seat left, never removes the current seat.
    let mut lapsed = owner_side.clone();
    lapsed.attributes.insert("buzz.deadline".into(), "1".into());
    let mut departed = baseline.clone();
    departed
        .get_mut(&side_name)
        .unwrap()
        .retain(|p| p.identity != owner_side.identity);
    for (current, case) in [
        (baseline.clone(), "side listed before its own renewal"),
        (departed, "side seat left after its listing"),
    ] {
        *mock.rooms.lock().unwrap() = current;
        mock.stale_lists
            .lock()
            .unwrap()
            .insert(side_name.clone(), vec![lapsed.clone(), agent_side.clone()]);
        mock.control.trace_steps.lock().unwrap().clear();
        mock.control.sweep(&state).await.unwrap();
        assert_eq!(removals(&mock), vec![], "{case}");
        let steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
        buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();
    }
    // An unreadable re-read defers only what a fresh read could rescue: a
    // main-dependency mismatch. A side row that refuses itself is removed.
    let mut overgranted = owner_side.clone();
    overgranted.permission.as_mut().unwrap().can_publish_sources =
        vec![TrackSource::Microphone as i32, TrackSource::Camera as i32];
    for (room, listing, expected, case) in [
        (
            &main_name,
            unjoined.clone(),
            vec![],
            "main mismatch, main re-read fails",
        ),
        (
            &side_name,
            vec![lapsed.clone(), agent_side.clone()],
            vec![(side_name.clone(), owner_side.identity.clone())],
            "expired side, side re-read fails",
        ),
        (
            &side_name,
            vec![overgranted.clone(), agent_side.clone()],
            vec![(side_name.clone(), owner_side.identity.clone())],
            "over-granted side, side re-read fails",
        ),
    ] {
        *mock.rooms.lock().unwrap() = baseline.clone();
        mock.stale_lists
            .lock()
            .unwrap()
            .insert(room.clone(), listing);
        mock.fail_lists.lock().unwrap().insert(room.clone());
        mock.control.trace_steps.lock().unwrap().clear();
        let result = mock.control.sweep(&state).await;
        mock.fail_lists.lock().unwrap().clear();
        assert_eq!(removals(&mock), expected, "{case}");
        assert_eq!(result.is_err(), expected.is_empty(), "{case}");
        let steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
        let deferred = steps.iter().any(|s| {
            matches!(
                &s.action,
                buzz_conformance::livekit::HuddleAction::Unavailable { room, identity, .. }
                    if room == &side_name && identity == &owner_side.identity
            )
        });
        assert_eq!(deferred, expected.is_empty(), "{case}: deferral");
        buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();
    }
    // When the side re-read succeeds and main's fails, the fallback judges
    // the fresh side row, not the listing it superseded.
    for (listed, current, expected, case) in [
        (
            lapsed.clone(),
            owner_side.clone(),
            vec![],
            "listed lapsed, fresh renewed, main re-read fails",
        ),
        (
            owner_side.clone(),
            overgranted.clone(),
            vec![(side_name.clone(), owner_side.identity.clone())],
            "listed valid, fresh over-granted, main re-read fails",
        ),
    ] {
        *mock.rooms.lock().unwrap() = HashMap::from([
            (main_name.clone(), baseline[&main_name].clone()),
            (side_name.clone(), vec![current, agent_side.clone()]),
        ]);
        mock.stale_lists
            .lock()
            .unwrap()
            .insert(side_name.clone(), vec![listed, agent_side.clone()]);
        // The main room lists once for the pass, then fails its re-read.
        mock.stale_lists
            .lock()
            .unwrap()
            .insert(main_name.clone(), unjoined.clone());
        mock.fail_lists.lock().unwrap().insert(main_name.clone());
        mock.control.trace_steps.lock().unwrap().clear();
        let result = mock.control.sweep(&state).await;
        mock.fail_lists.lock().unwrap().clear();
        assert_eq!(removals(&mock), expected, "{case}");
        assert_eq!(result.is_err(), expected.is_empty(), "{case}");
        let steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
        buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();
    }
    // A seat kept on its fresh row is traced with that row's permission.
    let mut unpermitted = owner_side.clone();
    unpermitted.permission = None;
    *mock.rooms.lock().unwrap() = baseline.clone();
    mock.stale_lists
        .lock()
        .unwrap()
        .insert(side_name.clone(), vec![unpermitted, agent_side.clone()]);
    mock.control.trace_steps.lock().unwrap().clear();
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(removals(&mock), vec![], "permission granted after listing");
    let steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    assert!(
        steps.iter().any(|s| matches!(
            &s.action,
            buzz_conformance::livekit::HuddleAction::Keep { room, identity, .. }
                if room == &side_name && identity == &owner_side.identity
        )),
        "fresh Keep not traced"
    );
    buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();
    // The re-read takes the side seat before its main room. A renewal writes
    // main then side, so a renewal landing after the main read would show a
    // side deadline that main read cannot cover, and evict a valid seat.
    *mock.rooms.lock().unwrap() = baseline.clone();
    mock.stale_lists
        .lock()
        .unwrap()
        .insert(main_name.clone(), unjoined.clone());
    *mock.change_after_list.lock().unwrap() = Some((main_name.clone(), renewed.clone()));
    mock.control.trace_steps.lock().unwrap().clear();
    mock.control.sweep(&state).await.unwrap();
    assert!(
        mock.change_after_list.lock().unwrap().is_none(),
        "main never re-read"
    );
    assert_eq!(removals(&mock), vec![], "renewal after the main re-read");
    let steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();

    // A main seat listed just before its lease lapsed, then renewed before
    // judgment, must be judged on a fresh read of that seat, not the listing.
    let mut lapsed_owner = owner_main.clone();
    lapsed_owner.attributes.insert(
        "buzz.deadline".into(),
        (chrono::Utc::now().timestamp() - 1).to_string(),
    );
    let lapsed_listing = vec![lapsed_owner.clone(), agent_main.clone()];
    let mut expired = baseline.clone();
    expired.insert(main_name.clone(), lapsed_listing.clone());
    let mut absent = baseline.clone();
    absent.insert(main_name.clone(), vec![agent_main.clone()]);
    for (current, unreadable, expected, label) in [
        (baseline.clone(), false, vec![], "renewed after listing"),
        (
            expired,
            false,
            vec![
                (main_name.clone(), owner_main.identity.clone()),
                (side_name.clone(), owner_side.identity.clone()),
            ],
            "still expired on re-read",
        ),
        (
            absent,
            false,
            vec![(side_name.clone(), owner_side.identity.clone())],
            "left after listing",
        ),
        (baseline.clone(), true, vec![], "re-read unavailable"),
    ] {
        *mock.rooms.lock().unwrap() = current;
        mock.stale_lists
            .lock()
            .unwrap()
            .insert(main_name.clone(), lapsed_listing.clone());
        if unreadable {
            mock.fail_lists.lock().unwrap().insert(main_name.clone());
        }
        mock.control.trace_steps.lock().unwrap().clear();
        let result = mock.control.sweep(&state).await;
        mock.fail_lists.lock().unwrap().clear();
        assert_eq!(result.is_err(), unreadable, "{label}: sweep result");
        let mut expected = expected;
        expected.sort();
        assert_eq!(removals(&mock), expected, "{label}");
        let steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
        buzz_conformance::livekit::check_log("buzz-http-test", &steps).unwrap();
    }
    *mock.rooms.lock().unwrap() = baseline.clone();

    // Presence reads host policy through the shared bounded reader: a stalled
    // policy read refuses as unavailable instead of holding the sweep.
    let mut stalled = state.clone();
    stalled.tenant_host_cache = Arc::new(crate::host_cache::HostCache::new());
    stalled.nip_fi_policy = Arc::new(StalledPolicy);
    let started = std::time::Instant::now();
    assert!(matches!(
        super::sweep::main_seat(&stalled, owner.community, huddle.as_u128(), &owner_main).await,
        Err(super::ControlError::Unavailable)
    ));
    assert!(started.elapsed() < crate::nip_fi_policy::POLICY_READ_BUDGET * 4);

    // Presence is a read: a writer holding the huddle's membership lock (a
    // join, archive or role change in flight) must not stall the sweep.
    let mut writer = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
        .await
        .unwrap();
    let held =
        buzz_db::channel_members::lock_channel_memberships_in_transaction(&mut writer, &[huddle])
            .await
            .unwrap();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        super::sweep::main_seat(&state, owner.community, huddle.as_u128(), &owner_main),
    )
    .await;
    drop(held);
    writer.rollback().await.unwrap();
    assert!(
        matches!(read, Ok(Ok(Some(_)))),
        "presence waited on a channel writer"
    );
    // Without the locks, presence still refuses an archived huddle and a
    // parent that does not match the channel's shape.
    for change in [
        "UPDATE channels SET archived_at = NOW() WHERE community_id = $1 AND id = $2",
        "UPDATE channels SET ttl_seconds = 600, ttl_deadline = NOW() + interval '600 seconds' \
         WHERE community_id = $1 AND id = $2",
    ] {
        sqlx::query(change)
            .bind(community.as_uuid())
            .bind(huddle)
            .execute(state.db.pool())
            .await
            .unwrap();
        assert!(
            matches!(
                super::sweep::main_seat(&state, owner.community, huddle.as_u128(), &owner_main)
                    .await,
                Ok(None)
            ),
            "presence kept a seat after {change}"
        );
        sqlx::query(
            "UPDATE channels SET archived_at = NULL, ttl_seconds = NULL, ttl_deadline = NULL \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(huddle)
        .execute(state.db.pool())
        .await
        .unwrap();
    }

    // Keep the agent directly admitted so owner loss cannot be masked by the
    // actor's delegated membership fallback. Channel roles and FI stay valid.
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
            &agent_key.public_key().to_hex(),
            "member",
            None,
            &owner_key,
        )
        .await
        .unwrap();
    // Mint using direct membership, with delegated membership explicitly disabled.
    let mut direct = state.clone();
    Arc::make_mut(&mut direct.config).allow_nip_oa_auth = false;
    Arc::make_mut(&mut direct.config).nip_fi.mode = buzz_auth::NipFiMode::Off;
    direct.livekit = Arc::new(mock.control.clone().into());
    let path = format!("/huddle/{huddle}");
    let body = br#"{"op":"join"}"#;
    let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner_key, &agent_key.public_key(), "").unwrap();
    let proof = super::postgres_tests::proof(&agent_key, &host, &path, body);
    let (status, response) = super::postgres_tests::request_with_tag(
        Arc::new(direct.clone()),
        &host,
        &path,
        &proof,
        body,
        Some(&tag),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{response:?}");
    let grant = &response["grant"];
    let claims = jsonwebtoken::decode::<serde_json::Value>(
        grant["token"].as_str().unwrap(),
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    let mut direct_main = agent_main.clone();
    direct_main.identity = grant["identity"].as_str().unwrap().to_owned();
    direct_main.attributes = serde_json::from_value(claims["attributes"].clone()).unwrap();
    *mock.rooms.lock().unwrap() = HashMap::from([(main_name.clone(), vec![direct_main.clone()])]);
    mock.control.sweep(&direct).await.unwrap();
    assert!(removals(&mock).is_empty());
    let _ = state
        .db
        .remove_relay_member(
            buzz_db::Scope::Home(community),
            &agent_key.public_key().to_hex(),
            &owner_key,
        )
        .await
        .unwrap();
    mock.control.sweep(&direct).await.unwrap();
    assert_eq!(
        removals(&mock),
        vec![(main_name.clone(), direct_main.identity)],
        "disabled owner fallback retained a revoked direct member"
    );
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
            &agent_key.public_key().to_hex(),
            "member",
            None,
            &owner_key,
        )
        .await
        .unwrap();
    let only_agent = HashMap::from([(main_name.clone(), vec![agent_main.clone()])]);
    for banned in [&owner_key, &agent_key] {
        *mock.rooms.lock().unwrap() = only_agent.clone();
        mock.control.sweep(&state).await.unwrap();
        assert!(removals(&mock).is_empty());
        state
            .db
            .ban_community_member(
                buzz_db::Scope::Home(community),
                &banned.public_key().to_bytes(),
                &owner_key.public_key().to_bytes(),
                None,
                None,
            )
            .await
            .unwrap();
        mock.control.sweep(&state).await.unwrap();
        assert_eq!(
            removals(&mock),
            vec![(main_name.clone(), agent_main.identity.clone())],
            "banned actor or owner must revoke the agent main"
        );
        state
            .db
            .unban_community_member(
                buzz_db::Scope::Home(community),
                &banned.public_key().to_bytes(),
                &owner_key.public_key().to_bytes(),
            )
            .await
            .unwrap();
    }
    let _ = state
        .db
        .remove_relay_member(
            buzz_db::Scope::Home(community),
            &owner_key.public_key().to_hex(),
            &owner_key,
        )
        .await
        .unwrap();
    // Removal cascades to agents. Re-admit this agent independently while its
    // owner remains absent, isolating the owner's own membership check.
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
            &agent_key.public_key().to_hex(),
            "member",
            None,
            &owner_key,
        )
        .await
        .unwrap();
    assert!(state
        .db
        .is_relay_member_writer(
            buzz_db::Scope::Home(community),
            &agent_key.public_key().to_hex()
        )
        .await
        .unwrap());
    assert!(!state
        .db
        .is_relay_member_writer(
            buzz_db::Scope::Home(community),
            &owner_key.public_key().to_hex()
        )
        .await
        .unwrap());
    *mock.rooms.lock().unwrap() = only_agent.clone();
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(
        removals(&mock),
        vec![(main_name.clone(), agent_main.identity.clone())],
        "direct agent membership must not hide owner membership loss"
    );
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
            &owner_key.public_key().to_hex(),
            "member",
            None,
            &owner_key,
        )
        .await
        .unwrap();
    mock.control.sweep(&state).await.unwrap();
    assert!(
        removals(&mock).is_empty(),
        "restored authority must preserve the seat"
    );

    // A known agent cannot discard its immutable owner and become a human.
    let mut unowned = agent_main.clone();
    unowned.attributes.remove("buzz.owner");
    unowned.permission = owner_main.permission.clone();
    *mock.rooms.lock().unwrap() = HashMap::from([(main_name.clone(), vec![unowned])]);
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(
        removals(&mock),
        vec![(main_name.clone(), agent_main.identity.clone())]
    );

    // A different, fully authorized owner cannot replace the stored owner.
    let other_owner = Keys::generate();
    let other_bytes = other_owner.public_key().to_bytes();
    state
        .db
        .ensure_user(buzz_db::Scope::Home(community), &other_bytes)
        .await
        .unwrap();
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
            &other_owner.public_key().to_hex(),
            "member",
            None,
            &owner_key,
        )
        .await
        .unwrap();
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, huddle),
            &other_bytes,
            buzz_db::channel::MemberRole::Member,
            Some(&owner_key.public_key().to_bytes()),
        )
        .await
        .unwrap();
    let mut wrong_owner = agent_main.clone();
    wrong_owner
        .attributes
        .insert("buzz.owner".into(), other_owner.public_key().to_hex());
    *mock.rooms.lock().unwrap() = HashMap::from([(main_name.clone(), vec![wrong_owner])]);
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(
        removals(&mock),
        vec![(main_name.clone(), agent_main.identity.clone())],
        "present owner must match the stored policy owner"
    );
    Arc::make_mut(&mut state.config).nip_fi.mode = buzz_auth::NipFiMode::DenyProtected;
    *mock.rooms.lock().unwrap() = only_agent;
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(
        removals(&mock),
        vec![(main_name.clone(), agent_main.identity.clone())],
        "DenyProtected must retire otherwise valid protected seats"
    );
    Arc::make_mut(&mut state.config).nip_fi.mode = buzz_auth::NipFiMode::Enforce;
    // Deletion is definitive authority loss, even with live protected leases.
    *mock.rooms.lock().unwrap() = baseline.clone();
    sqlx::query("UPDATE channels SET deleted_at = NOW() WHERE id = $1")
        .bind(huddle)
        .execute(state.db.pool())
        .await
        .unwrap();
    let deletion_result = mock.control.sweep(&state).await;
    let deleted_removals = removals(&mock);
    sqlx::query("UPDATE channels SET deleted_at = NULL WHERE id = $1")
        .bind(huddle)
        .execute(state.db.pool())
        .await
        .unwrap();
    let mut deleted_expected = baseline
        .iter()
        .flat_map(|(room, seats)| {
            seats
                .iter()
                .map(|seat| (room.clone(), seat.identity.clone()))
        })
        .collect::<Vec<_>>();
    deleted_expected.sort();
    assert!((chrono::Utc::now().timestamp() as u64) < deadline);
    mock.control.trace_steps.lock().unwrap().clear();
    *mock.rooms.lock().unwrap() = baseline.clone();
    let main_room = main_name.clone();
    mock.fail_lists.lock().unwrap().insert(main_room.clone());
    assert!(mock.control.sweep(&state).await.is_err());
    assert!(
        removals(&mock).is_empty(),
        "failed main listing must preserve dependent seats"
    );
    let outage_steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &outage_steps).unwrap();
    assert_eq!(
        outage_steps
            .iter()
            .filter(|s| matches!(
                s.action,
                buzz_conformance::livekit::HuddleAction::Unavailable { .. }
            ))
            .count(),
        2
    );
    // An unreadable main cannot extend a side's own protected deadline.
    let mut expired_side = agent_side.clone();
    expired_side
        .attributes
        .insert("buzz.deadline".into(), "1".into());
    mock.rooms
        .lock()
        .unwrap()
        .insert(side_name.clone(), vec![owner_side.clone(), expired_side]);
    assert!(mock.control.sweep(&state).await.is_err());
    let expired_removals = removals(&mock);
    // The owner renewed alone, then the main room became unreadable: the
    // owner's side seat still carries the agent's lease, which has passed.
    let mut owner_renewed_alone = owner_side.clone();
    owner_renewed_alone
        .attributes
        .insert("buzz.deadline".into(), (deadline + 60).to_string());
    owner_renewed_alone
        .attributes
        .insert("buzz.agent.deadline".into(), "1".into());
    mock.rooms.lock().unwrap().insert(
        side_name.clone(),
        vec![owner_renewed_alone, agent_side.clone()],
    );
    assert!(mock.control.sweep(&state).await.is_err());
    assert_eq!(
        removals(&mock),
        vec![(side_name.clone(), owner_side.identity.clone())],
        "an unreadable main must not keep a side seat past its agent's lease"
    );
    // A side seat without its agent's lease is no seat, even when its
    // holder's lease is live and the main room is unreadable.
    let mut keyless = owner_side.clone();
    keyless.attributes.remove("buzz.agent.deadline");
    mock.rooms
        .lock()
        .unwrap()
        .insert(side_name.clone(), vec![keyless, agent_side.clone()]);
    assert!(mock.control.sweep(&state).await.is_err());
    assert_eq!(
        removals(&mock),
        vec![(side_name.clone(), owner_side.identity.clone())],
        "a side seat without buzz.agent.deadline must fail closed"
    );
    assert_eq!(
        (deletion_result.is_ok(), deleted_removals, expired_removals),
        (true, deleted_expected, vec![(side_name.clone(), agent_side.identity.clone())]),
        "deleted huddle must remove all live seats; unreadable main must remove expired side and keep valid side"
    );
    *mock.rooms.lock().unwrap() = baseline.clone();
    mock.fail_lists.lock().unwrap().clear();
    mock.rooms.lock().unwrap().remove(&main_name);
    mock.control.sweep(&state).await.unwrap();
    let mut absent_expected = vec![
        (side_name.clone(), owner_side.identity.clone()),
        (side_name.clone(), agent_side.identity.clone()),
    ];
    absent_expected.sort();
    assert_eq!(
        removals(&mock),
        absent_expected,
        "an absent main must evict both sides"
    );
    let denied_steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &denied_steps).unwrap();
    let without_removals: Vec<_> = denied_steps
        .into_iter()
        .filter(|s| {
            !matches!(
                s.action,
                buzz_conformance::livekit::HuddleAction::Remove { .. }
            )
        })
        .collect();
    assert!(buzz_conformance::livekit::check_log("buzz-http-test", &without_removals).is_err());
    *mock.rooms.lock().unwrap() = baseline.clone();
    let mut outage = state.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
        .unwrap();
    pool.close().await;
    outage.db = buzz_db::Db::from_pool(pool);
    assert!(mock.control.sweep(&outage).await.is_err());
    assert!(
        removals(&mock).is_empty(),
        "DB outage must preserve all seats"
    );
    let unavailable_steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &unavailable_steps).unwrap();
    mock.control.sweep(&state).await.unwrap();
    assert!(
        removals(&mock).is_empty(),
        "all four permitted seats survive"
    );

    let kept_steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &kept_steps).unwrap();
    assert_eq!(
        kept_steps
            .iter()
            .filter(|s| matches!(
                s.action,
                buzz_conformance::livekit::HuddleAction::Keep { .. }
            ))
            .count(),
        4
    );
    let mut missing_seat = kept_steps.clone();
    let index = missing_seat
        .iter()
        .position(|s| {
            matches!(
                s.action,
                buzz_conformance::livekit::HuddleAction::Keep { .. }
            )
        })
        .unwrap();
    missing_seat.remove(index);
    assert!(buzz_conformance::livekit::check_log("buzz-http-test", &missing_seat).is_err());
    let mut missing_room = kept_steps;
    let index = missing_room
        .iter()
        .position(|s| {
            matches!(
                s.action,
                buzz_conformance::livekit::HuddleAction::Listing { .. }
            )
        })
        .unwrap();
    missing_room.remove(index);
    assert!(buzz_conformance::livekit::check_log("buzz-http-test", &missing_room).is_err());

    // Exercise permission drift through the real RoomClient update RPC. The
    // periodic worker must retire the widened side seat before lease expiry.
    let widened = ParticipantPermission {
        can_publish: true,
        can_publish_sources: mic.clone(),
        ..agent_side.permission.clone().unwrap()
    };
    mock.control
        .rooms
        .update_participant(
            &side_name,
            &agent_side.identity,
            livekit_api::services::room::UpdateParticipantOptions {
                permission: Some(widened.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        mock.control
            .rooms
            .list_participants(&side_name)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.identity == agent_side.identity)
            .unwrap()
            .permission,
        Some(widened)
    );
    let stop = tokio_util::sync::CancellationToken::new();
    let runner = tokio::spawn(
        mock.control
            .clone()
            .run(Arc::new(state.clone()), stop.clone()),
    );
    // Wait for the whole pass, not just its RPC, so stopping cannot cut the trace.
    let observed = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let steps = mock.control.trace_steps.lock().unwrap().clone();
            if steps.iter().any(|s| {
                matches!(
                    s.action,
                    buzz_conformance::livekit::HuddleAction::Remove { .. }
                )
            }) && buzz_conformance::livekit::check_log("buzz-http-test", &steps).is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    stop.cancel();
    runner.await.unwrap();
    observed.expect("permission drift must be removed on the next tick");
    assert_eq!(
        removals(&mock),
        vec![(side_name.clone(), agent_side.identity.clone())]
    );
    assert!((chrono::Utc::now().timestamp() as u64) < deadline);
    let drift_steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &drift_steps).unwrap();
    *mock.rooms.lock().unwrap() = baseline.clone();

    // Another device of the owner cannot replace the missing exact main identity.
    let other_owner = Party {
        admission: 3,
        ..owner
    };
    let other_main = participant(
        &mock,
        &other_owner,
        &main,
        huddle,
        mic.clone(),
        true,
        deadline,
    );
    mock.rooms
        .lock()
        .unwrap()
        .insert(main_name.clone(), vec![other_main, agent_main.clone()]);
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(
        removals(&mock),
        vec![(side_name.clone(), owner_side.identity.clone())]
    );
    // Nor can another admission of the same agent satisfy the side room name.
    let other_agent = Party {
        admission: 4,
        ..agent
    };
    let other_main = participant(&mock, &other_agent, &main, huddle, mic, false, deadline);
    mock.rooms
        .lock()
        .unwrap()
        .insert(main_name.clone(), vec![owner_main.clone(), other_main]);
    mock.control.sweep(&state).await.unwrap();
    let mut both_side = vec![
        (side_name.clone(), owner_side.identity.clone()),
        (side_name.clone(), agent_side.identity.clone()),
    ];
    both_side.sort();
    assert_eq!(removals(&mock), both_side);

    *mock.rooms.lock().unwrap() = baseline.clone();
    let now = chrono::Utc::now();
    let deny = state.nip_fi_deny_map.as_ref().unwrap();
    deny.merge_cross_pod_deny(
        "issuer-b",
        &owner_key.public_key(),
        now + chrono::Duration::seconds(60),
        || now,
    );
    mock.control.sweep(&state).await.unwrap();
    assert!(
        removals(&mock).is_empty(),
        "another issuer cannot revoke these seats"
    );
    // Owner denial applies to the agent's main seat as well as the owner.
    deny.merge_cross_pod_deny(
        "issuer-a",
        &owner_key.public_key(),
        now + chrono::Duration::seconds(60),
        || now,
    );
    for mode in [buzz_auth::NipFiMode::Off, buzz_auth::NipFiMode::Shadow] {
        Arc::make_mut(&mut state.config).nip_fi.mode = mode;
        mock.control.sweep(&state).await.unwrap();
        assert!(
            removals(&mock).is_empty(),
            "non-enforcing FI mode must not evict on a deny entry"
        );
    }
    let mut all = baseline
        .iter()
        .flat_map(|(room, seats)| {
            seats
                .iter()
                .map(|seat| (room.clone(), seat.identity.clone()))
        })
        .collect::<Vec<_>>();
    all.sort();
    // A shadow-mode community inside the rollout cohort enforces like Enforce.
    let config = Arc::make_mut(&mut state.config);
    config.nip_fi.enforce_percent = crate::nip_fi_config::rollout_bucket(*community.as_uuid()) + 1;
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(removals(&mock), all, "rollout cohort must enforce");
    let config = Arc::make_mut(&mut state.config);
    config.nip_fi.enforce_percent = 0;
    config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(removals(&mock), all);
    // A redelivered issuance cutoff must remove old seats but preserve fresh ones.
    state.nip_fi_deny_map = Some(deny_map());
    let cutoff = chrono::Utc::now().timestamp() - 1;
    let entry = buzz_auth::DenyEntry {
        until: chrono::Utc::now() + chrono::Duration::seconds(60),
        scope: buzz_auth::DenyScope::IssuedThrough(cutoff),
    };
    for _ in 0..2 {
        state
            .nip_fi_deny_map
            .as_ref()
            .unwrap()
            .merge_cross_pod_deny("issuer-a", &owner_key.public_key(), entry, chrono::Utc::now);
        for (issued, evicted) in [(cutoff, true), (cutoff + 1, false)] {
            let mut seats = baseline.clone();
            for room in seats.values_mut() {
                for seat in room {
                    seat.attributes
                        .insert("buzz.fi".into(), format!("issuer-a {issued}"));
                }
            }
            *mock.rooms.lock().unwrap() = seats;
            mock.control.sweep(&state).await.unwrap();
            assert_eq!(removals(&mock), if evicted { all.clone() } else { vec![] });
        }
    }
    *mock.rooms.lock().unwrap() = baseline.clone();
    state.nip_fi_deny_map = Some(deny_map());
    state.nip_fi_deny_map.as_ref().unwrap().begin_restore();
    mock.fail_removals
        .lock()
        .unwrap()
        .insert((main_name.clone(), owner_main.identity.clone()));
    assert!(mock.control.sweep(&state).await.is_err());
    assert_eq!(
        removals(&mock),
        all,
        "known FI denial must evict sides even if main removal fails"
    );
    mock.fail_removals.lock().unwrap().clear();
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(removals(&mock), all, "restore still fails closed");
    // The real periodic runner reaches this same production eviction path. Its
    // first pass may wait out the tick the earlier runner completed.
    state.nip_fi_deny_map = Some(deny_map());
    let mut expired = agent_main.clone();
    expired
        .attributes
        .insert("buzz.deadline".into(), "1".into());
    mock.rooms
        .lock()
        .unwrap()
        .insert(main_name.clone(), vec![owner_main, expired]);
    let stop = tokio_util::sync::CancellationToken::new();
    let runner = tokio::spawn(mock.control.clone().run(Arc::new(state), stop.clone()));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while mock.removed.lock().unwrap().len() < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(3), runner)
        .await
        .unwrap()
        .unwrap();
    let mut expected = both_side;
    expected.push((main_name, agent_main.identity));
    expected.sort();
    assert_eq!(removals(&mock), expected);
    mock.control.trace_steps.lock().unwrap().clear();
    // An agent's leave removes its exact main and every dependent side seat,
    // including the owner's distinct identity, without removing owner main.
    mock.control
        .leave(
            &[9; 32],
            owner.community,
            huddle.as_u128(),
            agent.key,
            agent.admission,
        )
        .await
        .unwrap();
    assert_eq!(removals(&mock), expected);
    let leave_steps = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &leave_steps).unwrap();
    // ListRooms outage still tombstones the main, even without a side manifest.
    mock.fail_rooms
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(mock
        .control
        .leave(
            &[10; 32],
            owner.community,
            huddle.as_u128(),
            agent.key,
            agent.admission
        )
        .await
        .is_err());
    assert_eq!(
        removals(&mock),
        vec![(
            expected
                .iter()
                .find(|(room, _)| !room.contains(":agent:"))
                .unwrap()
                .0
                .clone(),
            buzz_huddle_gate::identity(agent.key, agent.admission)
        )]
    );
    let failed_listing = std::mem::take(&mut *mock.control.trace_steps.lock().unwrap());
    buzz_conformance::livekit::check_log("buzz-http-test", &failed_listing).unwrap();
    mock.fail_rooms
        .store(false, std::sync::atomic::Ordering::SeqCst);
    mock.server.abort();
    let _ = mock.server.await;
}

/// A side microphone raise needs one committed state that authorizes both
/// the holder and the exact agent. One commit lifts the owner's timeout and
/// bans the agent, so the state before it mutes the owner and the state after
/// it denies the agent: reading the agent before the commit and the holder
/// after it must not restore the owner's microphone.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn side_raise_reads_holder_and_agent_from_one_snapshot() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = false;
    let mock = Mock::configured(super::test_support::TestConfig {
        lease: std::time::Duration::from_secs(120),
        ..Default::default()
    })
    .await;
    state.livekit = Arc::new(mock.control.clone().into());
    let host = format!("side-raise-{}.local", Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let home = buzz_db::Scope::Home(community);
    let owner_key = Keys::generate();
    let agent_key = Keys::generate();
    let (owner_bytes, agent_bytes) = (
        owner_key.public_key().to_bytes(),
        agent_key.public_key().to_bytes(),
    );
    for key in [&owner_bytes, &agent_bytes] {
        state.db.ensure_user(home.clone(), key).await.unwrap();
    }
    assert!(state
        .db
        .set_agent_owner(home.clone(), &agent_bytes, &owner_bytes)
        .await
        .unwrap());
    let huddle = state
        .db
        .create_channel(
            home.clone(),
            "side-raise",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &owner_bytes,
            None,
        )
        .await
        .unwrap()
        .id;
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, huddle),
            &agent_bytes,
            buzz_db::channel::MemberRole::Member,
            Some(&owner_bytes),
        )
        .await
        .unwrap();
    state
        .db
        .timeout_community_member(
            home.clone(),
            &owner_bytes,
            &agent_bytes,
            chrono::Utc::now() + chrono::Duration::minutes(5),
            None,
        )
        .await
        .unwrap();
    let deadline = (chrono::Utc::now().timestamp() + 120) as u64;
    let owner = Party {
        key: Key::from_bytes(owner_bytes),
        admission: 1,
        community: community.as_uuid().as_u128(),
        owner: None,
        authorized: true,
        timed_out: false,
    };
    let agent = Party {
        key: Key::from_bytes(agent_bytes),
        admission: 2,
        owner: Some(owner.key),
        ..owner
    };
    let main = Room::Main {
        community: owner.community,
        huddle: huddle.as_u128(),
    };
    let side = Room::Side {
        community: owner.community,
        huddle: huddle.as_u128(),
        agent,
    };
    let main_name = format!("buzz-http-test:{}:{huddle}", community.as_uuid());
    let side_name = format!(
        "{main_name}:agent:{}",
        buzz_huddle_gate::identity(agent.key, agent.admission)
    );
    let mic = vec![TrackSource::Microphone as i32];
    let owner_main = participant(&mock, &owner, &main, huddle, vec![], true, deadline);
    let agent_main = participant(&mock, &agent, &main, huddle, mic.clone(), false, deadline);
    let agent_side = participant(&mock, &agent, &side, huddle, vec![], true, deadline);
    // The owner's side microphone, disabled by the timeout.
    let mut owner_side = participant(&mock, &owner, &side, huddle, vec![], false, deadline);
    owner_side
        .attributes
        .insert(super::presence::TIMEOUT_MIC.into(), "1".into());
    let parsed = buzz_huddle_gate::parse_room("buzz-http-test", &side_name);

    // The sweep judges every main seat before any side seat, so a commit can
    // land between the agent's read and the holder's.
    let mut mains = HashMap::new();
    for info in [&owner_main, &agent_main] {
        let seat = super::sweep::main_seat(&state, owner.community, huddle.as_u128(), info)
            .await
            .unwrap()
            .expect("both main seats are authorized before the commit");
        mains.insert((main_name.clone(), info.identity.clone()), seat);
    }
    let mut tx = state.db.pool().begin().await.unwrap();
    sqlx::query(
        "UPDATE community_bans SET muted_until = NULL WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community.as_uuid())
    .bind(owner_bytes.to_vec())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
         VALUES ($1, $2, true, $3)",
    )
    .bind(community.as_uuid())
    .bind(agent_bytes.to_vec())
    .bind(owner_bytes.to_vec())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let verdict = mock
        .control
        .side_decision(&state, &parsed, &owner_side, &mains)
        .await
        .unwrap();
    assert!(
        verdict.as_ref().is_none_or(|(holder, room)| {
            super::presence::timeout_update(&owner_side, holder, room)
                .is_none_or(|update| !update.permission.is_some_and(|p| p.can_publish))
        }),
        "side microphone restored by holder and agent reads no single snapshot authorizes"
    );

    // Control: once the agent is authorized again, the pair is jointly
    // authorized, and the sweep restores only the owner's side microphone.
    sqlx::query("DELETE FROM community_bans WHERE community_id = $1 AND pubkey = $2")
        .bind(community.as_uuid())
        .bind(agent_bytes.to_vec())
        .execute(state.db.pool())
        .await
        .unwrap();
    *mock.rooms.lock().unwrap() = HashMap::from([
        (main_name.clone(), vec![owner_main, agent_main]),
        (
            side_name.clone(),
            vec![owner_side.clone(), agent_side.clone()],
        ),
    ]);
    mock.control.sweep(&state).await.unwrap();
    {
        let rooms = mock.rooms.lock().unwrap();
        let restored = &rooms[&side_name][0];
        assert_eq!(restored.identity, owner_side.identity);
        let permission = restored.permission.as_ref().unwrap();
        assert!(permission.can_publish);
        assert_eq!(permission.can_publish_sources, mic);
        assert!(!permission.can_subscribe);
        assert!(!restored
            .attributes
            .contains_key(super::presence::TIMEOUT_MIC));
        assert_eq!(rooms[&side_name][1], agent_side);
    }
    assert!(removals(&mock).is_empty());
    mock.server.abort();
    let _ = mock.server.await;
}

/// A restore needs one committed state that allows it. Moving from (no
/// timeout, no posting role) to (timeout, posting role) never allows a
/// microphone, so presence must not pair the first state's restriction with
/// the second state's role.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn presence_reads_restrictions_and_channel_roles_from_one_snapshot() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = false;
    let host = format!("restore-{}.local", Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let creator = Keys::generate();
    let actor = Keys::generate();
    let huddle = state
        .db
        .create_channel(
            buzz_db::Scope::Home(community),
            "restore",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &creator.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let mock = Mock::start().await;
    state.livekit = Arc::new(mock.control.clone().into());
    let party = Party {
        key: Key::from_bytes(actor.public_key().to_bytes()),
        admission: 1,
        community: community.as_uuid().as_u128(),
        owner: None,
        authorized: true,
        timed_out: false,
    };
    let room = Room::Main {
        community: party.community,
        huddle: huddle.as_u128(),
    };
    // A seat muted by an earlier timeout, now waiting for its restore.
    let mut info = participant(
        &mock,
        &party,
        &room,
        huddle,
        vec![],
        true,
        (chrono::Utc::now().timestamp() + 15) as u64,
    );
    info.attributes
        .insert(super::presence::TIMEOUT_MIC.into(), "1".into());

    let (arrived, release) = crate::nip_fi_test_hooks::huddle_presence_read_hook::arm(community);
    let judge = {
        let state = state.clone();
        let info = info.clone();
        tokio::spawn(async move {
            super::sweep::main_seat(&state, party.community, huddle.as_u128(), &info).await
        })
    };
    arrived.await.unwrap();
    // One commit: a new timeout, and the posting role back.
    let mut tx = state.db.pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO community_bans (community_id, pubkey, muted_until, actor_pubkey) \
         VALUES ($1, $2, NOW() + interval '5 minutes', $3)",
    )
    .bind(community.as_uuid())
    .bind(actor.public_key().to_bytes().to_vec())
    .bind(creator.public_key().to_bytes().to_vec())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by) \
         VALUES ($1, $2, $3, 'member', $4)",
    )
    .bind(community.as_uuid())
    .bind(huddle)
    .bind(actor.public_key().to_bytes().to_vec())
    .bind(creator.public_key().to_bytes().to_vec())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    release.notify_one();

    let seat = judge.await.unwrap().unwrap();
    assert!(
        seat.as_ref().is_none_or(|seat| seat.party.timed_out),
        "presence restored a microphone no committed state allowed"
    );
    // Control: once both changes are visible to one read, the seat is kept
    // and stays muted.
    let seat = super::sweep::main_seat(&state, party.community, huddle.as_u128(), &info)
        .await
        .unwrap()
        .expect("a member under timeout keeps a listening seat");
    assert!(seat.party.timed_out);
    mock.server.abort();
    let _ = mock.server.await;
}

/// Relay membership is part of the snapshot too: one commit that removes the
/// member and lifts their timeout never allows a microphone, so presence must
/// not pair the old membership with the lifted timeout.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn presence_reads_relay_membership_and_restrictions_from_one_snapshot() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = true;
    let host = format!("member-{}.local", Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let creator = Keys::generate();
    let actor = Keys::generate();
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
            &actor.public_key().to_hex(),
            "member",
            None,
            &creator,
        )
        .await
        .unwrap();
    let huddle = state
        .db
        .create_channel(
            buzz_db::Scope::Home(community),
            "member",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &creator.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, huddle),
            &actor.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Member,
            Some(&creator.public_key().to_bytes()),
        )
        .await
        .unwrap();
    state
        .db
        .timeout_community_member(
            buzz_db::Scope::Home(community),
            &actor.public_key().to_bytes(),
            &creator.public_key().to_bytes(),
            chrono::Utc::now() + chrono::Duration::minutes(5),
            None,
        )
        .await
        .unwrap();
    let mock = Mock::start().await;
    state.livekit = Arc::new(mock.control.clone().into());
    let party = Party {
        key: Key::from_bytes(actor.public_key().to_bytes()),
        admission: 1,
        community: community.as_uuid().as_u128(),
        owner: None,
        authorized: true,
        timed_out: false,
    };
    let room = Room::Main {
        community: party.community,
        huddle: huddle.as_u128(),
    };
    let mut info = participant(
        &mock,
        &party,
        &room,
        huddle,
        vec![],
        true,
        (chrono::Utc::now().timestamp() + 15) as u64,
    );
    info.attributes
        .insert(super::presence::TIMEOUT_MIC.into(), "1".into());
    // Control: the muted member under timeout keeps a listening seat.
    let seat = super::sweep::main_seat(&state, party.community, huddle.as_u128(), &info)
        .await
        .unwrap()
        .expect("a member under timeout keeps a listening seat");
    assert!(seat.party.timed_out);

    let (arrived, release) = crate::nip_fi_test_hooks::huddle_presence_read_hook::arm(community);
    let judge = {
        let state = state.clone();
        let info = info.clone();
        tokio::spawn(async move {
            super::sweep::main_seat(&state, party.community, huddle.as_u128(), &info).await
        })
    };
    arrived.await.unwrap();
    // One commit: the member is removed and their timeout lifted.
    let mut tx = state.db.pool().begin().await.unwrap();
    for remove in [
        "DELETE FROM relay_members WHERE community_id = $1 AND pubkey = $2",
        "DELETE FROM community_bans WHERE community_id = $1 AND pubkey = $3",
    ] {
        sqlx::query(remove)
            .bind(community.as_uuid())
            .bind(actor.public_key().to_hex())
            .bind(actor.public_key().to_bytes().to_vec())
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    release.notify_one();

    let seat = judge.await.unwrap().unwrap();
    assert!(
        seat.as_ref().is_none_or(|seat| seat.party.timed_out),
        "presence restored a microphone no committed state allowed"
    );
    mock.server.abort();
    let _ = mock.server.await;
}

/// Presence re-judges a seat against rules main added to channel writes: a
/// community's own members-only setting (with the deployment floor off) and
/// a group, which takes no huddle.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn presence_withdraws_seats_in_members_only_communities_and_groups() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = false;
    let host = format!("policy-{}.local", Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let creator = Keys::generate();
    let actor = Keys::generate();
    let huddle = state
        .db
        .create_channel(
            buzz_db::Scope::Home(community),
            "policy",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &creator.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, huddle),
            &actor.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Member,
            Some(&creator.public_key().to_bytes()),
        )
        .await
        .unwrap();
    let mock = Mock::start().await;
    state.livekit = Arc::new(mock.control.clone().into());
    let party = Party {
        key: Key::from_bytes(actor.public_key().to_bytes()),
        admission: 1,
        community: community.as_uuid().as_u128(),
        owner: None,
        authorized: true,
        timed_out: false,
    };
    let room = Room::Main {
        community: party.community,
        huddle: huddle.as_u128(),
    };
    let info = participant(
        &mock,
        &party,
        &room,
        huddle,
        vec![TrackSource::Microphone as i32],
        true,
        (chrono::Utc::now().timestamp() + 15) as u64,
    );
    let seated = || super::sweep::main_seat(&state, party.community, huddle.as_u128(), &info);
    let exec = |sql: &'static str, id: Uuid| {
        let pool = state.db.pool().clone();
        async move {
            sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
        }
    };
    assert!(
        seated().await.unwrap().is_some(),
        "control: an open community seats a member"
    );

    exec(
        "UPDATE communities SET require_relay_membership=true WHERE id=$1",
        *community.as_uuid(),
    )
    .await;
    assert!(
        seated().await.unwrap().is_none(),
        "a non-member kept a seat in a members-only community"
    );
    exec(
        "UPDATE communities SET require_relay_membership=false WHERE id=$1",
        *community.as_uuid(),
    )
    .await;
    assert!(seated().await.unwrap().is_some(), "control: reopened");

    exec(
        "UPDATE channels SET channel_type='group',admin_adds=true WHERE id=$1",
        huddle,
    )
    .await;
    assert!(
        seated().await.unwrap().is_none(),
        "a group kept a huddle seat"
    );
    mock.server.abort();
    let _ = mock.server.await;
}

/// Closing a community or changing its NIP-FI policy goes through the host
/// invalidation, locally and on every peer: each wakes the sweep, so a seat
/// the change withdraws goes now rather than at the next tick.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn community_policy_changes_wake_the_sweep_here_and_on_peers() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let mock = Mock::start().await;
    state.livekit = Arc::new(mock.control.clone().into());
    let community = buzz_core::CommunityId::from_uuid(Uuid::new_v4());
    let woken = || {
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            mock.control.wake.notified(),
        )
    };
    assert!(woken().await.is_err(), "control: nothing woke the sweep");
    state.invalidate_community_host(&buzz_core::TenantContext::resolved(
        community,
        "policy.local",
    ));
    assert!(
        woken().await.is_ok(),
        "a local policy change left seats until the tick"
    );
    state.apply_cache_invalidation(
        community,
        buzz_pubsub::cache_invalidation::CacheInvalidation::CommunityHost {
            host: "policy.local".into(),
        },
    );
    assert!(
        woken().await.is_ok(),
        "a peer's policy change left seats until the tick"
    );
    mock.server.abort();
    let _ = mock.server.await;
}

/// Retrying a members-only close via the operator endpoint after a transient
/// sweep failure must wake the LiveKit sweep even when `previous` is already
/// `true` and this pod holds zero WebSocket connections, while periodic
/// `disconnect_non_members` revalidation must not spam LiveKit sweeps.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn retrying_members_only_policy_wakes_sweep_even_with_no_sockets() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let operator = Keys::generate();
    let owner = Keys::generate();
    let ingress = "operator.local";
    {
        let config = Arc::make_mut(&mut state.config);
        config.require_relay_membership = false;
        config.relay_operator_api_origin = Some(format!("https://{ingress}"));
        config.relay_operator_pubkeys = vec![operator.public_key().to_hex()];
        config.relay_private_key = Some(Keys::generate().secret_key().to_secret_hex());
    }
    let mock = Mock::start().await;
    state.livekit = Arc::new(mock.control.clone().into());
    let state = Arc::new(state);

    let host = format!("retry-policy-{}.local", Uuid::new_v4().simple());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let owner_hex = owner.public_key().to_hex();
    sqlx::query(
        "INSERT INTO relay_members (community_id, pubkey, role, added_by) \
         VALUES ($1, $2, 'owner', $2)",
    )
    .bind(community.as_uuid())
    .bind(&owner_hex)
    .execute(state.db.pool())
    .await
    .unwrap();

    let woken = || {
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            mock.control.wake.notified(),
        )
    };
    let path = "/operator/communities/membership-policy";
    let body = serde_json::to_vec(&serde_json::json!({
        "community_id": community.as_uuid(),
        "expected_host": host,
        "require_relay_membership": true,
    }))
    .unwrap();
    let post_close = || {
        let state = state.clone();
        let auth = super::postgres_tests::proof(&operator, ingress, path, &body);
        let body = body.clone();
        async move {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header("host", ingress)
                .header("content-type", "application/json")
                .header("authorization", auth)
                .body(Body::from(body))
                .unwrap();
            crate::router::build_router(state)
                .oneshot(request)
                .await
                .unwrap()
                .status()
        }
    };

    assert!(woken().await.is_err(), "control: nothing woke the sweep");
    assert_eq!(post_close().await, StatusCode::OK);
    assert!(
        woken().await.is_ok(),
        "control: initial close woke the sweep"
    );
    assert!(woken().await.is_err(), "control: initial wake consumed");

    assert_eq!(post_close().await, StatusCode::OK);
    assert!(
        woken().await.is_ok(),
        "retrying a members-only close with no sockets left LiveKit seats until the tick"
    );

    assert_eq!(state.disconnect_non_members(community).await.unwrap(), 0);
    assert!(
        woken().await.is_err(),
        "periodic disconnect_non_members revalidation should not spam LiveKit sweeps"
    );
    mock.server.abort();
    let _ = mock.server.await;
}
