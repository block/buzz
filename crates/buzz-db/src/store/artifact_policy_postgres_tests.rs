//! The artifact-sync recovery marker lives on the channel row. A channel
//! writer that changes access policy or deletes the channel stamps it in the
//! same statement and never touches the `communities` row, and
//! `artifact_sync_boundary` reads the newest marker of the community's
//! channels and of the community row older relays still write.

use std::time::Duration;

use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::Keys;
use sqlx::PgPool;
use uuid::Uuid;

use crate::channel::ChannelUpdate;
use crate::{Db, Scope};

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
            .bind(format!("artifact-policy-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        Self {
            db: Db::from_pool(pool),
            community,
            owner: Keys::generate(),
        }
    }

    async fn channel(&self, name: &str) -> Uuid {
        self.db
            .create_channel(
                Scope::Home(self.community),
                name,
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &self.owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    async fn update(&self, channel: Uuid, update: ChannelUpdate) {
        self.db
            .update_channel(
                Scope::Channel(self.community, channel),
                update,
                &self.owner.public_key().to_bytes(),
            )
            .await
            .expect("update channel");
    }

    async fn channel_marker(&self, channel: Uuid) -> Option<DateTime<Utc>> {
        sqlx::query_scalar(
            "SELECT artifact_policy_modified_at FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_one(self.db.pool())
        .await
        .expect("read channel marker")
    }

    async fn community_marker(&self) -> DateTime<Utc> {
        sqlx::query_scalar("SELECT artifact_policy_modified_at FROM communities WHERE id = $1")
            .bind(self.community.as_uuid())
            .fetch_one(self.db.pool())
            .await
            .expect("read community marker")
    }

    async fn boundary(&self) -> DateTime<Utc> {
        self.db
            .artifact_sync_boundary(Scope::Community(self.community))
            .await
            .expect("read boundary")
            .1
    }
}

fn epoch() -> DateTime<Utc> {
    DateTime::<Utc>::UNIX_EPOCH
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn each_policy_change_advances_the_channel_marker_and_not_the_community_row() {
    let f = Fixture::new().await;
    let channel = f.channel("policy-marker").await;
    assert_eq!(f.channel_marker(channel).await, None);
    assert_eq!(f.boundary().await, epoch());

    let mut previous = epoch();
    for update in [
        ChannelUpdate {
            unlisted: Some(true),
            ..Default::default()
        },
        ChannelUpdate {
            ttl_seconds: Some(Some(3600)),
            ..Default::default()
        },
        ChannelUpdate {
            visibility: Some("private".into()),
            ..Default::default()
        },
    ] {
        f.update(channel, update).await;
        let marker = f
            .channel_marker(channel)
            .await
            .expect("a policy change stamps the channel");
        assert!(marker > previous, "{marker} is newer than {previous}");
        assert_eq!(f.boundary().await, marker);
        previous = marker;
    }
    assert_eq!(
        f.community_marker().await,
        epoch(),
        "channel code leaves the community row alone"
    );

    // A change that is not an access-policy change, and a repeat of the
    // current policy, keep the marker.
    f.update(
        channel,
        ChannelUpdate {
            description: Some("new description".into()),
            visibility: Some("private".into()),
            unlisted: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(f.channel_marker(channel).await, Some(previous));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_a_channel_advances_its_marker_and_not_the_community_row() {
    let f = Fixture::new().await;
    let plain = f.channel("delete-plain").await;
    let capturing = f.channel("delete-capturing").await;
    let untouched = f.channel("untouched").await;

    assert!(f
        .db
        .soft_delete_channel(Scope::Channel(f.community, plain))
        .await
        .expect("delete"));
    let first = f.channel_marker(plain).await.expect("delete stamps");
    assert_eq!(f.boundary().await, first);

    assert!(f
        .db
        .soft_delete_channel_capturing_members(Scope::Channel(f.community, capturing))
        .await
        .expect("delete capturing members")
        .is_some());
    let second = f.channel_marker(capturing).await.expect("delete stamps");
    assert!(second > first);
    assert_eq!(f.boundary().await, second);

    assert_eq!(f.channel_marker(untouched).await, None);
    assert_eq!(f.community_marker().await, epoch());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_boundary_is_the_newest_of_the_channel_and_community_markers() {
    let f = Fixture::new().await;
    let channel = f.channel("boundary").await;
    f.update(
        channel,
        ChannelUpdate {
            visibility: Some("private".into()),
            ..Default::default()
        },
    )
    .await;
    let stamped = f.channel_marker(channel).await.expect("stamped");

    // An older relay that still writes the community row wins when newer.
    let newer = stamped + chrono::Duration::hours(1);
    sqlx::query("UPDATE communities SET artifact_policy_modified_at = $2 WHERE id = $1")
        .bind(f.community.as_uuid())
        .bind(newer)
        .execute(f.db.pool())
        .await
        .expect("old relay marker");
    assert_eq!(f.boundary().await, newer);

    // A newer channel marker wins over it.
    let newest = newer + chrono::Duration::hours(1);
    sqlx::query(
        "UPDATE channels SET artifact_policy_modified_at = $3 WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(channel)
    .bind(newest)
    .execute(f.db.pool())
    .await
    .expect("newer channel marker");
    assert_eq!(f.boundary().await, newest);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_boundary_ignores_another_communitys_channels_and_refuses_a_missing_community() {
    let f = Fixture::new().await;
    let other = Fixture::new().await;
    let channel = other.channel("elsewhere").await;
    other
        .update(
            channel,
            ChannelUpdate {
                visibility: Some("private".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(other.boundary().await > epoch());
    assert_eq!(f.boundary().await, epoch());

    f.db.artifact_sync_boundary(Scope::Community(CommunityId::from_uuid(Uuid::new_v4())))
        .await
        .expect_err("an unknown community has no boundary");
    f.db.artifact_sync_boundary(Scope::Fleet)
        .await
        .expect_err("a fleet scope names no community");
}

/// A policy change used to lock the community row and wait behind anything
/// holding it. It now writes one channel row and does not wait.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_policy_change_does_not_wait_for_the_community_row() {
    let f = Fixture::new().await;
    let changed = f.channel("no-wait-update").await;
    let deleted = f.channel("no-wait-delete").await;

    let mut holder = f.db.pool().begin().await.expect("begin");
    sqlx::query("SELECT id FROM communities WHERE id = $1 FOR NO KEY UPDATE")
        .bind(f.community.as_uuid())
        .fetch_one(&mut *holder)
        .await
        .expect("hold the community row");
    tokio::time::timeout(Duration::from_secs(5), async {
        f.update(
            changed,
            ChannelUpdate {
                visibility: Some("private".into()),
                ..Default::default()
            },
        )
        .await;
        assert!(f
            .db
            .soft_delete_channel(Scope::Channel(f.community, deleted))
            .await
            .expect("delete"));
    })
    .await
    .expect("channel writes do not wait for the community row");
    holder.rollback().await.expect("release");
}
