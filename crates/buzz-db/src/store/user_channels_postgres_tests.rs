//! PostgreSQL contract for the per-user channel index: what a membership
//! change writes, what the worker writes and in whose transaction, and how the
//! index converges when a membership changes under a running item.

use std::time::Duration;

use buzz_core::CommunityId;
use nostr::Keys;
use uuid::Uuid;

use crate::channel::{ChannelType, ChannelVisibility, MemberRole};
use crate::outbox::{ClaimedItem, Finish};
use crate::user_channels::{Applied, UserChannelIndexer, OUTBOX_KIND};
use crate::{Db, Scope};

const LEASE: Duration = Duration::from_secs(300);

struct Fixture {
    db: Db,
    community: CommunityId,
}

async fn fixture() -> Fixture {
    let db = Db::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(8)
            .connect(&crate::test_support::database_url())
            .await
            .expect("test database"),
    );
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("user-channels-{}.example", community.simple()))
        .execute(&db.pool)
        .await
        .expect("community");
    Fixture {
        db,
        community: CommunityId::from_uuid(community),
    }
}

fn pubkey() -> (Keys, [u8; 32]) {
    let keys = Keys::generate();
    let bytes = keys.public_key().to_bytes();
    (keys, bytes)
}

impl Fixture {
    async fn channel(&self, owner: &[u8]) -> Uuid {
        crate::channel::create_channel(
            &self.db.pool,
            self.community,
            &format!("c-{}", Uuid::new_v4().simple()),
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            owner,
            None,
            &[],
            false,
        )
        .await
        .expect("channel")
        .id
    }

    async fn add(&self, channel: Uuid, who: &[u8], role: MemberRole) {
        self.add_as(channel, who, role, None).await;
    }

    async fn add_as(&self, channel: Uuid, who: &[u8], role: MemberRole, actor: Option<&[u8]>) {
        crate::channel_members::add_member(
            &self.db.pool,
            self.community,
            channel,
            who,
            role,
            actor,
        )
        .await
        .expect("add member");
    }

    /// The users of the queued items of `channel`, in queue order.
    async fn queued(&self, channel: Uuid) -> Vec<Vec<String>> {
        let rows: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT payload FROM outbox WHERE community_id = $1 AND channel_id = $2 \
             AND kind = $3 ORDER BY id",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(OUTBOX_KIND)
        .fetch_all(&self.db.pool)
        .await
        .expect("queued items");
        rows.iter()
            .map(|payload| {
                let mut users: Vec<String> = payload["users"]
                    .as_array()
                    .expect("users")
                    .iter()
                    .map(|user| user.as_str().expect("user").to_owned())
                    .collect();
                users.sort();
                users
            })
            .collect()
    }

    /// Claim every item of `channel`, apply it and finish it.
    async fn drain(&self, channel: Uuid) {
        for item in self.claim(channel).await {
            assert_eq!(
                self.indexer().apply(&item).await.expect("apply"),
                Applied::Done
            );
            self.db
                .outbox_store()
                .finish(&item, Finish::Done { keep: false })
                .await
                .expect("finish");
        }
    }

    async fn claim(&self, channel: Uuid) -> Vec<ClaimedItem> {
        self.db
            .outbox_store()
            .claim_due(
                &Scope::Channel(self.community, channel),
                &[OUTBOX_KIND],
                100,
                LEASE,
            )
            .await
            .expect("claim")
            .items
    }

    /// The (user, role) rows the index holds for `channel`, sorted.
    async fn rows(&self, channel: Uuid) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT pubkey_hex, role FROM user_channels \
             WHERE community_id = $1 AND channel_id = $2 ORDER BY pubkey_hex",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_all(&self.db.pool)
        .await
        .expect("rows")
    }

    fn indexer(&self) -> UserChannelIndexer {
        self.db.user_channel_indexer()
    }
}

fn sorted(users: &[&[u8; 32]]) -> Vec<String> {
    let mut users: Vec<String> = users.iter().map(hex::encode).collect();
    users.sort();
    users
}

fn row(user: &[u8; 32], role: &str) -> (String, String) {
    (hex::encode(user), role.to_owned())
}

/// Create, join, role change and leave each queue an item in their own
/// transaction and write no index row; the worker then brings the index to
/// the membership, and a removal takes the row back.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn membership_changes_queue_items_and_the_worker_writes_the_rows() {
    let f = fixture().await;
    let (_, owner) = pubkey();
    let (_, ann) = pubkey();
    let channel = f.channel(&owner).await;
    f.add(channel, &ann, MemberRole::Member).await;
    assert_eq!(
        f.queued(channel).await,
        vec![sorted(&[&owner]), sorted(&[&ann])]
    );
    assert!(f.rows(channel).await.is_empty(), "writers never write rows");
    f.drain(channel).await;
    let mut want = vec![row(&owner, "owner"), row(&ann, "member")];
    want.sort();
    assert_eq!(f.rows(channel).await, want);

    f.add_as(channel, &ann, MemberRole::Admin, Some(&owner))
        .await;
    f.drain(channel).await;
    assert!(f.rows(channel).await.contains(&row(&ann, "admin")));

    crate::channel_members::remove_member(&f.db.pool, f.community, channel, &ann, &ann)
        .await
        .expect("leave");
    f.drain(channel).await;
    assert_eq!(f.rows(channel).await, vec![row(&owner, "owner")]);
}

/// The other membership writers: a deployment kick, a new DM and a DM that
/// grows each queue an item for the people they change.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn kicks_and_dms_queue_items_for_the_people_they_change() {
    let f = fixture().await;
    let (_, owner) = pubkey();
    let (_, ann) = pubkey();
    let channel = f.channel(&owner).await;
    f.add(channel, &ann, MemberRole::Member).await;
    f.drain(channel).await;
    let kicked = crate::relay_admin_actions::deploy_kick_member(
        &f.db.pool,
        f.community,
        channel,
        &ann,
        &owner,
    )
    .await
    .expect("kick");
    assert_eq!(kicked, crate::relay_admin_actions::KickResult::Removed);
    assert_eq!(f.queued(channel).await, vec![sorted(&[&ann])]);
    f.drain(channel).await;
    assert_eq!(f.rows(channel).await, vec![row(&owner, "owner")]);

    let allow: crate::dm::AgentAddPolicy<'_> = &|_: &str, _: &[u8]| Ok(());
    let (dm, created) = crate::dm::create_dm(
        &f.db.pool,
        f.community,
        &[owner.as_slice(), ann.as_slice()],
        &owner,
        false,
        allow,
    )
    .await
    .expect("dm");
    assert!(created);
    assert_eq!(f.queued(dm.id).await, vec![sorted(&[&owner, &ann])]);
    f.drain(dm.id).await;
    let mut want = vec![row(&owner, "member"), row(&ann, "member")];
    want.sort();
    assert_eq!(f.rows(dm.id).await, want);

    // Opening the same DM again changes no membership.
    let members = [owner.as_slice(), ann.as_slice()];
    crate::dm::create_dm(&f.db.pool, f.community, &members, &owner, false, allow)
        .await
        .expect("reopen");
    assert!(
        f.claim(dm.id).await.is_empty(),
        "no item for an existing DM"
    );
}

/// A membership that changes between the item's reads and its writes is
/// noticed by the second look, so the item runs again and takes a stale row
/// back.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_membership_that_changes_under_an_item_makes_it_retry() {
    let f = fixture().await;
    let (_, owner) = pubkey();
    let (_, ann) = pubkey();
    let channel = f.channel(&owner).await;
    f.add(channel, &ann, MemberRole::Member).await;
    let items = f.claim(channel).await;
    let item = items
        .iter()
        .find(|item| item.payload["users"][0] == hex::encode(ann))
        .expect("ann's item");
    let leave = || async {
        crate::channel_members::remove_member(&f.db.pool, f.community, channel, &ann, &ann)
            .await
            .expect("leave");
    };
    assert_eq!(
        f.indexer().apply_with(item, leave).await.expect("apply"),
        Applied::Changed
    );
    assert_eq!(
        f.rows(channel).await,
        vec![row(&ann, "member")],
        "stale row"
    );
    assert_eq!(f.indexer().apply(item).await.expect("again"), Applied::Done);
    assert!(!f.rows(channel).await.contains(&row(&ann, "member")));
}

/// A user under an erasure fence gets no row, and the index refuses to write
/// a user's row in any transaction but that user's own.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fenced_user_gets_no_row_and_rows_are_written_in_the_users_own_transaction() {
    let f = fixture().await;
    let (_, owner) = pubkey();
    let (_, ann) = pubkey();
    let channel = f.channel(&owner).await;
    f.add(channel, &ann, MemberRole::Member).await;
    sqlx::query(
        "INSERT INTO user_deletion_fences (pubkey, scope_community_id, request_id) \
         VALUES ($1, NULL, gen_random_uuid())",
    )
    .bind(hex::encode(ann))
    .execute(&f.db.pool)
    .await
    .expect("fence");
    f.drain(channel).await;
    assert_eq!(f.rows(channel).await, vec![row(&owner, "owner")]);

    let mut tx = crate::begin_community_event_write_transaction(
        &f.db.pool,
        crate::WriteScope::Channel(f.community, channel),
        crate::observability::WriterOperation::Maintenance,
    )
    .await
    .expect("channel transaction");
    let error = crate::user_channels::delete_row(&mut tx, &hex::encode(owner), channel)
        .await
        .expect_err("a channel transaction may not write a user's row");
    assert!(error.to_string().contains("that user's transaction"));
}

/// Only an unreadable payload fails for good.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unreadable_item_is_invalid_data() {
    let f = fixture().await;
    let (_, owner) = pubkey();
    let channel = f.channel(&owner).await;
    sqlx::query("UPDATE outbox SET payload = '{\"users\": [\"nope\"]}' WHERE community_id = $1 AND kind = $2")
        .bind(f.community.as_uuid())
        .bind(OUTBOX_KIND)
        .execute(&f.db.pool)
        .await
        .expect("corrupt");
    let item = f.claim(channel).await.remove(0);
    assert!(matches!(
        f.indexer().apply(&item).await,
        Err(crate::DbError::InvalidData(_))
    ));
}

/// A DM that grows queues an item for exactly the people it added, not for
/// the members it already had. The item is applied twice, as a retry would,
/// and the index ends with every member once.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_dm_that_grows_queues_exactly_the_added_user() {
    let f = fixture().await;
    let (_, owner) = pubkey();
    let (_, ann) = pubkey();
    let (_, bob) = pubkey();
    let allow: crate::dm::AgentAddPolicy<'_> = &|_: &str, _: &[u8]| Ok(());
    let (dm, created) = crate::dm::create_dm(
        &f.db.pool,
        f.community,
        &[owner.as_slice(), ann.as_slice()],
        &owner,
        false,
        allow,
    )
    .await
    .expect("dm");
    assert!(created);
    f.drain(dm.id).await;

    let growth = crate::dm::grow_dm(
        &f.db.pool,
        f.community,
        dm.id,
        &owner,
        &[bob.as_slice()],
        allow,
        crate::dm::DmGrowMode::Include,
    )
    .await
    .expect("grow");
    assert!(
        matches!(&growth, crate::dm::DmGrowth::Grown { added } if added == &[bob.to_vec()]),
        "{growth:?}"
    );
    assert_eq!(f.queued(dm.id).await, vec![sorted(&[&bob])]);

    for item in f.claim(dm.id).await {
        for _ in 0..2 {
            assert_eq!(
                f.indexer().apply(&item).await.expect("apply"),
                Applied::Done
            );
        }
        f.db.outbox_store()
            .finish(&item, Finish::Done { keep: false })
            .await
            .expect("finish");
    }
    let mut want = vec![
        row(&owner, "member"),
        row(&ann, "member"),
        row(&bob, "member"),
    ];
    want.sort();
    assert_eq!(f.rows(dm.id).await, want);
}

/// Forking a DM into a new one queues one item naming everyone in the new DM,
/// and queues nothing for the source DM.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_forked_dm_queues_an_item_for_its_members() {
    let f = fixture().await;
    let (_, owner) = pubkey();
    let (_, ann) = pubkey();
    let (_, bob) = pubkey();
    let allow: crate::dm::AgentAddPolicy<'_> = &|_: &str, _: &[u8]| Ok(());
    let (source, _) = crate::dm::create_dm(
        &f.db.pool,
        f.community,
        &[owner.as_slice(), ann.as_slice()],
        &owner,
        false,
        allow,
    )
    .await
    .expect("source dm");
    f.drain(source.id).await;

    let (fork, created, _) = crate::dm::fork_dm(
        &f.db.pool,
        f.community,
        source.id,
        &owner,
        &[bob.as_slice()],
        false,
        allow,
    )
    .await
    .expect("fork");
    assert!(created);
    assert_ne!(fork.id, source.id);
    assert_eq!(f.queued(fork.id).await, vec![sorted(&[&owner, &ann, &bob])]);
    assert!(
        f.claim(source.id).await.is_empty(),
        "the source is untouched"
    );
    f.drain(fork.id).await;
    let mut want = vec![
        row(&owner, "member"),
        row(&ann, "member"),
        row(&bob, "member"),
    ];
    want.sort();
    assert_eq!(f.rows(fork.id).await, want);
}
