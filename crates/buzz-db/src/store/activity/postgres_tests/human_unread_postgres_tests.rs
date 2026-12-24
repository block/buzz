//! PostgreSQL contract for `unread_from_person` (`BUZZ_V1_HUMAN_UNREAD_SINCE`):
//! person vs agent classification, coalescing, cutover safety, bounded scan
//! floors, lost-write repair, and `since` propagation.

use super::*;
use chrono::Utc;
use sqlx::Row as _;

async fn db_now(f: &Fixture) -> DateTime<Utc> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&f.pool)
        .await
        .expect("db clock_timestamp")
}

async fn set_account_start(f: &Fixture, actor: &Keys, at: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO personal_read_accounts (community_id, actor, started_at) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (community_id, actor) DO UPDATE SET started_at = EXCLUDED.started_at",
    )
    .bind(f.community.as_uuid())
    .bind(actor.public_key().to_bytes().as_slice())
    .bind(at)
    .execute(&f.pool)
    .await
    .expect("set account start");
}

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

    // Start `me` explicitly at/after `cutover` on DB clock so `me`'s read floor >= cutover.
    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(60);
    set_account_start(&f, &f.me, now - chrono::Duration::seconds(30)).await;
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

    // 7. Coalescing: Person A -> Agent B -> Agent C in one deterministic batch retains Person A.
    let p_a = f.event(&f.other, 9, "person A", 18, vec![]);
    let a_b = f.event(&agent, 9, "agent B", 19, vec![]);
    let a_c = f.event(&agent2, 9, "agent C", 20, vec![]);
    f.lose(&p_a, None).await;
    f.lose(&a_b, None).await;
    f.lose(&a_c, None).await;
    let base_at = db_now(&f).await;
    let t_a = base_at + chrono::Duration::milliseconds(10);
    let t_b = base_at + chrono::Duration::milliseconds(20);
    let t_c = base_at + chrono::Duration::milliseconds(30);
    f.arrive(&p_a, t_a).await;
    f.arrive(&a_b, t_b).await;
    f.arrive(&a_c, t_c).await;
    writer::write_coalesced_for_test(
        &f.pool,
        f.community,
        f.channel,
        &[(&p_a, t_a), (&a_b, t_b), (&a_c, t_c)],
    )
    .await;
    // Verify the coalesced batch stored head = a_c, other = a_b, person = p_a BEFORE any read.
    let row = sqlx::query(
        "SELECT head_id, other_id, person_id FROM channel_heads \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("read coalesced head");
    let stored_head: Option<Vec<u8>> = row.try_get("head_id").expect("head_id");
    let stored_other: Option<Vec<u8>> = row.try_get("other_id").expect("other_id");
    let stored_person: Option<Vec<u8>> = row.try_get("person_id").expect("person_id");
    assert_eq!(stored_head.as_deref(), Some(a_c.id.as_bytes().as_slice()));
    assert_eq!(stored_other.as_deref(), Some(a_b.id.as_bytes().as_slice()));
    assert_eq!(stored_person.as_deref(), Some(p_a.id.as_bytes().as_slice()));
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

    // Advance channel read_through past `a_b`, then delete a newer person
    // message behind an agent head to verify the rebuild clears `person_*`.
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

    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(60);
    set_account_start(&f, &f.me, now - chrono::Duration::seconds(30)).await;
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
/// behind two distinct newer agents bumps `updated_at` (without changing `head`
/// or `other`) so `since` reports `true`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_cutover_and_late_person_write_since() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent1 = Keys::generate();
    let agent2 = Keys::generate();
    register_agent(&f, &agent1, Some(&owner)).await;
    register_agent(&f, &agent2, Some(&owner)).await;
    join_channel(&f, f.channel, &agent1).await;
    join_channel(&f, f.channel, &agent2).await;

    // Set account start and cutover explicitly on DB clock (no host/DB clock skew):
    // account starts strictly BEFORE `cutover`, while posts arrive AFTER `cutover`.
    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(60);
    set_account_start(&f, &f.me, cutover - chrono::Duration::seconds(60)).await;

    // An old relay wrote a channel head without populating person_*.
    let pre_agent = f.post(&agent1, "agent after cutover", 10).await;
    sqlx::query(
        "UPDATE channel_heads SET person_id = NULL, person_created_at = NULL, \
            person_received_at = NULL, person_known_from = NULL, person_checked_at = NULL \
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

    // Once viewer reads past `cutover`, two distinct newer agents post top-level
    // so `head = agent2` and `other = agent1`, yielding `false`.
    assert_eq!(
        f.mark_through(None, &pre_agent).await,
        IntentOutcome::Applied
    );
    let other_agent = f.post(&agent1, "newer agent 1", 20).await;
    let other_at = f.received(&other_agent).await;
    let head_agent = f.post(&agent2, "newer agent 2", 21).await;
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(false)
    );

    // Push cutover, read position, account start, membership sync, and head
    // update behind the 30 s commit-skew window so `since(marker)` is quiet
    // until the late person write.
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
    set_account_start(&f, &f.me, old_cutover).await;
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

    let updated_before: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("updated_at before");

    // Late-arriving person message strictly behind BOTH `head_agent` and `other_agent`
    // (but after viewer's `read_through`) updates only `person_*` and bumps `updated_at`.
    let late_person = f.event(&f.other, 9, "late person", 19, vec![]);
    f.lose(&late_person, None).await;
    let late_at = other_at - chrono::Duration::milliseconds(1);
    f.arrive(&late_person, late_at).await;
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

    // Verify stored `person_id`, untouched `head`/`other`, and bumped `updated_at`
    // BEFORE any read can repair the row.
    let row = sqlx::query(
        "SELECT head_id, other_id, person_id, updated_at FROM channel_heads \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("stored head after late person write");
    let stored_head: Option<Vec<u8>> = row.try_get("head_id").expect("head_id");
    let stored_other: Option<Vec<u8>> = row.try_get("other_id").expect("other_id");
    let stored_person: Option<Vec<u8>> = row.try_get("person_id").expect("person_id");
    let updated_after: DateTime<Utc> = row.try_get("updated_at").expect("updated_at");
    assert_eq!(
        stored_head.as_deref(),
        Some(head_agent.id.as_bytes().as_slice()),
        "head must stay agent2"
    );
    assert_eq!(
        stored_other.as_deref(),
        Some(other_agent.id.as_bytes().as_slice()),
        "other must stay agent1"
    );
    assert_eq!(
        stored_person.as_deref(),
        Some(late_person.id.as_bytes().as_slice()),
        "late write must store person_id directly"
    );
    assert!(
        updated_after > updated_before,
        "person_id update behind two newer agents must bump updated_at directly"
    );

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

    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(7200);
    set_account_start(&f, &f.me, cutover).await;
    set_account_start(&f, &viewer_above, cutover).await;
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;
    let _ = read_as(&f, &viewer_above, Some(cutover), &all()).await;

    // Seed 525 agent events spaced 3 seconds apart (spanning 1575 s > 900 s
    // so `oldest_scanned_created_at + 900s` sits cleanly between `oldest` and `newest`,
    // while the newest events stay inside ingest's `created_at` floor).
    let start_ts = (now.timestamp() - 2000) as u64;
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

    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(120);
    set_account_start(&f, &f.me, now - chrono::Duration::seconds(60)).await;
    set_account_start(&f, &viewer2, now - chrono::Duration::seconds(60)).await;
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;
    let _ = read_as(&f, &viewer2, Some(cutover), &all()).await;

    let _msg = f.post(&agent, "agent ping", 10).await;
    // Distrust the row (`seen_at = NULL`) and age every shared/membership stamp
    // (including `viewer2`'s `channel_members.sync_modified_at`) behind the 30 s
    // skew window so a recent join cannot return the row on `since`.
    sqlx::query(
        "UPDATE channel_heads SET seen_at = NULL, person_checked_at = NULL \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("distrust row");
    f.quiet().await;

    // Viewer 2 reads while repair stalls -> sees fail-safe `true` and records `marker`.
    set_freshness(f.community, Some(Freshness::Stalls(HookQuery::Channels)));
    let before = read_as(&f, &viewer2, Some(cutover), &all()).await;
    let ch_before = find_row(&before, &f.channel.to_string());
    assert!(ch_before.unread);
    assert_eq!(ch_before.unread_from_person, Some(true));
    let marker = before.marker.expect("marker");
    assert!(
        read_as(&f, &viewer2, Some(cutover), &since_query(marker))
            .await
            .rows
            .is_empty(),
        "viewer2's aged membership must keep since quiet before repair"
    );
    set_freshness(f.community, None);

    let updated_before: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("updated_at before repair");

    // Viewer 1's read repairs the row (`seen_at` NULL -> non-NULL, bumping `updated_at`).
    let repaired = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&repaired, &f.channel.to_string()).unread_from_person,
        Some(false)
    );
    let updated_after: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("updated_at after repair");
    assert!(
        updated_after > updated_before,
        "repairing distrusted agent-led row must bump updated_at"
    );

    // Viewer 2's `since` read now receives the row with `unread_from_person = false`.
    let delta = read_as(&f, &viewer2, Some(cutover), &since_query(marker)).await;
    let ch_after = find_row(&delta, &f.channel.to_string());
    assert!(ch_after.unread);
    assert_eq!(ch_after.unread_from_person, Some(false));
}

/// Idle agent-topped channel with older non-broadcast human thread replies:
/// - with cutover unset, `wanting_channels` is empty;
/// - with cutover set, the first read advances `person_checked_at` without
///   bumping `updated_at` (keeping `since` quiet), and subsequent reads find
///   `wanting_channels` empty instead of repeating thread/tag lookups;
/// - a missed top-level person message arriving after `person_checked_at`
///   behind two newer agents is still detected and repaired.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_idle_thread_replies_advance_person_checked_at_without_churn() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent1 = Keys::generate();
    let agent2 = Keys::generate();
    register_agent(&f, &agent1, Some(&owner)).await;
    register_agent(&f, &agent2, Some(&owner)).await;
    for member in [&owner, &agent1, &agent2] {
        join_channel(&f, f.channel, member).await;
    }

    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(600);
    set_account_start(&f, &f.me, cutover).await;
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;

    // Seed a root, an older non-broadcast person thread reply (> 30 s old),
    // and two newer top-level agent posts (> 30 s old so channel is idle).
    let root = f.event(&agent1, 9, "root", 10, vec![]);
    let reply = f.event(&f.other, 9, "person thread reply", 15, vec![]);
    let a1 = f.event(&agent1, 9, "agent1 top", 20, vec![]);
    let a2 = f.event(&agent2, 9, "agent2 top", 21, vec![]);
    f.store(&root, f.channel, None).await;
    f.store(&reply, f.channel, Some((&root, false))).await;
    f.store(&a1, f.channel, None).await;
    f.store(&a2, f.channel, None).await;

    // Backdate arrivals past the 30 s commit-skew window (still within the 900 s probe window).
    let t_root = now - chrono::Duration::seconds(200);
    let t_reply = now - chrono::Duration::seconds(120);
    let t_a1 = now - chrono::Duration::seconds(60);
    let t_a2 = now - chrono::Duration::seconds(50);
    f.arrive(&root, t_root).await;
    f.arrive(&reply, t_reply).await;
    f.arrive(&a1, t_a1).await;
    f.arrive(&a2, t_a2).await;
    sqlx::query(
        "UPDATE channel_heads \
         SET head_id = $3, head_created_at = $4, head_received_at = $5, head_pubkey = $6, \
             other_id = $7, other_created_at = $8, other_received_at = $9, \
             person_id = NULL, person_created_at = NULL, person_received_at = NULL, \
             person_known_from = NULL, person_checked_at = NULL, seen_at = $4 \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(a2.id.as_bytes().as_slice())
    .bind(DateTime::from_timestamp(a2.created_at.as_secs() as i64, 0).expect("ts"))
    .bind(t_a2)
    .bind(agent2.public_key().to_bytes().as_slice())
    .bind(a1.id.as_bytes().as_slice())
    .bind(DateTime::from_timestamp(a1.created_at.as_secs() as i64, 0).expect("ts"))
    .bind(t_a1)
    .execute(&f.pool)
    .await
    .expect("seed idle agent-topped head");
    f.quiet().await;

    let me = f.me.public_key().to_bytes();
    let mut conn = f.pool.acquire().await.expect("conn");
    // Unset cutover: zero rebuilds and zero watermark advances.
    let unset_probe = fill::probe_channels(&mut conn, f.community, &me, None, None)
        .await
        .expect("probe unset");
    assert!(unset_probe.rebuild.is_empty() && unset_probe.checked.is_empty());

    // With cutover set, a non-eligible person thread reply behind two agents
    // must NOT trigger a locked rebuild: only a lightweight watermark advance.
    let before_probe = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe before read 1");
    assert!(
        before_probe.rebuild.is_empty(),
        "thread-only person reply must not request a locked rebuild"
    );
    assert_eq!(before_probe.checked.len(), 1);
    assert_eq!(before_probe.checked[0].channel_id, f.channel);
    assert_eq!(before_probe.checked[0].checked_at, t_a2);
    drop(conn);

    let updated_before: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("updated_at before");

    // Take a marker before Read #1 advances `person_checked_at`.
    let marker = read_as(&f, &f.me, None, &all())
        .await
        .marker
        .expect("marker");

    // Read #1 with cutover set stamps `person_checked_at` without bumping `updated_at`.
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    let ch = find_row(&page, &f.channel.to_string());
    assert!(ch.unread);
    assert_eq!(ch.unread_from_person, Some(false));

    let (checked_at, updated_after): (Option<DateTime<Utc>>, DateTime<Utc>) = sqlx::query_as(
        "SELECT person_checked_at, updated_at FROM channel_heads \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("checked_at after read 1");
    assert_eq!(
        checked_at,
        Some(t_a2),
        "idle channel advances watermark to head_received_at"
    );
    assert_eq!(
        updated_after, updated_before,
        "advancing person_checked_at alone must not bump updated_at"
    );
    assert!(
        read_as(&f, &f.me, Some(cutover), &since_query(marker))
            .await
            .rows
            .is_empty(),
        "since must stay quiet after watermark-only advance"
    );

    // Read #2: neither rebuild nor watermark advance is needed.
    let mut conn = f.pool.acquire().await.expect("conn");
    let after_probe = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe read 2");
    assert!(
        after_probe.rebuild.is_empty() && after_probe.checked.is_empty(),
        "repeated unchanged read must skip already-checked thread replies"
    );

    // A later lost top-level person message behind two newer agents (arriving
    // after `person_checked_at`) is still caught and repaired.
    let missed = f.event(&f.other, 9, "missed person", 25, vec![]);
    f.lose(&missed, None).await;
    let t_missed = now - chrono::Duration::seconds(10);
    f.arrive(&missed, t_missed).await;
    let _a3 = f.post(&agent1, "agent1 newer", 26).await;
    let _a4 = f.post(&agent2, "agent2 newer", 27).await;

    assert_eq!(
        fill::wanting_channels(&mut conn, f.community, &me, None, Some(cutover))
            .await
            .expect("wanting after lost person"),
        vec![f.channel]
    );
    drop(conn);

    let repaired = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&repaired, &f.channel.to_string()).unread_from_person,
        Some(true)
    );
}

/// Agent-only channels and threads advance `person_checked_at` after one pass
/// (without triggering a locked rebuild or bumping `updated_at`), respect the
/// 30 s commit-skew overlap for recent posts without per-read write churn, and
/// make subsequent unchanged reads skip `users` lookups entirely.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_agent_only_channel_and_thread_advance_person_checked_at() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent1 = Keys::generate();
    let agent2 = Keys::generate();
    register_agent(&f, &agent1, Some(&owner)).await;
    register_agent(&f, &agent2, Some(&owner)).await;
    for member in [&owner, &agent1, &agent2] {
        join_channel(&f, f.channel, member).await;
    }

    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(600);
    set_account_start(&f, &f.me, cutover).await;
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;

    // Seed an agent-only channel and an agent-only thread, all > 30 s old.
    let root = f.event(&agent1, 9, "agent root", 10, vec![]);
    let a1 = f.event(&agent1, 9, "agent1 top", 15, vec![]);
    let a2 = f.event(&agent2, 9, "agent2 top", 16, vec![]);
    let r1 = f.event(&agent1, 9, "agent1 reply", 17, vec![]);
    let r2 = f.event(&agent2, 9, "agent2 reply", 18, vec![]);
    f.store(&root, f.channel, None).await;
    f.store(&a1, f.channel, None).await;
    f.store(&a2, f.channel, None).await;
    f.store(&r1, f.channel, Some((&root, false))).await;
    f.store(&r2, f.channel, Some((&root, false))).await;

    let t_root = now - chrono::Duration::seconds(200);
    let t_a1 = now - chrono::Duration::seconds(120);
    let t_a2 = now - chrono::Duration::seconds(60);
    let t_r1 = now - chrono::Duration::seconds(110);
    let t_r2 = now - chrono::Duration::seconds(55);
    f.arrive(&root, t_root).await;
    f.arrive(&a1, t_a1).await;
    f.arrive(&a2, t_a2).await;
    f.arrive(&r1, t_r1).await;
    f.arrive(&r2, t_r2).await;

    let root_id = root.id.as_bytes().to_vec();
    sqlx::query(
        "INSERT INTO personal_read_frontiers \
            (community_id, actor, channel_id, root_id, state, engaged_at, seq) \
         VALUES ($1, $2, $3, $4, 'followed', now(), 1) \
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE \
            SET state = 'followed', engaged_at = now()",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .bind(f.channel)
    .bind(&root_id)
    .execute(&f.pool)
    .await
    .expect("follow thread");

    let ts = |ev: &nostr::Event| {
        DateTime::from_timestamp(ev.created_at.as_secs() as i64, 0).expect("ts")
    };
    sqlx::query(
        "UPDATE channel_heads \
         SET head_id = $3, head_created_at = $4, head_received_at = $5, head_pubkey = $6, \
             other_id = $7, other_created_at = $8, other_received_at = $9, \
             person_id = NULL, person_created_at = NULL, person_received_at = NULL, \
             person_known_from = NULL, person_checked_at = NULL, seen_at = $10 \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(a2.id.as_bytes().as_slice())
    .bind(ts(&a2))
    .bind(t_a2)
    .bind(agent2.public_key().to_bytes().as_slice())
    .bind(a1.id.as_bytes().as_slice())
    .bind(ts(&a1))
    .bind(t_a1)
    .bind(ts(&r2))
    .execute(&f.pool)
    .await
    .expect("seed channel_heads");

    sqlx::query(
        "UPDATE thread_heads \
         SET activity_id = $3, activity_created_at = $4, activity_at = $5, activity_pubkey = $6, \
             other_id = $7, other_created_at = $8, other_received_at = $9, \
             person_id = NULL, person_created_at = NULL, person_received_at = NULL, \
             person_known_from = NULL, person_checked_at = NULL, seen_at = $4 \
         WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&root_id)
    .bind(r2.id.as_bytes().as_slice())
    .bind(ts(&r2))
    .bind(t_r2)
    .bind(agent2.public_key().to_bytes().as_slice())
    .bind(r1.id.as_bytes().as_slice())
    .bind(ts(&r1))
    .bind(t_r1)
    .execute(&f.pool)
    .await
    .expect("seed thread_heads");
    f.quiet().await;

    let me = f.me.public_key().to_bytes();
    let mut conn = f.pool.acquire().await.expect("conn");
    let ch_probe = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe agent-only channel");
    assert!(ch_probe.rebuild.is_empty());
    assert_eq!(ch_probe.checked.len(), 1);
    assert_eq!(ch_probe.checked[0].checked_at, t_a2);

    let th_probe = fill::probe_threads(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe agent-only thread");
    assert!(th_probe.rebuild.is_empty());
    assert_eq!(th_probe.checked.len(), 1);
    assert_eq!(th_probe.checked[0].root_id, root_id);
    assert_eq!(th_probe.checked[0].checked_at, t_r2);
    drop(conn);

    let ch_updated_before: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("ch updated_at");
    let th_updated_before: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM thread_heads WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&root_id)
    .fetch_one(&f.pool)
    .await
    .expect("th updated_at");

    // Read #1 advances both watermarks without bumping updated_at.
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(false)
    );
    assert_eq!(
        find_row(&page, &root.id.to_hex()).unread_from_person,
        Some(false)
    );

    let (ch_checked, ch_updated_after): (Option<DateTime<Utc>>, DateTime<Utc>) = sqlx::query_as(
        "SELECT person_checked_at, updated_at FROM channel_heads \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("ch after");
    assert_eq!(ch_checked, Some(t_a2));
    assert_eq!(ch_updated_after, ch_updated_before);

    let (th_checked, th_updated_after): (Option<DateTime<Utc>>, DateTime<Utc>) = sqlx::query_as(
        "SELECT person_checked_at, updated_at FROM thread_heads \
         WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&root_id)
    .fetch_one(&f.pool)
    .await
    .expect("th after");
    assert_eq!(th_checked, Some(t_r2));
    assert_eq!(th_updated_after, th_updated_before);

    // Read #2: both probes are completely empty.
    let mut conn = f.pool.acquire().await.expect("conn");
    let ch_probe2 = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe ch 2");
    let th_probe2 = fill::probe_threads(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe th 2");
    assert!(ch_probe2.rebuild.is_empty() && ch_probe2.checked.is_empty());
    assert!(th_probe2.rebuild.is_empty() && th_probe2.checked.is_empty());
    drop(conn);

    // A fresh agent post (< 30 s old) advances `head_received_at` past the aged
    // thread reply `r2` (`t_r2 = now - 55 s > t_a2 = now - 60 s`). One read
    // advances `person_checked_at` past `r2` up to the 30 s commit-skew overlap
    // (staying strictly below the fresh post), and an immediate repeat probe
    // returns empty (zero per-read watermark write churn).
    let _fresh = f.post(&agent1, "agent1 fresh", 30).await;
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;
    let (ch_checked_fresh, fresh_head): (Option<DateTime<Utc>>, DateTime<Utc>) = sqlx::query_as(
        "SELECT person_checked_at, head_received_at FROM channel_heads \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("ch after fresh");
    let ch_checked_fresh = ch_checked_fresh.expect("person_checked_at advanced past r2");
    assert!(ch_checked_fresh >= t_r2);
    assert!(
        ch_checked_fresh < fresh_head,
        "watermark must respect the 30 s commit-skew overlap before a fresh post"
    );
    let mut conn = f.pool.acquire().await.expect("conn");
    let fresh_probe = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe fresh");
    assert!(fresh_probe.rebuild.is_empty());
    assert!(
        fresh_probe.checked.is_empty(),
        "no aged events in (person_checked_at, now - 30s] means zero watermark churn"
    );
}

/// Reaction-masked agent head + person thread reply:
/// when two top-level agent posts were signed slightly earlier and 511
/// reactions follow (pushing both agents past `FILL_SCAN`), a person thread
/// reply still inside `FILL_SCAN` must NOT trigger a locked rebuild or a
/// repeated rebuild loop — both the lightweight watermark advance and a full
/// rebuild advance `person_checked_at` using the surviving `h.head_received_at`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn human_unread_reaction_masked_thread_reply_avoids_rebuild_loop() {
    let f = fixture().await;
    let owner = Keys::generate();
    let agent1 = Keys::generate();
    let agent2 = Keys::generate();
    register_agent(&f, &agent1, Some(&owner)).await;
    register_agent(&f, &agent2, Some(&owner)).await;
    for member in [&owner, &agent1, &agent2] {
        join_channel(&f, f.channel, member).await;
    }

    let now = db_now(&f).await;
    let cutover = now - chrono::Duration::seconds(600);
    set_account_start(&f, &f.me, cutover).await;
    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;

    let root = f.event(&agent1, 9, "old root", 1, vec![]);
    let a1 = f.event(&agent1, 9, "agent1 earlier signed", 10, vec![]);
    let a2 = f.event(&agent2, 9, "agent2 earlier signed", 11, vec![]);
    let reply = f.event(&f.other, 9, "person thread reply", 20, vec![]);
    f.store(&root, f.channel, None).await;
    f.store(&a1, f.channel, None).await;
    f.store(&a2, f.channel, None).await;
    f.store(&reply, f.channel, Some((&root, false))).await;

    let t_root = cutover - chrono::Duration::seconds(60);
    let t_reply = now - chrono::Duration::seconds(70);
    let t_a1 = now - chrono::Duration::seconds(60);
    let t_a2 = now - chrono::Duration::seconds(55);
    f.arrive(&root, t_root).await;
    f.arrive(&reply, t_reply).await;
    f.arrive(&a1, t_a1).await;
    f.arrive(&a2, t_a2).await;

    let ts = |ev: &nostr::Event| {
        DateTime::from_timestamp(ev.created_at.as_secs() as i64, 0).expect("ts")
    };

    // Bulk-insert 511 reactions signed after `reply` so `a1` and `a2` fall
    // outside `ORDER BY created_at DESC, id LIMIT 512`, while `reply` stays in.
    let newest_reaction_ts: DateTime<Utc> = sqlx::query_scalar(
        "WITH ins AS ( \
             INSERT INTO events (id, community_id, pubkey, created_at, received_at, \
                 kind, tags, content, sig, channel_id) \
             SELECT decode(md5('rx_' || g) || md5('rx2_' || g), 'hex'), \
                    $1, $2, \
                    $3 + make_interval(secs => g * 0.5), \
                    $3 + make_interval(secs => g * 0.5), \
                    7, '[]'::jsonb, '+', decode(repeat('aa', 64), 'hex'), $4 \
             FROM generate_series(1, 511) AS g \
             RETURNING created_at \
         ) SELECT max(created_at) FROM ins",
    )
    .bind(f.community.as_uuid())
    .bind(f.other.public_key().to_bytes().as_slice())
    .bind(ts(&reply) + chrono::Duration::seconds(1))
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("insert 511 reactions");

    sqlx::query(
        "UPDATE channel_heads \
         SET head_id = $3, head_created_at = $4, head_received_at = $5, head_pubkey = $6, \
             other_id = $7, other_created_at = $8, other_received_at = $9, \
             person_id = NULL, person_created_at = NULL, person_received_at = NULL, \
             person_known_from = NULL, person_checked_at = NULL, seen_at = $10 \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(a2.id.as_bytes().as_slice())
    .bind(ts(&a2))
    .bind(t_a2)
    .bind(agent2.public_key().to_bytes().as_slice())
    .bind(a1.id.as_bytes().as_slice())
    .bind(ts(&a1))
    .bind(t_a1)
    .bind(newest_reaction_ts)
    .execute(&f.pool)
    .await
    .expect("seed reaction-masked head");
    f.quiet().await;

    let me = f.me.public_key().to_bytes();
    let mut conn = f.pool.acquire().await.expect("conn");
    let before = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe masked before");
    assert!(
        before.rebuild.is_empty(),
        "reaction-masked channel with only thread reply must not rebuild"
    );
    assert_eq!(before.checked.len(), 1);
    assert_eq!(before.checked[0].checked_at, t_a2);
    drop(conn);

    // Read #1 advances `person_checked_at` to the surviving head (`t_a2`).
    let page = read_as(&f, &f.me, Some(cutover), &all()).await;
    assert_eq!(
        find_row(&page, &f.channel.to_string()).unread_from_person,
        Some(false)
    );
    let checked_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT person_checked_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("checked_at after read 1");
    assert_eq!(checked_at, Some(t_a2));

    // Read #2: completely quiet.
    let mut conn = f.pool.acquire().await.expect("conn");
    let after = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe masked after");
    assert!(after.rebuild.is_empty() && after.checked.is_empty());
    drop(conn);

    // Even when a full rebuild DOES run (e.g. `seen_at` behind the newest reaction)
    // and the 512-event scan finds no eligible top-level head, `fill_channels`
    // still advances `person_checked_at` using the surviving `h.head_received_at`.
    sqlx::query(
        "UPDATE channel_heads \
         SET person_checked_at = NULL, seen_at = $3 \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(newest_reaction_ts - chrono::Duration::seconds(5))
    .execute(&f.pool)
    .await
    .expect("make seen_at slightly behind");

    let _ = read_as(&f, &f.me, Some(cutover), &all()).await;
    let checked_after_fill: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT person_checked_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("checked_at after full fill");
    assert_eq!(
        checked_after_fill,
        Some(t_a2),
        "full rebuild must advance person_checked_at from surviving head when scan finds no head"
    );

    let mut conn = f.pool.acquire().await.expect("conn");
    let after_fill = fill::probe_channels(&mut conn, f.community, &me, None, Some(cutover))
        .await
        .expect("probe after full fill");
    assert!(after_fill.rebuild.is_empty() && after_fill.checked.is_empty());
}
