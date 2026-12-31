//! Postgres-backed tests for NIP-SL release: sending due schedules through
//! ingest, and ending the ones that cannot be sent.

use std::sync::Arc;

use buzz_auth::LimitType;
use buzz_core::kind::{KIND_DM_OPEN, KIND_SCHEDULE_STATUS};
use buzz_db::channel::MemberRole;
use buzz_db::event::EventQuery;
use buzz_db::scheduled_send::PendingSchedule;
use nostr::{Event, Keys};
use serde_json::json;
use uuid::Uuid;

use super::group_state_postgres_tests::{create_channel, edit_channel, http_auth, make_group};
use super::scheduled_release::{release, run_pass};
use super::scheduled_send::{ACCEPTING_FLAG, RELEASE_WINDOW};
use super::scheduled_send_postgres_tests::{bench, bench_with, new_address, signed, switch, Bench};
use super::system_channel_postgres_tests::{publish, req, sorted, LiveReq};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

/// A kind 9 by the bench author for `channel`, dated `at`.
fn note(b: &Bench, channel: Uuid, at: i64, text: &str, extra: &[&[&str]]) -> Event {
    let channel = channel.to_string();
    let here = ["h", channel.as_str()];
    let mut tags: Vec<&[&str]> = vec![&here];
    tags.extend(extra);
    signed(&b.author, 9, at, &tags, text)
}

/// Generation `generation` of `address`, sending `message` at its own time.
fn instruction(b: &Bench, address: &str, generation: u32, message: &Event) -> Event {
    let plaintext = serde_json::to_string(message).expect("message json");
    let due = message.created_at.as_secs() as i64;
    let created_at = b.now + i64::from(generation) - 1;
    b.sealed(address, generation, due, created_at, &plaintext)
}

/// Schedule `message` at a new address and return the address.
async fn schedule(b: &Bench, message: &Event) -> String {
    let address = new_address();
    let accepted = b.submit(&instruction(b, &address, 1, message)).await;
    assert_eq!(accepted, Ok(String::new()));
    address
}

/// Submit an instruction through `ingest_event_with_deferred_admission` with
/// explicit deferred admission metadata (NIP-OA or NIP-FI).
async fn submit_with_deferred(
    b: &Bench,
    event: &Event,
    deferred: Option<crate::handlers::ingest::DeferredActionAdmission>,
) {
    let auth = crate::handlers::ingest::IngestAuth::Http {
        pubkey: b.author.public_key(),
        scopes: buzz_auth::Scope::all_non_admin(),
        auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
        issuer: None,
    };
    let result = crate::handlers::ingest::ingest_event_with_deferred_admission(
        &b.f.state,
        &b.f.tenant,
        event.clone(),
        auth,
        deferred,
    )
    .await
    .expect("deferred instruction accepted");
    assert!(result.accepted, "not accepted: {}", result.message);
}

/// Schedule `message` at a new address using explicit deferred admission metadata.
async fn schedule_with_deferred(
    b: &Bench,
    message: &Event,
    deferred: Option<crate::handlers::ingest::DeferredActionAdmission>,
) -> String {
    let address = new_address();
    submit_with_deferred(b, &instruction(b, &address, 1, message), deferred).await;
    address
}

/// One pass of the release loop at `now`.
async fn pass(state: &Arc<AppState>, now: i64) {
    let _ = run_pass(state, &move || now, false)
        .await
        .expect("release pass");
}

/// Clone `state` with a mutated config for single-test gating checks.
fn with_config(
    state: &Arc<AppState>,
    mutate: impl FnOnce(&mut crate::config::Config),
) -> Arc<AppState> {
    let mut cfg = (*state.config).clone();
    mutate(&mut cfg);
    let mut cloned = (**state).clone();
    cloned.config = Arc::new(cfg);
    Arc::new(cloned)
}

/// Load the due schedule row for `address` at `at`.
async fn due_row(b: &Bench, address: &str, at: i64) -> buzz_db::scheduled_send::DueSchedule {
    b.f.state
        .db
        .due_schedules(at, None, 100)
        .await
        .expect("due schedules")
        .into_iter()
        .find(|r| r.community_id == b.f.tenant.community() && r.schedule_id == address)
        .expect("scheduled row is due")
}

/// How the schedule at `address` ended, from its stored status: the status,
/// then the message a `sent` status names or the reason of another.
async fn outcome(b: &Bench, address: &str) -> Option<String> {
    let statuses =
        b.f.state
            .db
            .query_events(
                buzz_db::Scope::Community(b.f.tenant.community()),
                &EventQuery {
                    kinds: Some(vec![KIND_SCHEDULE_STATUS as i32]),
                    d_tag: Some(format!("{}:{address}", b.author.public_key().to_hex())),
                    limit: Some(1),
                    ..EventQuery::for_community(b.f.tenant.community())
                },
            )
            .await
            .expect("query statuses");
    let status = &statuses.first()?.event;
    let tag = |name: &str| {
        status
            .tags
            .iter()
            .map(|tag| tag.as_slice())
            .find(|tag| tag[0] == name)
            .map(|tag| tag[1].clone())
    };
    let detail = tag("e").or_else(|| tag("reason"));
    Some(
        [tag("status"), detail]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(":"),
    )
}

fn sent(message: &Event) -> Option<String> {
    Some(format!("sent:{}", message.id.to_hex()))
}

/// The ids of `messages` that are stored, sorted.
async fn stored(b: &Bench, messages: &[&Event]) -> Vec<String> {
    let ids: Vec<String> = messages.iter().map(|m| m.id.to_hex()).collect();
    sorted(req(&b.f, &b.author, json!({"kinds": [9], "ids": ids})).await)
}

/// A message is never reported as failed once it was delivered, even when
/// a group it mentions stops taking mentions after it committed: a live
/// retry of the stored message answers as a duplicate, and its schedule's
/// release ends as sent without storing or delivering it again. A message
/// that was never stored is still refused at release.
/// A soft-deleted message counts as stored (its row still conflicts on
/// insert); one erased before its release has no row, so the release
/// transaction keeps the refusal rather than posting it again.
/// Mutation: drop the stored-message check after a group refusal, skip
/// soft-deleted rows, or let a release insert after a refusal → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_stored_group_mention_is_not_refused_after_the_group_stops_taking_mentions() {
    let b = bench_with(|state, _| {
        let mut config = (*state.config).clone();
        config.mentionable_groups = true;
        state.config = Arc::new(config);
    })
    .await;
    let state = &b.f.state;
    let team = make_group(state, &b.f.tenant, &b.author, &[]).await;
    edit_channel(
        state,
        &b.f.tenant,
        &b.author,
        team,
        &[&["mentionable", "true"]],
    )
    .await
    .expect("mentionable");
    let g = team.to_string();
    let by_hand = note(&b, b.channel, b.now - 30, "sent by hand", &[&["g", &g]]);
    let by_hand_address = schedule(&b, &by_hand).await;
    let never = note(&b, b.channel, b.now - 30, "never stored", &[&["g", &g]]);
    let never_address = schedule(&b, &never).await;
    let deleted = note(
        &b,
        b.channel,
        b.now - 30,
        "sent then deleted",
        &[&["g", &g]],
    );
    let deleted_address = schedule(&b, &deleted).await;
    let erased = note(&b, b.channel, b.now - 30, "sent then erased", &[&["g", &g]]);
    let erased_address = schedule(&b, &erased).await;
    assert_eq!(b.submit(&by_hand).await, Ok(String::new()));
    assert_eq!(b.submit(&deleted).await, Ok(String::new()));
    assert_eq!(b.submit(&erased).await, Ok(String::new()));
    // Soft-deleted: the row stays and still conflicts on insert.
    let removal = signed(
        &b.author,
        5,
        b.now,
        &[&["e", &deleted.id.to_hex()], &["h", &b.channel.to_string()]],
        "",
    );
    assert_eq!(b.submit(&removal).await, Ok(String::new()));
    // Erased by cleanup after it was sent: no row is left at release.
    sqlx::query("DELETE FROM events WHERE community_id = $1 AND id = $2")
        .bind(b.f.tenant.community().as_uuid())
        .bind(erased.id.as_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("erase");
    edit_channel(
        state,
        &b.f.tenant,
        &b.author,
        team,
        &[&["mentionable", "false"]],
    )
    .await
    .expect("no longer mentionable");

    // The client lost the OK and sends the same message again, deleted or not.
    assert_eq!(b.submit(&by_hand).await, Ok("duplicate:".to_string()));
    assert_eq!(b.submit(&deleted).await, Ok("duplicate:".to_string()));
    // A message that was never stored is refused.
    assert!(b.submit(&never).await.is_err(), "an unstored message");

    pass(state, b.now).await;
    assert_eq!(outcome(&b, &by_hand_address).await, sent(&by_hand));
    assert_eq!(outcome(&b, &deleted_address).await, sent(&deleted));
    for (message, address) in [(&never, &never_address), (&erased, &erased_address)] {
        let ended = outcome(&b, address).await;
        assert!(
            ended.is_some() && ended != sent(message),
            "a message with no stored row is not sent at release: {ended:?}"
        );
    }
    // Nothing was stored again: not the deleted one, not the erased one.
    assert_eq!(
        stored(&b, &[&by_hand, &never, &deleted, &erased]).await,
        vec![by_hand.id.to_hex()]
    );
}

/// An instruction is a home row. A schedule whose instruction id resolves to
/// a row in a channel finds no instruction at release, so nothing is sent,
/// while a schedule with a home instruction in the same pass is.
/// Mutation: look the instruction up with `Scope::Community` → RED (the
/// channel row is found and the message is sent).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_release_finds_its_instruction_only_at_home() {
    let b = bench().await;
    let (state, community) = (&b.f.state, b.f.tenant.community());
    let due = b.now + 3600;
    let healthy = note(&b, b.channel, due, "home instruction", &[]);
    let moved = note(&b, b.channel, due, "channel instruction", &[]);
    let healthy_address = schedule(&b, &healthy).await;
    let moved_address = schedule(&b, &moved).await;
    let row = due_row(&b, &moved_address, due).await;
    sqlx::query("UPDATE events SET channel_id = $3 WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(&row.instruction_id)
        .bind(b.channel)
        .execute(state.db.pool())
        .await
        .expect("put the instruction in a channel");

    pass(state, due).await;

    assert_eq!(outcome(&b, &healthy_address).await, sent(&healthy));
    assert_eq!(stored(&b, &[&moved]).await, Vec::<String>::new());
    assert_eq!(outcome(&b, &moved_address).await, None);
}

/// Sending at the release time: a channel message, a thread reply and a DM
/// are stored and delivered once with their statuses, and a message that is
/// already stored ends its schedule as sent.
/// Mutation: release ahead of `not_before` → RED (stored before its time).
/// Commit the message without ending the schedule → RED (no status, and the
/// later pass sends again). Skip ordinary delivery after the store → RED (no
/// live message).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_due_schedule_is_sent_once_at_its_time() {
    let b = bench().await;
    let (state, community) = (&b.f.state, b.f.tenant.community());
    let due = b.now + 3600;

    let by_hand = note(&b, b.channel, b.now - 30, "sent by hand first", &[]);
    let by_hand_address = schedule(&b, &by_hand).await;
    assert_eq!(b.submit(&by_hand).await, Ok(String::new()));
    pass(state, b.now).await;
    assert_eq!(outcome(&b, &by_hand_address).await, sent(&by_hand));

    let root = publish(
        &b.f,
        &b.author,
        9,
        "root",
        &[&["h", &b.channel.to_string()]],
    )
    .await;
    let peer = Keys::generate();
    let opened = signed(
        &b.author,
        KIND_DM_OPEN,
        b.now,
        &[&["p", &peer.public_key().to_hex()]],
        "",
    );
    let opened = ingest_event(state, &b.f.tenant, opened, http_auth(&b.author))
        .await
        .expect("open the DM");
    let response = opened.message.strip_prefix("response:").expect("response");
    let response: serde_json::Value = serde_json::from_str(response).expect("response json");
    let dm: Uuid = response["channel_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("DM id");

    let messages = [
        note(&b, b.channel, due, "to the channel", &[]),
        note(
            &b,
            b.channel,
            due,
            "to the thread",
            &[&["e", &root, "", "reply"]],
        ),
        note(&b, dm, due, "to the DM", &[]),
    ];
    let all: Vec<&Event> = messages.iter().collect();
    let ids = sorted(messages.iter().map(|m| m.id.to_hex()).collect());
    let mut addresses = Vec::new();
    for message in &messages {
        addresses.push(schedule(&b, message).await);
    }
    let author = b.author.public_key().to_hex();
    let filters = json!([
        {"kinds": [9], "#h": [b.channel.to_string(), dm.to_string()]},
        {"kinds": [KIND_SCHEDULE_STATUS], "#p": [author]},
    ]);
    let mut live = LiveReq::open(&b.f, &b.author, filters).await;

    pass(state, due - 1).await;
    assert!(stored(&b, &all).await.is_empty());
    live.assert_quiet("author").await;

    pass(state, due).await;
    let (mut delivered, mut statuses) = (Vec::new(), 0);
    for _ in 0..2 * messages.len() {
        match live.next_event().await {
            (9, _, id) => delivered.push(id),
            (kind, _, _) => {
                assert_eq!(u32::from(kind), KIND_SCHEDULE_STATUS);
                statuses += 1;
            }
        }
    }
    assert_eq!((sorted(delivered), statuses), (ids.clone(), messages.len()));
    assert_eq!(stored(&b, &all).await, ids);
    for (address, message) in addresses.iter().zip(&messages) {
        assert_eq!(outcome(&b, address).await, sent(message));
    }
    assert!(b.instructions().await.is_empty());
    let in_dm = json!({"kinds": [9], "#h": [dm.to_string()]});
    assert_eq!(req(&b.f, &peer, in_dm).await, [messages[2].id.to_hex()]);
    let replies = state
        .db
        .get_thread_metadata_by_event(
            buzz_db::Scope::Community(community),
            &hex::decode(&root).expect("root id"),
        )
        .await
        .expect("thread metadata")
        .map(|thread| thread.reply_count);
    assert_eq!(replies, Some(1));

    pass(state, due + 1).await;
    live.assert_quiet("author").await;
}

/// Releasing a scheduled message does not read its channel or thread for its
/// author on `/buzz/v1`: both stay unread from the position they had. A live
/// post by the author reads them.
/// Mutation: end the schedule without `activity::released` → RED (the release
/// moves both positions).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_release_does_not_read_the_conversation_for_its_author() {
    buzz_db::activity::set_writer_enabled(true);
    let b = bench().await;
    let (state, channel) = (&b.f.state, b.channel.to_string());
    let peer = Keys::generate();
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(b.f.tenant.community(), b.channel),
            &peer.public_key().to_bytes(),
            MemberRole::Member,
            Some(&b.author.public_key().to_bytes()),
        )
        .await
        .expect("add the peer");
    let here = ["h", channel.as_str()];
    // `(id, unread, id read through)` of the author's conversation and thread.
    let rows = || async {
        assert!(buzz_db::activity::flush_pending(std::time::Duration::from_secs(5)).await);
        let page = state
            .db
            .activity(
                b.f.tenant.community(),
                &b.author.public_key(),
                buzz_db::personal_read::DEFAULT_RETENTION_SECONDS,
                &buzz_db::activity::Query {
                    kinds: buzz_db::activity::RowKind::LIST.to_vec(),
                    select: buzz_db::activity::Select::Page {
                        before: None,
                        limit: 10,
                    },
                },
            )
            .await
            .expect("read activity");
        let mut rows: Vec<(String, bool, Option<String>)> = page
            .rows
            .into_iter()
            .map(|row| {
                let read = row.anchor.and_then(|anchor| anchor.read_through);
                (row.id, row.unread, read.and_then(|read| read.id))
            })
            .collect();
        rows.sort();
        rows
    };
    let expect = |unread: bool, root: &str, channel_at: &str, thread_at: &str| {
        let mut rows = vec![
            (channel.clone(), unread, Some(channel_at.to_owned())),
            (root.to_owned(), unread, Some(thread_at.to_owned())),
        ];
        rows.sort();
        rows
    };

    rows().await; // Starts the author's account.
    let root = publish(&b.f, &b.author, 9, "root", &[&here]).await;
    let in_thread = ["e", root.as_str(), "", "reply"];
    let detail = publish(&b.f, &b.author, 9, "a detail", &[&here, &in_thread]).await;
    let due = b.now + 60;
    for message in [
        note(&b, b.channel, due, "good morning", &[]),
        note(&b, b.channel, due, "and a reply", &[&in_thread]),
    ] {
        schedule(&b, &message).await;
    }
    publish(&b.f, &peer, 9, "while you were away", &[&here]).await;
    publish(&b.f, &peer, 9, "an answer", &[&here, &in_thread]).await;
    assert_eq!(rows().await, expect(true, &root, &root, &detail));

    pass(state, due).await;
    let sent = json!({"kinds": [9], "#h": [channel], "authors": [b.author.public_key().to_hex()]});
    assert_eq!(req(&b.f, &b.author, sent).await.len(), 4, "both were sent");
    assert_eq!(rows().await, expect(true, &root, &root, &detail));

    let live = publish(&b.f, &b.author, 9, "I am back", &[&here]).await;
    let reply = publish(&b.f, &b.author, 9, "reading this", &[&here, &in_thread]).await;
    assert_eq!(rows().await, expect(false, &root, &live, &reply));
}

/// A cancel or an edit races the release of its schedule on another process:
/// either the change is accepted and the message is never sent, or the
/// message is sent and the change is refused.
/// Mutation: end the schedule as sent without the pending-generation
/// condition → RED (an accepted cancel and a sent message together). Fail
/// a schedule whose instruction this process cannot open → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_change_and_a_release_cannot_both_win() {
    let b = bench().await;
    let mut other_process = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("a second relay state");
    switch(&mut other_process, &b.switches);
    let (due, moved) = (b.now + 3600, b.now + 7200);
    {
        let other = Arc::get_mut(&mut other_process).expect("the test owns its state");
        other.relay_keypair = b.f.state.relay_keypair.clone();
        let mut cfg = (*other.config).clone();
        cfg.relay_private_key = b.f.state.config.relay_private_key.clone();
        other.config = Arc::new(cfg);
    }

    // Concurrent cross-process cancel-vs-release race: at most one wins.
    let message = note(&b, b.channel, due, "race", &[]);
    let address = schedule(&b, &message).await;
    let cancel = b.cancel(&address, 2, b.now + 1);
    let at_due = move || due;
    let (released, changed) =
        tokio::join!(run_pass(&other_process, &at_due, false), b.submit(&cancel));
    released.expect("release pass");
    let was_sent = !stored(&b, &[&message]).await.is_empty();
    match changed {
        Ok(_) => assert!(!was_sent, "cancelled and sent"),
        Err(refusal) => {
            assert_eq!(refusal, "invalid: send ended");
            assert!(was_sent, "refused and not sent");
        }
    }
    assert_eq!(outcome(&b, &address).await == sent(&message), was_sent);

    // In order: a cancel keeps the message unsent, and an edit moves it.
    let cancelled = note(&b, b.channel, due, "cancelled", &[]);
    let address = schedule(&b, &cancelled).await;
    assert_eq!(
        b.submit(&b.cancel(&address, 2, b.now + 1)).await,
        Ok(String::new())
    );
    let first = note(&b, b.channel, due, "first text", &[]);
    let second = note(&b, b.channel, moved, "second text", &[]);
    let edited = schedule(&b, &first).await;
    assert_eq!(
        b.submit(&instruction(&b, &edited, 2, &second)).await,
        Ok(String::new())
    );
    pass(&other_process, due).await;
    assert!(stored(&b, &[&cancelled, &first, &second]).await.is_empty());
    assert_eq!(outcome(&b, &address).await, None);
    pass(&other_process, moved).await;
    assert_eq!(
        stored(&b, &[&cancelled, &first, &second]).await,
        [second.id.to_hex()]
    );
    assert_eq!(outcome(&b, &edited).await, sent(&second));

    // Two releases racing after a claim hold lapses must post once and emit one status.
    let race_msg = note(&b, b.channel, b.now + 86_400, "race after hold lapse", &[]);
    let race_addr = schedule(&b, &race_msg).await;
    let author_bytes = b.author.public_key().to_bytes();
    let sched = PendingSchedule {
        author: &author_bytes,
        schedule_id: &race_addr,
        generation: 1,
    };
    let race_due = b.now + 86_400;
    assert!(b
        .f
        .state
        .db
        .claim_schedule(b.f.tenant.community(), &sched, race_due, race_due + 5)
        .await
        .unwrap());
    assert!(b
        .f
        .state
        .db
        .claim_schedule(b.f.tenant.community(), &sched, race_due + 10, race_due + 20)
        .await
        .unwrap());
    let mk_rel = |ts| super::scheduled_release::Release {
        schedule: sched,
        due_nip_fi: None,
        now: ts,
        clock: None,
        window_expired: std::sync::atomic::AtomicBool::new(false),
        committed_status: std::sync::Mutex::new(None),
    };
    let (rel_a, rel_b) = (mk_rel(race_due + 10), mk_rel(race_due + 11));
    let (res_a, res_b) = tokio::join!(
        super::ingest::release_scheduled_message(&b.f.state, &b.f.tenant, race_msg.clone(), &rel_a),
        super::ingest::release_scheduled_message(&b.f.state, &b.f.tenant, race_msg.clone(), &rel_b),
    );
    assert_ne!(
        res_a.unwrap().accepted,
        res_b.unwrap().accepted,
        "exactly one racer wins"
    );
    assert_eq!(stored(&b, &[&race_msg]).await, vec![race_msg.id.to_hex()]);
    let race_statuses =
        b.f.state
            .db
            .query_events(
                buzz_db::Scope::Community(b.f.tenant.community()),
                &EventQuery {
                    kinds: Some(vec![KIND_SCHEDULE_STATUS as i32]),
                    d_tag: Some(format!("{}:{race_addr}", b.author.public_key().to_hex())),
                    limit: Some(10),
                    ..EventQuery::for_community(b.f.tenant.community())
                },
            )
            .await
            .expect("query race statuses");
    assert_eq!(
        race_statuses.len(),
        1,
        "only one sent status must be stored after racing releases"
    );
    assert_eq!(outcome(&b, &race_addr).await, sent(&race_msg));
}

/// What stops a send at release decides how the schedule ends, and nothing
/// is sent: an archived channel, a lost membership, a deleted channel, a
/// timeout and a ban. Deleting a channel by command cancels its schedules
/// at once.
/// Mutation: answer every refusal with the general reason → RED. Cancel only
/// the released schedule on a ban or a deleted channel → RED (the later
/// schedule stays pending).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_schedule_that_cannot_be_sent_ends_with_its_reason() {
    let b = bench().await;
    let (state, tenant, community) = (&b.f.state, &b.f.tenant, b.f.tenant.community());
    let author = b.author.public_key().to_bytes();
    let host = Keys::generate();
    let moderator = host.public_key().to_bytes();
    let (due, far) = (b.now + 3600, b.now + 86400);

    let archived = create_channel(state, tenant, &b.author, &[]).await;
    let deleted = create_channel(state, tenant, &b.author, &[]).await;
    let deleted_by_command = create_channel(state, tenant, &b.author, &[]).await;
    let left = create_channel(state, tenant, &host, &[&["visibility", "private"]]).await;
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, left),
            &author,
            MemberRole::Member,
            Some(&moderator),
        )
        .await
        .expect("join");
    state.invalidate_membership(tenant, left, &author);

    let mut messages = Vec::new();
    let mut plan = |channel: Uuid, at: i64, text: &str| {
        messages.push(note(&b, channel, at, text, &[]));
        messages.len() - 1
    };
    let in_archived = plan(archived, due, "archived");
    let in_left = plan(left, due, "left");
    let in_deleted = [plan(deleted, due, "deleted"), plan(deleted, far, "deleted")];
    let at_deletion = plan(deleted_by_command, far, "deleted by command");
    let timed_out = plan(b.channel, due + 60, "timed out");
    let banned = [
        plan(b.channel, due + 120, "banned"),
        plan(b.channel, far, "banned"),
    ];
    let mut addresses = Vec::new();
    for message in &messages {
        addresses.push(schedule(&b, message).await);
    }
    let ended = |index: usize| outcome(&b, &addresses[index]);
    let reason = |text: &str| Some(text.to_string());

    state
        .db
        .archive_channel(buzz_db::Scope::Channel(community, archived))
        .await
        .expect("archive");
    state
        .db
        .remove_member(buzz_db::Scope::Channel(community, left), &author, &author)
        .await
        .expect("leave");
    state.invalidate_membership(tenant, left, &author);
    let gone = deleted_by_command.to_string();
    publish(&b.f, &b.author, 9008, "", &[&["h", &gone]]).await;
    // Warm `membership_cache` for `deleted` AFTER `publish(9008)` invalidated
    // the community cache, then delete `deleted` directly without cancelling
    // its schedules or invalidating the cache. Release-time `check_channel_membership`
    // must classify `DbError::ChannelNotFound` as a permanent refusal (yielding
    // `cancelled:channel_deleted`), not a transient `error:` deferral.
    assert!(state
        .is_member_cached(community, deleted, &author)
        .await
        .expect("warm stale membership cache"));
    sqlx::query("UPDATE channels SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(deleted)
        .execute(state.db.pool())
        .await
        .expect("delete the channel without cancelling");
    // Publish with a slightly lagging pod clock (`b.now - 5`) and verify the
    // signed `kind:30361` status still satisfies `created_at >= ended_at`.
    let cancelled_ended_at: i64 = sqlx::query_scalar(
        "SELECT ended_at FROM scheduled_sends WHERE community_id = $1 AND schedule_id = $2",
    )
    .bind(community.as_uuid())
    .bind(&addresses[at_deletion])
    .fetch_one(state.db.pool())
    .await
    .expect("ended_at");
    pass(state, b.now - 5).await;
    assert_eq!(
        ended(at_deletion).await,
        reason("cancelled:channel_deleted")
    );
    let status_created_at: i64 = sqlx::query_scalar(
        "SELECT status_created_at FROM scheduled_sends WHERE community_id = $1 AND schedule_id = $2",
    )
    .bind(community.as_uuid())
    .bind(&addresses[at_deletion])
    .fetch_one(state.db.pool())
    .await
    .expect("status_created_at");
    assert!(
        status_created_at >= cancelled_ended_at,
        "NIP-SL §Status requires status created_at ({status_created_at}) >= ended_at ({cancelled_ended_at})"
    );
    for index in in_deleted {
        assert_eq!(ended(index).await, None);
    }
    pass(state, due).await;
    assert_eq!(ended(in_archived).await, reason("failed:archived"));
    assert_eq!(ended(in_left).await, reason("failed:not_permitted"));
    for index in in_deleted {
        assert_eq!(ended(index).await, reason("cancelled:channel_deleted"));
    }
    for index in [timed_out, banned[0], banned[1]] {
        assert_eq!(ended(index).await, None);
    }

    let muted_until = chrono::Utc::now() + chrono::Duration::hours(1);
    state
        .db
        .timeout_community_member(
            buzz_db::Scope::Home(community),
            &author,
            &moderator,
            muted_until,
            None,
        )
        .await
        .expect("time out the author");
    state.invalidate_restrictions(tenant);
    pass(state, due + 60).await;
    assert_eq!(ended(timed_out).await, reason("failed:restricted"));

    // The timeout left the author's row; a ban set on it cancels nothing.
    let banned_rows = sqlx::query(
        "UPDATE community_bans SET banned = true WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community.as_uuid())
    .bind(author.as_slice())
    .execute(state.db.pool())
    .await
    .expect("store a ban that cancelled nothing")
    .rows_affected();
    assert_eq!(banned_rows, 1);
    state.invalidate_restrictions(tenant);
    pass(state, due + 120).await;
    for index in banned {
        assert_eq!(ended(index).await, reason("cancelled:banned"));
    }

    let all: Vec<&Event> = messages.iter().collect();
    assert!(stored(&b, &all).await.is_empty());
}

/// A release waits while the community switch is off, while another process
/// holds the schedule and while its author is over the message rate limit, and
/// a schedule that waits past its window is missed.
/// Mutation: release a schedule another process holds → RED (sent under
/// the hold). Skip the author's rate limit → RED (sent over the limit). Release
/// after the window → RED (sent instead of missed).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_release_waits_for_its_turn_and_not_past_its_window() {
    let b = bench().await;
    let (state, community) = (&b.f.state, b.f.tenant.community());
    let author = b.author.public_key().to_bytes();
    let window = RELEASE_WINDOW;

    let early = b.now + 100;
    let unreleased = note(&b, b.channel, early, "never released", &[]);
    let address = schedule(&b, &unreleased).await;
    b.switches.set(ACCEPTING_FLAG, false);
    pass(state, early + window).await;
    assert_eq!(outcome(&b, &address).await, None);
    pass(state, early + window + 1).await;
    assert_eq!(outcome(&b, &address).await, Some("missed".into()));
    b.switches.set(ACCEPTING_FLAG, true);

    // A backoff hold (`claimed_until`) defers release until it lapses, and then
    // the next pass sends the schedule.
    let due = b.now + 3600;
    let held = note(&b, b.channel, due, "held", &[]);
    let address = schedule(&b, &held).await;
    let pending = PendingSchedule {
        author: &author,
        schedule_id: &address,
        generation: 1,
    };
    let claimed = state
        .db
        .claim_schedule(community, &pending, due, due + 30)
        .await
        .expect("claim");
    assert!(claimed);
    pass(state, due + 29).await;
    assert!(stored(&b, &[&held]).await.is_empty());
    pass(state, due + 30).await;
    assert_eq!(outcome(&b, &address).await, sent(&held));

    let waiting = note(&b, b.channel, due, "over the limit", &[]);
    let address = schedule(&b, &waiting).await;
    let per_minute = crate::settings::HUMAN_MESSAGES_PER_MIN.default;
    for now in [due + 31, due + window] {
        while crate::admission::check_principal(
            state.admission_rate_limiter.as_ref(),
            &b.f.tenant,
            &b.author.public_key(),
            LimitType::Messages,
            60,
            per_minute,
        )
        .await
        .is_ok()
        {}
        pass(state, now).await;
        assert_eq!(outcome(&b, &address).await, None);
    }
    pass(state, due + window + 1).await;
    assert_eq!(outcome(&b, &address).await, Some("missed".into()));
    assert!(stored(&b, &[&unreleased, &waiting]).await.is_empty());
}

/// An agent's schedule is sent like its owner's, and a ban of the owner
/// cancels the agent's schedules with the ban.
/// Mutation: record the ban without cancelling → RED (no status until a
/// release).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_agents_schedule_is_sent_and_ends_with_its_owners_ban() {
    let mut b = bench().await;
    let owner = std::mem::replace(&mut b.author, Keys::generate());
    let (state, community) = (&b.f.state, b.f.tenant.community());
    let (agent, owner) = (
        b.author.public_key().to_bytes(),
        owner.public_key().to_bytes(),
    );
    for user in [&agent, &owner] {
        state
            .db
            .ensure_user(buzz_db::Scope::Home(community), user)
            .await
            .expect("user");
    }
    let owned = state
        .db
        .set_agent_owner(buzz_db::Scope::Home(community), &agent, &owner)
        .await
        .expect("set the owner");
    assert!(owned);
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, b.channel),
            &agent,
            MemberRole::Member,
            None,
        )
        .await
        .expect("join");
    state.invalidate_membership(&b.f.tenant, b.channel, &agent);

    let due = b.now + 3600;
    let first = note(&b, b.channel, due, "from the agent", &[]);
    let second = note(&b, b.channel, due + 60, "after the ban", &[]);
    let later = note(&b, b.channel, b.now + 86400, "long after the ban", &[]);
    let first_address = schedule(&b, &first).await;
    let cancelled = [schedule(&b, &second).await, schedule(&b, &later).await];

    pass(state, due).await;
    assert_eq!(outcome(&b, &first_address).await, sent(&first));
    state
        .db
        .ban_community_member(buzz_db::Scope::Home(community), &owner, &owner, None, None)
        .await
        .expect("ban the owner");
    pass(state, due).await;
    for address in &cancelled {
        assert_eq!(
            outcome(&b, address).await,
            Some("cancelled:banned".to_string())
        );
    }
    assert_eq!(
        stored(&b, &[&first, &second, &later]).await,
        [first.id.to_hex()]
    );
}

/// An agent's release meets the message limit of its rate tier.
/// Mutation: release agents at the standard limit regardless of tier → RED
/// (the elevated agent's schedule is never sent).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_agents_release_uses_its_rate_tier() {
    use crate::admission::agent_tier::{self, AgentTier};

    let mut b = bench().await;
    let owner = std::mem::replace(&mut b.author, Keys::generate());
    let (state, community) = (&b.f.state, b.f.tenant.community());
    let (agent, owner) = (
        b.author.public_key().to_bytes(),
        owner.public_key().to_bytes(),
    );
    for user in [&agent, &owner] {
        state
            .db
            .ensure_user(buzz_db::Scope::Home(community), user)
            .await
            .expect("user");
    }
    assert!(state
        .db
        .set_agent_owner(buzz_db::Scope::Home(community), &agent, &owner)
        .await
        .expect("set the owner"));
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, b.channel),
            &agent,
            MemberRole::Member,
            None,
        )
        .await
        .expect("join");
    state.invalidate_membership(&b.f.tenant, b.channel, &agent);

    // Spend the standard allowance with a bounded fixture: the exact quota
    // counter at the standard limit, with a TTL that outlives both passes.
    let limit = |setting: &_| state.feature_flags.for_community(setting, community);
    let standard = AgentTier::Standard.messages_per_min(limit);
    assert!(standard + 2 <= AgentTier::Elevated.messages_per_min(limit));
    let key = buzz_auth::rate_limit::rate_limit_key(
        &b.f.tenant,
        &b.author.public_key(),
        &LimitType::Messages,
    );
    let mut redis = state.redis_pool.clone();
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg(standard)
        .arg("EX")
        .arg(120)
        .query_async(&mut redis)
        .await
        .expect("seed the quota counter");

    let due = b.now + 3600;
    let message = note(&b, b.channel, due, "from an elevated agent", &[]);
    let address = schedule(&b, &message).await;
    pass(state, due).await;
    assert_eq!(outcome(&b, &address).await, None);

    agent_tier::set(
        &state.redis_pool,
        &b.author.public_key(),
        AgentTier::Elevated,
    )
    .await
    .expect("raise the tier");
    // The standard release spent one more attempt, and the window is still
    // open, so only the elevated limit lets the second attempt through.
    let (count, ttl_ms): (u64, i64) = redis::pipe()
        .cmd("GET")
        .arg(&key)
        .cmd("PTTL")
        .arg(&key)
        .query_async(&mut redis)
        .await
        .expect("read the quota counter");
    assert_eq!(count, standard + 1);
    assert!(ttl_ms > 0, "the quota window expired between passes");
    // The deferral holds the schedule until the counter's TTL (at most 120 s).
    pass(state, due + 121).await;
    assert_eq!(outcome(&b, &address).await, sent(&message));
    agent_tier::set(
        &state.redis_pool,
        &b.author.public_key(),
        AgentTier::Standard,
    )
    .await
    .expect("reset the tier");
}

/// NIP-SL §Release: removing a direct member or an agent's stored owner from
/// `relay_members`, or removing an author from `pubkey_allowlist`, ends the
/// pending send as `failed/not_permitted` at release time instead of posting.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn release_denies_removed_relay_member_owner_and_non_allowlisted_author() {
    // Cases 1 & 2: require_relay_membership = true (configured before channel
    // creation so AppState is uniquely owned).
    let b = bench_with(|state, _| {
        let mut config = (*state.config).clone();
        config.require_relay_membership = true;
        state.config = Arc::new(config);
    })
    .await;
    let community = b.f.tenant.community();

    // Case 1: direct member removed from `relay_members` before release.
    let author_hex = b.author.public_key().to_hex();
    let relay_keys = b.f.state.relay_keypair.clone();
    let _ =
        b.f.state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(community),
                &author_hex,
                "member",
                None,
                &relay_keys,
            )
            .await
            .expect("add relay member");
    let due = b.now + 3600;
    let msg1 = note(&b, b.channel, due, "direct member revoked", &[]);
    let addr1 = schedule(&b, &msg1).await;
    let _ =
        b.f.state
            .db
            .remove_relay_member(buzz_db::Scope::Home(community), &author_hex, &relay_keys)
            .await
            .expect("remove relay member");
    pass(&b.f.state, due).await;
    assert_eq!(
        outcome(&b, &addr1).await,
        Some("failed:not_permitted".to_string())
    );
    assert!(stored(&b, &[&msg1]).await.is_empty());

    // Case 2a: `allow_nip_oa_auth = false` — direct-member agent linked to
    // member owner `O`; once the agent is removed from `relay_members`,
    // release MUST refuse with `failed:not_permitted` even while `O` remains
    // a relay member (matching live-post enforcement).
    let owner = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let agent = b.author.public_key().to_bytes();
    b.f.state
        .db
        .ensure_user(
            buzz_db::Scope::Home(community),
            owner.public_key().as_bytes(),
        )
        .await
        .expect("ensure owner");
    b.f.state
        .db
        .ensure_user(buzz_db::Scope::Home(community), &agent)
        .await
        .expect("ensure agent");
    b.f.state
        .db
        .set_agent_owner(
            buzz_db::Scope::Home(community),
            &agent,
            &owner.public_key().to_bytes(),
        )
        .await
        .expect("link owner");
    let _ =
        b.f.state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(community),
                &owner_hex,
                "member",
                None,
                &relay_keys,
            )
            .await
            .expect("add owner relay member");
    let _ =
        b.f.state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(community),
                &author_hex,
                "member",
                None,
                &relay_keys,
            )
            .await
            .expect("re-add agent direct relay member");
    let msg2a = note(
        &b,
        b.channel,
        due + 30,
        "direct agent removed while allow_nip_oa_auth=false",
        &[],
    );
    let addr2a = schedule(&b, &msg2a).await;
    let _ =
        b.f.state
            .db
            .remove_relay_member(buzz_db::Scope::Home(community), &author_hex, &relay_keys)
            .await
            .expect("remove agent direct relay member");
    assert!(!b.f.state.config.allow_nip_oa_auth);
    pass(&b.f.state, due + 30).await;
    assert_eq!(
        outcome(&b, &addr2a).await,
        Some("failed:not_permitted".to_string()),
        "removed direct-member agent must not inherit owner membership when allow_nip_oa_auth=false"
    );
    assert!(stored(&b, &[&msg2a]).await.is_empty());

    // Case 2b: `allow_nip_oa_auth = true` — non-member agent with a proven
    // NIP-OA `auth` tag for member owner `O` releases while `O` is a member,
    // and fails once `O` is removed.
    let state_nip_oa = with_config(&b.f.state, |cfg| {
        cfg.allow_nip_oa_auth = true;
    });
    let nip_oa_tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &b.author.public_key(), "")
        .expect("compute nip-oa tag");
    let nip_oa_deferred = crate::handlers::ingest::DeferredActionAdmission {
        nip_fi: None,
        nip_oa_auth_tag: Some(nip_oa_tag),
        admitted_owner: Some(owner.public_key().to_bytes()),
    };
    let msg2_ok = note(
        &b,
        b.channel,
        due + 45,
        "owner active under allow_nip_oa_auth",
        &[],
    );
    let addr2_ok = schedule_with_deferred(&b, &msg2_ok, Some(nip_oa_deferred.clone())).await;
    pass(&state_nip_oa, due + 45).await;
    assert_eq!(outcome(&b, &addr2_ok).await, sent(&msg2_ok));
    assert_eq!(stored(&b, &[&msg2_ok]).await, vec![msg2_ok.id.to_hex()]);

    let msg2 = note(&b, b.channel, due + 60, "owner removed from relay", &[]);
    let addr2 = schedule_with_deferred(&b, &msg2, Some(nip_oa_deferred)).await;
    let _ =
        b.f.state
            .db
            .remove_relay_member(buzz_db::Scope::Home(community), &owner_hex, &relay_keys)
            .await
            .expect("remove owner relay member");
    pass(&state_nip_oa, due + 60).await;
    assert_eq!(
        outcome(&b, &addr2).await,
        Some("failed:not_permitted".to_string())
    );
    assert!(stored(&b, &[&msg2]).await.is_empty());

    // Case 3: author removed from `pubkey_allowlist` before release.
    let b3 = bench_with(|state, _| {
        let mut config = (*state.config).clone();
        config.require_relay_membership = false;
        config.pubkey_allowlist_enabled = true;
        state.config = Arc::new(config);
    })
    .await;
    let community3 = b3.f.tenant.community();
    let author3 = b3.author.public_key().to_bytes();
    b3.f.state
        .db
        .add_to_allowlist(buzz_db::Scope::Home(community3), &author3, &author3, None)
        .await
        .expect("allowlist author");
    let due3 = b3.now + 3600;
    let msg3 = note(&b3, b3.channel, due3, "removed from allowlist", &[]);
    let addr3 = schedule(&b3, &msg3).await;
    b3.f.state
        .db
        .remove_from_allowlist(buzz_db::Scope::Home(community3), &author3)
        .await
        .expect("remove allowlist author");
    pass(&b3.f.state, due3).await;
    assert_eq!(
        outcome(&b3, &addr3).await,
        Some("failed:not_permitted".to_string())
    );
    assert!(stored(&b3, &[&msg3]).await.is_empty());

    // Case 4: per-community `communities.require_relay_membership = true`
    // while deployment-wide `config.require_relay_membership = false` (#10170).
    let b4 = bench_with(|state, _| {
        let mut config = (*state.config).clone();
        config.require_relay_membership = false;
        config.allow_nip_oa_auth = false;
        state.config = Arc::new(config);
    })
    .await;
    let community4 = b4.f.tenant.community();
    sqlx::query("UPDATE communities SET require_relay_membership = true WHERE id = $1")
        .bind(community4.as_uuid())
        .execute(b4.f.state.db.pool())
        .await
        .expect("enable per-community require_relay_membership");
    let author4_hex = b4.author.public_key().to_hex();
    let relay_keys4 = b4.f.state.relay_keypair.clone();
    let _ =
        b4.f.state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(community4),
                &author4_hex,
                "member",
                None,
                &relay_keys4,
            )
            .await
            .expect("add member for per-community gate");
    let due4 = b4.now + 3600;
    let msg4 = note(
        &b4,
        b4.channel,
        due4,
        "per-community membership revoked",
        &[],
    );
    let addr4 = schedule(&b4, &msg4).await;
    let _ =
        b4.f.state
            .db
            .remove_relay_member(buzz_db::Scope::Home(community4), &author4_hex, &relay_keys4)
            .await
            .expect("remove member for per-community gate");
    pass(&b4.f.state, due4).await;
    assert_eq!(
        outcome(&b4, &addr4).await,
        Some("failed:not_permitted".to_string()),
        "per-community require_relay_membership must be enforced at release even when global floor is false"
    );
    assert!(stored(&b4, &[&msg4]).await.is_empty());

    // Case 5: `owner_provenance` gating matches live-post enforcement:
    //   - `none` (stored `users.agent_owner_pubkey` fallback) NEVER grants
    //     `ViaOwner` membership, even when `allow_nip_oa_auth = true`.
    //   - `nip_oa` grants `ViaOwner` membership only when `allow_nip_oa_auth = true`.
    //   - `nip_fi` grants `ViaOwner` membership even when `allow_nip_oa_auth = false`.
    let owner4 = Keys::generate();
    let owner4_hex = owner4.public_key().to_hex();
    let agent4 = b4.author.public_key().to_bytes();
    b4.f.state
        .db
        .ensure_user(
            buzz_db::Scope::Home(community4),
            owner4.public_key().as_bytes(),
        )
        .await
        .expect("ensure owner4");
    b4.f.state
        .db
        .ensure_user(buzz_db::Scope::Home(community4), &agent4)
        .await
        .expect("ensure agent4");
    b4.f.state
        .db
        .set_agent_owner(
            buzz_db::Scope::Home(community4),
            &agent4,
            &owner4.public_key().to_bytes(),
        )
        .await
        .expect("link owner4");
    let _ =
        b4.f.state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(community4),
                &owner4_hex,
                "member",
                None,
                &relay_keys4,
            )
            .await
            .expect("add owner4 relay member");
    let _ =
        b4.f.state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(community4),
                &author4_hex,
                "member",
                None,
                &relay_keys4,
            )
            .await
            .expect("re-add agent4 direct member");
    let assertion_no_owner = buzz_auth::VerifiedAssertion::new_for_test(b4.author.public_key());
    let nip_fi_no_owner = crate::handlers::ingest::DeferredActionAdmission {
        nip_fi: Some(crate::handlers::ingest::DeferredNipFi::from_assertion(
            &assertion_no_owner,
            None,
            Some((b4.now, 0)),
        )),
        nip_oa_auth_tag: None,
        admitted_owner: None,
    };
    let assertion_with_owner = buzz_auth::VerifiedAssertion::new_for_test(b4.author.public_key())
        .with_owner_for_test(owner4.public_key());
    let nip_fi_with_owner = crate::handlers::ingest::DeferredActionAdmission {
        nip_fi: Some(crate::handlers::ingest::DeferredNipFi::from_assertion(
            &assertion_with_owner,
            None,
            Some((b4.now, 0)),
        )),
        nip_oa_auth_tag: None,
        admitted_owner: Some(owner4.public_key().to_bytes()),
    };
    let nip_oa_tag4 = buzz_sdk::nip_oa::compute_auth_tag(&owner4, &b4.author.public_key(), "")
        .expect("compute nip-oa tag4");
    let nip_oa_deferred4 = crate::handlers::ingest::DeferredActionAdmission {
        nip_fi: None,
        nip_oa_auth_tag: Some(nip_oa_tag4),
        admitted_owner: Some(owner4.public_key().to_bytes()),
    };

    let msg5_linked_off = note(
        &b4,
        b4.channel,
        due4 + 30,
        "linked owner with allow_nip_oa_auth=false",
        &[],
    );
    let addr5_linked_off =
        schedule_with_deferred(&b4, &msg5_linked_off, Some(nip_fi_no_owner.clone())).await;
    let msg5_nip_oa_off = note(
        &b4,
        b4.channel,
        due4 + 35,
        "nip-oa owner with allow_nip_oa_auth=false",
        &[],
    );
    let addr5_nip_oa_off =
        schedule_with_deferred(&b4, &msg5_nip_oa_off, Some(nip_oa_deferred4.clone())).await;
    // Schedule `addr5_token` first at generation 1 without token owner (`none`),
    // then replace at generation 2 with a NIP-FI token carrying `owner4` so both
    // INSERT and UPDATE (replace) paths exercise `owner_provenance` persistence.
    let msg5_token_gen1 = note(
        &b4,
        b4.channel,
        due4 + 44,
        "initial gen1 without token owner",
        &[],
    );
    let addr5_token =
        schedule_with_deferred(&b4, &msg5_token_gen1, Some(nip_fi_no_owner.clone())).await;
    let msg5_token = note(&b4, b4.channel, due4 + 45, "owner from nip-fi token", &[]);
    submit_with_deferred(
        &b4,
        &instruction(&b4, &addr5_token, 2, &msg5_token),
        Some(nip_fi_with_owner),
    )
    .await;
    let msg5_linked_on = note(
        &b4,
        b4.channel,
        due4 + 130,
        "linked owner with allow_nip_oa_auth=true",
        &[],
    );
    let addr5_linked_on = schedule_with_deferred(&b4, &msg5_linked_on, Some(nip_fi_no_owner)).await;
    let msg5_nip_oa_on = note(
        &b4,
        b4.channel,
        due4 + 135,
        "nip-oa owner with allow_nip_oa_auth=true",
        &[],
    );
    let addr5_nip_oa_on =
        schedule_with_deferred(&b4, &msg5_nip_oa_on, Some(nip_oa_deferred4)).await;
    let _ =
        b4.f.state
            .db
            .remove_relay_member(buzz_db::Scope::Home(community4), &author4_hex, &relay_keys4)
            .await
            .expect("remove agent4 direct member");

    // With `allow_nip_oa_auth = false`: only `nip_fi` releases via `ViaOwner`.
    pass(&b4.f.state, due4 + 60).await;
    assert_eq!(
        outcome(&b4, &addr5_linked_off).await,
        Some("failed:not_permitted".to_string()),
        "unproven linked owner must not bypass allow_nip_oa_auth=false"
    );
    assert_eq!(
        outcome(&b4, &addr5_nip_oa_off).await,
        Some("failed:not_permitted".to_string()),
        "nip-oa owner must not release when allow_nip_oa_auth=false"
    );
    assert_eq!(
        outcome(&b4, &addr5_token).await,
        sent(&msg5_token),
        "NIP-FI token owner must still honor ViaOwner membership"
    );

    // With `allow_nip_oa_auth = true`: proven `nip_oa` releases via `ViaOwner`,
    // while unproven `users.agent_owner_pubkey` (`owner_provenance = 'none'`)
    // is still denied — matching live posts exactly.
    let state_nip_oa_on = with_config(&b4.f.state, |cfg| {
        cfg.allow_nip_oa_auth = true;
    });
    pass(&state_nip_oa_on, due4 + 160).await;
    assert_eq!(
        outcome(&b4, &addr5_linked_on).await,
        Some("failed:not_permitted".to_string()),
        "unproven linked owner (owner_provenance=none) must not inherit ViaOwner even when allow_nip_oa_auth=true"
    );
    assert_eq!(
        outcome(&b4, &addr5_nip_oa_on).await,
        sent(&msg5_nip_oa_on),
        "proven nip-oa owner must honor ViaOwner when allow_nip_oa_auth=true"
    );
}

/// When `relay_private_key` is unset, `is_enabled()` is false and `release()`
/// must NOT release pending sends. Under `BUZZ_NIP_FI_MODE=shadow`, an
/// optional -> required community upgrade (`communities.requires_nip_fi = true`)
/// refuses pre-upgrade issuer-less sends at release as `failed: rejected` while
/// preserving instruction text for `text_retention`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn release_respects_relay_key_prerequisite_and_nip_fi_upgrade() {
    let b = bench().await;
    let due = b.now + 86_600;
    let message = note(
        &b,
        b.channel,
        due,
        "must not release without deferred actions",
        &[],
    );
    let address = schedule(&b, &message).await;
    let row = due_row(&b, &address, due).await;

    // 0. Transient DB failure during release defers without changing pending state.
    let closed_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy(&b.f.state.config.database_url)
        .expect("lazy pool");
    closed_pool.close().await;
    let mut degraded = (*b.f.state).clone();
    degraded.db = buzz_db::Db::from_pool(closed_pool);
    let err = release(&Arc::new(degraded), &row, due)
        .await
        .expect_err("closed DB defers");
    assert!(
        matches!(err, super::scheduled_release::ReleaseDeferral::Other(ref m) if m.contains("database error")),
        "{err:?}"
    );
    assert_eq!(outcome(&b, &address).await, None);
    assert!(stored(&b, &[&message]).await.is_empty());
    let deferred_head =
        b.f.state
            .db
            .schedule_head(
                b.f.tenant.community(),
                &b.author.public_key().to_bytes(),
                &address,
            )
            .await
            .expect("schedule head after transient deferral")
            .expect("schedule must still exist");
    assert_eq!(
        deferred_head.state, "pending",
        "transient failure must leave schedule pending"
    );

    // 1. Unset `relay_private_key` blocks release (process prerequisite).
    let state_no_key = with_config(&b.f.state, |cfg| {
        cfg.relay_private_key = None;
    });
    assert!(!super::scheduled_send::is_enabled(
        &state_no_key,
        b.f.tenant.community()
    ));
    release(&state_no_key, &row, due)
        .await
        .expect("blocked release returns Ok without sending");
    assert!(stored(&b, &[&message]).await.is_empty());
    assert_eq!(outcome(&b, &address).await, None);

    // 2. Optional -> required NIP-FI upgrade under `BUZZ_NIP_FI_MODE=shadow`:
    // an issuer-less send scheduled before the community required NIP-FI MUST
    // NOT release once `communities.requires_nip_fi = true` flips the
    // community's effective mode to `Enforce`. It ends `failed: rejected`
    // (preserving text for `text_retention`).
    sqlx::query("UPDATE communities SET requires_nip_fi = true WHERE id = $1")
        .bind(b.f.tenant.community().as_uuid())
        .execute(b.f.state.db.pool())
        .await
        .expect("enable requires_nip_fi");
    let upgraded_row = due_row(&b, &address, due).await;
    assert!(upgraded_row.community_requires_nip_fi);
    let state_shadow = with_config(&b.f.state, |cfg| {
        cfg.nip_fi.mode = buzz_auth::NipFiMode::Shadow;
    });
    release(&state_shadow, &upgraded_row, due)
        .await
        .expect("upgraded community release");
    assert!(
        stored(&b, &[&message]).await.is_empty(),
        "issuer-less pre-upgrade send must not post after optional->required upgrade"
    );
    assert_eq!(
        outcome(&b, &address).await,
        Some("failed:rejected".to_string())
    );
    let head =
        b.f.state
            .db
            .schedule_head(
                b.f.tenant.community(),
                &b.author.public_key().to_bytes(),
                &address,
            )
            .await
            .expect("head")
            .expect("head present");
    assert!(
        head.instruction_stored,
        "failed: rejected must retain instruction text for text_retention"
    );

    // 3. Reverting to optional allows a new issuer-less send to release
    // normally under `Shadow`, while `Enforce` continues refusing issuer-less sends.
    sqlx::query("UPDATE communities SET requires_nip_fi = false WHERE id = $1")
        .bind(b.f.tenant.community().as_uuid())
        .execute(b.f.state.db.pool())
        .await
        .expect("revert requires_nip_fi");
    let msg2 = note(
        &b,
        b.channel,
        due,
        "releases while community is optional",
        &[],
    );
    let addr2 = schedule(&b, &msg2).await;
    let row2 = due_row(&b, &addr2, due).await;
    assert!(!row2.community_requires_nip_fi);
    release(&state_shadow, &row2, due)
        .await
        .expect("optional community release under shadow");
    assert_eq!(outcome(&b, &addr2).await, sent(&msg2));
    assert_eq!(stored(&b, &[&msg2]).await, vec![msg2.id.to_hex()]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn leader_poll_wakes_on_nudge_and_fails_over_to_standby() {
    use std::time::Duration;

    use super::scheduled_release::run_leader_loop;
    use super::scheduled_send::ENABLED_FLAG;

    let b = bench().await;
    b.switches.set(ENABLED_FLAG, true);

    // Unique per-test advisory lock key so concurrent tests never collide.
    let lock_key = i64::from_le_bytes(
        b.f.tenant.community().as_uuid().as_bytes()[..8]
            .try_into()
            .expect("8 bytes"),
    );

    // Give each replica its own shutdown token so we can test graceful SIGTERM
    // resignation on `first` without cancelling `standby`.
    let mut first_state = (*b.f.state).clone();
    first_state.scheduled_release_cancel = tokio_util::sync::CancellationToken::new();
    let first_state = Arc::new(first_state);
    let mut standby_state = (*b.f.state).clone();
    standby_state.scheduled_release_cancel = tokio_util::sync::CancellationToken::new();
    let standby_state = Arc::new(standby_state);

    // Start the first replica with a long 60s poll and a short 100ms follower check.
    let first = tokio::spawn(run_leader_loop(
        Arc::clone(&first_state),
        lock_key,
        Duration::from_secs(60),
        Duration::from_millis(100),
    ));

    // Wait until the first replica acquires the session leader lock.
    let acquired_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if b.f
            .state
            .db
            .try_lock_session_leader(lock_key)
            .await
            .expect("probe lock")
            .is_none()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < acquired_deadline,
            "first replica must acquire session leader lock"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let standby = tokio::spawn(run_leader_loop(
        Arc::clone(&standby_state),
        lock_key,
        Duration::from_secs(60),
        Duration::from_millis(100),
    ));

    // While the leader is sleeping on its 60s poll, submit a "send now" schedule.
    // `scheduled_send::accept` fires `notify_scheduled_send_wake`, so the leader
    // must deliver well before the 60s poll.
    let due1 = chrono::Utc::now().timestamp();
    let msg1 = note(&b, b.channel, due1, "woken by nudge", &[]);
    let addr1 = schedule(&b, &msg1).await;

    let deliver1_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while outcome(&b, &addr1).await != sent(&msg1) {
        assert!(
            tokio::time::Instant::now() < deliver1_deadline,
            "leader must wake on nudge well before 60s poll; got {:?}",
            outcome(&b, &addr1).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Trigger graceful shutdown on the active leader: it must exit cleanly and
    // resign the session lock immediately so standby takes over.
    first_state.begin_shutdown();
    tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .expect("leader must resign promptly on begin_shutdown()")
        .expect("leader task must exit cleanly");

    let due2 = chrono::Utc::now().timestamp();
    let msg2 = note(&b, b.channel, due2, "delivered after failover", &[]);
    let addr2 = schedule(&b, &msg2).await;

    let deliver2_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while outcome(&b, &addr2).await != sent(&msg2) {
        assert!(
            tokio::time::Instant::now() < deliver2_deadline,
            "standby must take over leadership and deliver; got {:?}",
            outcome(&b, &addr2).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    standby_state.begin_shutdown();
    tokio::time::timeout(Duration::from_secs(2), standby)
        .await
        .expect("standby must resign promptly on begin_shutdown()")
        .expect("standby task must exit cleanly");
}

/// Regression coverage for:
/// 1. Bounded `release_due_pass_bounded` carrying `next_release_cursor` past
///    disabled-community rows so they neither hot-loop nor starve enabled
///    communities sorted after them.
/// 2. `PolicyOrData` (`DenyProtected`) deferral NOT setting `had_unclaimed_error`
///    while a dependency failure (unavailable rate limiter) DOES set it.
/// 3. Ephemeral-channel TTL lock order: `flush_channel_ttl_refreshes` acquires
///    the `channels` row lock BEFORE `mark_schedule_sent_in_transaction` locks
///    `scheduled_sends`, matching `soft_delete_channel_capturing_members`.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn release_page_cap_cursor_deferrals_and_ttl_lock_order() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use crate::settings::{flags::EvaluationContext, flags::FlagEvaluator};
    use buzz_auth::NipFiMode;
    use buzz_core::CommunityId;
    use buzz_pubsub::rate_limiter::RedisRateLimiter;

    use super::scheduled_release::{
        release_due_pass_bounded, run_leader_loop_with_params, ReleasePagination,
    };
    use super::scheduled_send::ENABLED_FLAG;

    // 1. Page cap + cursor continuation across a disabled community.
    let disabled = bench().await;
    let enabled = bench().await;
    let enabled_community = enabled.f.tenant.community();
    let due = disabled.now.max(enabled.now) + 10_000;

    // Place 4 due rows in `disabled` strictly earlier than 2 due rows in `enabled`.
    for i in 0..4 {
        let m = note(
            &disabled,
            disabled.channel,
            due + i,
            &format!("skip-{i}"),
            &[],
        );
        schedule(&disabled, &m).await;
    }
    let m_en1 = note(&enabled, enabled.channel, due + 10, "after-disabled-1", &[]);
    let m_en2 = note(&enabled, enabled.channel, due + 11, "after-disabled-2", &[]);
    let addr_en1 = schedule(&enabled, &m_en1).await;
    let addr_en2 = schedule(&enabled, &m_en2).await;

    struct OnlyCommunityEnabled(CommunityId);
    impl FlagEvaluator for OnlyCommunityEnabled {
        fn bool_value(&self, key: &str, ctx: &EvaluationContext, _: bool) -> Option<bool> {
            Some(
                (key == ENABLED_FLAG.key || key == ACCEPTING_FLAG.key)
                    && ctx.community() == Some(self.0),
            )
        }
        fn int_value(&self, _: &str, _: &EvaluationContext, _: i64) -> Option<i64> {
            None
        }
        fn str_value(&self, _: &str, _: &EvaluationContext, _: &str) -> Option<String> {
            None
        }
    }

    let mut runner_state = (*enabled.f.state).clone();
    runner_state.feature_flags = Arc::new(crate::settings::provider::FeatureFlags::from_evaluator(
        "test-cursor",
        Arc::new(OnlyCommunityEnabled(enabled_community)),
    ));
    let runner_state = Arc::new(runner_state);
    let check_at = due + 20;

    // Pass 1 (page_size=2, max_pages=2): hits the page cap before draining
    // past `disabled`'s 4 skipped rows and yields a continuation cursor.
    let pass1 = release_due_pass_bounded(
        &runner_state,
        &move || check_at,
        None,
        2,
        2,
        &runner_state.scheduled_release_cancel,
    )
    .await
    .expect("pass 1");
    assert!(
        pass1.next_release_cursor.is_some(),
        "4 disabled rows across 2x2 pages must hit page cap and yield a cursor"
    );
    assert!(
        !pass1.had_attempted_release,
        "skipped disabled-community rows must not count as attempted releases"
    );
    assert!(!pass1.had_unclaimed_error);
    assert_eq!(outcome(&enabled, &addr_en1).await, None);

    // Subsequent continuation passes resume strictly after the previous cursor,
    // reach `enabled`, send both rows, and terminate cleanly (a spin loop that
    // dropped the cursor would never terminate or reach `enabled`).
    let mut next_cursor = pass1.next_release_cursor;
    let mut continuation_passes = 0usize;
    while let Some(cursor) = next_cursor {
        continuation_passes += 1;
        assert!(
            continuation_passes <= 10,
            "cursor continuation must terminate without spinning on skipped rows"
        );
        let next = release_due_pass_bounded(
            &runner_state,
            &move || check_at,
            Some(cursor),
            2,
            2,
            &runner_state.scheduled_release_cancel,
        )
        .await
        .expect("continuation pass");
        assert!(!next.had_unclaimed_error);
        next_cursor = next.next_release_cursor;
    }
    assert_eq!(outcome(&enabled, &addr_en1).await, sent(&m_en1));
    assert_eq!(outcome(&enabled, &addr_en2).await, sent(&m_en2));

    // 1b. Exercise the full leader loop (`run_leader_loop_with_params`) with
    // `page_size=2, max_pages=1` and a 10s `leader_poll`:
    //   - When only `disabled`'s 4 rows remain, the continuation cycle drains
    //     without attempting any release and MUST park on `leader_poll` rather
    //     than hot-looping back to the head.
    //   - When a continuation cycle actually attempts an enabled release, it
    //     MUST rescan the head immediately without waiting `leader_poll` so a
    //     row sorting before the cursor whose claim just expired is sent right
    //     away, then settle back to `leader_poll` once only disabled rows remain.
    let mut loop_cfg = (*runner_state.config).clone();
    loop_cfg.nip_fi.mode = NipFiMode::Off;
    let mut loop_state = (*runner_state).clone();
    loop_state.config = Arc::new(loop_cfg);
    loop_state.scheduled_release_cancel = tokio_util::sync::CancellationToken::new();
    loop_state.scheduled_release_wake = Arc::new(tokio::sync::Notify::new());
    let loop_state = Arc::new(loop_state);

    let loop_lock_key = i64::from_le_bytes(
        disabled.f.tenant.community().as_uuid().as_bytes()[..8]
            .try_into()
            .expect("8 bytes"),
    );
    let clock_calls = Arc::new(AtomicUsize::new(0));
    let flip_after_call = Arc::new(AtomicUsize::new(usize::MAX));
    let clock_calls_task = Arc::clone(&clock_calls);
    let flip_after_task = Arc::clone(&flip_after_call);
    let loop_handle = tokio::spawn(run_leader_loop_with_params(
        Arc::clone(&loop_state),
        loop_lock_key,
        Duration::from_secs(10),
        Duration::from_millis(50),
        Duration::from_millis(50),
        ReleasePagination {
            page_size: 2,
            max_pages: 1,
        },
        Arc::new(move || {
            let n = clock_calls_task.fetch_add(1, Ordering::SeqCst) + 1;
            if n > flip_after_task.load(Ordering::SeqCst) {
                check_at + 1
            } else {
                check_at
            }
        }),
    ));

    // Wait for the initial disabled-only continuation cycle to drain and park
    // on `leader_poll`. A zero-sleep hot loop never stabilizes here.
    let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let settled_calls = loop {
        let before = clock_calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let after = clock_calls.load(Ordering::SeqCst);
        if before >= 6 && after == before {
            break after;
        }
        assert!(
            tokio::time::Instant::now() < settle_deadline,
            "disabled-community continuation hot-looped instead of sleeping leader_poll (clock calls={after})"
        );
    };
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(
        clock_calls.load(Ordering::SeqCst),
        settled_calls,
        "leader loop must stay parked on leader_poll while only disabled-community rows remain"
    );

    // Schedule `m_head` before all disabled rows (temporarily claimed until
    // `check_at + 1` so Pass 1 skips it and takes a cursor) and `m_tail` after
    // all disabled rows. Flip the clock to `check_at + 1` right after Pass 1's
    // `due_schedules` call (`settled_calls + 2`: cancel pass + Pass 1 query).
    let m_head = note(&enabled, enabled.channel, due - 1, "rescan-head", &[]);
    let addr_head = schedule(&enabled, &m_head).await;
    sqlx::query(
        "UPDATE scheduled_sends SET claimed_until = $1 WHERE community_id = $2 AND schedule_id = $3",
    )
    .bind(check_at + 1)
    .bind(enabled_community.as_uuid())
    .bind(&addr_head)
    .execute(enabled.f.state.db.pool())
    .await
    .expect("claim m_head until check_at + 1");
    let m_tail = note(&enabled, enabled.channel, due + 12, "rescan-tail", &[]);
    let addr_tail = schedule(&enabled, &m_tail).await;

    flip_after_call.store(settled_calls + 2, Ordering::SeqCst);
    loop_state.scheduled_release_wake.notify_one();

    let rescan_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if outcome(&enabled, &addr_tail).await == sent(&m_tail)
            && outcome(&enabled, &addr_head).await == sent(&m_head)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < rescan_deadline,
            "continuation that attempted a release must rescan head without waiting leader_poll (tail={:?}, head={:?})",
            outcome(&enabled, &addr_tail).await,
            outcome(&enabled, &addr_head).await,
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Once `m_head` and `m_tail` are sent, only the 4 disabled rows remain and
    // the leader loop must settle back onto `leader_poll` without spinning.
    let resettle_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let resettled_calls = loop {
        let before = clock_calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let after = clock_calls.load(Ordering::SeqCst);
        if after == before {
            break after;
        }
        assert!(
            tokio::time::Instant::now() < resettle_deadline,
            "leader loop failed to settle after rescan drained (clock calls={after})"
        );
    };
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(
        clock_calls.load(Ordering::SeqCst),
        resettled_calls,
        "leader loop must stay parked after enabled rows finish and only disabled rows remain"
    );

    loop_state.scheduled_release_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), loop_handle)
        .await
        .expect("leader loop exits cleanly on cancel")
        .expect("leader loop task ok");

    // 2. PolicyOrData (`DenyProtected`) vs dependency failure (unavailable Redis).
    let due_def = enabled.now + 300;
    let m_policy = note(&enabled, enabled.channel, due_def, "deny-protected", &[]);
    let addr_policy = schedule(&enabled, &m_policy).await;
    let state_deny_protected = with_config(&enabled.f.state, |cfg| {
        cfg.nip_fi.mode = NipFiMode::DenyProtected;
    });
    let policy_outcome = run_pass(&state_deny_protected, &move || due_def, false)
        .await
        .expect("deny_protected pass");
    assert!(
        !policy_outcome.had_unclaimed_error,
        "PolicyOrData deferral (deny_protected) must not count toward leader step-down"
    );
    assert_eq!(outcome(&enabled, &addr_policy).await, None);

    let m_dep = note(&enabled, enabled.channel, due_def + 5, "redis-down", &[]);
    let addr_dep = schedule(&enabled, &m_dep).await;
    let dead_redis =
        buzz_pubsub::redis_connection("redis://127.0.0.1:1").expect("build dead redis pool");
    let mut state_dep_down = (*enabled.f.state).clone();
    state_dep_down.admission_rate_limiter = Arc::new(RedisRateLimiter::new(dead_redis));
    let state_dep_down = Arc::new(state_dep_down);
    let dep_outcome = run_pass(&state_dep_down, &move || due_def + 5, false)
        .await
        .expect("dependency-down pass");
    assert!(
        dep_outcome.had_unclaimed_error,
        "dependency deferral (unavailable rate limiter) must count toward leader step-down"
    );
    assert_eq!(outcome(&enabled, &addr_dep).await, None);

    // 3. Ephemeral-channel TTL lock order: `channels` row lock before
    //    `scheduled_sends` row lock.
    let ttl_b = bench().await;
    let ttl_community = ttl_b.f.tenant.community();
    sqlx::query(
        "UPDATE channels SET ttl_seconds = 3600, ttl_deadline = NOW() + interval '1 hour' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(ttl_community.as_uuid())
    .bind(ttl_b.channel)
    .execute(ttl_b.f.state.db.pool())
    .await
    .expect("make channel ephemeral");

    let due_ttl = ttl_b.now + 600;
    let m_ttl = note(&ttl_b, ttl_b.channel, due_ttl, "ephemeral lock order", &[]);
    let addr_ttl = schedule(&ttl_b, &m_ttl).await;
    let row_ttl = due_row(&ttl_b, &addr_ttl, due_ttl).await;

    // Hold `channels FOR UPDATE` like `soft_delete_channel_capturing_members` does.
    let mut tx_a = ttl_b.f.state.db.pool().begin().await.expect("begin tx_a");
    let _: i32 =
        sqlx::query_scalar("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR UPDATE")
            .bind(ttl_community.as_uuid())
            .bind(ttl_b.channel)
            .fetch_one(&mut *tx_a)
            .await
            .expect("lock channel row");

    let rel_state = Arc::clone(&ttl_b.f.state);
    let rel_handle = tokio::spawn(async move { release(&rel_state, &row_ttl, due_ttl).await });

    // Wait until `release` blocks on Tx A's `channels` row lock during
    // `flush_channel_ttl_refreshes`.
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS ( \
                SELECT 1 \
                FROM pg_locks mine \
                JOIN pg_locks waiter \
                  ON waiter.locktype = 'transactionid' \
                 AND waiter.transactionid = mine.transactionid \
                 AND NOT waiter.granted \
                WHERE mine.pid = pg_backend_pid() \
                  AND mine.locktype = 'transactionid' \
                  AND mine.granted \
            )",
        )
        .fetch_one(&mut *tx_a)
        .await
        .expect("check pg_locks waiter");
        if waiting {
            break;
        }
        assert!(
            tokio::time::Instant::now() < wait_deadline,
            "release must block on channels row lock during flush_channel_ttl_refreshes"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Because `flush_channel_ttl_refreshes` runs BEFORE
    // `mark_schedule_sent_in_transaction`, `scheduled_sends` MUST still be
    // unlocked here (reversing the order would fail NOWAIT with 55P03).
    let locked_schedule: i32 = sqlx::query_scalar(
        "SELECT 1 FROM scheduled_sends \
         WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
         FOR UPDATE NOWAIT",
    )
    .bind(ttl_community.as_uuid())
    .bind(ttl_b.author.public_key().to_bytes().as_slice())
    .bind(&addr_ttl)
    .fetch_one(&mut *tx_a)
    .await
    .expect("scheduled_sends must not be locked before channels TTL refresh completes");
    assert_eq!(locked_schedule, 1);

    tx_a.rollback().await.expect("rollback tx_a");
    tokio::time::timeout(Duration::from_secs(5), rel_handle)
        .await
        .expect("release finishes after channel lock released")
        .expect("release task")
        .expect("release succeeds");
    assert_eq!(outcome(&ttl_b, &addr_ttl).await, sent(&m_ttl));

    // 4. Sparse-work dependency failure: a single due send on a leader with
    //    broken Redis must NOT reset its failure streak on empty intermediate
    //    passes while `claimed_until` holds the row; the degraded leader steps
    //    down and the healthy standby delivers well before `T + RELEASE_WINDOW`.
    use super::scheduled_release::run_leader_loop_with_clock_and_backoff;
    use std::sync::atomic::AtomicI64;

    let fail_b = bench().await;
    fail_b.switches.set(ENABLED_FLAG, true);
    let due_sparse = fail_b.now + 7200;
    let m_sparse = note(
        &fail_b,
        fail_b.channel,
        due_sparse,
        "sparse failover delivery",
        &[],
    );
    let addr_sparse = schedule(&fail_b, &m_sparse).await;

    let lock_key = i64::from_le_bytes(
        fail_b.f.tenant.community().as_uuid().as_bytes()[..8]
            .try_into()
            .expect("8 bytes"),
    );
    let virtual_now = Arc::new(AtomicI64::new(due_sparse));
    let clock: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let now = Arc::clone(&virtual_now);
        Arc::new(move || now.load(Ordering::Relaxed))
    };

    let dead_redis2 =
        buzz_pubsub::redis_connection("redis://127.0.0.1:1").expect("build dead redis pool");
    let mut degraded_state = (*fail_b.f.state).clone();
    degraded_state.scheduled_release_cancel = tokio_util::sync::CancellationToken::new();
    degraded_state.admission_rate_limiter = Arc::new(RedisRateLimiter::new(dead_redis2));
    let degraded_state = Arc::new(degraded_state);

    let mut healthy_state = (*fail_b.f.state).clone();
    healthy_state.scheduled_release_cancel = tokio_util::sync::CancellationToken::new();
    let healthy_state = Arc::new(healthy_state);

    let degraded = tokio::spawn(run_leader_loop_with_clock_and_backoff(
        Arc::clone(&degraded_state),
        lock_key,
        Duration::from_millis(20),
        Duration::from_millis(600),
        Duration::from_millis(20),
        Arc::clone(&clock),
    ));

    // Wait until the degraded pod holds the session leader lock.
    let acquire_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if fail_b
            .f
            .state
            .db
            .try_lock_session_leader(lock_key)
            .await
            .expect("probe lock")
            .is_none()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < acquire_deadline,
            "degraded leader must acquire lock first"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let healthy = tokio::spawn(run_leader_loop_with_clock_and_backoff(
        Arc::clone(&healthy_state),
        lock_key,
        Duration::from_millis(20),
        Duration::from_millis(25),
        Duration::from_millis(20),
        Arc::clone(&clock),
    ));

    // Advance the virtual clock in +121s steps (each exceeding max 120s
    // `RETRY_SECS` backoff while staying well inside the 900s window), with
    // 250ms real pauses (exceeding `failed_pass_pause_with_base(20ms, 4)` <= 160ms)
    // so every tick triggers one fresh attempt plus empty intermediate passes.
    let deliver_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while outcome(&fail_b, &addr_sparse).await != sent(&m_sparse) {
        assert!(
            tokio::time::Instant::now() < deliver_deadline,
            "degraded leader must step down on sparse dependency failures so standby delivers; outcome={:?}",
            outcome(&fail_b, &addr_sparse).await
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        let current = virtual_now.load(Ordering::Relaxed);
        if current + 121 <= due_sparse + RELEASE_WINDOW {
            virtual_now.store(current + 121, Ordering::Relaxed);
        }
    }
    assert!(
        virtual_now.load(Ordering::Relaxed) <= due_sparse + RELEASE_WINDOW,
        "healthy standby must deliver before T + RELEASE_WINDOW"
    );

    degraded_state.begin_shutdown();
    healthy_state.begin_shutdown();
    tokio::time::timeout(Duration::from_secs(2), degraded)
        .await
        .expect("degraded loop exits")
        .expect("degraded task");
    tokio::time::timeout(Duration::from_secs(2), healthy)
        .await
        .expect("healthy loop exits")
        .expect("healthy task");
}
