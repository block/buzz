//! With `admin_adds` on, only a channel's owners and admins admit anyone or
//! change a role, and nobody joins on their own. `put_member` decides it under
//! the channel's membership lock, which the settings write takes too. The flag
//! is set through the real settings write (`update_channel`).

use crate::channel::ChannelUpdate;
use crate::{Db, DbError, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_core::CommunityId;
use sqlx::PgPool;
use uuid::Uuid;

struct Fixture {
    pool: PgPool,
    db: Db,
    community: CommunityId,
    owner: Vec<u8>,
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
            .bind(format!("admin-adds-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        let fixture = Self {
            db: Db::from_pool(pool.clone()),
            pool,
            community,
            owner: Vec::new(),
        };
        Self {
            owner: fixture.person().await,
            ..fixture
        }
    }

    async fn person(&self) -> Vec<u8> {
        let pubkey = nostr::Keys::generate().public_key().to_bytes().to_vec();
        self.db
            .ensure_user(Scope::Home(self.community), &pubkey)
            .await
            .expect("ensure user");
        pubkey
    }

    async fn channel(&self, visibility: ChannelVisibility) -> Uuid {
        self.db
            .create_channel(
                Scope::Home(self.community),
                &format!("admin-adds-{}", Uuid::new_v4().simple()),
                ChannelType::Stream,
                visibility,
                None,
                &self.owner,
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    async fn set_admin_adds(&self, channel: Uuid, admin_adds: bool) {
        let updated = self
            .db
            .update_channel(
                Scope::Channel(self.community, channel),
                ChannelUpdate {
                    admin_adds: Some(admin_adds),
                    ..Default::default()
                },
                &self.owner,
            )
            .await
            .expect("set admin_adds");
        assert_eq!(updated.admin_adds, admin_adds);
    }

    async fn put(
        &self,
        channel: Uuid,
        target: &[u8],
        requested: Option<MemberRole>,
        actor: Option<&[u8]>,
    ) -> crate::Result<String> {
        self.db
            .put_member(
                Scope::Channel(self.community, channel),
                target,
                requested,
                actor,
            )
            .await
            .map(|member| member.role)
    }

    async fn role(&self, channel: Uuid, pubkey: &[u8]) -> Option<String> {
        self.db
            .get_member_role(Scope::Channel(self.community, channel), pubkey)
            .await
            .expect("read role")
    }
}

fn assert_refused(result: crate::Result<String>, what: &str) {
    match result {
        Err(DbError::AccessDenied(message)) => assert!(
            message.contains("only owners and admins"),
            "{what}: {message}"
        ),
        other => panic!("{what}: expected the admin_adds refusal, got {other:?}"),
    }
}

/// While `admin_adds` is on, in an open and a private channel: nobody joins
/// on their own, a member or bot adds nobody and promotes no guest, a no-op
/// put stays idempotent, and owners and admins admit and change roles. Off
/// again, the usual rules return.
/// Mutation: drop the `admin_adds` check from `decide_member_put`, or stop
/// passing the column from `put_members_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_owners_and_admins_admit_while_admin_adds_is_on() {
    let f = Fixture::new().await;
    for visibility in [ChannelVisibility::Open, ChannelVisibility::Private] {
        let channel = f.channel(visibility).await;
        let (admin, member, bot, guest, newcomer) = (
            f.person().await,
            f.person().await,
            f.person().await,
            f.person().await,
            f.person().await,
        );
        for (who, role) in [
            (&admin, MemberRole::Admin),
            (&member, MemberRole::Member),
            (&bot, MemberRole::Bot),
            (&guest, MemberRole::Guest),
        ] {
            f.put(channel, who, Some(role), Some(&f.owner))
                .await
                .expect("owner adds");
        }
        f.set_admin_adds(channel, true).await;

        if visibility == ChannelVisibility::Open {
            assert_refused(f.put(channel, &newcomer, None, None).await, "self-join");
            assert_refused(
                f.db.put_first_member(Scope::Channel(f.community, channel), &newcomer)
                    .await
                    .map(|m| m.map(|m| m.role).unwrap_or_default()),
                "first join",
            );
            let outsider = f.person().await;
            assert_refused(
                f.put(channel, &newcomer, None, Some(&outsider)).await,
                "non-member adds",
            );
        }
        for actor in [&member, &bot, &guest] {
            assert_refused(
                f.put(channel, &newcomer, None, Some(actor)).await,
                "non-admin adds",
            );
        }
        assert_refused(
            f.put(channel, &guest, Some(MemberRole::Member), Some(&member))
                .await,
            "member promotes a guest",
        );
        assert_eq!(f.role(channel, &newcomer).await, None);
        assert_eq!(f.role(channel, &guest).await.as_deref(), Some("guest"));

        // Repeating a current role changes nothing, so it is still allowed.
        assert_eq!(
            f.put(channel, &member, Some(MemberRole::Member), Some(&member))
                .await
                .expect("no-op put"),
            "member"
        );
        assert_eq!(
            f.put(channel, &guest, None, Some(&member))
                .await
                .expect("no-op put"),
            "guest"
        );

        // Owners and admins admit and change roles as before.
        assert_eq!(
            f.put(channel, &newcomer, Some(MemberRole::Guest), Some(&admin))
                .await
                .expect("admin adds"),
            "guest"
        );
        assert_eq!(
            f.put(channel, &newcomer, Some(MemberRole::Member), Some(&f.owner))
                .await
                .expect("owner promotes"),
            "member"
        );

        // Off again: a member adds people as before.
        f.set_admin_adds(channel, false).await;
        let later = f.person().await;
        assert_eq!(
            f.put(channel, &later, None, Some(&member))
                .await
                .expect("member adds once admin_adds is off"),
            "member"
        );
    }
}

/// An `admin_adds` change and an admission are ordered by the membership
/// lock. A join waiting on an uncommitted change is decided on the new
/// setting, and the settings write waits for an admission in progress.
/// Mutation: leave `admin_adds` out of `ChannelUpdate::changes_admission`
/// (the settings write then skips the membership lock) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn admin_adds_and_admissions_are_ordered_by_the_membership_lock() {
    let f = Fixture::new().await;
    let channel = f.channel(ChannelVisibility::Open).await;
    let joiner = f.person().await;

    let mut tx = f.pool.begin().await.expect("begin");
    crate::channel_members::acquire_channel_membership_lock(&mut tx, f.community, channel)
        .await
        .expect("lock");
    sqlx::query("UPDATE channels SET admin_adds = true WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(channel)
        .execute(&mut *tx)
        .await
        .expect("turn admin_adds on");
    let join = tokio::spawn({
        let db = f.db.clone();
        let (community, joiner) = (f.community, joiner.clone());
        async move {
            db.put_member(Scope::Channel(community, channel), &joiner, None, None)
                .await
                .map(|m| m.role)
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!join.is_finished(), "the join waits for the setting change");
    tx.commit().await.expect("commit setting change");
    assert_refused(join.await.expect("join task"), "join after admin_adds");
    assert_eq!(f.role(channel, &joiner).await, None);

    let mut admission = f.pool.begin().await.expect("begin admission");
    crate::channel_members::acquire_channel_membership_lock(&mut admission, f.community, channel)
        .await
        .expect("lock");
    let update = tokio::spawn({
        let db = f.db.clone();
        let (community, owner) = (f.community, f.owner.clone());
        async move {
            db.update_channel(
                Scope::Channel(community, channel),
                ChannelUpdate {
                    admin_adds: Some(false),
                    ..Default::default()
                },
                &owner,
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !update.is_finished(),
        "an admin_adds change waits for an admission in progress"
    );
    admission.commit().await.expect("commit admission");
    assert!(
        !update
            .await
            .expect("update task")
            .expect("update")
            .admin_adds
    );
}

/// A default channel with `admin_adds` on is not one: nobody joins it on
/// their own, so it is left out of the auto-join lists.
/// Mutation: drop `NOT admin_adds` from either list → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn auto_join_lists_leave_out_admin_adds_channels() {
    let f = Fixture::new().await;
    let channel = f.channel(ChannelVisibility::Open).await;
    f.db.update_channel(
        Scope::Channel(f.community, channel),
        ChannelUpdate {
            auto_join: Some(true),
            ..Default::default()
        },
        &f.owner,
    )
    .await
    .expect("flag default channel");
    let newcomer = f.person().await;
    let listed = |db: Db, community: CommunityId, newcomer: Vec<u8>| async move {
        let newcomer = nostr::PublicKey::from_slice(&newcomer).expect("newcomer pubkey");
        let all = db
            .list_auto_join_channels(Scope::Home(community))
            .await
            .expect("list")
            .into_iter()
            .any(|c| c.id == channel);
        let never_joined = db
            .list_never_joined_auto_join_channels(Scope::User(community, newcomer))
            .await
            .expect("list never joined")
            .contains(&channel);
        (all, never_joined)
    };
    assert_eq!(
        listed(f.db.clone(), f.community, newcomer.clone()).await,
        (true, true)
    );
    f.set_admin_adds(channel, true).await;
    assert_eq!(
        listed(f.db.clone(), f.community, newcomer.clone()).await,
        (false, false)
    );
}
