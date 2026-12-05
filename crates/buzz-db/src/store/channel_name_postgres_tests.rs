//! Two listed open channels in a community never share a name, ignoring
//! case. Every write that can make a channel claim a listed name goes through
//! the real store functions here: create, rename, private to open, and
//! unlisted to listed. An archived channel keeps its name; a deleted one
//! frees it.

use crate::channel::ChannelUpdate;
use crate::error::DbError;
use crate::Db;
use crate::Scope;
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use nostr::Keys;
use sqlx::PgPool;
use uuid::Uuid;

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
        Self {
            community: insert_community(&pool).await,
            db: Db::from_pool(pool),
            owner: Keys::generate(),
        }
    }

    async fn create(
        &self,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
    ) -> crate::error::Result<Uuid> {
        self.create_in(self.community, name, channel_type, visibility)
            .await
    }

    async fn create_in(
        &self,
        community: CommunityId,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
    ) -> crate::error::Result<Uuid> {
        self.db
            .create_channel(
                Scope::Home(community),
                name,
                channel_type,
                visibility,
                None,
                &self.owner.public_key().to_bytes(),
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
                &self.owner.public_key().to_bytes(),
            )
            .await
            .map(|_| ())
    }

    async fn listing_state(&self, channel: Uuid) -> (String, String, bool) {
        let channel = self
            .db
            .get_channel(Scope::Channel(self.community, channel))
            .await
            .expect("reload channel");
        (channel.name, channel.visibility, channel.unlisted)
    }
}

async fn insert_community(pool: &PgPool) -> CommunityId {
    let community = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(community.as_uuid())
        .bind(format!("channel-name-{}.test", community.as_uuid()))
        .execute(pool)
        .await
        .expect("insert community");
    community
}

fn assert_taken(result: crate::error::Result<impl std::fmt::Debug>, name: &str) {
    match result {
        Err(DbError::ChannelNameTaken(taken)) => assert_eq!(taken, name),
        other => panic!("expected {name:?} to be taken, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn invisible_names_are_rejected_by_every_store_entry_point() {
    let f = Fixture::new().await;
    let existing = f.open("visible").await;
    for name in ["\u{200b}", "\u{200c}\u{200d}", "\u{feff}"] {
        assert!(matches!(
            f.create(name, ChannelType::Stream, ChannelVisibility::Open)
                .await,
            Err(DbError::InvalidData(_))
        ));
        let id = Uuid::new_v4();
        assert!(matches!(
            f.db.create_channel_with_id(
                f.community,
                id,
                name,
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &f.owner.public_key().to_bytes(),
                None
            )
            .await,
            Err(DbError::InvalidData(_))
        ));
        assert!(matches!(
            f.update(
                existing,
                ChannelUpdate {
                    name: Some(name.into()),
                    description: Some("must not be written".into()),
                    ..Default::default()
                }
            )
            .await,
            Err(DbError::InvalidData(_))
        ));
        let after = f.db.get_channel(f.community, existing).await.unwrap();
        assert_eq!(after.name, "visible");
        assert!(after.description.is_none());
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM channels WHERE community_id = $1")
        .bind(f.community.as_uuid())
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    assert_eq!(count, 1, "refused creates store no channel");

    // Existing invalid names remain readable, editable without a name change,
    // and repairable. Emulate a row written before this validation existed.
    sqlx::query("UPDATE channels SET name = $1 WHERE community_id = $2 AND id = $3")
        .bind("\u{200b}")
        .bind(f.community.as_uuid())
        .bind(existing)
        .execute(f.db.pool())
        .await
        .unwrap();
    assert_eq!(
        f.db.get_channel(f.community, existing).await.unwrap().name,
        "\u{200b}"
    );
    f.update(
        existing,
        ChannelUpdate {
            description: Some("still editable".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    f.update(
        existing,
        ChannelUpdate {
            name: Some("👩‍💻".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let repaired = f.db.get_channel(f.community, existing).await.unwrap();
    assert_eq!(repaired.name, "👩‍💻");
    assert_eq!(repaired.description.as_deref(), Some("still editable"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_listed_name_is_taken_only_for_listed_channels() {
    let f = Fixture::new().await;
    f.open("Square-iOS").await;

    // Another listed channel cannot take it, whatever its case or type, and
    // the display prefix is not part of the name.
    for (name, channel_type) in [
        ("square-ios", ChannelType::Stream),
        ("SQUARE-IOS", ChannelType::Forum),
        ("#square-ios ", ChannelType::Stream),
    ] {
        assert_taken(
            f.create(name, channel_type, ChannelVisibility::Open).await,
            buzz_core::channel::canonical_channel_name(name),
        );
    }

    // Channels the directory does not list may repeat it.
    for (channel_type, visibility) in [
        (ChannelType::Stream, ChannelVisibility::Private),
        (ChannelType::Forum, ChannelVisibility::Private),
        (ChannelType::Dm, ChannelVisibility::Private),
        (ChannelType::Workflow, ChannelVisibility::Open),
        (ChannelType::System, ChannelVisibility::Open),
    ] {
        f.create("square-ios", channel_type, visibility)
            .await
            .unwrap_or_else(|e| panic!("{channel_type:?}/{visibility:?}: {e}"));
    }

    // Names are per community.
    let other = insert_community(f.db.pool()).await;
    f.create_in(
        other,
        "square-ios",
        ChannelType::Stream,
        ChannelVisibility::Open,
    )
    .await
    .expect("another community may use the name");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_change_that_would_list_a_taken_name_changes_nothing() {
    let f = Fixture::new().await;
    f.open("payments").await;

    let private = f
        .create("payments", ChannelType::Stream, ChannelVisibility::Private)
        .await
        .expect("private channel");
    let unlisted = f.open("payments-unlisted").await;
    f.update(
        unlisted,
        ChannelUpdate {
            name: Some("payments".into()),
            unlisted: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("an unlisted channel may share the name");
    let other = f.open("payments-team").await;

    let cases = [
        (
            private,
            ChannelUpdate {
                visibility: Some("open".into()),
                ..Default::default()
            },
        ),
        (
            unlisted,
            ChannelUpdate {
                unlisted: Some(false),
                ..Default::default()
            },
        ),
        (
            other,
            ChannelUpdate {
                name: Some("PAYMENTS".into()),
                description: Some("rolled back with the name".into()),
                ..Default::default()
            },
        ),
    ];
    for (channel, update) in cases {
        let before = f.listing_state(channel).await;
        let description =
            f.db.get_channel(Scope::Channel(f.community, channel))
                .await
                .expect("reload")
                .description;
        let attempted = update.name.clone().unwrap_or_else(|| before.0.clone());
        assert_taken(f.update(channel, update).await, &attempted);
        assert_eq!(f.listing_state(channel).await, before);
        assert_eq!(
            f.db.get_channel(Scope::Channel(f.community, channel))
                .await
                .expect("reload")
                .description,
            description,
            "the whole update rolls back"
        );
    }

    // A rename to a free name, and the same name in another case, still work.
    f.update(
        other,
        ChannelUpdate {
            name: Some("payments-core".into()),
            ..Default::default()
        },
    )
    .await
    .expect("rename to a free name");
    f.update(
        other,
        ChannelUpdate {
            name: Some("Payments-Core".into()),
            ..Default::default()
        },
    )
    .await
    .expect("a channel may change the case of its own name");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_archived_channel_keeps_its_name_until_it_is_deleted() {
    let f = Fixture::new().await;
    let archived = f.open("square-ios").await;
    f.db.archive_channel(Scope::Channel(f.community, archived))
        .await
        .expect("archive");

    assert_taken(
        f.create("square-ios", ChannelType::Stream, ChannelVisibility::Open)
            .await,
        "square-ios",
    );
    f.db.unarchive_channel(Scope::Channel(f.community, archived))
        .await
        .expect("unarchive never collides");
    f.db.archive_channel(Scope::Channel(f.community, archived))
        .await
        .expect("archive again");

    assert!(f
        .db
        .soft_delete_channel(Scope::Channel(f.community, archived))
        .await
        .expect("delete"));
    f.open("square-ios").await;
}
