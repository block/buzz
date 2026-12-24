//! PostgreSQL contract for `unread_from_person` (`BUZZ_V1_HUMAN_UNREAD_SINCE`):
//! person vs agent classification, coalescing, cutover safety, bounded scan
//! floors, lost-write repair, and `since` propagation.

use super::*;
use chrono::Utc;

fn since_query(marker: Marker) -> Query {
    Query {
        kinds: RowKind::LIST.to_vec(),
        select: Select::Since(marker),
    }
}

async fn register_agent(f: &Fixture, agent: &Keys, owner: Option<&Keys>) {
    sqlx::query(
        "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (community_id, pubkey) DO UPDATE \
             SET agent_owner_pubkey = EXCLUDED.agent_owner_pubkey",
    )
    .bind(f.community.as_uuid())
    .bind(agent.public_key().to_bytes().as_slice())
    .bind(owner.map(|o| o.public_key().to_bytes().to_vec()))
    .execute(&f.pool)
    .await
    .expect("register agent");
}

async fn join_channel(f: &Fixture, channel: Uuid, member: &Keys) {
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey) \
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(f.community.as_uuid())
    .bind(channel)
    .bind(member.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("join channel");
}

async fn read_as(f: &Fixture, actor: &Keys, cutover: Option<DateTime<Utc>>, query: &Query) -> Page {
    f.db.activity(
        f.community,
        &actor.public_key(),
        DEFAULT_RETENTION_SECONDS,
        cutover,
        query,
    )
    .await
    .expect("read activity")
}

fn find_row<'a>(page: &'a Page, id: &str) -> &'a Row {
    page.rows
        .iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("row {id} missing from {:?}", page.rows))
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_core_rules_for_conversations_threads_and_mentions() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent = Keys::generate();
    let agent2 = Keys::generate();
    let ownerless_agent = Keys::generate();
    let late_owner_agent = Keys::generate();
    let no_user_row_person = Keys::generate();
    register_agent(&f, &agent, Some(&owner)).await;
    register_agent(&f, &agent2, Some(&owner)).await;
    register_agent(&f, &ownerless_agent, None).await;
    register_agent(&f, &late_owner_agent, None).await;
    for member in [
        &owner,
        &agent,
        &agent2,
        &ownerless_agent,
        &late_owner_agent,
        &no_user_row_person,
    ] {
        join_channel(&f, f.channel, member).await;
    }

    // Start `me` after a cutover in the past so `me`'s read floor >= cutover.
    let cutover = Utc::now() - chrono::Duration::seconds(5);
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;

    // 1. Agent-only post: unset cutover omits field; set cutover reports false.
    let root = f.post(&agent, "agent root", 10).await;
    let without = read_as(&f, &f.me, None, &all()).await;
    let ch_without = find_row(&without, &f.channel.to_string());
    assert!(ch_without.unread);
    assert_eq!(ch_without.unread_from_person, None);

    let with = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&with, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));

    // Mention rows omit `unread_from_person` even when cutover is set.
    let ping = f.event(&agent, 9, "ping", 11, vec![f.tag_me()]);
    f.store(&ping, f.channel, Some((&root, false))).await;
    let mentions = read_as(
        &f,
        &f.me,
        Some(cutover),
        &Query {
            select: Select::Mentions {
                before: None,
                limit: DEFAULT_LIMIT,
                unread: false,
            },
            ..all()
        },
    )
    .await;
    let mrow = find_row(&mentions, &ping.id.to_hex());
    assert!(mrow.unread);
    assert_eq!(mrow.unread_from_person, None);

    // Thread with only an agent reply has unread=true, unread_from_person=false.
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let trow = find_row(&page, &root.id.to_hex());
    assert!(trow.unread);
    assert_eq!(trow.unread_from_person, Some(false));

    // Muted row has unread=false, unread_from_person=false.
    assert_eq!(
        f.intent(ReadIntent::SetState {
            target: f.target(None),
            state: ReadState::Muted,
        })
        .await,
        IntentOutcome::Applied
    );
    let muted = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&muted, &f.channel.to_string());
    assert!(!ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));
    assert_eq!(
        f.intent(ReadIntent::SetState {
            target: f.target(None),
            state: ReadState::Default,
        })
        .await,
        IntentOutcome::Applied
    );

    // Whole-row mark_unread forces unread_from_person=true even on agent-only row.
    assert_eq!(f.mark_through(None, &root).await, IntentOutcome::Applied);
    let read_row = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&read_row, &f.channel.to_string());
    assert!(!ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));

    assert_eq!(
        f.intent(ReadIntent::MarkUnread {
            target: f.target(None),
            message_id: None,
        })
        .await,
        IntentOutcome::Applied
    );
    let flagged = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&flagged, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(true));

    // Mark unread from here on an agent message also forces unread_from_person=true.
    assert_eq!(f.mark_through(None, &root).await, IntentOutcome::Applied);
    assert_eq!(
        f.intent(ReadIntent::MarkUnread {
            target: f.target(None),
            message_id: Some(root.id.to_hex()),
        })
        .await,
        IntentOutcome::Applied
    );
    let from_here = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&from_here, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(true));
    assert_eq!(f.mark_through(None, &root).await, IntentOutcome::Applied);

    // 2. Author with no `users` row counts as a person (`NOT EXISTS`, never inner join).
    let stranger = f.post(&no_user_row_person, "stranger", 12).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(true)
    );
    assert_eq!(
        f.mark_through(None, &stranger).await,
        IntentOutcome::Applied
    );

    // 3. Ownerless agent (`agent_owner_pubkey IS NULL`) counts as a person.
    let bug_agent_msg = f.post(&ownerless_agent, "ownerless", 13).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(true)
    );
    assert_eq!(
        f.mark_through(None, &bug_agent_msg).await,
        IntentOutcome::Applied
    );

    // 4. Owner recorded AFTER an agent posted: old `person_*` stays true until read,
    //    subsequent posts by that agent are classified as agent (false).
    let before_link = f.post(&late_owner_agent, "before link", 14).await;
    register_agent(&f, &late_owner_agent, Some(&owner)).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(true)
    );
    assert_eq!(
        f.mark_through(None, &before_link).await,
        IntentOutcome::Applied
    );
    let _after_link = f.post(&late_owner_agent, "after link", 15).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));

    // 5. `["audience","agents"]` by a person never flips unread_from_person.
    let quiet_human = f.event(
        &f.other,
        9,
        "agents only",
        16,
        vec![Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&quiet_human, f.channel, None).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(false)
    );

    // 6. Broadcast reply by a person marks both channel and thread unread_from_person=true;
    //    reading it in its thread clears channel unread and unread_from_person to false.
    let bcast = f.event(&f.other, 9, "broadcast human", 17, vec![f.tag_me()]);
    f.store(&bcast, f.channel, Some((&root, true))).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(true)
    );
    assert_eq!(
        find_row(&page, &root.id.to_hex()).unread_from_person,
        Some(true)
    );
    assert_eq!(
        f.mark_through(Some(&root), &bcast).await,
        IntentOutcome::Applied
    );
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(!ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));

    // 7. Coalescing: Person A -> Agent B -> Agent C in one un-flushed batch retains Person A.
    let p_a = f.event(&f.other, 9, "person A", 18, vec![]);
    let a_b = f.event(&agent, 9, "agent B", 19, vec![]);
    let a_c = f.event(&agent2, 9, "agent C", 20, vec![]);
    f.insert(&p_a, f.channel, None).await;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    f.insert(&a_b, f.channel, None).await;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    f.insert(&a_c, f.channel, None).await;
    flush().await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(true));

    // Deleting agent head `a_c` preserves `person_*` (`p_a`).
    f.delete(&a_c).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(true)
    );

    // Deleting `p_a` rebuilds; earlier `bcast` was already behind `me`'s channel? No, channel
    // read_through is still `before_link` (bcast was read in thread, not channel), so mark_through
    // `a_b` first, then test delete of a new person message with no unread person behind it.
    assert_eq!(f.mark_through(None, &a_b).await, IntentOutcome::Applied);
    let temp_person = f.post(&f.other, "temp person", 21).await;
    let _after_temp = f.post(&agent, "agent after temp", 22).await;
    assert_eq!(
        find_row(
            &read_as(&f, &f.me, Some(cutover), &all()).await,
            &f.channel.to_string()
        )
        .unread_from_person,
        Some(true)
    );
    f.delete(&temp_person).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));

    // 8. Owner posts and then relays an agent message (`relayed-from`): v1 treats both as
    //    person; deleting the relayed message rebuilds to the owner's earlier post.
    let _ = f.mark_through(None, &_after_temp).await;
    let owner_own = f.post(&owner, "owner own", 23).await;
    let relayed = f.event(
        &owner,
        9,
        "owner relayed",
        24,
        vec![Tag::parse(["relayed-from", &agent.public_key().to_hex()]).expect("tag")],
    );
    f.store(&relayed, f.channel, None).await;
    let _agent_after_relay = f.post(&agent, "agent after relay", 25).await;
    assert_eq!(
        find_row(
            &read_as(&f, &f.me, Some(cutover), &all()).await,
            &f.channel.to_string()
        )
        .unread_from_person,
        Some(true)
    );
    f.delete(&relayed).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(true),
        "owner's earlier post must survive deleting the relayed post"
    );
    assert_eq!(
        f.mark_through(None, &owner_own).await,
        IntentOutcome::Applied
    );

    // 9. Own live post advances read position so subsequent agent post is false;
    //    own scheduled post does not advance read position so earlier person / scheduled stays true.
    let _my_live = f.post(&f.me, "my live", 26).await;
    let after_live = f.post(&agent, "agent after my live", 27).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));
    assert_eq!(
        f.mark_through(None, &after_live).await,
        IntentOutcome::Applied
    );

    let _alice_before_sched = f.post(&f.other, "alice before sched", 28).await;
    let my_sched = f.event(&f.me, 9, "my scheduled", 29, vec![]);
    f.release(&my_sched, None).await;
    let _agent_after_sched = f.post(&agent, "agent after sched", 30).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(true));
}

/// Lost person write followed by two agents (channel and thread): the freshness
/// probe catches it when `human_unread_since` is set (and skips it when unset),
/// and rebuild restores `unread_from_person = true`.
///
/// Mutation: drop the person arm from `channel_wanting` or `thread_wanting` -> RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_lost_person_write_behind_two_agents_is_repaired() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent1 = Keys::generate();
    let agent2 = Keys::generate();
    register_agent(&f, &agent1, Some(&owner)).await;
    register_agent(&f, &agent2, Some(&owner)).await;
    for member in [&owner, &agent1, &agent2] {
        join_channel(&f, f.channel, member).await;
    }

    let cutover = Utc::now() - chrono::Duration::seconds(5);
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;

    // Seed a thread root so both channel and thread are tested.
    let root = f.post(&agent1, "root", 10).await;
    let _ = f.mark_through(None, &root).await;

    // Person posts at offset 20, then two agents post at 30 and 31 (channel & thread).
    let _alice_ch = f.post(&f.other, "alice channel", 20).await;
    let _a1_ch = f.post(&agent1, "agent1 channel", 30).await;
    let _a2_ch = f.post(&agent2, "agent2 channel", 31).await;

    let _alice_th = f.event(&f.other, 9, "alice thread", 21, vec![f.tag_me()]);
    f.store(&_alice_th, f.channel, Some((&root, false))).await;
    let _a1_th = f.reply(&agent1, &root, "agent1 thread", 32).await;
    let _a2_th = f.reply(&agent2, &root, "agent2 thread", 33).await;

    // First read populates `seen_at` cleanly.
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;

    // Simulate that Alice's background write was lost (head = agent2, other = agent1,
    // seen_at is already caught up, person_* is NULL).
    sqlx::query(
        "UPDATE channel_heads SET person_id = NULL, person_created_at = NULL, \
            person_received_at = NULL, person_known_from = NULL \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("clear channel person");
    sqlx::query(
        "UPDATE thread_heads SET person_id = NULL, person_created_at = NULL, \
            person_received_at = NULL, person_known_from = NULL \
         WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(root.id.as_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("clear thread person");

    // Without cutover, the probe does not trigger a rebuild storm on legacy rows.
    let me = f.me.public_key().to_bytes();
    let mut conn = f.pool.acquire().await.expect("conn");
    assert!(
        fill::wanting_channels(&mut conn, f.community, &me, None, None)
            .await
            .expect("wanting channels")
            .is_empty()
    );
    assert!(
        fill::wanting_threads(&mut conn, f.community, &me, None, None)
            .await
            .expect("wanting threads")
            .is_empty()
    );

    // With cutover set, the probe catches both channel and thread!
    assert_eq!(
        fill::wanting_channels(&mut conn, f.community, &me, None, Some(cutover))
            .await
            .expect("wanting channels"),
        vec![f.channel]
    );
    assert_eq!(
        fill::wanting_threads(&mut conn, f.community, &me, None, Some(cutover))
            .await
            .expect("wanting threads"),
        vec![(f.channel, root.id.as_bytes().to_vec())]
    );
    drop(conn);

    // Reading with cutover repairs both rows and returns `unread_from_person = true`.
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(true)
    );
    assert_eq!(
        find_row(&page, &root.id.to_hex()).unread_from_person,
        Some(true)
    );
}

/// Old relay's late write before `$cutover` fails safe to `true`; after reading
/// past `$cutover`, an agent post is `false`, and a late-arriving person write
/// behind an agent head bumps `updated_at` so `since` reports `true`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_cutover_and_late_person_write_since() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent = Keys::generate();
    register_agent(&f, &agent, Some(&owner)).await;
    join_channel(&f, f.channel, &agent).await;

    // Account starts BEFORE the cutover.
    let _ = read_as(&f, &f.me, None, &all()).await;
    let cutover = Utc::now() + chrono::Duration::milliseconds(20);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // An old relay wrote a channel head without populating person_*.
    let pre_agent = f.post(&agent, "agent after cutover", 10).await;
    sqlx::query(
        "UPDATE channel_heads SET person_id = NULL, person_created_at = NULL, \
            person_received_at = NULL, person_known_from = NULL \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("simulate old relay");

    // Viewer's read position is still before `cutover` -> fail-safe `true`.
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(true));

    // Once viewer reads past `cutover`, the next agent post yields `false`.
    assert_eq!(
        f.mark_through(None, &pre_agent).await,
        IntentOutcome::Applied
    );
    let head_agent = f.post(&agent, "newer agent", 20).await;
    let head_at = f.received(&head_agent).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(false)
    );
    // Push the cutover, read position, and head update behind the 30 s
    // commit-skew window so `since(marker)` is quiet until the late person write.
    let old_cutover = cutover - chrono::Duration::seconds(120);
    sqlx::query(
        "UPDATE personal_read_frontiers \
         SET through_timestamp = through_timestamp - interval '60 seconds' \
         WHERE community_id = $1 AND actor = $2 AND channel_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("age frontier");
    sqlx::query("UPDATE personal_read_accounts SET started_at = $2 WHERE community_id = $1")
        .bind(f.community.as_uuid())
        .bind(old_cutover)
        .execute(&f.pool)
        .await
        .expect("age account start");
    f.quiet().await;
    let marker = read_as(&f, &f.me, Some(old_cutover), &all())
        .await
        .marker
        .expect("marker");
    assert!(
        read_as(&f, &f.me, Some(old_cutover), &since_query(marker))
            .await
            .rows
            .is_empty(),
        "quiet before late person write"
    );

    // Late-arriving person message whose `received_at` is behind `head_agent`
    // (but after viewer's `read_through`) updates `person_*` and bumps `updated_at`.
    let late_person = f.event(&f.other, 9, "late person", 19, vec![]);
    let (_, inserted) =
        f.db.insert_event_with_thread_metadata(
            crate::Scope::Channel(f.community, f.channel),
            &late_person,
            None,
        )
        .await
        .expect("insert late person");
    assert!(inserted);
    let late_at = head_at - chrono::Duration::milliseconds(1);
    sqlx::query(
        "UPDATE events SET received_at = $3 \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(late_person.id.as_bytes().as_slice())
    .bind(late_at)
    .execute(&f.pool)
    .await
    .expect("set late received_at");
    writer::write_late_for_test(
        &f.pool,
        f.community,
        f.channel,
        writer::LateWrite {
            head: Some((&late_person, late_at)),
            other: None,
            edit: None,
            reply: None,
        },
    )
    .await;

    let delta = read_as(&f, &f.me, Some(old_cutover), &since_query(marker)).await;
    let ch = find_row(&delta, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(true));
    assert_eq!(
        ch.preview.as_ref().map(|p| p.id.as_str()),
        Some(head_agent.id.to_hex().as_str()),
        "head stayed the agent message while person_* updated"
    );
}

/// Distrusted row with > `FILL_SCAN` (512) newer events:
/// - when repair is skipped, answers `true` (fail-safe via `seen_at IS NULL`);
/// - when rebuilt, records `person_known_from = oldest_scanned_created_at + 900s`,
///   answering `true` below the floor and `false` above it;
/// - a subsequent rebuild with no gap keeps the existing floor instead of raising it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_distrusted_scan_floor_preserves_valid_floor_and_fails_safe_when_skipped() {
    use super::test_hooks::{set_freshness, Freshness, Query as HookQuery};

    let f = fixture().await;
    let owner = Keys::generate();
    let agent = Keys::generate();
    let viewer_above = Keys::generate();
    register_agent(&f, &agent, Some(&owner)).await;
    join_channel(&f, f.channel, &agent).await;
    join_channel(&f, f.channel, &viewer_above).await;

    let cutover = Utc::now() - chrono::Duration::seconds(7200);
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;
    let _ = read_as(&f, &viewer_above, Some(cutover), &all()).await;

    // Seed 525 agent events spaced 3 seconds apart (spanning 1575 s > 900 s
    // so `oldest_scanned_created_at + 900s` sits cleanly between `oldest` and `newest`,
    // while the newest events stay inside ingest's `created_at` floor).
    let start_ts = Timestamp::now().as_secs() - 2000;
    let mut events = Vec::with_capacity(525);
    let mut ids = Vec::with_capacity(525);
    let mut created_ats = Vec::with_capacity(525);
    let mut received_ats = Vec::with_capacity(525);
    for i in 0..525_u64 {
        let ts = start_ts + i * 3;
        let ev = EventBuilder::new(Kind::Custom(9), format!("agent {i}"))
            .custom_created_at(Timestamp::from(ts))
            .sign_with_keys(&agent)
            .expect("sign");
        let dt = DateTime::from_timestamp(ts as i64, 0).expect("dt");
        ids.push(ev.id.as_bytes().to_vec());
        created_ats.push(dt);
        received_ats.push(dt);
        events.push(ev);
    }
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, received_at, kind, tags, content, sig, channel_id) \
         SELECT $1, id, $2, created_at, received_at, 9, '[]'::jsonb, 'agent', $3, $4 \
         FROM unnest($5::bytea[], $6::timestamptz[], $7::timestamptz[]) AS t(id, created_at, received_at)",
    )
    .bind(f.community.as_uuid())
    .bind(agent.public_key().to_bytes().as_slice())
    .bind(vec![0_u8; 64])
    .bind(f.channel)
    .bind(&ids)
    .bind(&created_ats)
    .bind(&received_ats)
    .execute(&f.pool)
    .await
    .expect("bulk insert 525 agent events");

    // Seed a distrusted `channel_heads` row (`seen_at = NULL`, head = newest agent).
    let newest = events.last().expect("newest");
    let newest_dt = *created_ats.last().expect("newest_dt");
    sqlx::query(
        "INSERT INTO channel_heads (community_id, channel_id, head_id, head_created_at, \
            head_received_at, head_pubkey, head_text, seen_at, updated_at) \
         VALUES ($1, $2, $3, $4, $4, $5, 'agent', NULL, clock_timestamp()) \
         ON CONFLICT (community_id, channel_id) DO UPDATE \
             SET head_id = EXCLUDED.head_id, head_created_at = EXCLUDED.head_created_at, \
                 head_received_at = EXCLUDED.head_received_at, head_pubkey = EXCLUDED.head_pubkey, \
                 person_id = NULL, person_created_at = NULL, person_received_at = NULL, \
                 person_known_from = NULL, seen_at = NULL, updated_at = clock_timestamp()",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(newest.id.as_bytes().as_slice())
    .bind(newest_dt)
    .bind(agent.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("seed distrusted head");

    // Set `me`'s read position BELOW the 512-event floor, and `viewer_above`'s ABOVE it.
    let expected_oldest = created_ats[525 - FILL_SCAN as usize];
    let expected_floor = expected_oldest + chrono::Duration::seconds(900);
    let below_pos = expected_floor - chrono::Duration::seconds(10);
    let above_pos = expected_floor + chrono::Duration::seconds(5);
    // Keep both viewers' account start_at <= below_pos so POSITION equals through_timestamp.
    sqlx::query("UPDATE personal_read_accounts SET started_at = $2 WHERE community_id = $1")
        .bind(f.community.as_uuid())
        .bind(cutover)
        .execute(&f.pool)
        .await
        .expect("backdate account start");
    for (viewer, pos) in [(&f.me, below_pos), (&viewer_above, above_pos)] {
        sqlx::query(
            "INSERT INTO personal_read_frontiers (community_id, actor, channel_id, root_id, through_timestamp, state, marked_unread) \
             VALUES ($1, $2, $3, ''::bytea, $4, 'default', false) \
             ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE \
                 SET through_timestamp = EXCLUDED.through_timestamp, marked_unread = false",
        )
        .bind(f.community.as_uuid())
        .bind(viewer.public_key().to_bytes().as_slice())
        .bind(f.channel)
        .bind(pos)
        .execute(&f.pool)
        .await
        .expect("set frontier");
    }

    // 1. When repair is skipped (stalled freshness check), even `viewer_above` gets `true`
    //    because `seen_at IS NULL`.
    set_freshness(f.community, Some(Freshness::Stalls(HookQuery::Channels)));
    let stalled = read_as(&f, &viewer_above, Some(cutover), &all()).await;
    set_freshness(f.community, None);
    let ch = find_row(&stalled, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(true));

    // 2. With freshness enabled, rebuild scans 512 events and sets `person_known_from`.
    let above_page = read_as(&f, &viewer_above, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&above_page, &f.channel.to_string()).unread_from_person,
        Some(false)
    );
    let below_page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&below_page, &f.channel.to_string()).unread_from_person,
        Some(true)
    );
    let stored_floor: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT person_known_from FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("read floor");
    assert_eq!(stored_floor, Some(expected_floor));

    // 3. Post 10 more agent messages and delete the newest agent head (triggering a rebuild
    //    with NO gap past `seen_at`): `person_known_from` must stay at `expected_floor`!
    let mut last_new = None;
    for j in 0..10_u64 {
        let ts = start_ts + (525 + j) * 3;
        let ev = EventBuilder::new(Kind::Custom(9), format!("extra {j}"))
            .custom_created_at(Timestamp::from(ts))
            .sign_with_keys(&agent)
            .expect("sign");
        f.store(&ev, f.channel, None).await;
        last_new = Some(ev);
    }
    f.delete(&last_new.expect("last")).await;
    let after_rebuild = read_as(&f, &viewer_above, Some(cutover), &all()).await;
    let floor_after: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT person_known_from FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("read floor after rebuild");
    assert_eq!(
        floor_after,
        Some(expected_floor),
        "rebuild with no gap must not raise a valid person_known_from floor"
    );
    assert_eq!(
        find_row(&after_rebuild, &f.channel.to_string()).unread_from_person,
        Some(false)
    );
}

/// When one viewer's read repairs a distrusted agent-led row (`seen_at` NULL -> non-NULL),
/// `updated_at` bumps so a second viewer's `since` read reports the flip from `true` to `false`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_second_viewer_since_sees_first_viewers_repair() {
    use super::test_hooks::{set_freshness, Freshness, Query as HookQuery};

    let f = fixture().await;
    let owner = Keys::generate();
    let agent = Keys::generate();
    let viewer2 = Keys::generate();
    register_agent(&f, &agent, Some(&owner)).await;
    join_channel(&f, f.channel, &agent).await;
    join_channel(&f, f.channel, &viewer2).await;

    let cutover = Utc::now() - chrono::Duration::seconds(5);
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;
    let _ = read_as(&f, &viewer2, Some(cutover), &all()).await;

    let _msg = f.post(&agent, "agent ping", 10).await;
    // Distrust the row (`seen_at = NULL`) and age `updated_at` behind the skew window.
    sqlx::query(
        "UPDATE channel_heads SET seen_at = NULL, updated_at = updated_at - interval '1 hour' \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("distrust row");

    // Viewer 2 reads while repair stalls -> sees fail-safe `true` and records `marker`.
    set_freshness(f.community, Some(Freshness::Stalls(HookQuery::Channels)));
    let before = read_as(&f, &viewer2, Some(cutover), &all()).await;
    set_freshness(f.community, None);
    let ch_before = find_row(&before, &f.channel.to_string());
    assert!(ch_before.unread);
    assert_eq!(ch_before.unread_from_person, Some(true));
    let marker = before.marker.expect("marker");

    // Viewer 1's read repairs the row (`seen_at` NULL -> non-NULL, bumping `updated_at`).
    let repaired = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&repaired, &f.channel.to_string()).unread_from_person,
        Some(false)
    );

    // Viewer 2's `since` read now receives the row with `unread_from_person = false`.
    let delta = read_as(&f, &viewer2, Some(cutover), &since_query(marker)).await;
    let ch_after = find_row(&delta, &f.channel.to_string());
    assert!(ch_after.unread);
    assert_eq!(ch_after.unread_from_person, Some(false));
}
