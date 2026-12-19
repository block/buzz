//! Postgres-backed tests for NIP-SL privacy: a schedule instruction is read
//! only by its author and a schedule status only by the author its `p` tag
//! names, on every read path, and clients can store neither.

use buzz_core::kind::{KIND_SCHEDULE_INSTRUCTION, KIND_SCHEDULE_STATUS};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::json;
use uuid::Uuid;

use super::group_state_postgres_tests::{create_channel, edit_channel, http_auth};
use super::system_channel_postgres_tests::{
    bridge, bridge_count, bridge_ids, count, fixture, publish, req, sorted, LiveReq,
};
use crate::handlers::ingest::{ingest_event, IngestError};

fn signed(keys: &Keys, kind: u32, content: &str, tags: &[&[&str]]) -> Event {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).unwrap())
        .collect();
    EventBuilder::new(Kind::Custom(kind as u16), content)
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign")
}

/// Stored schedule events reach their author and nobody else through REQ,
/// COUNT, the bridge, search and live delivery, whether a filter names their
/// kind, mixes it with a public kind or looks them up by id. Search returns
/// them to nobody. Ingest refuses a status from a client.
/// Mutation: drop 30360 from `AUTHOR_ONLY_KINDS`, or 30361 from
/// `RESULT_GATED_KINDS` → RED (the outsider reads and receives them). Drop the
/// kind exclusion from the search query → RED on the desired-state schema
/// (search returns the instruction to its author).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn schedule_events_reach_only_their_author() {
    let f = fixture().await;
    let author = Keys::generate();
    let outsider = Keys::generate();
    let author_hex = author.public_key().to_hex();
    let schedule = Uuid::new_v4().simple().to_string();
    // Every event below carries this word, so search can match each of them.
    let word = format!("needle{}", Uuid::new_v4().simple());

    let instruction = signed(
        &author,
        KIND_SCHEDULE_INSTRUCTION,
        &word,
        &[
            &["d", &schedule],
            &["not_before", "1900000000"],
            &["generation", "1"],
        ],
    );
    let status_tags: [&[&str]; 4] = [
        &["d", &format!("{author_hex}:{schedule}")],
        &["p", &author_hex],
        &["status", "missed"],
        &["generation", "1"],
    ];
    let status = signed(
        &f.state.relay_keypair,
        KIND_SCHEDULE_STATUS,
        &word,
        &status_tags,
    );

    // Only the relay writes a status.
    let forged = signed(&author, KIND_SCHEDULE_STATUS, &word, &status_tags);
    match ingest_event(&f.state, &f.tenant, forged, http_auth(&author)).await {
        Err(IngestError::Rejected(message)) => assert_eq!(message, "restricted: relay-only kind"),
        Err(error) => panic!("expected a relay-only refusal, got {error:?}"),
        Ok(_) => panic!("expected a relay-only refusal, got an accepted event"),
    }

    // A public message by the same author, as the control.
    let channel = create_channel(&f.state, &f.tenant, &author, &[]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &author,
        channel,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the channel");
    let message = publish(&f, &author, 9, &word, &[&["h", &channel.to_string()]]).await;

    let instruction_id = instruction.id.to_hex();
    let status_id = status.id.to_hex();
    let by_id = json!({"ids": [instruction_id, status_id]});

    // Live: both readers hold a kindless id subscription, which the filter
    // gates admit, so only the fan-out gate keeps the events from the
    // outsider.
    let mut author_live = LiveReq::open(&f, &author, json!([by_id])).await;
    let mut outsider_live = LiveReq::open(&f, &outsider, json!([by_id])).await;
    assert!(author_live.history.is_empty() && outsider_live.history.is_empty());
    for event in [&instruction, &status] {
        f.state
            .db
            .insert_event(buzz_db::Scope::Home(f.tenant.community()), event)
            .await
            .expect("store the schedule event");
        crate::handlers::event::fan_out_pubsub_event(
            &f.state,
            buzz_pubsub::ChannelEvent {
                community_id: f.tenant.community(),
                topic: buzz_pubsub::EventTopic::Global,
                channel_id: None,
                event: event.clone(),
                received_at: None,
            },
        )
        .await;
        assert_eq!(author_live.next_event().await.2, event.id.to_hex());
    }
    outsider_live.assert_quiet("outsider").await;

    // History: each filter with what the author reads and what the outsider
    // reads.
    let own_instruction = json!({"kinds": [KIND_SCHEDULE_INSTRUCTION], "authors": [author_hex]});
    let own_status = json!({"kinds": [KIND_SCHEDULE_STATUS], "#p": [author_hex]});
    let mixed = json!({"kinds": [9, KIND_SCHEDULE_INSTRUCTION], "authors": [author_hex]});
    let cases = [
        (&own_instruction, vec![instruction_id.clone()], vec![]),
        (&own_status, vec![status_id.clone()], vec![]),
        (&by_id, vec![instruction_id.clone(), status_id], vec![]),
        (
            &mixed,
            vec![message.clone(), instruction_id],
            vec![message.clone()],
        ),
    ];
    for (filter, own, other) in cases {
        for (reader, who, expected) in [(&author, "author", own), (&outsider, "outsider", other)] {
            let expected = sorted(expected);
            let total = expected.len() as u64;
            assert_eq!(
                sorted(req(&f, reader, filter.clone()).await),
                expected,
                "{who}: REQ {filter}"
            );
            assert_eq!(
                count(&f, reader, filter.clone()).await,
                total,
                "{who}: COUNT {filter}"
            );
            assert_eq!(
                sorted(bridge_ids(
                    bridge(&f, reader, "/query", json!([filter])).await
                )),
                expected,
                "{who}: bridge /query {filter}"
            );
            assert_eq!(
                bridge_count(bridge(&f, reader, "/count", json!([filter])).await),
                total,
                "{who}: bridge /count {filter}"
            );
        }
    }

    // Mixed-kind `limit: 1` probe with a strictly newer hidden `kind:30360`
    // instruction: pre-LIMIT SQL pushdown must exclude the foreign author-only
    // row before `LIMIT 1`, so the outsider still receives the older visible
    // public message instead of an empty page that would leak existence/time.
    let newer_schedule = Uuid::new_v4().simple().to_string();
    let newer_instruction =
        nostr::EventBuilder::new(Kind::Custom(KIND_SCHEDULE_INSTRUCTION as u16), &word)
            .tags([
                Tag::parse(["d", &newer_schedule]).expect("d tag"),
                Tag::parse(["not_before", "1900000000"]).expect("not_before tag"),
                Tag::parse(["generation", "1"]).expect("generation tag"),
            ])
            .custom_created_at(nostr::Timestamp::from(
                nostr::Timestamp::now().as_secs() + 60,
            ))
            .sign_with_keys(&author)
            .expect("sign newer instruction");
    f.state
        .db
        .insert_event(
            buzz_db::Scope::Home(f.tenant.community()),
            &newer_instruction,
        )
        .await
        .expect("store newer instruction");
    let mixed_limit_one =
        json!({"kinds": [9, KIND_SCHEDULE_INSTRUCTION], "authors": [author_hex], "limit": 1});
    assert_eq!(
        req(&f, &outsider, mixed_limit_one.clone()).await,
        vec![message.clone()],
        "outsider REQ with limit:1 must return the older public message, not an empty page"
    );
    assert_eq!(
        bridge_ids(bridge(&f, &outsider, "/query", json!([mixed_limit_one])).await),
        vec![message.clone()],
        "outsider /query with limit:1 must return the older public message, not an empty page"
    );

    // Search finds the public message and neither schedule event, even for
    // their author.
    for (filter, expected) in [
        (&own_instruction, vec![]),
        (&own_status, vec![]),
        (&mixed, vec![message]),
    ] {
        let mut filter = filter.clone();
        filter["search"] = json!(word);
        for (reader, who) in [(&author, "author"), (&outsider, "outsider")] {
            assert_eq!(
                req(&f, reader, filter.clone()).await,
                expected,
                "{who}: NIP-50 search {filter}"
            );
            assert_eq!(
                bridge_ids(bridge(&f, reader, "/query", json!([filter])).await),
                expected,
                "{who}: bridge search {filter}"
            );
        }
    }
}

/// NIP-09 `kind:5` deletion requests targeting a stored `kind:30360`
/// instruction or relay-signed `kind:30361` status (by `e` or `a` tag, with or
/// without a `k` tag, from either the author or an agent's owning human) are
/// rejected with `DELETION_TARGET_DENIED`, never leak existence/kind through
/// privacy-tag diagnostics, leave both stored events live, and persist no
/// `kind:5` event.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn nip09_deletion_refuses_schedule_instructions_and_statuses() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent = Keys::generate();
    let agent_hex = agent.public_key().to_hex();
    let relay_hex = f.state.relay_keypair.public_key().to_hex();
    let schedule = Uuid::new_v4().simple().to_string();

    // Link agent to owner so `is_agent_owner` is true on this community.
    for keys in [&owner, &agent] {
        f.state
            .db
            .ensure_user(
                buzz_db::Scope::Home(f.tenant.community()),
                keys.public_key().as_bytes(),
            )
            .await
            .expect("ensure user");
    }
    f.state
        .db
        .set_agent_owner(
            buzz_db::Scope::Home(f.tenant.community()),
            &agent.public_key().to_bytes(),
            &owner.public_key().to_bytes(),
        )
        .await
        .expect("link agent owner");

    let instruction = signed(
        &agent,
        KIND_SCHEDULE_INSTRUCTION,
        "{}",
        &[
            &["d", &schedule],
            &["not_before", "1900000000"],
            &["generation", "1"],
        ],
    );
    let status = signed(
        &f.state.relay_keypair,
        KIND_SCHEDULE_STATUS,
        "",
        &[
            &["d", &format!("{agent_hex}:{schedule}")],
            &["p", &agent_hex],
            &["status", "missed"],
            &["generation", "1"],
        ],
    );

    f.state
        .db
        .insert_event(buzz_db::Scope::Home(f.tenant.community()), &instruction)
        .await
        .expect("store instruction");
    f.state
        .db
        .insert_event(buzz_db::Scope::Home(f.tenant.community()), &status)
        .await
        .expect("store status");

    let instr_id = instruction.id.to_hex();
    let status_id = status.id.to_hex();
    let instr_a = format!("{KIND_SCHEDULE_INSTRUCTION}:{agent_hex}:{schedule}");
    let status_a = format!("{KIND_SCHEDULE_STATUS}:{relay_hex}:{agent_hex}:{schedule}");

    let cases: [(&str, Vec<Vec<&str>>); 8] = [
        (
            "30360 e-tag with k",
            vec![vec!["e", &instr_id], vec!["k", "30360"]],
        ),
        ("30360 e-tag without k", vec![vec!["e", &instr_id]]),
        (
            "30360 a-tag with k",
            vec![vec!["a", &instr_a], vec!["k", "30360"]],
        ),
        ("30360 a-tag without k", vec![vec!["a", &instr_a]]),
        (
            "30361 e-tag with k",
            vec![vec!["e", &status_id], vec!["k", "30361"]],
        ),
        ("30361 e-tag without k", vec![vec!["e", &status_id]]),
        (
            "30361 a-tag with k",
            vec![vec!["a", &status_a], vec!["k", "30361"]],
        ),
        ("30361 a-tag without k", vec![vec!["a", &status_a]]),
    ];

    for (actor, who) in [(&agent, "author"), (&owner, "agent_owner")] {
        for (label, tags) in &cases {
            let tag_slices: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
            let del = signed(actor, buzz_core::kind::KIND_DELETION, "", &tag_slices);
            let del_id = del.id;
            match ingest_event(&f.state, &f.tenant, del, http_auth(actor)).await {
                Err(IngestError::Rejected(msg)) => {
                    assert!(
                        msg.contains(crate::handlers::side_effects::DELETION_TARGET_DENIED),
                        "{who} {label}: expected DELETION_TARGET_DENIED, got {msg:?}"
                    );
                }
                Err(other) => panic!("{who} {label}: expected Rejected, got {other:?}"),
                Ok(_) => panic!("{who} {label}: expected refusal, got accepted"),
            }
            assert!(
                f.state
                    .db
                    .get_event_by_id_for_event_write(
                        buzz_db::Scope::Community(f.tenant.community()),
                        del_id.as_bytes(),
                    )
                    .await
                    .expect("lookup kind:5")
                    .is_none(),
                "{who} {label}: refused kind:5 must not be stored"
            );
        }
    }

    // Both stored NIP-SL events remain live and readable by the author.
    assert_eq!(
        sorted(req(&f, &agent, json!({ "ids": [&instr_id, &status_id] })).await),
        sorted(vec![instr_id, status_id]),
    );
}
