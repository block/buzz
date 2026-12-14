//! A channel that names a membership authority (NIP-MA) starts with no
//! members, and nothing but the authority's own list (a later change) ever
//! writes its membership. Every writer of `channel_members` refuses such a
//! channel here, in the database layer, so a caller added later cannot
//! unseal one by forgetting a check. The rows these tests inspect are written
//! through the production writers; where a test needs a member row on a
//! sealed channel to prove a removal is refused, it inserts the row directly.

use crate::channel::{ChannelCreate, ChannelUpdate, NewChannel};
use crate::{Db, DbError, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use nostr::Keys;
use sqlx::PgPool;
use uuid::Uuid;

struct Fixture {
    pool: PgPool,
    db: Db,
    community: CommunityId,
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
            .bind(format!("membership-authority-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        Self {
            db: Db::from_pool(pool.clone()),
            pool,
            community,
        }
    }

    fn key() -> Vec<u8> {
        Keys::generate().public_key().to_bytes().to_vec()
    }

    /// Creates a channel through the production create path. With an
    /// `authority`, the channel names it and starts with no members.
    async fn create(
        &self,
        channel_type: ChannelType,
        authority: Option<&[u8]>,
        members: &[Vec<u8>],
    ) -> crate::Result<Uuid> {
        let channel_id = Uuid::new_v4();
        let creator = Keys::generate();
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9007), "")
            .tags([
                nostr::Tag::parse(["h", &channel_id.to_string()]).expect("h tag"),
                nostr::Tag::parse(["name", "sealed"]).expect("name tag"),
            ])
            .sign_with_keys(&creator)
            .expect("sign 9007");
        let outcome = self
            .db
            .create_channel_with_event(
                Scope::Channel(self.community, channel_id),
                NewChannel {
                    name: &format!("sealed-{}", channel_id.simple()),
                    channel_type,
                    visibility: ChannelVisibility::Private,
                    description: None,
                    created_by: &creator_bytes,
                    ttl_seconds: None,
                    labels: &[],
                    unlisted: false,
                    admin_adds: false,
                    handle: None,
                    mentionable: false,
                    membership_authority: authority,
                    members,
                },
                &event,
            )
            .await?;
        assert!(matches!(outcome, ChannelCreate::Created(..)));
        Ok(channel_id)
    }

    /// Active member rows, in pubkey order.
    async fn active_members(&self, channel: Uuid) -> Vec<Vec<u8>> {
        sqlx::query_scalar(
            "SELECT pubkey FROM channel_members WHERE community_id = $1 AND channel_id = $2 \
             AND removed_at IS NULL ORDER BY pubkey",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_all(&self.pool)
        .await
        .expect("read members")
    }
}

/// A channel created with an authority stores the key and starts with no
/// members, not even its creator; an ordinary channel keeps its owner. The
/// community id travels with the record for the `community` tag.
/// Mutation: let `insert_channel_rows` add the owner and members whatever
/// the authority → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_channel_is_created_with_no_members() {
    let f = Fixture::new().await;
    let authority = Fixture::key();

    let sealed = f
        .create(ChannelType::Stream, Some(&authority), &[])
        .await
        .expect("create sealed channel");
    assert!(
        f.active_members(sealed).await.is_empty(),
        "the creator is not made an owner"
    );
    let record =
        f.db.get_channel(Scope::Channel(f.community, sealed))
            .await
            .expect("read channel");
    assert_eq!(record.membership_authority.as_deref(), Some(&authority[..]));
    assert_eq!(record.community_id, *f.community.as_uuid());

    let ordinary = f
        .create(ChannelType::Stream, None, &[])
        .await
        .expect("create ordinary channel");
    assert_eq!(f.active_members(ordinary).await.len(), 1);
    let record =
        f.db.get_channel(Scope::Channel(f.community, ordinary))
            .await
            .expect("read channel");
    assert_eq!(record.membership_authority, None);
}

/// The create refuses what would put a member in a sealed channel: initial
/// members, and a key that is not 32 bytes.
/// Mutation: drop the `members` or length check in `insert_channel_rows` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_channel_refuses_initial_members_and_short_keys() {
    let f = Fixture::new().await;
    let authority = Fixture::key();
    let result = f
        .create(ChannelType::Stream, Some(&authority), &[Fixture::key()])
        .await;
    assert!(matches!(result, Err(DbError::InvalidData(_))), "{result:?}");
    let result = f
        .create(ChannelType::Stream, Some(&authority[..31]), &[])
        .await;
    assert!(matches!(result, Err(DbError::InvalidData(_))), "{result:?}");
}

/// The relay signs no member list for a channel with an authority: a locked
/// snapshot refuses to store one, though the same replacement on an ordinary
/// channel is stored.
/// Mutation: drop the authority check from `replace_member_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_relay_cannot_store_its_own_member_list_for_an_authority_channel() {
    let f = Fixture::new().await;
    let relay = Keys::generate();
    let authority = Fixture::key();
    let sealed = f
        .create(ChannelType::Stream, Some(&authority), &[])
        .await
        .expect("create sealed channel");
    let ordinary = f
        .create(ChannelType::Stream, None, &[])
        .await
        .expect("create ordinary channel");

    for (channel, stored) in [(sealed, false), (ordinary, true)] {
        let mut snapshot =
            f.db.lock_member_snapshot(
                Scope::Channel(f.community, channel),
                &relay.public_key().to_bytes(),
            )
            .await
            .expect("lock snapshot");
        let tags = crate::channel::group_members_tags(
            &channel.to_string(),
            snapshot.identity.as_ref(),
            &snapshot.members,
        )
        .expect("roster tags");
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
            .tags(tags)
            .sign_with_keys(&relay)
            .expect("sign roster");
        let result = snapshot.replace_member_event(&event).await;
        if stored {
            assert!(result.expect("ordinary roster stored").1);
        } else {
            assert!(
                matches!(result, Err(DbError::AccessDenied(_))),
                "{:?}",
                result.map(|_| ())
            );
        }
        snapshot.release().await.expect("release");
    }
}

/// The shared settings writer refuses `auto_join` on a channel with an
/// authority, so no caller (the kind:9002 path or `update_channel`) can make
/// one a default channel. `false` and ordinary channels are unaffected.
/// Mutation: drop the guard from `update_channel_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_settings_writer_refuses_auto_join_on_an_authority_channel() {
    let f = Fixture::new().await;
    let owner = Fixture::key();
    let sealed = f
        .create(ChannelType::Stream, Some(&Fixture::key()), &[])
        .await
        .expect("create sealed channel");
    let auto_join = |on| ChannelUpdate {
        auto_join: Some(on),
        ..Default::default()
    };
    let scope = || Scope::Channel(f.community, sealed);
    let refused = f.db.update_channel(scope(), auto_join(true), &owner).await;
    assert!(
        matches!(&refused, Err(DbError::AccessDenied(m)) if m == crate::channel::AUTO_JOIN_AUTHORITY_REFUSAL),
        "{refused:?}"
    );
    assert!(!f.db.get_channel(scope()).await.expect("channel").auto_join);

    let ordinary =
        f.db.create_channel(
            Scope::Home(f.community),
            &format!("ordinary-{}", Uuid::new_v4().simple()),
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create ordinary open channel")
        .id;
    let open =
        f.db.update_channel(
            Scope::Channel(f.community, ordinary),
            auto_join(true),
            &owner,
        )
        .await
        .expect("an ordinary open stream can be a default channel");
    assert!(open.auto_join);
}
