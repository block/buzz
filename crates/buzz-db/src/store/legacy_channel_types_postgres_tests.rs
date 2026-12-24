//! A read that does not name a channel returns only the legacy channel types
//! (NIP-CL). The relay must leave out a channel type that it adds later, not
//! only `system`: a client sees a channel only if it knows the channel's type.

use crate::event::ThreadMetadataParams;
use crate::store::activity::{self, Query, RowKind, Select};
use crate::test_support::ScratchDb;
use crate::Db;
use crate::Scope;
use buzz_core::CommunityId;
use chrono::DateTime;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

/// A channel type that no client knows. The test adds it to the enum of a
/// scratch database, as a later migration would.
pub(super) const FUTURE_TYPE: &str = "future_type";

/// A migrated scratch database with [`FUTURE_TYPE`] in `channel_type`, so the
/// shared test database keeps its schema. Dropping the guard drops the
/// database.
pub(super) async fn scratch_db_with_future_type() -> (Db, ScratchDb) {
    let (pool, scratch) =
        ScratchDb::migrated(&crate::test_support::database_url(), "legacy_types").await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TYPE channel_type ADD VALUE '{FUTURE_TYPE}'"
    )))
    .execute(&pool)
    .await
    .expect("add future channel type");
    (Db::from_pool(pool), scratch)
}

async fn insert_channel(
    pool: &PgPool,
    community: CommunityId,
    channel_type: &str,
    visibility: &str,
    member: Option<&Keys>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by)
         VALUES($1,$2,$3,$4::channel_visibility,$5::channel_type,$6)",
    )
    .bind(community.as_uuid())
    .bind(id)
    .bind(format!("{channel_type}-{visibility}"))
    .bind(visibility)
    .bind(channel_type)
    .bind(Keys::generate().public_key().to_bytes().as_slice())
    .execute(pool)
    .await
    .expect("insert channel");
    if let Some(member) = member {
        sqlx::query(
            "INSERT INTO channel_members(community_id,channel_id,pubkey,role)
             VALUES($1,$2,$3,'member')",
        )
        .bind(community.as_uuid())
        .bind(id)
        .bind(member.public_key().to_bytes().as_slice())
        .execute(pool)
        .await
        .expect("insert member");
    }
    id
}

/// Mutation: put back `channel_type <> 'system'` in
/// `get_accessible_channel_ids`, `get_accessible_channels` or the sidebar
/// roster → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reads_that_name_no_channel_leave_out_a_type_added_later() {
    let (db, _scratch) = scratch_db_with_future_type().await;
    let pool = db.pool.clone();
    let community = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(community.as_uuid())
        .bind(format!("legacy-types-{}.test", community.as_uuid()))
        .execute(&pool)
        .await
        .expect("insert community");
    let reader = Keys::generate();
    sqlx::query(
        "INSERT INTO personal_read_accounts(community_id,actor,started_at)
         VALUES($1,$2,'1900-01-01T00:00:00Z')",
    )
    .bind(community.as_uuid())
    .bind(reader.public_key().to_bytes().as_slice())
    .execute(&pool)
    .await
    .expect("start read account");

    let mut legacy = Vec::new();
    for channel_type in buzz_core::channel::LEGACY_CHANNEL_TYPES {
        legacy.push(insert_channel(&pool, community, channel_type, "private", Some(&reader)).await);
    }
    let open_legacy = insert_channel(&pool, community, "stream", "open", None).await;
    let mut unknown = Vec::new();
    for (visibility, member) in [("open", None), ("private", Some(&reader))] {
        unknown.push(insert_channel(&pool, community, FUTURE_TYPE, visibility, member).await);
        unknown.push(insert_channel(&pool, community, "system", visibility, member).await);
    }
    let mut expected = legacy.clone();
    expected.push(open_legacy);
    expected.sort();

    let reader_bytes = reader.public_key().to_bytes();
    let mut ids = db
        .get_accessible_channel_ids(Scope::User(
            community,
            nostr::PublicKey::from_slice(&reader_bytes).unwrap(),
        ))
        .await
        .expect("accessible channel ids");
    ids.sort();
    assert_eq!(ids, expected, "get_accessible_channel_ids");

    let mut listed: Vec<Uuid> = db
        .get_accessible_channels(
            Scope::User(
                community,
                nostr::PublicKey::from_slice(&reader_bytes).unwrap(),
            ),
            None,
            None,
        )
        .await
        .expect("accessible channels")
        .into_iter()
        .map(|channel| channel.channel.id)
        .collect();
    listed.sort();
    assert_eq!(listed, expected, "get_accessible_channels");

    let mut joined: Vec<Uuid> = db
        .activity(
            community,
            &reader.public_key(),
            crate::store::personal_read::DEFAULT_RETENTION_SECONDS,
            None,
            &crate::store::activity::Query {
                kinds: crate::store::activity::RowKind::LIST.to_vec(),
                select: crate::store::activity::Select::Page {
                    before: None,
                    limit: crate::store::activity::MAX_LIMIT,
                },
            },
        )
        .await
        .expect("activity")
        .rows
        .into_iter()
        .map(|row| row.channel_id)
        .collect();
    joined.sort();
    legacy.sort();
    assert_eq!(joined, legacy, "activity roster");

    activity_lists_only_legacy_types(&db, community, &reader, &legacy, &unknown[2..]).await;
}

/// Store a message as the relay does: the event, then its mention rows.
async fn store(
    db: &Db,
    community: CommunityId,
    channel: Uuid,
    event: &Event,
    root: Option<&Event>,
) {
    let at = |event: &Event| {
        DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
    };
    let meta = root.map(|root| ThreadMetadataParams {
        event_id: event.id.as_bytes(),
        event_created_at: at(event),
        channel_id: channel,
        parent_event_id: Some(root.id.as_bytes()),
        parent_event_created_at: Some(at(root)),
        root_event_id: Some(root.id.as_bytes()),
        root_event_created_at: Some(at(root)),
        depth: 1,
        broadcast: false,
    });
    db.insert_event_with_thread_metadata(crate::Scope::Channel(community, channel), event, meta)
        .await
        .expect("store event");
    crate::runtime::insert_mentions(&db.pool, crate::Scope::Channel(community, channel), event)
        .await
        .expect("store mentions");
}

/// The activity list, its totals, its mention feed, its removals and its
/// repair leave out the reader's channels of other types (the private future
/// and system ones), as the conversation rows always did.
///
/// Mutation: drop the type filter from the threads, mentions or unread
/// mention reads, from `removed`, or from either repair query → RED.
async fn activity_lists_only_legacy_types(
    db: &Db,
    community: CommunityId,
    reader: &Keys,
    legacy: &[Uuid],
    hidden: &[Uuid],
) {
    let listed = legacy[0];
    let other = Keys::generate();
    let base = Timestamp::now().as_secs() - 600;
    let event = |author: &Keys, text: &str, offset: u64, tags: Vec<Tag>| {
        EventBuilder::new(Kind::Custom(9), text)
            .tags(tags)
            .custom_created_at(Timestamp::from(base + offset))
            .sign_with_keys(author)
            .expect("sign test event")
    };
    let tag = Tag::parse(["p", &reader.public_key().to_hex()]).expect("tag");
    activity::set_writer_enabled(true);
    let mut roots = Vec::new();
    for (i, &channel) in std::iter::once(&listed).chain(hidden).enumerate() {
        let offset = 10 * i as u64;
        let root = event(reader, "question", offset, vec![]);
        store(db, community, channel, &root, None).await;
        let reply = event(&other, "answer", offset + 1, vec![tag.clone()]);
        store(db, community, channel, &reply, Some(&root)).await;
        let ping = event(&other, "ping", offset + 2, vec![tag.clone()]);
        store(db, community, channel, &ping, None).await;
        roots.push(root);
    }
    activity::flush().await;
    let heads = |table: &'static str| async move {
        let mut channels: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT channel_id FROM {table} WHERE community_id = $1"
        )))
        .bind(community.as_uuid())
        .fetch_all(&db.pool)
        .await
        .expect("read heads");
        channels.sort();
        channels
    };
    // The writer keeps every channel's rows; the reads choose.
    assert_eq!(heads("thread_heads").await.len(), 1 + hidden.len());

    let read = |query: Query| async move {
        db.activity(
            community,
            &reader.public_key(),
            crate::store::personal_read::DEFAULT_RETENTION_SECONDS,
            None,
            &query,
        )
        .await
        .expect("read activity")
    };
    let all = || Query {
        kinds: RowKind::LIST.to_vec(),
        select: Select::Page {
            before: None,
            limit: activity::DEFAULT_LIMIT,
        },
    };
    let mut ids: Vec<String> = read(all())
        .await
        .rows
        .into_iter()
        .map(|row| row.id)
        .collect();
    ids.sort();
    let mut expected: Vec<String> = legacy.iter().map(Uuid::to_string).collect();
    expected.push(roots[0].id.to_hex());
    expected.sort();
    assert_eq!(ids, expected, "activity rows");
    let page = read(all()).await;
    let totals = page.totals.expect("totals");
    assert_eq!((totals.thread, totals.mention), (1, 2), "activity totals");
    let mentions = read(Query {
        select: Select::Mentions {
            before: None,
            limit: activity::DEFAULT_LIMIT,
            unread: false,
        },
        ..all()
    })
    .await;
    assert_eq!(mentions.rows.len(), 2, "mention feed");
    assert!(mentions.rows.iter().all(|row| row.channel_id == listed));

    // A read repairs only the rows it lists.
    activity::set_writer_enabled(false);
    for table in ["channel_heads", "thread_heads"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE community_id = $1"
        )))
        .bind(community.as_uuid())
        .execute(&db.pool)
        .await
        .expect("forget rows");
    }
    assert_eq!(read(all()).await.rows.len(), legacy.len() + 1);
    let mut sorted = legacy.to_vec();
    sorted.sort();
    assert_eq!(heads("channel_heads").await, sorted, "repaired channels");
    assert_eq!(heads("thread_heads").await, [listed], "repaired threads");

    // Leaving a hidden channel reports nothing: the list never showed it.
    let marker = page.marker.expect("marker");
    sqlx::query(
        "UPDATE channel_members SET removed_at = now(), sync_modified_at = clock_timestamp() \
         WHERE community_id = $1 AND pubkey = $2 AND channel_id = ANY($3)",
    )
    .bind(community.as_uuid())
    .bind(reader.public_key().to_bytes().as_slice())
    .bind(hidden.to_vec())
    .execute(&db.pool)
    .await
    .expect("leave hidden channels");
    let since = read(Query {
        select: Select::Since(marker),
        ..all()
    })
    .await;
    assert!(since.removed.is_empty(), "removals: {:?}", since.removed);
}
