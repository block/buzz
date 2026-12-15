//! Public allowlist management and its effect on ordinary connections.

use super::*;

fn assert_error(response: (StatusCode, String), status: StatusCode, reason: &str) {
    let (actual, body) = response;
    assert_eq!(actual, status, "expected {reason}: {body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"],
        reason
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn virtual_only_enforcement_bootstraps_through_community_management() {
    let relay = Relay::start(VIRTUAL_ONLY);
    let community = seed(A, false).await;
    let client = Keys::generate();
    relay.set_enabled(&community, true).await;
    relay.assert_entries(&community, &[]).await;

    let command = edit_event(A, &community.owner, ADD, &client);
    let unbound_proof = EventBuilder::new(Kind::HttpAuth, "")
        .tags([
            tag(["u", &format!("http://{A}{COMMUNITY_PATH}")]),
            tag(["method", "POST"]),
        ])
        .sign_with_keys(&community.owner)
        .unwrap();
    let encoded = STANDARD.encode(serde_json::to_vec(&unbound_proof).unwrap());
    let response = relay
        .http
        .post(format!("http://{}{COMMUNITY_PATH}", relay.addr))
        .header("host", A)
        .header("authorization", format!("Nostr {encoded}"))
        .json(&command)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("missing payload tag"));
    relay.assert_entries(&community, &[]).await;

    let (status, body) = relay
        .http_post(
            A,
            &community.owner,
            &[],
            "/events",
            serde_json::to_string(&command).unwrap(),
        )
        .await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::UNAUTHORIZED, "authentication required\n")
    );
    relay.assert_edit_applied(&community, &command).await;
    relay.assert_entries(&community, &[&client]).await;
    relay.assert_missing_evidence(A, &community.owner).await;
    relay.assert_missing_evidence(A, &client).await;
    relay
        .assert_admitted(A, &client, &self_evidence(&client, A))
        .await;

    // Keep the request host canonical. Only the signed audience differs.
    let unlisted = Keys::generate();
    for audience_host in [format!("{A}/"), A.to_ascii_uppercase()] {
        let edit = edit_event(&audience_host, &community.owner, ADD, &unlisted);
        assert_error(
            relay.edit(A, &community.owner, &edit).await,
            StatusCode::BAD_REQUEST,
            "invalid_event",
        );
        relay
            .assert_denied(
                &format!("noncanonical audience https://{audience_host}"),
                A,
                &client,
                &self_evidence(&client, &audience_host),
                Refusal::Evidence,
            )
            .await;
    }
    relay.assert_entries(&community, &[&client]).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn operator_switch_and_community_entries_require_separate_authority() {
    let relay = Relay::start(&[]);
    let a = seed(A, false).await;
    let b = seed(B, false).await;
    let client = Keys::generate();

    let (status, body) = relay.toggle(&a, &a.owner, true).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "community owner toggled: {body}"
    );
    let (status, body) = relay
        .http_post(
            OPERATOR,
            &relay.operator,
            &[],
            OPERATOR_PATH,
            json!({
                "community_id": a.id.as_uuid(), "expected_host": A, "enabled": true,
                "keys": [client.public_key().to_hex()],
            })
            .to_string(),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "operator submitted entries: {body}"
    );

    let read_path = format!(
        "{OPERATOR_PATH}?community_id={}&expected_host={A}",
        a.id.as_uuid()
    );
    let (status, body) = relay
        .http_request(
            Method::GET,
            OPERATOR,
            &relay.operator,
            &[],
            &read_path,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "operator switch readback: {body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["enabled"],
        false,
        "{body}"
    );

    let disabled_edit = edit_event(A, &a.owner, ADD, &client);
    assert_error(
        relay.edit(A, &a.owner, &disabled_edit).await,
        StatusCode::FORBIDDEN,
        "allowlist_disabled",
    );

    relay.set_enabled(&a, true).await;
    relay.set_enabled(&b, true).await;
    relay.assert_entries(&a, &[]).await;
    let evidence = self_evidence(&client, A);
    relay
        .assert_denied(
            "enabled but unlisted",
            A,
            &client,
            &evidence,
            Refusal::Evidence,
        )
        .await;

    for actor in [&relay.operator, &b.owner] {
        let event = edit_event(A, actor, ADD, &client);
        assert_error(
            relay.edit(A, actor, &event).await,
            StatusCode::FORBIDDEN,
            "authorization_denied",
        );
        assert_error(
            relay.read_entries(A, actor).await,
            StatusCode::FORBIDDEN,
            "authorization_denied",
        );
    }

    let wrong_audience = edit_event(B, &a.owner, ADD, &client);
    assert_error(
        relay.edit(A, &a.owner, &wrong_audience).await,
        StatusCode::BAD_REQUEST,
        "invalid_event",
    );
    let mismatched_proof = edit_event(A, &b.owner, ADD, &client);
    assert_error(
        relay.edit(A, &a.owner, &mismatched_proof).await,
        StatusCode::FORBIDDEN,
        "authorization_denied",
    );
    relay.assert_entries(&a, &[]).await;

    relay.edit_key(&a, ADD, &client).await;
    relay.assert_entries(&a, &[&client]).await;
    relay.assert_entries(&b, &[]).await;
    relay.assert_admitted(A, &client, &evidence).await;
    relay
        .assert_denied(
            "listed in another community",
            B,
            &client,
            &self_evidence(&client, B),
            Refusal::Evidence,
        )
        .await;
}

pub(super) async fn assert_read_served(socket: &mut Socket) {
    let id = uuid::Uuid::new_v4().simple().to_string();
    send(socket, json!(["REQ", &id, {"kinds": [0], "limit": 1}])).await;
    let frame = ws_frame(socket, |frame| frame[1] == id && frame[0] != "EVENT").await;
    assert_eq!(frame, json!(["EOSE", id]));
}

async fn assert_old_session_fenced(socket: &mut Socket) {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let request = Message::text(json!(["REQ", &id, {"kinds": [0], "limit": 1}]).to_string());
    // The server may already be closing after the committed trust change.
    // The receive loop checks for a refusal, and fails on any data or EOSE.
    let _ = tokio::time::timeout(TIMEOUT, socket.send(request))
        .await
        .expect("REQ send deadline");
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if (frame[0] == "NOTICE" && frame[1] == DENIED_NOTICE)
                        || (frame[0] == "CLOSED" && frame[1] == id && frame[2] == DENIED_NOTICE)
                    {
                        return;
                    }
                    assert!(
                        !matches!(frame[0].as_str(), Some("EVENT" | "EOSE")) || frame[1] != id,
                        "old session still served a new REQ: {frame}",
                    );
                }
                Some(Ok(Message::Close(Some(frame)))) if frame.code == CloseCode::Policy => return,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                other => panic!("expected old session refusal or policy close: {other:?}"),
            }
        }
    })
    .await
    .expect("old session refusal deadline");
}

// FI-TRACE-VIRTUAL-LIVE-TRUST
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn disable_and_remove_fence_live_sessions_without_revoking_other_communities() {
    let relay = Relay::start(&[]);
    let peer = Relay::start(&[]);
    let a = seed(A, false).await;
    let b = seed(B, false).await;
    let client = Keys::generate();
    let agent = Keys::generate();
    relay.set_enabled(&a, true).await;
    relay.set_enabled(&b, true).await;
    let first_add = edit_event_at(
        A,
        &a.owner,
        ADD,
        &client,
        Timestamp::from_secs(Timestamp::now().as_secs() - 1),
    );
    relay.assert_edit_applied(&a, &first_add).await;
    relay.edit_key(&b, ADD, &client).await;

    let evidence = self_evidence(&client, A);
    let agent_evidence = agent_evidence(&agent, &client);
    let mut before_disable = relay.assert_admitted(A, &client, &evidence).await;
    let mut agent_before_disable = peer.assert_admitted(A, &agent, &agent_evidence).await;
    let mut neighbor = peer
        .assert_admitted(B, &client, &self_evidence(&client, B))
        .await;
    assert_read_served(&mut before_disable).await;

    relay.set_enabled(&a, false).await;
    peer.assert_denied(
        "disabled after admission",
        A,
        &client,
        &evidence,
        Refusal::Evidence,
    )
    .await;
    assert_old_session_fenced(&mut agent_before_disable).await;
    relay.set_enabled(&a, true).await;
    relay.assert_entries(&a, &[&client]).await;
    let mut before_remove = peer.assert_admitted(A, &client, &evidence).await;
    let mut agent_before_remove = peer.assert_admitted(A, &agent, &agent_evidence).await;
    assert_old_session_fenced(&mut before_disable).await;
    assert_read_served(&mut before_remove).await;

    relay.edit_key(&a, REMOVE, &client).await;
    assert_error(
        relay.edit(A, &a.owner, &first_add).await,
        StatusCode::CONFLICT,
        "event_replayed",
    );
    relay.assert_entries(&a, &[]).await;
    peer.assert_denied(
        "removed after admission",
        A,
        &client,
        &evidence,
        Refusal::Evidence,
    )
    .await;
    peer.assert_denied(
        "delegating owner removed",
        A,
        &agent,
        &agent_evidence,
        Refusal::Evidence,
    )
    .await;
    relay.edit_key(&a, ADD, &client).await;
    let mut regranted = peer.assert_admitted(A, &client, &evidence).await;
    let mut agent_regranted = peer.assert_admitted(A, &agent, &agent_evidence).await;
    assert_old_session_fenced(&mut before_remove).await;
    assert_old_session_fenced(&mut agent_before_remove).await;
    assert_read_served(&mut regranted).await;
    assert_read_served(&mut agent_regranted).await;
    assert_read_served(&mut neighbor).await;
}

pub(super) fn agent_evidence(agent: &Keys, owner: &Keys) -> [String; 1] {
    let now = Timestamp::now().as_secs();
    agent_evidence_until(agent, owner, now, now + 120)
}

fn agent_evidence_until(agent: &Keys, owner: &Keys, issued: u64, deadline: u64) -> [String; 1] {
    let scope = format!("kind={ASSERTION_KIND}&created_at<{deadline}");
    [carrier(&assertion(
        agent,
        A,
        issued,
        issued + 120,
        Some(delegation(owner, agent, &scope)),
    ))]
}

async fn publish(relay: &Relay, author: &Keys, evidence: &[String], event: &Event) {
    let (status, body) = relay
        .http_post(
            A,
            author,
            evidence,
            "/events",
            serde_json::to_string(event).unwrap(),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "publish kind {}: {body}",
        event.kind.as_u16()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["accepted"],
        true,
        "{body}"
    );
}

async fn schedule(
    relay: &Relay,
    author: &Keys,
    evidence: &[String],
    channel: &str,
    due: u64,
    text: &str,
) -> (String, Event) {
    let (schedule_id, message, instruction) = schedule_instruction(author, channel, due, text);
    publish(relay, author, evidence, &instruction).await;
    (schedule_id, message)
}

fn schedule_instruction(
    author: &Keys,
    channel: &str,
    due: u64,
    text: &str,
) -> (String, Event, Event) {
    let message = EventBuilder::new(Kind::Custom(9), text)
        .tag(tag(["h", channel]))
        .custom_created_at(Timestamp::from_secs(due))
        .sign_with_keys(author)
        .unwrap();
    let schedule_id = uuid::Uuid::new_v4().simple().to_string();
    let instruction = EventBuilder::new(
        Kind::Custom(30360),
        serde_json::to_string(&message).unwrap(),
    )
    .tags([
        tag(["d", &schedule_id]),
        tag(["not_before", &due.to_string()]),
        tag(["generation", "1"]),
    ])
    .sign_with_keys(author)
    .unwrap();
    (schedule_id, message, instruction)
}

async fn assert_scheduled_owner_grant(
    pool: &sqlx::PgPool,
    community: &Community,
    signer: &Keys,
    schedule_id: &str,
) -> i64 {
    let (stored, active): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT s.virtual_grant_generation, g.generation
         FROM scheduled_sends s
         LEFT JOIN nip_fi_virtual_grants g ON g.community_id = s.community_id AND g.pubkey = $4
         WHERE s.community_id = $1 AND s.author = $2 AND s.schedule_id = $3",
    )
    .bind(community.id.as_uuid())
    .bind(signer.public_key().as_bytes().as_slice())
    .bind(schedule_id)
    .bind(community.owner.public_key().as_bytes().as_slice())
    .fetch_one(pool)
    .await
    .unwrap_or_else(|error| panic!("read accepted schedule {schedule_id}: {error}"));
    let active =
        active.unwrap_or_else(|| panic!("schedule {schedule_id}: owner has no active grant"));
    assert_eq!(
        stored,
        Some(active),
        "schedule {schedule_id}: accepted schedule must capture the owner's active grant generation"
    );
    active
}

// FI-TRACE-VIRTUAL-DEFERRED-TRUST
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn queued_messages_keep_their_original_grant_across_disable_and_remove() {
    let relay = Relay::start(SCHEDULING);
    queued_sends_follow_grant_changes(&relay, None).await;
}

// FI-TRACE-VIRTUAL-DEFERRED-TRUST, across pods: the accepting pod's release
// sees grant changes another pod committed.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn queued_messages_follow_grant_changes_committed_on_another_pod() {
    let relay = Relay::start(SCHEDULING);
    let manager = Relay::start(&[]);
    queued_sends_follow_grant_changes(&relay, Some(manager)).await;
}

const SCHEDULING: &[(&str, &str)] = &[
    ("BUZZ_SCHEDULED_SENDS_ACCEPTING", "true"),
    ("BUZZ_SCHEDULED_SENDS_ENABLED", "true"),
];

/// `relay` accepts every send; `manager` commits every grant change. Default
/// Off runs no grant sweep, so each retired send is cancelled by release alone.
async fn queued_sends_follow_grant_changes(relay: &Relay, peer: Option<Relay>) {
    let manager = peer.as_ref().unwrap_or(relay);
    let community = seed(A, false).await;
    let author = &community.owner;
    let agent = Keys::generate();
    manager.set_enabled(&community, true).await;
    let first_add = edit_event_at(
        A,
        author,
        ADD,
        author,
        Timestamp::from_secs(Timestamp::now().as_secs() - 1),
    );
    manager.assert_edit_applied(&community, &first_add).await;
    let evidence = self_evidence(author, A);
    let delegated = agent_evidence(&agent, author);

    let channel_id = uuid::Uuid::new_v4();
    let channel = channel_id.to_string();
    let create = EventBuilder::new(Kind::Custom(9007), "")
        .tags([tag(["h", &channel]), tag(["name", "schedule-test"])])
        .sign_with_keys(author)
        .unwrap();
    publish(relay, author, &evidence, &create).await;
    let add_agent = buzz_sdk::build_add_member(channel_id, &agent.public_key().to_hex(), None)
        .unwrap()
        .sign_with_keys(author)
        .unwrap();
    publish(relay, author, &evidence, &add_agent).await;

    let database_url = std::env::var("DATABASE_URL").unwrap();
    let pool = sqlx::PgPool::connect(&database_url).await.unwrap();
    let due = Timestamp::now().as_secs() + 20;
    let before_disable = schedule(relay, author, &evidence, &channel, due, "before disable").await;
    let initial_generation =
        assert_scheduled_owner_grant(&pool, &community, author, &before_disable.0).await;
    manager.set_enabled(&community, false).await;
    manager.set_enabled(&community, true).await;
    let before_remove = schedule(
        relay,
        &agent,
        &delegated,
        &channel,
        due,
        "before owner removal",
    )
    .await;
    let reenabled_generation =
        assert_scheduled_owner_grant(&pool, &community, &agent, &before_remove.0).await;
    assert_ne!(initial_generation, reenabled_generation, "re-enabled grant");
    manager.edit_key(&community, REMOVE, author).await;
    manager.edit_key(&community, ADD, author).await;
    // Even a pod with scheduling disabled can hold the release leader lock.
    // Stop it before the due time so only the accepting pod can release.
    drop(peer);
    // Only the owner delegation expires before release. Keep the new grant
    // and the channel permissions unchanged from acceptance through release.
    let delegation_deadline = due - 5;
    let issued = Timestamp::now().as_secs();
    assert!(
        issued < delegation_deadline,
        "fixture must have time to enqueue before the deadline"
    );
    let short_delegation = agent_evidence_until(&agent, author, issued, delegation_deadline);
    let current = schedule(
        relay,
        &agent,
        &short_delegation,
        &channel,
        due,
        "current grant",
    )
    .await;
    let accepted_by = Timestamp::now().as_secs();
    let regranted_generation =
        assert_scheduled_owner_grant(&pool, &community, &agent, &current.0).await;
    assert!(
        ![initial_generation, reenabled_generation].contains(&regranted_generation),
        "regrant must allocate a fresh generation: {initial_generation}, {reenabled_generation}, {regranted_generation}"
    );
    assert!(
        accepted_by < delegation_deadline,
        "relay must accept the send before the NIP-OA deadline"
    );

    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let mut terminal = true;
            for ((schedule_id, _), signer, expected) in [
                (&before_disable, author, ("cancelled", Some("disconnected"))),
                (&before_remove, &agent, ("cancelled", Some("disconnected"))),
                (&current, &agent, ("sent", None)),
            ] {
                let (state, reason, ended_at): (String, Option<String>, Option<i64>) = sqlx::query_as(
                    "SELECT state, reason, ended_at FROM scheduled_sends WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
                )
                .bind(community.id.as_uuid())
                .bind(signer.public_key().as_bytes().as_slice())
                .bind(schedule_id)
                .fetch_one(&pool)
                .await
                .expect("accepted schedule row");
                if state == "pending" {
                    terminal = false;
                } else {
                    assert_eq!((state.as_str(), reason.as_deref()), expected, "schedule {schedule_id}");
                    if schedule_id == &current.0 {
                        let published_at = u64::try_from(ended_at.expect("sent timestamp")).unwrap();
                        println!("delegated send accepted_by={accepted_by} oa_deadline={delegation_deadline} due={due} published_at={published_at}");
                        assert!(published_at >= due, "relay published before the send was due");
                    }
                }
            }
            if terminal {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("worker must settle all three schedules");

    let (status, body) = relay.http_post(A, author, &evidence, "/query", json!([{
        "kinds": [9], "#h": [channel], "ids": [before_disable.1.id, before_remove.1.id, current.1.id],
    }]).to_string()).await;
    assert_eq!(status, StatusCode::OK, "scheduled messages query: {body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!([current.1])
    );

    // The same delegation can no longer enqueue: T has passed.
    assert!(Timestamp::now().as_secs() >= delegation_deadline);
    let (expired_id, _, expired) = schedule_instruction(
        &agent,
        &channel,
        Timestamp::now().as_secs() + 20,
        "after deadline",
    );
    let (status, body) = relay
        .http_post(
            A,
            &agent,
            &short_delegation,
            "/events",
            serde_json::to_string(&expired).unwrap(),
        )
        .await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "evidence rejected\n"),
        "expired delegation enqueue"
    );
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scheduled_sends WHERE community_id = $1 AND schedule_id = $2",
    )
    .bind(community.id.as_uuid())
    .bind(&expired_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored, 0,
        "refused enqueue must not persist schedule {expired_id}"
    );
}

fn wall_ms() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    u64::try_from(since.unwrap().as_millis()).unwrap()
}

async fn sleep_until_ms(at: u64) {
    tokio::time::sleep(Duration::from_millis(at.saturating_sub(wall_ms()))).await;
}

/// The relay's own `now`, read on this host, lies between `before` and
/// `after`; a bracket inside `[T−1 s, T)` proves admission saw `now < T`, one
/// inside `[T, T+1 s)` pins the first expired second.
async fn bracketed_enqueue(
    relay: &Relay,
    agent: &Keys,
    evidence: &[String],
    instruction: &Event,
) -> (u64, (StatusCode, String), u64) {
    let before = wall_ms();
    let body = serde_json::to_string(instruction).unwrap();
    let response = relay.http_post(A, agent, evidence, "/events", body).await;
    (before, response, wall_ms())
}

// FI-TRACE-VIRTUAL-DEFERRED-TRUST, at the NIP-OA deadline T itself: a
// delegated enqueue whose admission reads `now` in `[T−1, T)` is accepted, a
// new enqueue under the same delegation at `now >= T` is refused while a
// fresh delegation is not, and the accepted send executes after T. The grant
// and the agent's channel membership stay unchanged throughout.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_delegated_send_accepted_just_before_its_deadline_executes_after_it() {
    let relay = Relay::start(SCHEDULING);
    let community = seed(A, false).await;
    let owner = &community.owner;
    let agent = Keys::generate();
    relay.set_enabled(&community, true).await;
    let first_add = edit_event_at(
        A,
        owner,
        ADD,
        owner,
        Timestamp::from_secs(Timestamp::now().as_secs() - 1),
    );
    relay.assert_edit_applied(&community, &first_add).await;
    let evidence = self_evidence(owner, A);
    let channel_id = uuid::Uuid::new_v4();
    let channel = channel_id.to_string();
    let create = EventBuilder::new(Kind::Custom(9007), "")
        .tags([tag(["h", &channel]), tag(["name", "deadline-test"])])
        .sign_with_keys(owner)
        .unwrap();
    publish(&relay, owner, &evidence, &create).await;
    let add_agent = buzz_sdk::build_add_member(channel_id, &agent.public_key().to_hex(), None)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap();
    publish(&relay, owner, &evidence, &add_agent).await;

    let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    // Everything that decides the send besides the deadline: the owner's
    // grant generation and the agent's channel membership.
    let unchanged = || {
        let pool = pool.clone();
        let (community, owner, agent) = (community.id, owner.public_key(), agent.public_key());
        async move {
            sqlx::query_as::<_, (Option<i64>, String, Option<chrono::DateTime<chrono::Utc>>)>(
                "SELECT g.generation, m.role::text, m.removed_at
                 FROM nip_fi_virtual_grants g, channel_members m
                 WHERE g.community_id = $1 AND g.pubkey = $2
                   AND m.community_id = $1 AND m.channel_id = $3 AND m.pubkey = $4",
            )
            .bind(community.as_uuid())
            .bind(owner.as_bytes().as_slice())
            .bind(channel_id)
            .bind(agent.as_bytes().as_slice())
            .fetch_one(&pool)
            .await
            .expect("grant and membership")
        }
    };
    let decided_by = unchanged().await;
    assert!(
        decided_by.0.is_some() && decided_by.2.is_none(),
        "{decided_by:?}"
    );

    let issued = Timestamp::now().as_secs();
    let deadline = issued + 3;
    let due = deadline + 5;
    let short = agent_evidence_until(&agent, owner, issued, deadline);
    let (accepted_id, accepted_message, accepted) =
        schedule_instruction(&agent, &channel, due, "accepted at T-1");
    sleep_until_ms((deadline - 1) * 1000 + 50).await;
    let (before, response, after) = bracketed_enqueue(&relay, &agent, &short, &accepted).await;
    println!("T={deadline} enqueue@T-1 before_ms={before} after_ms={after} response={response:?}");
    assert!(
        before >= (deadline - 1) * 1000 && after < deadline * 1000,
        "the T-1 enqueue must start and end inside [T-1, T): {before}..{after}"
    );
    assert_eq!(response.0, StatusCode::OK, "enqueue at T-1: {}", response.1);
    assert_eq!(
        serde_json::from_str::<Value>(&response.1).unwrap()["accepted"],
        true,
        "{}",
        response.1
    );
    assert_scheduled_owner_grant(&pool, &community, &agent, &accepted_id).await;

    sleep_until_ms(deadline * 1000).await;
    let (refused_id, _, refused) = schedule_instruction(&agent, &channel, due, "refused at T");
    let (before, response, after) = bracketed_enqueue(&relay, &agent, &short, &refused).await;
    println!("T={deadline} enqueue@T before_ms={before} after_ms={after} response={response:?}");
    assert!(
        before >= deadline * 1000 && after < (deadline + 1) * 1000,
        "the T enqueue must start and end inside [T, T+1): {before}..{after}"
    );
    assert_eq!(
        (response.0, response.1.as_str()),
        (StatusCode::FORBIDDEN, "evidence rejected\n"),
        "an enqueue at T under the expired delegation"
    );
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scheduled_sends WHERE community_id = $1 AND schedule_id = $2",
    )
    .bind(community.id.as_uuid())
    .bind(&refused_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, 0, "refused enqueue must not persist {refused_id}");
    // Control: the same instruction at the same moment under a fresh
    // delegation is accepted, so the refusal is the deadline's.
    let now = Timestamp::now().as_secs();
    let fresh = agent_evidence_until(&agent, owner, now, now + 120);
    let (before, response, after) = bracketed_enqueue(&relay, &agent, &fresh, &refused).await;
    println!("T={deadline} control@T before_ms={before} after_ms={after} response={response:?}");
    assert_eq!(
        response.0,
        StatusCode::OK,
        "fresh delegation at T: {}",
        response.1
    );

    let (state, ended_at): (String, Option<i64>) =
        tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                let row: (String, Option<i64>) = sqlx::query_as(
                    "SELECT state, ended_at FROM scheduled_sends
                     WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
                )
                .bind(community.id.as_uuid())
                .bind(agent.public_key().as_bytes().as_slice())
                .bind(&accepted_id)
                .fetch_one(&pool)
                .await
                .expect("accepted schedule row");
                if row.0 != "pending" {
                    return row;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .expect("release must settle the accepted send");
    println!("T={deadline} due={due} release state={state} ended_at={ended_at:?}");
    assert_eq!(state, "sent", "a send accepted at T-1 executes after T");
    let ended_at = u64::try_from(ended_at.expect("sent timestamp")).unwrap();
    assert!(
        ended_at >= due && due > deadline,
        "{ended_at} {due} {deadline}"
    );
    let (status, body) = relay
        .http_post(
            A,
            owner,
            &self_evidence(owner, A),
            "/query",
            json!([{"kinds": [9], "#h": [channel], "ids": [accepted_message.id]}]).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!([accepted_message])
    );
    assert_eq!(unchanged().await, decided_by, "grant or membership changed");
}
