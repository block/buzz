//! PostgreSQL contract for reads that moved from assembled SQL text to one
//! static statement with bound parameters: every optional-filter arm of
//! `get_accessible_channels`, the channel list of `get_last_message_at_bulk`,
//! and the generation reads of the search index record. Seeding goes straight
//! to the tables so each arm is reachable.
//!
//! nextest runs each test in its own process on its own database, so the
//! global `search_index_generations` table does not leak between tests.
use crate::{search_index, Db, DbConfig, Scope};
use buzz_core::CommunityId;
use nostr::{Event, EventBuilder, Keys, Kind};
use sqlx::PgPool;
use uuid::Uuid;

async fn connect() -> Db {
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("Postgres wrapper must provide an isolated database URL");
    Db::new(&DbConfig {
        database_url,
        ..DbConfig::default()
    })
    .await
    .expect("connect to isolated database")
}

async fn create_community(pool: &PgPool) -> CommunityId {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("static-sql-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("create community");
    CommunityId::from_uuid(id)
}

async fn create_channel(
    pool: &PgPool,
    community: CommunityId,
    name: &str,
    channel_type: &str,
    visibility: &str,
    unlisted: bool,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels (id, community_id, name, channel_type, visibility, unlisted, created_by) \
         VALUES ($1, $2, $3, $4::channel_type, $5::channel_visibility, $6, $7)",
    )
    .bind(id)
    .bind(community.as_uuid())
    .bind(name)
    .bind(channel_type)
    .bind(visibility)
    .bind(unlisted)
    .bind(Keys::generate().public_key().to_bytes().as_slice())
    .execute(pool)
    .await
    .expect("create channel");
    id
}

async fn add_member(
    pool: &PgPool,
    community: CommunityId,
    channel: Uuid,
    member: &Keys,
    role: &str,
    hidden: bool,
) {
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role, hidden_at) \
         VALUES ($1, $2, $3, $4::member_role, CASE WHEN $5 THEN NOW() END)",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(member.public_key().to_bytes().as_slice())
    .bind(role)
    .bind(hidden)
    .execute(pool)
    .await
    .expect("add member");
}

/// Names of the channels read, in the order read, with the membership flag.
fn named(rows: Vec<crate::channel_members::AccessibleChannel>) -> Vec<(String, bool)> {
    rows.into_iter()
        .map(|row| (row.channel.name, row.is_member))
        .collect()
}

/// Both optional filters of `get_accessible_channels`, in every combination.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessible_channels_apply_every_optional_filter() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    let other_community = create_community(pool).await;
    let me = Keys::generate();
    let stranger = Keys::generate();

    let open_listed =
        create_channel(pool, community, "a-open-listed", "stream", "open", false).await;
    let open_unlisted_other =
        create_channel(pool, community, "b-open-unlisted", "stream", "open", true).await;
    let open_unlisted_mine = create_channel(
        pool,
        community,
        "c-open-unlisted-mine",
        "forum",
        "open",
        true,
    )
    .await;
    let private_mine = create_channel(
        pool,
        community,
        "d-private-mine",
        "stream",
        "private",
        false,
    )
    .await;
    let private_other = create_channel(
        pool,
        community,
        "e-private-other",
        "stream",
        "private",
        false,
    )
    .await;
    let private_as_writer = create_channel(
        pool,
        community,
        "f-private-writer",
        "stream",
        "private",
        false,
    )
    .await;
    let dm_visible = create_channel(pool, community, "g-dm", "dm", "private", false).await;
    let dm_hidden = create_channel(pool, community, "h-dm-hidden", "dm", "private", false).await;
    let deleted = create_channel(pool, community, "i-deleted", "stream", "open", false).await;
    let _foreign =
        create_channel(pool, other_community, "z-foreign", "stream", "open", false).await;
    sqlx::query("UPDATE channels SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(deleted)
        .execute(pool)
        .await
        .expect("delete channel");

    add_member(pool, community, open_unlisted_mine, &me, "member", false).await;
    add_member(pool, community, private_mine, &me, "member", false).await;
    add_member(pool, community, private_other, &stranger, "member", false).await;
    add_member(pool, community, private_as_writer, &me, "writer", false).await;
    add_member(pool, community, dm_visible, &me, "member", false).await;
    add_member(pool, community, dm_hidden, &me, "member", true).await;
    let _ = (open_listed, open_unlisted_other);

    let read = |visibility: Option<&'static str>, member_only: Option<bool>| {
        let db = db.clone();
        let me = me.public_key();
        async move {
            named(
                db.get_accessible_channels(Scope::User(community, me), visibility, member_only)
                    .await
                    .expect("accessible channels"),
            )
        }
    };
    let t = |name: &str| (name.to_owned(), true);
    let f = |name: &str| (name.to_owned(), false);

    // No filter: listed open channels, plus every channel the caller is an
    // active non-writer member of. The unlisted open channel appears only to
    // its member, a hidden DM is skipped, and a writer grant is not membership.
    let everything = vec![
        f("a-open-listed"),
        t("d-private-mine"),
        t("c-open-unlisted-mine"),
        t("g-dm"),
    ];
    assert_eq!(read(None, None).await, everything);
    assert_eq!(read(None, Some(false)).await, everything);

    // member_only keeps just the member rows.
    let mine = vec![t("d-private-mine"), t("c-open-unlisted-mine"), t("g-dm")];
    assert_eq!(read(None, Some(true)).await, mine);

    // The visibility filter narrows either set.
    assert_eq!(
        read(Some("open"), None).await,
        vec![f("a-open-listed"), t("c-open-unlisted-mine")]
    );
    assert_eq!(
        read(Some("private"), None).await,
        vec![t("d-private-mine"), t("g-dm")]
    );
    assert_eq!(
        read(Some("open"), Some(true)).await,
        vec![t("c-open-unlisted-mine")]
    );
    assert_eq!(
        read(Some("private"), Some(true)).await,
        vec![t("d-private-mine"), t("g-dm")]
    );
    assert!(read(Some("no-such-visibility"), None).await.is_empty());

    // A caller with no memberships sees only the listed open channel.
    let stranger_rows = named(
        db.get_accessible_channels(Scope::User(community, stranger.public_key()), None, None)
            .await
            .expect("stranger channels"),
    );
    assert_eq!(
        stranger_rows,
        vec![f("a-open-listed"), t("e-private-other")]
    );
}

fn message(keys: &Keys, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .sign_with_keys(keys)
        .expect("sign event")
}

/// `get_last_message_at_bulk` reads one `channel_id = ANY($2)` statement: an
/// empty list reads nothing, a channel without events is omitted, a deleted
/// event does not count, and another community's channel is not read.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn last_message_bulk_reads_only_the_named_channels() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    let other_community = create_community(pool).await;
    let author = Keys::generate();
    let busy = create_channel(pool, community, "busy", "stream", "open", false).await;
    let quiet = create_channel(pool, community, "quiet", "stream", "open", false).await;
    let empty = create_channel(pool, community, "empty", "stream", "open", false).await;
    let foreign = create_channel(pool, other_community, "foreign", "stream", "open", false).await;

    let first = message(&author, "first");
    let second = message(&author, "second");
    let quiet_message = message(&author, "quiet");
    let foreign_message = message(&author, "foreign");
    for (scope, event) in [
        (Scope::Channel(community, busy), &first),
        (Scope::Channel(community, busy), &second),
        (Scope::Channel(community, quiet), &quiet_message),
        (Scope::Channel(other_community, foreign), &foreign_message),
    ] {
        db.insert_event(scope, event).await.expect("insert event");
    }

    let read = |channels: Vec<Uuid>| {
        let db = db.clone();
        async move {
            db.get_last_message_at_bulk(Scope::Channels(community, channels))
                .await
                .expect("last message times")
        }
    };

    assert!(read(vec![]).await.is_empty());
    let all = read(vec![busy, quiet, empty, foreign]).await;
    assert_eq!(all.len(), 2, "no event, or another community: {all:?}");
    assert!(all.contains_key(&busy));
    assert!(all.contains_key(&quiet) && !all.contains_key(&empty) && !all.contains_key(&foreign));
    assert_eq!(read(vec![quiet]).await.len(), 1);
    assert!(read(vec![empty]).await.is_empty());

    // Deleting every event of a channel drops it from the answer.
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND channel_id = $2")
        .bind(community.as_uuid())
        .bind(quiet)
        .execute(pool)
        .await
        .expect("delete events");
    let after = read(vec![busy, quiet]).await;
    assert_eq!(after.keys().copied().collect::<Vec<_>>(), vec![busy]);
}

fn names(generation: i64) -> search_index::GenerationNames {
    search_index::GenerationNames {
        index_name: format!("static-sql-g{generation}"),
        write_alias: format!("static-sql-g{generation}-write"),
    }
}

/// The generation reads (`active`, `writable`, `live`, `all`, `get`) through
/// a replacement, a retirement and an unknown number.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn generation_reads_follow_a_replacement_and_a_retirement() {
    let db = connect().await;
    let pool = db.pool();

    assert!(search_index::active(pool).await.expect("active").is_none());
    assert!(search_index::writable(pool)
        .await
        .expect("writable")
        .is_empty());
    assert!(search_index::live(pool).await.expect("live").is_empty());
    assert!(search_index::all(pool).await.expect("all").is_empty());
    assert!(search_index::get(pool, 1).await.expect("get").is_none());

    let first = search_index::register_first(pool, names(1), 4, true)
        .await
        .expect("register first");
    assert_eq!(first.state, search_index::IndexState::Active);
    let numbers = |rows: Vec<search_index::IndexGeneration>| {
        rows.into_iter().map(|g| g.generation).collect::<Vec<_>>()
    };
    assert_eq!(
        search_index::active(pool)
            .await
            .expect("active")
            .map(|g| g.generation),
        Some(1)
    );
    assert_eq!(
        numbers(search_index::writable(pool).await.expect("writable")),
        [1]
    );
    let fetched = search_index::get(pool, 1)
        .await
        .expect("get")
        .expect("generation 1");
    assert_eq!(fetched.index_name, "static-sql-g1");
    assert!(fetched.created_age.is_some() && fetched.promoted_age.is_none());

    // A replacement makes generation 1 retire and generation 2 active.
    let replacement = search_index::replace(pool, 1, &names, 5)
        .await
        .expect("replace")
        .expect("replacement accepted");
    assert_eq!(replacement.generation, 2);
    assert_eq!(replacement.mapping_version, 5);
    assert_eq!(
        search_index::active(pool)
            .await
            .expect("active")
            .map(|g| g.generation),
        Some(2)
    );
    assert_eq!(
        numbers(search_index::writable(pool).await.expect("writable")),
        [2]
    );
    assert_eq!(
        numbers(search_index::live(pool).await.expect("live")),
        [1, 2]
    );
    assert_eq!(
        search_index::get(pool, 1)
            .await
            .expect("get")
            .expect("generation 1")
            .state,
        search_index::IndexState::Retiring
    );

    // A retired generation is no longer live, but is still recorded.
    search_index::mark_retired(pool, 1)
        .await
        .expect("mark retired")
        .expect("retiring generation retires");
    assert_eq!(numbers(search_index::live(pool).await.expect("live")), [2]);
    assert_eq!(numbers(search_index::all(pool).await.expect("all")), [1, 2]);
    assert_eq!(
        search_index::get(pool, 1)
            .await
            .expect("get")
            .expect("generation 1")
            .state,
        search_index::IndexState::Retired
    );
    assert!(search_index::get(pool, 99).await.expect("get").is_none());
}
