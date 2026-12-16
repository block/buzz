//! Writers store the home channel id for channel-less rows, never NULL.
//!
//! Each test writes through a production writer with no channel, reads the
//! stored `channel_id` column, and then reads the row back through a
//! production reader that treats the home id as channel-less. The reader
//! side of this change is covered in `home_channel_postgres_tests`.

use buzz_core::CommunityId;
use chrono::{DateTime, Duration, Utc};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

use crate::moderation::{NewAction, NewReport, ReportTarget};
use crate::{event, feed, moderation, relay_admin_actions, Db, EventQuery, Scope, HOME_CHANNEL_ID};

struct Fixture {
    db: Db,
    community: CommunityId,
    channel: Uuid,
    keys: Keys,
}

impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test database");
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("home-writer-{}.example", id.simple()))
            .execute(&pool)
            .await
            .expect("insert community");
        let keys = Keys::generate();
        let channel = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, created_by) VALUES ($1, $2, 'home-writer', $3)",
        )
        .bind(channel)
        .bind(id)
        .bind(keys.public_key().to_bytes().as_slice())
        .execute(&pool)
        .await
        .expect("insert channel");
        Self {
            db: Db::from_pool(pool),
            community: CommunityId::from_uuid(id),
            channel,
            keys,
        }
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// The stored `channel_id` of an events row.
    async fn stored_event_channel(&self, event: &Event) -> Option<Uuid> {
        sqlx::query_scalar("SELECT channel_id FROM events WHERE community_id = $1 AND id = $2")
            .bind(self.community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(self.pool())
            .await
            .expect("read stored event channel")
    }

    /// Rows of `table` in this community that store NULL.
    async fn null_channel_rows(&self, table: &str) -> i64 {
        let sql = match table {
            "events" => "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id IS NULL",
            "event_mentions" => {
                "SELECT count(*) FROM event_mentions WHERE community_id = $1 AND channel_id IS NULL"
            }
            "moderation_reports" => {
                "SELECT count(*) FROM moderation_reports WHERE community_id = $1 AND channel_id IS NULL"
            }
            "moderation_actions" => {
                "SELECT count(*) FROM moderation_actions WHERE community_id = $1 AND channel_id IS NULL"
            }
            _ => unreachable!("only the tables that store a channel-less row"),
        };
        sqlx::query_scalar(sql)
            .bind(self.community.as_uuid())
            .fetch_one(self.pool())
            .await
            .expect("count NULL channels")
    }

    async fn assert_nothing_stores_null(&self) {
        for table in [
            "events",
            "event_mentions",
            "moderation_reports",
            "moderation_actions",
        ] {
            assert_eq!(
                self.null_channel_rows(table).await,
                0,
                "{table} must not store NULL for a channel-less row"
            );
        }
    }

    async fn stored_mention_channels(&self, event: &Event) -> Vec<Option<Uuid>> {
        sqlx::query_scalar(
            "SELECT channel_id FROM event_mentions WHERE community_id = $1 AND event_id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_all(self.pool())
        .await
        .expect("read stored mention channels")
    }
}

fn signed(keys: &Keys, kind: u16, content: &str, tags: Vec<Tag>, at: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(keys)
        .expect("sign event")
}

fn now() -> u64 {
    Timestamp::now().as_secs()
}

fn p_tag(keys: &Keys) -> Tag {
    Tag::parse(["p", &keys.public_key().to_hex()]).expect("p tag")
}

/// A plain insert of a channel-less event, and the mention rows it indexes,
/// store the home id. A channel event keeps its channel. Both read back as
/// they did when they stored NULL.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn insert_event_stores_the_home_id_for_a_channel_less_event() {
    let f = Fixture::new().await;
    let mentioned = Keys::generate();
    let note = signed(&f.keys, 1, "home note", vec![p_tag(&mentioned)], now());
    let (stored, inserted) =
        f.db.insert_event(Scope::Home(f.community), &note)
            .await
            .expect("insert channel-less event");
    assert!(inserted);
    assert_eq!(stored.channel_id, None, "callers still see no channel");

    assert_eq!(f.stored_event_channel(&note).await, Some(HOME_CHANNEL_ID));
    assert_eq!(
        f.stored_mention_channels(&note).await,
        vec![Some(HOME_CHANNEL_ID)]
    );

    let in_channel = signed(&f.keys, 9, "channel post", vec![p_tag(&mentioned)], now());
    f.db.insert_event(Scope::Channel(f.community, f.channel), &in_channel)
        .await
        .expect("insert channel event");
    assert_eq!(
        f.stored_event_channel(&in_channel).await,
        Some(f.channel),
        "a channel event keeps its channel"
    );
    assert_eq!(
        f.stored_mention_channels(&in_channel).await,
        vec![Some(f.channel)]
    );

    // Readers: global history, the activity feed and the mentions feed
    // return the home note and report it as channel-less.
    let mut q = EventQuery::for_community(f.community);
    q.kinds = Some(vec![1]);
    q.global_only = true;
    let rows = event::query_events(f.pool(), &q).await.expect("query");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event.id, note.id);
    assert_eq!(rows[0].channel_id, None);
    let mentions = feed::query_mentions(
        f.pool(),
        f.community,
        mentioned.public_key().to_bytes().as_slice(),
        &[f.channel],
        None,
        50,
    )
    .await
    .expect("mentions feed");
    let mut ids: Vec<_> = mentions.iter().map(|e| e.event.id).collect();
    ids.sort();
    let mut want = vec![note.id, in_channel.id];
    want.sort();
    assert_eq!(ids, want, "the mentions feed reads home and channel rows");

    f.assert_nothing_stores_null().await;
}

/// The insert that records thread metadata is the second events writer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn insert_with_thread_metadata_stores_the_home_id() {
    let f = Fixture::new().await;
    let note = signed(&f.keys, 1, "home note", vec![], now());
    event::insert_event_with_thread_metadata(f.pool(), f.community, &note, None, None)
        .await
        .expect("insert");
    assert_eq!(f.stored_event_channel(&note).await, Some(HOME_CHANNEL_ID));
    f.assert_nothing_stores_null().await;
}

/// The three replacement writers (addressable, NIP-33 and the roster) store
/// the home id, and a later write replaces the head they stored.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn replacement_writers_store_the_home_id_and_replace_it() {
    let f = Fixture::new().await;
    let at = now();

    let first = signed(&f.keys, 0, r#"{"name":"one"}"#, vec![], at);
    f.db.replace_addressable_event(Scope::Home(f.community), &first)
        .await
        .expect("write profile");
    assert_eq!(f.stored_event_channel(&first).await, Some(HOME_CHANNEL_ID));
    let second = signed(&f.keys, 0, r#"{"name":"two"}"#, vec![], at + 1);
    let (_, inserted) =
        f.db.replace_addressable_event(Scope::Home(f.community), &second)
            .await
            .expect("replace profile");
    assert!(
        inserted,
        "a newer profile replaces the one that stored home"
    );
    let live: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND kind = 0 AND deleted_at IS NULL",
    )
    .bind(f.community.as_uuid())
    .fetch_all(f.pool())
    .await
    .expect("live profiles");
    assert_eq!(live, vec![second.id.as_bytes().to_vec()]);
    let head = event::get_latest_global_replaceable(
        f.pool(),
        f.community,
        0,
        f.keys.public_key().to_bytes().as_slice(),
    )
    .await
    .expect("read head")
    .expect("head exists");
    assert_eq!(head.event.id, second.id);
    assert_eq!(head.channel_id, None);

    let tagged = Keys::generate();
    let param = signed(
        &f.keys,
        30023,
        "article",
        vec![Tag::parse(["d", "slug"]).expect("d tag"), p_tag(&tagged)],
        at,
    );
    f.db.replace_parameterized_event(Scope::Home(f.community), &param, "slug")
        .await
        .expect("write parameterized event");
    assert_eq!(f.stored_event_channel(&param).await, Some(HOME_CHANNEL_ID));
    assert_eq!(
        f.stored_mention_channels(&param).await,
        vec![Some(HOME_CHANNEL_ID)]
    );
    let param2 = signed(
        &f.keys,
        30023,
        "article v2",
        vec![Tag::parse(["d", "slug"]).expect("d tag")],
        at + 1,
    );
    let (_, inserted) =
        f.db.replace_parameterized_event(Scope::Home(f.community), &param2, "slug")
            .await
            .expect("replace parameterized event");
    assert!(inserted);

    let relay = Keys::generate();
    let write_roster = || async {
        let mut tx = crate::begin_community_write_transaction(
            f.pool(),
            f.community,
            crate::observability::WriterOperation::Authorization,
        )
        .await
        .expect("begin roster write");
        let stored = crate::relay_members::write_nip43_membership_snapshot(&mut tx, &relay)
            .await
            .expect("write roster");
        tx.commit().await.expect("commit roster");
        stored
    };
    let roster = write_roster().await;
    assert_eq!(roster.channel_id, None);
    assert_eq!(
        f.stored_event_channel(&roster.event).await,
        Some(HOME_CHANNEL_ID)
    );
    // Shift the stored roster so the next write is not ordered by the clock
    // alone, then write again: the home roster is retired, one list is live.
    let ahead = DateTime::<Utc>::from_timestamp(now() as i64 + 600, 0).expect("time");
    sqlx::query("UPDATE events SET created_at = $3 WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(roster.event.id.as_bytes().as_slice())
        .bind(ahead)
        .execute(f.pool())
        .await
        .expect("move roster ahead");
    let second_roster = write_roster().await;
    assert!(second_roster.event.created_at.as_secs() as i64 > ahead.timestamp());
    let live: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND kind = $2 AND deleted_at IS NULL",
    )
    .bind(f.community.as_uuid())
    .bind(buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as i32)
    .fetch_all(f.pool())
    .await
    .expect("live rosters");
    assert_eq!(live, vec![second_roster.event.id.as_bytes().to_vec()]);

    f.assert_nothing_stores_null().await;
}

/// Report and audit writers store the home id when no channel is known, and
/// the channel when there is one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn moderation_writers_store_the_home_id() {
    let f = Fixture::new().await;
    let actor = [7u8; 32];
    let target = [9u8; 32];

    let new_report = |n: u8, channel_id: Option<Uuid>| {
        let f = &f;
        async move {
            moderation::insert_report(
                f.pool(),
                f.community,
                NewReport {
                    report_event_id: &[n; 32],
                    reporter_pubkey: &actor,
                    target: ReportTarget::Pubkey(target.to_vec()),
                    channel_id,
                    report_type: "spam",
                    note: None,
                },
            )
            .await
            .expect("insert report")
        }
    };
    let home_report = new_report(1, None).await;
    let channel_report = new_report(2, Some(f.channel)).await;
    let stored_report = |id: Uuid| {
        let f = &f;
        async move {
            sqlx::query_scalar::<_, Option<Uuid>>(
                "SELECT channel_id FROM moderation_reports WHERE community_id = $1 AND id = $2",
            )
            .bind(f.community.as_uuid())
            .bind(id)
            .fetch_one(f.pool())
            .await
            .expect("stored report channel")
        }
    };
    assert_eq!(stored_report(home_report).await, Some(HOME_CHANNEL_ID));
    assert_eq!(stored_report(channel_report).await, Some(f.channel));
    let read = moderation::get_report(f.pool(), f.community, home_report)
        .await
        .expect("read report")
        .expect("report exists");
    assert_eq!(read.channel_id, None, "readers see no channel");

    let new_action = |channel_id: Option<Uuid>| {
        let f = &f;
        async move {
            moderation::insert_action(
                f.pool(),
                f.community,
                NewAction {
                    actor_pubkey: &actor,
                    action: "ban",
                    target_pubkey: Some(&target),
                    target_event_id: None,
                    channel_id,
                    reason_code: None,
                    public_reason: None,
                    private_reason: None,
                    matched_principal: None,
                    actor_authority: None,
                },
            )
            .await
            .expect("insert action")
        }
    };
    let home_action = new_action(None).await;
    let channel_action = new_action(Some(f.channel)).await;
    let stored_action = |id: Uuid| {
        let f = &f;
        async move {
            sqlx::query_scalar::<_, Option<Uuid>>(
                "SELECT channel_id FROM moderation_actions WHERE community_id = $1 AND id = $2",
            )
            .bind(f.community.as_uuid())
            .bind(id)
            .fetch_one(f.pool())
            .await
            .expect("stored action channel")
        }
    };
    assert_eq!(stored_action(home_action).await, Some(HOME_CHANNEL_ID));
    assert_eq!(stored_action(channel_action).await, Some(f.channel));

    // The audit rows of an unban and an untimeout name no channel.
    moderation::ban_member(f.pool(), f.community, &target, &actor, None, None)
        .await
        .expect("ban");
    assert!(moderation::unban_member_with_audit(
        f.pool(),
        f.community,
        &target,
        &actor,
        "relay_operator"
    )
    .await
    .expect("unban"));
    moderation::timeout_member(
        f.pool(),
        f.community,
        &target,
        &actor,
        Utc::now() + Duration::hours(1),
        None,
    )
    .await
    .expect("timeout");
    assert!(moderation::untimeout_member_with_audit(
        f.pool(),
        f.community,
        &target,
        &actor,
        "relay_operator",
        None,
    )
    .await
    .expect("untimeout"));
    let audited: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT action, channel_id FROM moderation_actions \
         WHERE community_id = $1 AND action IN ('unban', 'untimeout') ORDER BY action",
    )
    .bind(f.community.as_uuid())
    .fetch_all(f.pool())
    .await
    .expect("audit rows");
    assert_eq!(
        audited,
        vec![
            ("unban".to_owned(), Some(HOME_CHANNEL_ID)),
            ("untimeout".to_owned(), Some(HOME_CHANNEL_ID)),
        ]
    );

    f.assert_nothing_stores_null().await;
}

/// The admin decision paths write the same audit rows: a decision-only
/// resolution, a claim for enforcement, and a direct action.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn admin_action_audit_rows_store_the_home_id() {
    let f = Fixture::new().await;
    let actor = [3u8; 32];
    let target = [4u8; 32];
    let new_report = |n: u8| {
        let f = &f;
        async move {
            moderation::insert_report(
                f.pool(),
                f.community,
                NewReport {
                    report_event_id: &[n; 32],
                    reporter_pubkey: &[5u8; 32],
                    target: ReportTarget::Pubkey(target.to_vec()),
                    channel_id: None,
                    report_type: "spam",
                    note: None,
                },
            )
            .await
            .expect("insert report")
        }
    };

    let decided = new_report(1).await;
    assert!(relay_admin_actions::resolve_report_decision_atomic(
        f.pool(),
        f.community,
        decided,
        "dismissed",
        "dismiss_report",
        &actor,
        "relay_operator",
        Some(&target),
        None,
        None,
        Some("reason"),
    )
    .await
    .expect("resolve"));

    let claimed = new_report(2).await;
    let claim = relay_admin_actions::claim_report(
        f.pool(),
        f.community,
        claimed,
        Uuid::new_v4(),
        &actor,
        "operator",
        "ban",
        Some("reason"),
        None,
        "resolve:ban",
        "relay_operator",
        Some(&target),
        None,
        None,
    )
    .await
    .expect("claim");
    assert!(matches!(
        claim,
        relay_admin_actions::ClaimResult::Claimed(_)
    ));

    let event_id = [6u8; 32];
    let direct = relay_admin_actions::claim_direct_action(
        f.pool(),
        &relay_admin_actions::DirectActionInput {
            community_id: f.community,
            request_id: Uuid::new_v4(),
            actor_pubkey: &actor,
            actor_role: "operator",
            actor_authority: "relay_operator",
            action: "delete",
            reason: Some("reason"),
            timeout_secs: None,
            timeout_until: None,
            target_pubkey: Some(&target),
            target_event_id: Some(&event_id),
            channel_id: None,
        },
    )
    .await
    .expect("direct claim");
    assert!(matches!(
        direct,
        relay_admin_actions::DirectClaim::Claimed(_)
    ));

    let rows: Vec<Option<Uuid>> =
        sqlx::query_scalar("SELECT channel_id FROM moderation_actions WHERE community_id = $1")
            .bind(f.community.as_uuid())
            .fetch_all(f.pool())
            .await
            .expect("audit rows");
    assert_eq!(rows.len(), 3, "one audit row per decision path");
    assert!(rows.iter().all(|channel| *channel == Some(HOME_CHANNEL_ID)));
    f.assert_nothing_stores_null().await;
}

/// Store a kind:13534 head signed by `relay` at `at`, with `channel`.
async fn store_roster_head(f: &Fixture, relay: &Keys, at: u64, channel: Option<Uuid>) -> Event {
    let kind = buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST;
    let event = signed(
        relay,
        kind as u16,
        "",
        vec![Tag::parse(["-"]).expect("protected tag")],
        at,
    );
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW(), $9)",
    )
    .bind(f.community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .bind(relay.public_key().to_bytes().as_slice())
    .bind(DateTime::from_timestamp(at as i64, 0).expect("timestamp"))
    .bind(kind as i32)
    .bind(serde_json::to_value(&event.tags).expect("tags"))
    .bind(&event.content)
    .bind(event.sig.serialize().as_slice())
    .bind(channel)
    .execute(f.pool())
    .await
    .expect("store the roster head");
    event
}

/// The kind:13534 roster write of the reader release (which still stores
/// NULL). It takes its timestamp from the production lookup and retires the
/// live head through the production supersede statement, then stores the new
/// head with `channel_id = NULL`.
async fn write_roster_as_reader_release(f: &Fixture, relay: &Keys) -> Event {
    let kind = buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as i32;
    let pubkey = relay.public_key().to_bytes();
    let mut conn = f.pool().acquire().await.expect("connection");
    let newest = super::relay_members::newest_membership_list_created_at(
        &mut conn,
        f.community,
        kind,
        pubkey.as_slice(),
    )
    .await
    .expect("newest roster");
    drop(conn);
    let at = newest
        .map(|newest| (newest.timestamp() as u64 + 1).max(now()))
        .unwrap_or_else(now);

    let (_, supersede) = super::replaceable::replacement_sql(
        false,
        super::replaceable::hard_deletes_superseded(kind),
    );
    sqlx::query(supersede)
        .bind(f.community.as_uuid())
        .bind(kind)
        .bind(pubkey.as_slice())
        .execute(f.pool())
        .await
        .expect("retire the live roster head");
    store_roster_head(f, relay, at, None).await
}

/// The supported mixed-version overlap: the reader release (writes NULL,
/// looks up NULL or the home id) and this writer release (writes the home id)
/// take turns writing the roster, starting from a future-dated home-id head.
/// Each write must retire the other's head, so exactly one live head remains
/// and the reader path returns it, and each new head must be newer than the
/// one it replaces. A head lookup that matched NULL only would leave two live
/// heads after the NULL write; a timestamp lookup that matched NULL only would
/// date a head before the future-dated one it replaces.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn roster_writes_that_store_null_and_the_home_id_keep_one_live_head() {
    let f = Fixture::new().await;
    let relay = Keys::generate();
    let kind = buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as i32;

    let future = now() + 3600;
    let mut previous = store_roster_head(&f, &relay, future, Some(HOME_CHANNEL_ID)).await;

    // This release writes first, against the future-dated home-id head. It
    // also writes twice in a row, so its second write has a home-id head to
    // date against with no NULL head in between.
    for (step, stores_null) in [false, true, false, false, true, false]
        .into_iter()
        .enumerate()
    {
        let head = if stores_null {
            write_roster_as_reader_release(&f, &relay).await
        } else {
            let stored =
                f.db.rewrite_nip43_membership_list(Scope::Home(f.community), &relay)
                    .await
                    .expect("write the roster as this release");
            stored.snapshot.expect("the rewrite stores a list").event
        };
        assert!(
            head.created_at > previous.created_at,
            "step {step}: the new head must be dated after the one it replaces"
        );
        previous = head.clone();

        let live: Vec<(Vec<u8>, Option<Uuid>)> = sqlx::query_as(
            "SELECT id, channel_id FROM events \
             WHERE community_id = $1 AND kind = $2 AND deleted_at IS NULL",
        )
        .bind(f.community.as_uuid())
        .bind(kind)
        .fetch_all(f.pool())
        .await
        .expect("live roster heads");
        let expected_channel = if stores_null {
            None
        } else {
            Some(HOME_CHANNEL_ID)
        };
        assert_eq!(
            live,
            vec![(head.id.as_bytes().to_vec(), expected_channel)],
            "step {step}: exactly one live head, the one just written"
        );
        let read = event::get_latest_global_replaceable(
            f.pool(),
            f.community,
            kind,
            relay.public_key().to_bytes().as_slice(),
        )
        .await
        .expect("read the head")
        .expect("a head exists");
        assert_eq!(read.event.id, head.id, "step {step}: the reader sees it");
    }
}
