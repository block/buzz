//! The artifact-sync recovery marker lives on the channel row. A channel
//! writer that changes access policy or deletes the channel stamps it in the
//! same statement. For one release it also stamps the `communities` column
//! that relays from before the channel marker read, and
//! `artifact_sync_boundary` reads the newest marker of the community's
//! channels and of that column.

use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::Keys;
use sqlx::PgPool;
use uuid::Uuid;

use super::channel::stamp_community_policy_marker;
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
async fn each_policy_change_advances_the_channel_marker_and_the_community_column() {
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
        // The community column an older relay reads is stamped too: it is
        // set after the channel marker in the same transaction.
        let community = f.community_marker().await;
        assert!(
            community >= marker,
            "the community column {community} is stamped with the channel marker {marker}"
        );
        assert_eq!(f.boundary().await, community);
        previous = marker;
    }

    // A change that is not an access-policy change, and a repeat of the
    // current policy, keep both markers.
    let community_before = f.community_marker().await;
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
    assert_eq!(f.community_marker().await, community_before);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_a_channel_advances_its_marker_and_the_community_column() {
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
    let community_first = f.community_marker().await;
    assert!(community_first >= first, "the community column is stamped");
    assert_eq!(f.boundary().await, community_first);

    assert!(f
        .db
        .soft_delete_channel_capturing_members(Scope::Channel(f.community, capturing))
        .await
        .expect("delete capturing members")
        .is_some());
    let second = f.channel_marker(capturing).await.expect("delete stamps");
    assert!(second > first);
    let community_second = f.community_marker().await;
    assert!(community_second >= second && community_second > community_first);
    assert_eq!(f.boundary().await, community_second);

    assert_eq!(f.channel_marker(untouched).await, None);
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

/// Acceptance criterion for the contract release that stops the community
/// write. A channel stamps its marker with `clock_timestamp()` before it
/// commits, so a slow writer can commit after a newer stamp. A boundary that
/// is only the newest channel marker does not move when that late commit
/// lands, and a client that checkpointed in between misses the change for
/// good. Today the community stamp, taken last in the writer's transaction,
/// moves the boundary. A boundary that replaces it must keep this test
/// passing without that stamp (a fingerprint of per-channel policy versions
/// or a commit-ordered change stream).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_policy_change_committed_after_a_newer_stamp_still_moves_the_boundary() {
    let f = Fixture::new().await;
    let slow = f.channel("slow-writer").await;
    let fast = f.channel("fast-writer").await;
    let community = f.community.as_uuid();

    // The slow writer runs the same statements as `update_channel_on`: it
    // stamps its channel, then (below) the community column. It stalls
    // between the two.
    let mut slow_tx = f.db.pool().begin().await.expect("begin slow writer");
    sqlx::query(
        "UPDATE channels SET visibility = 'private', artifact_policy_modified_at = clock_timestamp() \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(community)
    .bind(slow)
    .execute(&mut *slow_tx)
    .await
    .expect("slow writer stamps its channel");
    let slow_stamp: DateTime<Utc> = sqlx::query_scalar(
        "SELECT artifact_policy_modified_at FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(community)
    .bind(slow)
    .fetch_one(&mut *slow_tx)
    .await
    .expect("read the slow stamp");

    // A later stamp commits first.
    f.update(
        fast,
        ChannelUpdate {
            visibility: Some("private".into()),
            ..Default::default()
        },
    )
    .await;
    let fast_stamp = f.channel_marker(fast).await.expect("fast writer stamped");
    assert!(slow_stamp < fast_stamp, "the slow stamp is the older one");

    // A client checkpoints between the two commits.
    let checkpoint = f.boundary().await;
    assert!(checkpoint >= fast_stamp);

    stamp_community_policy_marker(&mut slow_tx, f.community)
        .await
        .expect("slow writer stamps the community");
    slow_tx.commit().await.expect("commit slow writer");

    // The slow change is now committed, and no channel marker is newer than
    // the checkpoint: a channel-only boundary would not have moved.
    assert_eq!(f.channel_marker(slow).await, Some(slow_stamp));
    assert!(slow_stamp < checkpoint);
    assert_ne!(
        f.boundary().await,
        checkpoint,
        "the late commit must change the boundary, so the next incremental sync resets"
    );
}
