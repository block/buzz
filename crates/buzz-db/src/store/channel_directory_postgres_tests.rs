//! The channel directory mirrors `channels` through every writer of a channel.
//!
//! Each test drives the real store functions (create, rename, visibility,
//! archive, delete, the TTL reaper, kind:9002 and kind:9007 events, and DM
//! open, grow and leave) and then compares every directory row with its
//! channel. The comparison spells the listing rule with
//! `LISTED_CHANNEL_SQL`, the predicate of the unique index on `channels`, so
//! a directory key that drifts from that index fails here. A second check
//! asserts that the directory never holds two rows the future unique indexes
//! would refuse, after refused writes too.

use crate::channel::{ChannelMetadataEdit, ChannelUpdate, NewChannel, LISTED_CHANNEL_SQL};
use crate::dm::{AgentAddPolicy, DmGrowMode, DmGrowth};
use crate::error::DbError;
use crate::{Db, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use nostr::Keys;
use sqlx::{PgPool, Row};
use uuid::Uuid;

const ALLOW: AgentAddPolicy<'static> = &|_: &str, _: &[u8]| Ok(());

struct Fixture {
    db: Db,
    community: CommunityId,
    owner: Keys,
}

impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB");
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            crate::migration::run_migrations(&pool)
                .await
                .expect("migrate test DB");
        }
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
            .bind(community.as_uuid())
            .bind(format!("channel-directory-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        Self {
            db: Db::from_pool(pool),
            community,
            owner: Keys::generate(),
        }
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    fn owner_bytes(&self) -> Vec<u8> {
        self.owner.public_key().to_bytes().to_vec()
    }

    async fn create(
        &self,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
    ) -> crate::error::Result<Uuid> {
        self.db
            .create_channel(
                Scope::Home(self.community),
                name,
                channel_type,
                visibility,
                None,
                &self.owner_bytes(),
                None,
            )
            .await
            .map(|channel| channel.id)
    }

    async fn open(&self, name: &str) -> Uuid {
        self.create(name, ChannelType::Stream, ChannelVisibility::Open)
            .await
            .expect("create open channel")
    }

    async fn update(&self, channel: Uuid, update: ChannelUpdate) -> crate::error::Result<()> {
        self.db
            .update_channel(
                Scope::Channel(self.community, channel),
                update,
                &self.owner_bytes(),
            )
            .await
            .map(|_| ())
    }

    async fn rename(&self, channel: Uuid, name: &str) -> crate::error::Result<()> {
        self.update(
            channel,
            ChannelUpdate {
                name: Some(name.into()),
                ..Default::default()
            },
        )
        .await
    }

    /// The directory row of `channel`: name, listed key, group key, DM hash,
    /// archived and deleted flags.
    async fn row(&self, channel: Uuid) -> Row5 {
        let row = sqlx::query(
            "SELECT name, listed_name, group_name, participant_hash, \
                    archived_at IS NOT NULL AS archived, deleted_at IS NOT NULL AS deleted \
             FROM channel_directory WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_optional(self.pool())
        .await
        .expect("read directory row")
        .unwrap_or_else(|| panic!("channel {channel} has no directory row"));
        Row5 {
            name: row.get("name"),
            listed_name: row.get("listed_name"),
            group_name: row.get("group_name"),
            participant_hash: row.get("participant_hash"),
            archived: row.get("archived"),
            deleted: row.get("deleted"),
        }
    }

    async fn directory_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM channel_directory WHERE community_id = $1")
            .bind(self.community.as_uuid())
            .fetch_one(self.pool())
            .await
            .expect("count directory rows")
    }

    /// Every channel has a directory row equal to it, there is no row without
    /// a channel, and the keys the unique indexes will use hold no duplicate.
    async fn assert_mirrors(&self) {
        let differing: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "WITH expected AS ( \
                 SELECT id, \
                        CASE WHEN {LISTED_CHANNEL_SQL} THEN lower(name) END AS listed, \
                        CASE WHEN channel_type = 'group' AND deleted_at IS NULL \
                             THEN lower(name) END AS grouped \
                 FROM channels WHERE community_id = $1) \
             SELECT c.id FROM channels c \
             JOIN expected e ON e.id = c.id \
             LEFT JOIN channel_directory d \
                    ON d.community_id = c.community_id AND d.channel_id = c.id \
             WHERE c.community_id = $1 AND ( \
                   d.channel_id IS NULL \
                OR d.name <> c.name \
                OR d.channel_type <> c.channel_type \
                OR d.visibility <> c.visibility \
                OR d.unlisted <> c.unlisted \
                OR d.archived_at IS DISTINCT FROM c.archived_at \
                OR d.deleted_at IS DISTINCT FROM c.deleted_at \
                OR d.participant_hash IS DISTINCT FROM c.participant_hash \
                OR d.nip29_group_id IS DISTINCT FROM c.nip29_group_id \
                OR d.listed_name IS DISTINCT FROM e.listed \
                OR d.group_name IS DISTINCT FROM e.grouped)"
        )))
        .bind(self.community.as_uuid())
        .fetch_all(self.pool())
        .await
        .expect("compare directory with channels");
        assert!(
            differing.is_empty(),
            "directory rows missing or different: {differing:?}"
        );
        let channels: i64 =
            sqlx::query_scalar("SELECT count(*) FROM channels WHERE community_id = $1")
                .bind(self.community.as_uuid())
                .fetch_one(self.pool())
                .await
                .expect("count channels");
        assert_eq!(
            self.directory_rows().await,
            channels,
            "a directory row has no channel"
        );
        self.assert_no_duplicate_keys().await;
    }

    async fn assert_no_duplicate_keys(&self) {
        for column in [
            "listed_name",
            "group_name",
            "participant_hash",
            "nip29_group_id",
        ] {
            let duplicates: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM (SELECT {column} FROM channel_directory \
                 WHERE community_id = $1 AND {column} IS NOT NULL \
                 GROUP BY {column} HAVING count(*) > 1) AS d"
            )))
            .bind(self.community.as_uuid())
            .fetch_one(self.pool())
            .await
            .expect("count duplicate keys");
            assert_eq!(duplicates, 0, "two directory rows share a {column}");
        }
    }
}

struct Row5 {
    name: String,
    listed_name: Option<String>,
    group_name: Option<String>,
    participant_hash: Option<Vec<u8>>,
    archived: bool,
    deleted: bool,
}

fn new_channel<'a>(created_by: &'a [u8], name: &'a str) -> NewChannel<'a> {
    NewChannel {
        name,
        channel_type: ChannelType::Stream,
        visibility: ChannelVisibility::Open,
        description: None,
        created_by,
        ttl_seconds: None,
        labels: &[],
        unlisted: false,
        admin_adds: false,
        members: &[],
    }
}

fn event(kind: u16, channel: Uuid, tags: &[[&str; 2]], keys: &Keys) -> nostr::Event {
    let mut all = vec![nostr::Tag::parse(["h", &channel.to_string()]).expect("h tag")];
    all.extend(tags.iter().map(|tag| nostr::Tag::parse(*tag).expect("tag")));
    all.push(nostr::Tag::parse(["client", &Uuid::new_v4().to_string()]).expect("client tag"));
    nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
        .tags(all)
        .sign_with_keys(keys)
        .expect("sign event")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn every_create_path_writes_the_row_with_the_channel() {
    let f = Fixture::new().await;

    // `Db::create_channel`.
    let open = f.open("Square-iOS").await;
    let row = f.row(open).await;
    assert_eq!(row.name, "Square-iOS");
    assert_eq!(row.listed_name.as_deref(), Some("square-ios"));
    assert_eq!(row.group_name, None);

    // `Db::create_channel_with_id`, and its replay.
    let with_id = Uuid::new_v4();
    let owner = f.owner_bytes();
    let create = |name: &'static str| {
        f.db.create_channel_with_id(
            Scope::Channel(f.community, with_id),
            name,
            ChannelType::Forum,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
    };
    assert!(create("Forum One").await.expect("create with id").1);
    assert!(!create("Other Name").await.expect("replay").1);
    let row = f.row(with_id).await;
    assert_eq!(row.name, "Forum One", "a replay writes nothing");
    assert_eq!(row.listed_name.as_deref(), Some("forum one"));

    // `Db::create_channel_with_event` (kind:9007), and its replay.
    let by_event = Uuid::new_v4();
    let create_event = event(9007, by_event, &[["name", "From Event"]], &f.owner);
    let created =
        f.db.create_channel_with_event(
            Scope::Channel(f.community, by_event),
            new_channel(&owner, "From Event"),
            &create_event,
        )
        .await
        .expect("create with event");
    assert!(matches!(created, crate::channel::ChannelCreate::Created(_)));
    let replay =
        f.db.create_channel_with_event(
            Scope::Channel(f.community, by_event),
            new_channel(&owner, "Replay Name"),
            &create_event,
        )
        .await
        .expect("replay create");
    assert!(matches!(
        replay,
        crate::channel::ChannelCreate::Exists { resent: true }
    ));
    assert_eq!(f.row(by_event).await.name, "From Event");

    // Private, unlisted, and the other types are in the directory but hold
    // no listed name.
    let private = f
        .create("Hidden", ChannelType::Stream, ChannelVisibility::Private)
        .await
        .expect("private");
    assert_eq!(f.row(private).await.listed_name, None);
    let group = f
        .create("Ops Group", ChannelType::Group, ChannelVisibility::Open)
        .await
        .expect("group");
    let row = f.row(group).await;
    assert_eq!(row.listed_name, None, "a group is not a listed channel");
    assert_eq!(row.group_name.as_deref(), Some("ops group"));

    f.assert_mirrors().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_create_leaves_no_row_and_no_duplicate() {
    let f = Fixture::new().await;
    let first = f.open("taken").await;
    let before = f.directory_rows().await;

    for attempt in ["taken", "TAKEN"] {
        let refused = f
            .create(attempt, ChannelType::Stream, ChannelVisibility::Open)
            .await;
        assert!(
            matches!(refused, Err(DbError::ChannelNameTaken(_))),
            "{refused:?}"
        );
    }
    // The same refusal through the kind:9007 path rolls back its row too.
    let owner = f.owner_bytes();
    let channel = Uuid::new_v4();
    let refused =
        f.db.create_channel_with_event(
            Scope::Channel(f.community, channel),
            new_channel(&owner, "taken"),
            &event(9007, channel, &[["name", "taken"]], &f.owner),
        )
        .await;
    assert!(
        matches!(refused, Err(DbError::ChannelNameTaken(_))),
        "{refused:?}"
    );

    assert_eq!(f.directory_rows().await, before);
    assert_eq!(f.row(first).await.listed_name.as_deref(), Some("taken"));
    f.assert_mirrors().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_rename_moves_the_name_and_a_collision_changes_nothing() {
    let f = Fixture::new().await;
    let a = f.open("alpha").await;
    let b = f.open("beta").await;

    f.rename(a, "Gamma").await.expect("rename");
    let row = f.row(a).await;
    assert_eq!(
        (row.name.as_str(), row.listed_name.as_deref()),
        ("Gamma", Some("gamma"))
    );
    // The old name is free again, for the same channel set to a new one.
    f.open("alpha").await;

    // A collision, in any case, is refused by `channels` and the transaction
    // rolls the directory write back with it.
    let refused = f.rename(b, "GAMMA").await;
    assert!(
        matches!(refused, Err(DbError::ChannelNameTaken(_))),
        "{refused:?}"
    );
    let row = f.row(b).await;
    assert_eq!(
        (row.name.as_str(), row.listed_name.as_deref()),
        ("beta", Some("beta"))
    );

    // Through the kind:9002 event path.
    let edit = ChannelMetadataEdit {
        columns: ChannelUpdate {
            name: Some("Delta".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    f.db.apply_channel_metadata_event(
        Scope::Channel(f.community, b),
        &event(9002, b, &[["name", "Delta"]], &f.owner),
        edit,
        &[],
    )
    .await
    .expect("kind:9002 rename");
    assert_eq!(f.row(b).await.listed_name.as_deref(), Some("delta"));

    f.assert_mirrors().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn visibility_and_unlisted_changes_move_the_listing_key() {
    let f = Fixture::new().await;
    let channel = f.open("lobby").await;
    assert_eq!(f.row(channel).await.listed_name.as_deref(), Some("lobby"));

    f.update(
        channel,
        ChannelUpdate {
            unlisted: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("unlist");
    assert_eq!(f.row(channel).await.listed_name, None);

    f.update(
        channel,
        ChannelUpdate {
            unlisted: Some(false),
            visibility: Some("private".into()),
            ..Default::default()
        },
    )
    .await
    .expect("make private");
    assert_eq!(f.row(channel).await.listed_name, None);

    f.update(
        channel,
        ChannelUpdate {
            visibility: Some("open".into()),
            ..Default::default()
        },
    )
    .await
    .expect("make open");
    assert_eq!(f.row(channel).await.listed_name.as_deref(), Some("lobby"));
    f.assert_mirrors().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn archive_and_restore_mirror_and_an_archived_channel_keeps_its_name() {
    let f = Fixture::new().await;
    let channel = f.open("old-news").await;
    let scope = Scope::Channel(f.community, channel);

    f.db.archive_channel(scope.clone()).await.expect("archive");
    let row = f.row(channel).await;
    assert!(row.archived);
    assert_eq!(row.listed_name.as_deref(), Some("old-news"));
    f.assert_mirrors().await;
    let refused = f
        .create("old-news", ChannelType::Stream, ChannelVisibility::Open)
        .await;
    assert!(
        matches!(refused, Err(DbError::ChannelNameTaken(_))),
        "{refused:?}"
    );

    f.db.unarchive_channel(scope).await.expect("restore");
    assert!(!f.row(channel).await.archived);

    // Through the kind:9002 event path.
    let edit = ChannelMetadataEdit {
        archived: Some(true),
        ..Default::default()
    };
    f.db.apply_channel_metadata_event(
        Scope::Channel(f.community, channel),
        &event(9002, channel, &[["archived", "true"]], &f.owner),
        edit,
        &[],
    )
    .await
    .expect("kind:9002 archive");
    assert!(f.row(channel).await.archived);
    f.assert_mirrors().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_delete_frees_the_name_and_a_recreate_takes_it() {
    let f = Fixture::new().await;
    let first = f.open("phoenix").await;
    let group = f
        .create("phoenix", ChannelType::Group, ChannelVisibility::Open)
        .await
        .expect("a group may share a channel's name");
    assert_eq!(f.row(group).await.group_name.as_deref(), Some("phoenix"));

    assert!(f
        .db
        .soft_delete_channel(Scope::Channel(f.community, first))
        .await
        .expect("delete"));
    let row = f.row(first).await;
    assert!(row.deleted);
    assert_eq!(row.listed_name, None, "a deleted channel holds no name");
    f.assert_mirrors().await;

    let again = f.open("phoenix").await;
    assert_eq!(f.row(again).await.listed_name.as_deref(), Some("phoenix"));
    assert_eq!(f.directory_rows().await, 3, "the deleted row stays");

    assert!(f
        .db
        .soft_delete_channel(Scope::Channel(f.community, group))
        .await
        .expect("delete group"));
    assert_eq!(f.row(group).await.group_name, None);
    let regroup = f
        .create("phoenix", ChannelType::Group, ChannelVisibility::Open)
        .await
        .expect("recreate group");
    assert_eq!(f.row(regroup).await.group_name.as_deref(), Some("phoenix"));
    f.assert_mirrors().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_ttl_reaper_archives_the_directory_row_with_the_channel() {
    let f = Fixture::new().await;
    let ephemeral =
        f.db.create_channel(
            Scope::Home(f.community),
            "scratch",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &f.owner_bytes(),
            Some(3600),
        )
        .await
        .expect("ephemeral channel")
        .id;
    let permanent = f.open("keeper").await;
    sqlx::query(
        "UPDATE channels SET ttl_deadline = NOW() - interval '1 second' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(ephemeral)
    .execute(f.pool())
    .await
    .expect("expire the deadline");

    let reaped =
        f.db.reap_expired_ephemeral_channels(Scope::Fleet)
            .await
            .expect("reap");
    assert!(reaped.iter().any(|r| r.channel_id == ephemeral));
    assert!(f.row(ephemeral).await.archived);
    assert!(!f.row(permanent).await.archived);
    f.assert_mirrors().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_ttl_reaper_writes_many_directory_rows_in_one_statement() {
    let f = Fixture::new().await;
    let mut expired = Vec::new();
    for n in 0..25 {
        let id =
            f.db.create_channel(
                Scope::Home(f.community),
                &format!("scratch-{n}"),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &f.owner_bytes(),
                Some(3600),
            )
            .await
            .expect("ephemeral channel")
            .id;
        expired.push(id);
    }
    let permanent = f.open("keeper").await;
    sqlx::query(
        "UPDATE channels SET ttl_deadline = NOW() - interval '1 second' \
         WHERE community_id = $1 AND ttl_seconds IS NOT NULL",
    )
    .bind(f.community.as_uuid())
    .execute(f.pool())
    .await
    .expect("expire the deadlines");

    let reaped =
        f.db.reap_expired_ephemeral_channels(Scope::Fleet)
            .await
            .expect("reap");
    for id in &expired {
        assert!(
            reaped.iter().any(|r| r.channel_id == *id),
            "{id} not reaped"
        );
        assert!(f.row(*id).await.archived);
    }
    assert!(!f.row(permanent).await.archived);
    f.assert_mirrors().await;

    // The reaper's transaction rewrote all 25 rows with one command: rows
    // written by one statement share a command id (`cmin`); a statement per
    // channel would leave 25 of them.
    let commands: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT cmin::text) FROM channel_directory \
         WHERE community_id = $1 AND archived_at IS NOT NULL",
    )
    .bind(f.community.as_uuid())
    .fetch_one(f.pool())
    .await
    .expect("count the commands that wrote the rows");
    assert_eq!(
        commands, 1,
        "the reaper wrote the rows in {commands} statements"
    );
}

async fn dm_users(f: &Fixture, count: usize) -> Vec<Vec<u8>> {
    let mut keys = Vec::new();
    for _ in 0..count {
        let key = Keys::generate().public_key().to_bytes().to_vec();
        f.db.ensure_user(Scope::Home(f.community), &key)
            .await
            .expect("user");
        keys.push(key);
    }
    keys
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn dm_create_duplicate_grow_and_leave_keep_the_hash_in_step() {
    let f = Fixture::new().await;
    let people = dm_users(&f, 3).await;
    let [a, b, c] = [
        people[0].as_slice(),
        people[1].as_slice(),
        people[2].as_slice(),
    ];
    let scope = Scope::Home(f.community);

    // Create.
    let (dm, created) =
        f.db.open_dm(scope.clone(), &[b], a, false, ALLOW)
            .await
            .expect("open dm");
    assert!(created);
    let row = f.row(dm.id).await;
    let hash = row.participant_hash.expect("a DM row holds its hash");
    assert_eq!(row.listed_name, None, "a DM is not a listed channel");
    f.assert_mirrors().await;

    // A duplicate open, from either side and through the other creators,
    // finds the DM and adds no row.
    for (opener, other) in [(a, b), (b, a)] {
        let (again, created) =
            f.db.open_dm(scope.clone(), &[other], opener, false, ALLOW)
                .await
                .expect("reopen");
        assert!(!created);
        assert_eq!(again.id, dm.id);
    }
    let (again, created) =
        f.db.create_dm_if_missing(scope.clone(), &[a, b], a)
            .await
            .expect("create if missing");
    assert!(!created);
    assert_eq!(again.id, dm.id);
    assert_eq!(f.directory_rows().await, 1);
    assert_eq!(
        f.row(dm.id).await.participant_hash.as_deref(),
        Some(hash.as_slice())
    );

    // Grow in place: the identity moves to the grown set.
    let grown =
        f.db.grow_dm(
            Scope::Channel(f.community, dm.id),
            a,
            &[c],
            ALLOW,
            DmGrowMode::Include,
        )
        .await
        .expect("grow");
    assert!(matches!(grown, DmGrowth::Grown { .. }), "{grown:?}");
    let moved = f.row(dm.id).await.participant_hash.expect("hash");
    assert_ne!(moved, hash);
    f.assert_mirrors().await;

    // A second DM of the first pair now exists, since the first one moved
    // on. Growing it into the first one's new identity is refused, and the
    // refused claim leaves both rows as they were.
    let (small, created) =
        f.db.open_dm(scope.clone(), &[b], a, false, ALLOW)
            .await
            .expect("second dm of the pair");
    assert!(created);
    assert_eq!(
        f.row(small.id).await.participant_hash.as_deref(),
        Some(hash.as_slice())
    );
    let result =
        f.db.grow_dm(
            Scope::Channel(f.community, small.id),
            a,
            &[c],
            ALLOW,
            DmGrowMode::Include,
        )
        .await
        .expect("grow into an existing identity");
    assert!(
        matches!(result, DmGrowth::Existing(id) if id == dm.id),
        "{result:?}"
    );
    assert_eq!(
        f.row(small.id).await.participant_hash.as_deref(),
        Some(hash.as_slice())
    );
    assert_eq!(
        f.row(dm.id).await.participant_hash.as_deref(),
        Some(moved.as_slice())
    );
    f.assert_mirrors().await;

    // A person leaving ends the DM's identity.
    f.db.remove_member(Scope::Channel(f.community, dm.id), c, c)
        .await
        .expect("leave");
    assert_eq!(f.row(dm.id).await.participant_hash, None);
    f.assert_mirrors().await;

    // The pair still finds its second DM, and nothing new is written.
    let (found, created) =
        f.db.open_dm(scope, &[b], a, false, ALLOW)
            .await
            .expect("open again");
    assert!(!created);
    assert_eq!(found.id, small.id);
    assert_eq!(f.directory_rows().await, 2);
    f.assert_mirrors().await;
}

/// An agent joining or leaving a DM never changes which DM it is, unless the
/// identity it would take is held elsewhere: then the DM stops being any
/// group's DM. Both moves go through the DM identity writers.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn agents_joining_or_leaving_a_dm_keep_the_hash_in_step() {
    let f = Fixture::new().await;
    let people = dm_users(&f, 5).await;
    let [a, b, g1, g2, g3] = [
        people[0].as_slice(),
        people[1].as_slice(),
        people[2].as_slice(),
        people[3].as_slice(),
        people[4].as_slice(),
    ];
    for agent in [g1, g2, g3] {
        assert!(f
            .db
            .set_agent_owner(Scope::Home(f.community), agent, a)
            .await
            .expect("agent owner"));
    }
    let scope = Scope::Home(f.community);

    // A DM of one person and two agents, and a smaller one of the same
    // person. The smaller DM grows into the first one's identity: refused
    // for want of a free identity, so it keeps no hash.
    let (full, _) =
        f.db.open_dm(scope.clone(), &[g1, g2], a, false, ALLOW)
            .await
            .expect("full dm");
    let (small, _) =
        f.db.open_dm(scope.clone(), &[g1], a, false, ALLOW)
            .await
            .expect("small dm");
    let full_hash = f.row(full.id).await.participant_hash.expect("hash");
    assert!(f.row(small.id).await.participant_hash.is_some());
    let grown =
        f.db.grow_dm(
            Scope::Channel(f.community, small.id),
            a,
            &[g2],
            ALLOW,
            DmGrowMode::AgentsOnly,
        )
        .await
        .expect("agent joins in place");
    assert!(matches!(grown, DmGrowth::Grown { .. }), "{grown:?}");
    assert_eq!(f.row(small.id).await.participant_hash, None);
    assert_eq!(
        f.row(full.id).await.participant_hash.as_deref(),
        Some(full_hash.as_slice())
    );
    f.assert_mirrors().await;

    // A DM of two people and an agent: when the agent leaves, the DM becomes
    // the people's DM, since nobody else has it.
    let (group, _) =
        f.db.open_dm(scope, &[b, g3], a, false, ALLOW)
            .await
            .expect("group dm");
    let before = f.row(group.id).await.participant_hash.expect("hash");
    f.db.remove_member(Scope::Channel(f.community, group.id), g3, g3)
        .await
        .expect("agent leaves");
    let after = f
        .row(group.id)
        .await
        .participant_hash
        .expect("people's hash");
    assert_ne!(after, before);
    f.assert_mirrors().await;
}

/// The directory's listing keys use the same rule as the indexes on
/// `channels` for every combination of type, visibility, unlisted and
/// deleted, so a change to `LISTED_CHANNEL_SQL` that the directory misses
/// fails here.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_listing_keys_follow_the_index_predicates_for_every_state() {
    let f = Fixture::new().await;
    let mut n = 0;
    for channel_type in ["stream", "forum", "dm", "workflow", "system", "group"] {
        for visibility in ["open", "private"] {
            for unlisted in [false, true] {
                for deleted in [false, true] {
                    n += 1;
                    let id = Uuid::new_v4();
                    sqlx::query(
                        "INSERT INTO channels (id, community_id, name, channel_type, visibility, \
                                               unlisted, created_by, deleted_at) \
                         VALUES ($1, $2, $3, $4::channel_type, $5::channel_visibility, $6, $7, \
                                 CASE WHEN $8 THEN NOW() END)",
                    )
                    .bind(id)
                    .bind(f.community.as_uuid())
                    .bind(format!("Mixed-{n}"))
                    .bind(channel_type)
                    .bind(visibility)
                    .bind(unlisted)
                    .bind(f.owner_bytes())
                    .bind(deleted)
                    .execute(f.pool())
                    .await
                    .expect("insert channel");
                    let mut conn = f.pool().acquire().await.expect("connection");
                    crate::store::channel_directory::sync_channel(&mut conn, f.community, id)
                        .await
                        .expect("sync");
                }
            }
        }
    }
    f.assert_mirrors().await;
    let listed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_directory WHERE community_id = $1 AND listed_name IS NOT NULL",
    )
    .bind(f.community.as_uuid())
    .fetch_one(f.pool())
    .await
    .expect("count listed");
    assert_eq!(listed, 2, "open, listed, live streams and forums only");
}

/// A relay that predates the directory writes `channels` and nothing else.
/// Its rows are stale or missing, nothing it leaves refuses a write of this
/// release, and a later write or the resync a backfill runs repairs them.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn rows_an_older_relay_leaves_behind_do_not_block_writes_and_repair() {
    let f = Fixture::new().await;
    let renamed = f.open("alpha").await;
    let deleted = f.open("bravo").await;
    let archived = f.open("charlie").await;

    // The older relay renames, deletes and archives without the directory.
    for sql in [
        "UPDATE channels SET name = 'alpha-2' WHERE community_id = $1 AND id = $2",
        "UPDATE channels SET deleted_at = NOW() WHERE community_id = $1 AND id = $2",
        "UPDATE channels SET archived_at = NOW() WHERE community_id = $1 AND id = $2",
    ]
    .iter()
    .zip([renamed, deleted, archived])
    {
        sqlx::query(*sql.0)
            .bind(f.community.as_uuid())
            .bind(sql.1)
            .execute(f.pool())
            .await
            .expect("old relay write");
    }
    // It also creates a channel this release never sees.
    let missing = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels (id, community_id, name, created_by) VALUES ($1, $2, 'delta', $3)",
    )
    .bind(missing)
    .bind(f.community.as_uuid())
    .bind(f.owner_bytes())
    .execute(f.pool())
    .await
    .expect("old relay create");

    // The directory still lists the old names, so two rows hold `alpha` and
    // `bravo` once this release creates channels with them. Nothing refuses.
    let new_alpha = f.open("alpha").await;
    let new_bravo = f.open("bravo").await;
    let stale: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_directory \
         WHERE community_id = $1 AND listed_name IN ('alpha', 'bravo')",
    )
    .bind(f.community.as_uuid())
    .fetch_one(f.pool())
    .await
    .expect("count");
    assert_eq!(stale, 4, "the stale rows and the new ones coexist");

    // The next write to a stale channel, whatever it changes, replaces the
    // whole row.
    f.update(
        renamed,
        ChannelUpdate {
            description: Some("touched".into()),
            ..Default::default()
        },
    )
    .await
    .expect("touch");
    assert_eq!(f.row(renamed).await.listed_name.as_deref(), Some("alpha-2"));

    // The resync a backfill runs over every channel repairs the rest.
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM channels WHERE community_id = $1")
        .bind(f.community.as_uuid())
        .fetch_all(f.pool())
        .await
        .expect("channel ids");
    for id in ids {
        let mut conn = f.pool().acquire().await.expect("connection");
        crate::store::channel_directory::sync_channel(&mut conn, f.community, id)
            .await
            .expect("resync");
    }
    f.assert_mirrors().await;
    assert!(f.row(deleted).await.deleted);
    assert!(f.row(archived).await.archived);
    assert_eq!(f.row(missing).await.listed_name.as_deref(), Some("delta"));
    assert_eq!(f.row(new_alpha).await.listed_name.as_deref(), Some("alpha"));
    assert_eq!(f.row(new_bravo).await.listed_name.as_deref(), Some("bravo"));
}

/// A community's rows are its own: another community's channel with the
/// same name and id space has its own row, and writes in one leave the other.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn communities_keep_separate_rows_for_the_same_name() {
    let f = Fixture::new().await;
    let other = Fixture::new().await;
    f.open("shared-name").await;
    other.open("shared-name").await;
    assert_eq!(f.directory_rows().await, 1);
    assert_eq!(other.directory_rows().await, 1);
    f.assert_mirrors().await;
    other.assert_mirrors().await;
}
