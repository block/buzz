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

use super::group_state_postgres_tests::{create_channel, http_auth};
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
    let per_minute = state.auth.config().rate_limits.human_messages_per_min;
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

    // Case 2b: `allow_nip_oa_auth = true` — non-member agent linked to member
    // owner `O` releases while `O` is a member, and fails once `O` is removed.
    let state_nip_oa = with_config(&b.f.state, |cfg| {
        cfg.allow_nip_oa_auth = true;
    });
    let msg2_ok = note(
        &b,
        b.channel,
        due + 45,
        "owner active under allow_nip_oa_auth",
        &[],
    );
    let addr2_ok = schedule(&b, &msg2_ok).await;
    pass(&state_nip_oa, due + 45).await;
    assert_eq!(outcome(&b, &addr2_ok).await, sent(&msg2_ok));
    assert_eq!(stored(&b, &[&msg2_ok]).await, vec![msg2_ok.id.to_hex()]);

    let msg2 = note(&b, b.channel, due + 60, "owner removed from relay", &[]);
    let addr2 = schedule(&b, &msg2).await;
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
