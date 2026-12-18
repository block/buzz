//! Readers treat a stored [`HOME_CHANNEL_ID`] the same as SQL NULL: the row
//! has no channel.
//!
//! A later writer change stores the home id for new channel-less rows. Each
//! test here writes a row through the production writer, then sets its
//! channel to the home id the way that writer will, and reads it back
//! through one production reader. Readers in other modules' tests:
//! `thread_window`, `push`, `search_outbox`, and the user-deletion batches.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

use crate::moderation::{NewAction, NewReport, ReportTarget};
use crate::operator_listener::{ClaimedDelivery, DeliveryAdmission};
use crate::search::{ChannelScope, SearchMode, SearchQuery, SearchSort};
use crate::{
    admin_moderation, event, feed, media::MediaAccess, moderation, operator_listener, reminder,
    search, Db, EventQuery, Scope, HOME_CHANNEL_ID,
};

struct Fixture {
    db: Db,
    community: CommunityId,
    host: String,
    channel: Uuid,
    keys: Keys,
}

impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test database");
        let id = Uuid::new_v4();
        let host = format!("home-reader-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(&host)
            .execute(&pool)
            .await
            .expect("insert community");
        let keys = Keys::generate();
        let channel = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, created_by) VALUES ($1, $2, 'home-reader', $3)",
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
            host,
            channel,
            keys,
        }
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// Insert `event` with no channel through the production writer.
    async fn insert_home(&self, event: &Event) {
        event::insert_event(self.pool(), self.community, event, None)
            .await
            .expect("insert channel-less event");
    }

    /// Store the home id on an event row, as the writer change will.
    async fn set_home(&self, event: &Event) {
        let updated =
            sqlx::query("UPDATE events SET channel_id = $3 WHERE community_id = $1 AND id = $2")
                .bind(self.community.as_uuid())
                .bind(event.id.as_bytes().as_slice())
                .bind(HOME_CHANNEL_ID)
                .execute(self.pool())
                .await
                .expect("store the home id")
                .rows_affected();
        assert_eq!(updated, 1, "exactly one events row takes the home id");
    }
}

async fn set_home_moderation(pool: &PgPool, table: &str, community: CommunityId, id: Uuid) {
    let sql = match table {
        "moderation_reports" => {
            "UPDATE moderation_reports SET channel_id = $3 WHERE community_id = $1 AND id = $2"
        }
        "moderation_actions" => {
            "UPDATE moderation_actions SET channel_id = $3 WHERE community_id = $1 AND id = $2"
        }
        _ => unreachable!("only the moderation tables"),
    };
    let updated = sqlx::query(sql)
        .bind(community.as_uuid())
        .bind(id)
        .bind(HOME_CHANNEL_ID)
        .execute(pool)
        .await
        .expect("store the home id")
        .rows_affected();
    assert_eq!(updated, 1, "exactly one {table} row takes the home id");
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

fn ids(events: &[buzz_core::event::StoredEvent]) -> Vec<[u8; 32]> {
    events.iter().map(|e| e.event.id.to_bytes()).collect()
}

/// Every events read decodes through `row_to_stored_event`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn event_decode_reads_home_as_no_channel() {
    let f = Fixture::new().await;
    let note = signed(&f.keys, 1, "home note", vec![], now());
    f.insert_home(&note).await;
    f.set_home(&note).await;

    let stored = event::get_event_by_id(f.pool(), f.community, note.id.as_bytes())
        .await
        .expect("read event")
        .expect("event exists");
    assert_eq!(stored.channel_id, None);
}

/// `global_only` history and its count both match home-id rows.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn global_only_query_and_count_match_home_rows() {
    let f = Fixture::new().await;
    let note = signed(&f.keys, 1, "home note", vec![], now());
    f.insert_home(&note).await;
    f.set_home(&note).await;

    let mut q = EventQuery::for_community(f.community);
    q.kinds = Some(vec![1]);
    q.global_only = true;
    let rows = event::query_events(f.pool(), &q).await.expect("query");
    assert_eq!(ids(&rows), vec![note.id.to_bytes()]);
    assert_eq!(rows[0].channel_id, None);
    assert_eq!(event::count_events(f.pool(), &q).await.expect("count"), 1);
}

/// A channel list that includes channel-less rows matches home-id rows,
/// with an empty list and with channels.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn channel_scope_with_globals_matches_home_rows() {
    let f = Fixture::new().await;
    let note = signed(&f.keys, 1, "home note", vec![], now());
    f.insert_home(&note).await;
    f.set_home(&note).await;

    for channels in [vec![], vec![f.channel]] {
        let mut q = EventQuery::for_community(f.community);
        q.kinds = Some(vec![1]);
        q.channel_ids = Some(channels.clone());
        q.channel_ids_include_global = true;
        let rows = event::query_events(f.pool(), &q).await.expect("query");
        assert_eq!(
            ids(&rows),
            vec![note.id.to_bytes()],
            "channels {channels:?}"
        );
        assert_eq!(event::count_events(f.pool(), &q).await.expect("count"), 1);
    }
}

/// The latest channel-less replaceable read finds a home-id head.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn latest_global_replaceable_reads_home_head() {
    let f = Fixture::new().await;
    let profile = signed(&f.keys, 0, r#"{"name":"home"}"#, vec![], now());
    f.db.replace_addressable_event(Scope::Home(f.community), &profile)
        .await
        .expect("write profile");
    f.set_home(&profile).await;

    let head = event::get_latest_global_replaceable(
        f.pool(),
        f.community,
        0,
        f.keys.public_key().to_bytes().as_slice(),
    )
    .await
    .expect("read head")
    .expect("head exists");
    assert_eq!(head.event.id, profile.id);
    assert_eq!(head.channel_id, None);
}

/// Channel-less replacement sees a home-id head: an older write is stale,
/// and a newer write retires the head.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn global_replacement_sees_home_head() {
    let f = Fixture::new().await;
    let at = now();
    let head = signed(&f.keys, 0, r#"{"name":"head"}"#, vec![], at);
    f.db.replace_addressable_event(Scope::Home(f.community), &head)
        .await
        .expect("write head");
    f.set_home(&head).await;

    let older = signed(&f.keys, 0, r#"{"name":"older"}"#, vec![], at - 10);
    let (_, inserted) =
        f.db.replace_addressable_event(Scope::Home(f.community), &older)
            .await
            .expect("write older");
    assert!(!inserted, "an older write must lose to the home-id head");

    let newer = signed(&f.keys, 0, r#"{"name":"newer"}"#, vec![], at + 1);
    let (_, inserted) =
        f.db.replace_addressable_event(Scope::Home(f.community), &newer)
            .await
            .expect("write newer");
    assert!(inserted);
    let live: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND kind = 0 AND pubkey = $2 \
         AND deleted_at IS NULL",
    )
    .bind(f.community.as_uuid())
    .bind(f.keys.public_key().to_bytes().as_slice())
    .fetch_all(f.pool())
    .await
    .expect("live profiles");
    assert_eq!(live, vec![newer.id.as_bytes().to_vec()], "one live head");
}

/// The relay roster write sees a home-id roster: the new list is newer and
/// retires it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn roster_write_sees_home_roster() {
    let f = Fixture::new().await;
    let relay = Keys::generate();
    let write = || async {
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
    let first = write().await;
    f.set_home(&first.event).await;
    // Put the old roster ahead of the clock, so only the max(created_at)
    // read can make the new one newer.
    let ahead = DateTime::<Utc>::from_timestamp(now() as i64 + 600, 0).expect("time");
    sqlx::query("UPDATE events SET created_at = $3 WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(first.event.id.as_bytes().as_slice())
        .bind(ahead)
        .execute(f.pool())
        .await
        .expect("move old roster ahead");

    let second = write().await;
    assert!(
        second.event.created_at.as_secs() as i64 > ahead.timestamp(),
        "the new roster must be newer than the home-id roster"
    );
    let live: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND kind = $2 AND deleted_at IS NULL",
    )
    .bind(f.community.as_uuid())
    .bind(buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as i32)
    .fetch_all(f.pool())
    .await
    .expect("live rosters");
    assert_eq!(live, vec![second.event.id.as_bytes().to_vec()]);
}

/// The activity feed shows home-id rows with and without channels.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_feed_matches_home_rows() {
    let f = Fixture::new().await;
    let job = signed(&f.keys, 43001, "home job", vec![], now());
    f.insert_home(&job).await;
    f.set_home(&job).await;

    for channels in [vec![], vec![f.channel]] {
        let rows = feed::query_activity(f.pool(), f.community, &channels, None, 50)
            .await
            .expect("activity");
        assert_eq!(ids(&rows), vec![job.id.to_bytes()], "channels {channels:?}");
        assert_eq!(rows[0].channel_id, None);
    }
}

fn search_query(f: &Fixture, q: &str, channel_scope: ChannelScope) -> SearchQuery {
    SearchQuery {
        community: f.community,
        q: q.to_owned(),
        channel_scope,
        kinds: None,
        authors: None,
        since: None,
        until: None,
        page: 1,
        per_page: 20,
        mode: SearchMode::FullText,
        sort: SearchSort::Relevance,
        from: None,
        has: Vec::new(),
    }
}

/// Postgres full-text search scoped to channel-less rows finds home-id rows.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn search_matches_home_rows() {
    let f = Fixture::new().await;
    let note = signed(&f.keys, 1, "zephyrhomeword", vec![], now());
    f.insert_home(&note).await;
    f.set_home(&note).await;

    for scope in [
        ChannelScope::ChannelLessOnly,
        ChannelScope::ChannelsOrChannelLess(vec![f.channel]),
    ] {
        let label = format!("{scope:?}");
        let result = search::search(
            f.pool(),
            &search_query(&f, "zephyrhomeword", scope),
            None,
            false,
        )
        .await
        .expect("search");
        let hits: Vec<_> = result.hits.iter().map(|h| h.event_id).collect();
        assert_eq!(hits, vec![note.id.to_bytes()], "{label}");
        assert_eq!(result.hits[0].channel_id, None, "{label}");
    }
}

/// People search finds a home-id kind:0 profile.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn profile_name_search_matches_home_profiles() {
    let f = Fixture::new().await;
    let profile = signed(&f.keys, 0, r#"{"name":"zephyrprofile"}"#, vec![], now());
    f.db.replace_addressable_event(Scope::Home(f.community), &profile)
        .await
        .expect("write profile");
    f.set_home(&profile).await;

    let result =
        search::search_profile_names(f.pool(), f.community, "zephyrprofile", None, 1, 20, false)
            .await
            .expect("people search");
    let hits: Vec<_> = result.hits.iter().map(|h| h.event_id).collect();
    assert_eq!(hits, vec![profile.id.to_bytes()]);
    assert_eq!(result.hits[0].channel_id, None);
}

/// People search finds a verified profile whose event has the home id.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn verified_profile_search_matches_home_rows() {
    let f = Fixture::new().await;
    let author = Keys::generate();
    let subject = Keys::generate().public_key().to_hex();
    let at = now();
    let verified = signed(
        &author,
        30382,
        "",
        vec![
            Tag::parse(["d", &subject]).expect("d tag"),
            Tag::parse(["p", &subject]).expect("p tag"),
            Tag::parse(["display_name", "zephyrverified"]).expect("name tag"),
        ],
        at,
    );
    f.insert_home(&verified).await;
    f.set_home(&verified).await;
    sqlx::query(
        "INSERT INTO nip_fi_profile_heads (community_id, pubkey, issuer, issued_at, event) \
         VALUES ($1, $2, 'issuer', 0, $3::jsonb)",
    )
    .bind(f.community.as_uuid())
    .bind(&subject)
    .bind(serde_json::to_value(&verified).expect("event json"))
    .execute(f.pool())
    .await
    .expect("insert verified profile head");

    let result = search::search_profile_names(
        f.pool(),
        f.community,
        "zephyrverified",
        Some(author.public_key().to_bytes()),
        1,
        20,
        false,
    )
    .await
    .expect("people search");
    let hits: Vec<_> = result.hits.iter().map(|h| h.event_id).collect();
    assert_eq!(hits, vec![verified.id.to_bytes()]);
    assert_eq!(result.hits[0].channel_id, None);
}

/// Operator-listener delivery admits a home-id event like a channel-less one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_listener_delivers_home_rows() {
    let f = Fixture::new().await;
    let listener = Keys::generate().public_key().to_bytes().to_vec();
    let target = Keys::generate();
    let target_pubkey = target.public_key().to_bytes().to_vec();
    operator_listener::register_pubkeys(f.pool(), &listener, std::slice::from_ref(&target_pubkey))
        .await
        .expect("register target");
    let mention = signed(
        &f.keys,
        9,
        "home mention",
        vec![Tag::public_key(target.public_key())],
        now(),
    );
    f.insert_home(&mention).await;
    f.set_home(&mention).await;

    let delivery = ClaimedDelivery {
        id: Uuid::new_v4(),
        claim_id: Uuid::new_v4(),
        listener_pubkey: listener,
        target_pubkey,
        community: f.community,
        community_host: f.host.clone(),
        event_id: mention.id.as_bytes().to_vec(),
        event_kind: 9,
        event_created_at: DateTime::from_timestamp(mention.created_at.as_secs() as i64, 0)
            .expect("event time"),
        attempt: 1,
    };
    let open = DeliveryAdmission {
        require_membership: false,
        allow_owner_membership: false,
        require_allowlist: false,
    };
    let loaded = operator_listener::load_deliverable_event(f.pool(), &delivery, open)
        .await
        .expect("load delivery")
        .expect("home-id event is deliverable");
    assert_eq!(loaded.event.id, mention.id);
    assert_eq!(loaded.channel_id, None);
}

/// Media access counts a home-id reference as readable by everyone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_access_reads_home_references() {
    let f = Fixture::new().await;
    let hash = "c".repeat(64);
    let base = format!("https://{}/media", f.host);
    f.db.record_media_publications(Scope::Home(f.community), vec![hash.clone()])
        .await
        .expect("record publication");
    let profile = signed(
        &f.keys,
        0,
        &serde_json::json!({"picture": format!("{base}/{hash}.bin")}).to_string(),
        vec![],
        now(),
    );
    f.db.insert_event(Scope::Home(f.community), &profile)
        .await
        .expect("write profile");
    f.set_home(&profile).await;

    let outsider = Keys::generate();
    let access =
        f.db.media_access(
            Scope::Community(f.community),
            &hash,
            "bin",
            &base,
            outsider.public_key().as_bytes(),
            false,
            |_, _| true,
        )
        .await
        .expect("media access");
    assert_eq!(access, MediaAccess::Allowed);
}

/// Due reminders decode a home-id row as channel-less.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn due_reminder_reads_home_as_no_channel() {
    let f = Fixture::new().await;
    let due = (now() - 1).to_string();
    let reminder_event = signed(
        &f.keys,
        buzz_core::kind::KIND_EVENT_REMINDER as u16,
        "home reminder",
        vec![
            Tag::parse(["d", &Uuid::new_v4().to_string()]).expect("d tag"),
            Tag::parse(["not_before", &due]).expect("not_before tag"),
        ],
        now(),
    );
    f.insert_home(&reminder_event).await;
    f.set_home(&reminder_event).await;

    let due = reminder::query_due_reminders(f.pool(), Utc::now().timestamp(), 10_000, None)
        .await
        .expect("due reminders");
    let row = due
        .iter()
        .find(|row| row.id == reminder_event.id.as_bytes())
        .expect("reminder is due");
    assert_eq!(row.channel_id, None);
}

/// The user-deletion source query keeps a relay-signed hidden-DM state row
/// with the home id attributed to its viewer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deletion_source_attributes_home_hidden_dm_state() {
    let f = Fixture::new().await;
    let relay = Keys::generate();
    let viewer = Keys::generate();
    let hex = viewer.public_key().to_hex();
    let state = signed(
        &relay,
        30622,
        "",
        vec![
            Tag::parse(["d", &hex]).expect("d tag"),
            Tag::parse(["p", &hex]).expect("p tag"),
        ],
        now(),
    );
    f.insert_home(&state).await;
    f.set_home(&state).await;

    // scope-lint: manual: authored.sql filters e.community_id = $1
    let selected: Vec<Vec<u8>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM ({}) AS source",
        include_str!("user_deletion/content_batches/authored.sql")
    )))
    .bind(f.community.as_uuid())
    .bind(vec![viewer.public_key().to_bytes().to_vec()])
    .bind(relay.public_key().to_hex())
    .fetch_all(f.pool())
    .await
    .expect("deletion source");
    assert_eq!(selected, vec![state.id.as_bytes().to_vec()]);
}

/// Moderation report and action decodes read the home id as no channel.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn moderation_decodes_read_home_as_no_channel() {
    let f = Fixture::new().await;
    let report_event = [1u8; 32];
    let reporter = Keys::generate().public_key().to_bytes();
    let target = [2u8; 32];
    let report_id = moderation::insert_report(
        f.pool(),
        f.community,
        NewReport {
            report_event_id: &report_event,
            reporter_pubkey: &reporter,
            target: ReportTarget::Event(target.to_vec()),
            channel_id: None,
            report_type: "spam",
            note: None,
        },
    )
    .await
    .expect("insert report");
    set_home_moderation(f.pool(), "moderation_reports", f.community, report_id).await;

    let report = moderation::get_report(f.pool(), f.community, report_id)
        .await
        .expect("get report")
        .expect("report exists");
    assert_eq!(report.channel_id, None);
    let listed = moderation::list_reports(f.pool(), f.community, None, 10)
        .await
        .expect("list reports");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].channel_id, None);
    let admin = admin_moderation::list_reports(
        f.pool(),
        Some(*f.community.as_uuid()),
        None,
        None,
        None,
        None,
        None,
        None,
        10,
    )
    .await
    .expect("admin list reports");
    assert_eq!(admin.len(), 1);
    assert_eq!(admin[0].channel_id, None);

    let actor = Keys::generate().public_key().to_bytes();
    let action_id = moderation::insert_action(
        f.pool(),
        f.community,
        NewAction {
            actor_pubkey: &actor,
            action: "delete_message",
            target_pubkey: None,
            target_event_id: Some(&target),
            channel_id: None,
            reason_code: None,
            public_reason: None,
            private_reason: None,
            matched_principal: None,
            actor_authority: None,
        },
    )
    .await
    .expect("insert action");
    set_home_moderation(f.pool(), "moderation_actions", f.community, action_id).await;
    let actions = moderation::list_actions(f.pool(), f.community, 10)
        .await
        .expect("list actions");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].channel_id, None);
}

/// The operator event preview reads the home id as no channel.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn admin_event_preview_reads_home_as_no_channel() {
    let f = Fixture::new().await;
    let note = signed(&f.keys, 1, "home note", vec![], now());
    f.insert_home(&note).await;
    f.set_home(&note).await;

    let preview =
        admin_moderation::get_event_preview(f.pool(), *f.community.as_uuid(), note.id.as_bytes())
            .await
            .expect("preview")
            .expect("event exists");
    assert_eq!(preview.channel_id, None);
}
