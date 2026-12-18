//! Virtual-issuer scheduled sends submitted over WebSocket `EVENT`
//! (`kind:30360`), verifying captured `virtual_grant_generation`, owner
//! provenance, cancellation across revocation/regrant, and due release.

use super::*;

async fn publish_ws(socket: &mut Socket, event: &Event) {
    let id = event.id.to_hex();
    send(socket, json!(["EVENT", event])).await;
    let ok = ws_frame(socket, |frame| frame[0] == "OK" && frame[1] == id).await;
    assert_eq!(
        ok[2],
        true,
        "WS publish kind {} refused: {ok}",
        event.kind.as_u16()
    );
}

/// Virtual-issuer `kind:30360` instructions submitted over WebSocket `EVENT`
/// (both self Client and delegated Agent) capture the active grant generation,
/// are cancelled when that grant is retired and never revived by a regrant,
/// while a fresh WS schedule admitted after the regrant publishes when due.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn websocket_scheduled_sends_capture_virtual_grant_generation_and_follow_revocation() {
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

    let owner_evidence = self_evidence(owner, A);
    let delegated_before = agent_evidence(&agent, owner);

    // Open virtual Client WS and create a channel + add agent as member.
    let mut owner_ws = relay.assert_admitted(A, owner, &owner_evidence).await;
    let channel_id = uuid::Uuid::new_v4();
    let channel = channel_id.to_string();
    let create = EventBuilder::new(Kind::Custom(9007), "")
        .tags([tag(["h", &channel]), tag(["name", "ws-schedule-test"])])
        .sign_with_keys(owner)
        .unwrap();
    publish_ws(&mut owner_ws, &create).await;
    let add_agent = buzz_sdk::build_add_member(channel_id, &agent.public_key().to_hex(), None)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap();
    publish_ws(&mut owner_ws, &add_agent).await;

    let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
    let pool = sqlx::PgPool::connect(&database_url).await.unwrap();
    let due = Timestamp::now().as_secs() + 18;

    // 1. Self Client WS schedule under initial generation g1.
    let (self_id, self_msg, self_instr) =
        schedule_instruction(owner, &channel, due, "ws self before remove");
    publish_ws(&mut owner_ws, &self_instr).await;
    let g1 = assert_scheduled_owner_grant(&pool, &community, owner, &self_id).await;

    // 2. Delegated Agent WS schedule under the same generation g1.
    let mut agent_ws_before = relay.assert_admitted(A, &agent, &delegated_before).await;
    let (agent_old_id, agent_old_msg, agent_old_instr) =
        schedule_instruction(&agent, &channel, due, "ws agent before remove");
    publish_ws(&mut agent_ws_before, &agent_old_instr).await;
    let g1_agent = assert_scheduled_owner_grant(&pool, &community, &agent, &agent_old_id).await;
    assert_eq!(g1_agent, g1);

    // 3. Remove owner (retires g1) and re-add owner (allocates fresh g2 != g1).
    relay.edit_key(&community, REMOVE, owner).await;
    relay.edit_key(&community, ADD, owner).await;

    // 4. Fresh delegated Agent WS schedule admitted under g2.
    let delegated_after = agent_evidence(&agent, owner);
    let mut agent_ws_after = relay.assert_admitted(A, &agent, &delegated_after).await;
    let (agent_fresh_id, agent_fresh_msg, agent_fresh_instr) =
        schedule_instruction(&agent, &channel, due, "ws agent after regrant");
    publish_ws(&mut agent_ws_after, &agent_fresh_instr).await;
    let g2 = assert_scheduled_owner_grant(&pool, &community, &agent, &agent_fresh_id).await;
    assert_ne!(g2, g1, "regrant must allocate a fresh grant generation");

    // 5. Wait for release worker to settle all three WS schedules.
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let mut all_terminal = true;
            for (schedule_id, signer, expected) in [
                (&self_id, owner, ("cancelled", Some("disconnected"))),
                (&agent_old_id, &agent, ("cancelled", Some("disconnected"))),
                (&agent_fresh_id, &agent, ("sent", None)),
            ] {
                let (state, reason, ended_at): (String, Option<String>, Option<i64>) =
                    sqlx::query_as(
                        "SELECT state, reason, ended_at FROM scheduled_sends
                         WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
                    )
                    .bind(community.id.as_uuid())
                    .bind(signer.public_key().as_bytes().as_slice())
                    .bind(schedule_id)
                    .fetch_one(&pool)
                    .await
                    .expect("WS schedule row");
                if state == "pending" {
                    all_terminal = false;
                } else {
                    assert_eq!(
                        (state.as_str(), reason.as_deref()),
                        expected,
                        "WS schedule {schedule_id}"
                    );
                    if schedule_id == &agent_fresh_id {
                        let published_at =
                            u64::try_from(ended_at.expect("sent timestamp")).unwrap();
                        assert!(
                            published_at >= due,
                            "relay published WS schedule before due time"
                        );
                    }
                }
            }
            if all_terminal {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("worker must settle all three WS schedules");

    // 6. Query over WebSocket REQ: only the post-regrant message was published.
    let sub_id = "ws-sched-check";
    send(
        &mut agent_ws_after,
        json!([
            "REQ",
            sub_id,
            {
                "kinds": [9],
                "#h": [channel],
                "ids": [self_msg.id, agent_old_msg.id, agent_fresh_msg.id],
            }
        ]),
    )
    .await;
    let mut published = Vec::new();
    loop {
        let frame = ws_frame(&mut agent_ws_after, |f| {
            (f[0] == "EVENT" || f[0] == "EOSE") && f[1] == sub_id
        })
        .await;
        if frame[0] == "EOSE" {
            break;
        }
        published.push(frame[2]["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        published,
        vec![agent_fresh_msg.id.to_hex()],
        "only the post-regrant WS schedule must publish"
    );
}
