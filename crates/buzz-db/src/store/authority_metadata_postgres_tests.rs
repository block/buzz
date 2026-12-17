//! Who reads a private authority channel's kind:39000 beyond its members
//! (NIP-MA): its authority, always, and its creator until the authority's
//! first list. The channel set and the per-channel check share one rule.

use crate::channel::{ChannelCreate, NewChannel};
use crate::{Db, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use uuid::Uuid;

struct Fixture {
    pool: PgPool,
    db: Db,
    community: CommunityId,
}

/// A channel made through the production create path.
struct Made {
    channel: Uuid,
    creator: Keys,
    authority: Option<Keys>,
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
            .bind(format!("authority-metadata-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        Self {
            db: Db::from_pool(pool.clone()),
            pool,
            community,
        }
    }

    async fn make(&self, visibility: ChannelVisibility, with_authority: bool) -> Made {
        let (channel, creator) = (Uuid::new_v4(), Keys::generate());
        let authority = with_authority.then(Keys::generate);
        let authority_bytes = authority.as_ref().map(|a| a.public_key().to_bytes());
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).expect("h tag"),
                Tag::parse(["name", "meta"]).expect("name tag"),
            ])
            .sign_with_keys(&creator)
            .expect("sign 9007");
        let outcome = self
            .db
            .create_channel_with_event(
                Scope::Channel(self.community, channel),
                NewChannel {
                    name: &format!("meta-{}", channel.simple()),
                    channel_type: ChannelType::Stream,
                    visibility,
                    description: None,
                    created_by: &creator_bytes,
                    ttl_seconds: None,
                    labels: &[],
                    unlisted: false,
                    admin_adds: false,
                    handle: None,
                    mentionable: false,
                    membership_authority: authority_bytes.as_ref().map(|key| key.as_slice()),
                    members: &[],
                },
                &event,
            )
            .await
            .expect("create");
        assert!(matches!(outcome, ChannelCreate::Created(..)));
        Made {
            channel,
            creator,
            authority,
        }
    }

    /// The channels `who` reads the metadata of without being a member.
    async fn set(&self, who: &Keys) -> Vec<Uuid> {
        let mut channels = self
            .db
            .group_metadata_channels(Scope::User(self.community, who.public_key()))
            .await
            .expect("group_metadata_channels");
        channels.sort();
        channels
    }

    /// Whether the per-channel check lets `who` read `channel`'s metadata.
    async fn reads(&self, channel: Uuid, who: &Keys) -> bool {
        let key = who.public_key().to_bytes().to_vec();
        self.db
            .group_metadata_readers(
                Scope::Channel(self.community, channel),
                std::slice::from_ref(&key),
            )
            .await
            .expect("group_metadata_readers")
            == vec![key]
    }

    /// Both forms of the rule must agree: the set and the per-channel check.
    async fn agree(&self, made: &Made, who: &Keys) -> bool {
        let in_set = self.set(who).await.contains(&made.channel);
        assert_eq!(in_set, self.reads(made.channel, who).await);
        in_set
    }

    /// The authority's list for the channel, stored as the relay would store
    /// it (the event row), live or taken down.
    async fn store_list(&self, made: &Made, taken_down: bool) {
        let authority = made.authority.as_ref().expect("an authority channel");
        let list = EventBuilder::new(Kind::Custom(39002), "")
            .tags([Tag::parse(["d", &made.channel.to_string()]).expect("d tag")])
            .sign_with_keys(authority)
            .expect("sign list");
        // The event row alone: writers refuse a list until the
        // relay accepts one (a later change), so it is planted directly.
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, \
             sig, channel_id, d_tag, deleted_at) \
             VALUES ($1, $2, $3, now(), 39002, '[]'::jsonb, '', $4, $5, $6, \
                     CASE WHEN $7 THEN now() END)",
        )
        .bind(self.community.as_uuid())
        .bind(list.id.as_bytes().as_slice())
        .bind(authority.public_key().to_bytes().as_slice())
        .bind(list.sig.serialize().as_slice())
        .bind(made.channel)
        .bind(made.channel.to_string())
        .bind(taken_down)
        .execute(&self.pool)
        .await
        .expect("plant the list");
        // What accepting a list records on the channel row, taken down or not.
        sqlx::query(
            "UPDATE channels SET membership_authority_list_id = $3 \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(made.channel)
        .bind(list.id.as_bytes().as_slice())
        .execute(&self.pool)
        .await
        .expect("record the list");
    }
}

/// The authority reads a private authority channel's metadata, member or not,
/// and the creator too while the authority has signed no list. Nobody else
/// does, and no other channel's metadata is granted.
/// Mutation: drop the authority branch, or the creator branch, of
/// `GROUP_METADATA_CHANNELS_SQL` (or of the per-channel check) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_authority_and_the_creator_read_a_private_authority_channels_metadata() {
    let f = Fixture::new().await;
    let sealed = f.make(ChannelVisibility::Private, true).await;
    let authority = sealed.authority.as_ref().expect("authority");
    let (outsider, other_creator) = (Keys::generate(), Keys::generate());

    assert!(f.agree(&sealed, authority).await, "the authority");
    assert!(f.agree(&sealed, &sealed.creator).await, "the creator");
    assert!(!f.agree(&sealed, &outsider).await, "an outsider");
    assert!(!f.agree(&sealed, &other_creator).await);
    assert_eq!(f.set(&outsider).await, Vec::<Uuid>::new());

    // Another channel of the same creator and a different authority is its
    // own grant: the authority of one channel reads nothing of the other.
    let second = f.make(ChannelVisibility::Private, true).await;
    assert!(!f.agree(&second, authority).await);
    assert!(
        !f.agree(&sealed, second.authority.as_ref().expect("authority"))
            .await
    );
}

/// Only a private channel with an authority grants anything: an open
/// authority channel is readable by the community already, an ordinary
/// private channel has no authority and its creator is no member to read it,
/// and a deleted channel grants no one.
/// Mutation: drop the `visibility` test, the `membership_authority IS NOT
/// NULL` test of the creator branch, or the `deleted_at` test → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_a_private_authority_channel_grants_its_metadata() {
    let f = Fixture::new().await;
    let open = f.make(ChannelVisibility::Open, true).await;
    let ordinary = f.make(ChannelVisibility::Private, false).await;
    for made in [&open, &ordinary] {
        assert!(!f.agree(made, &made.creator).await);
        if let Some(authority) = made.authority.as_ref() {
            assert!(!f.agree(made, authority).await);
        }
    }

    let sealed = f.make(ChannelVisibility::Private, true).await;
    let authority = sealed.authority.as_ref().expect("authority");
    assert!(f.agree(&sealed, authority).await);
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(sealed.channel)
        .execute(&f.pool)
        .await
        .expect("delete the channel");
    assert!(!f.agree(&sealed, authority).await);
    assert!(!f.agree(&sealed, &sealed.creator).await);
}

/// The creator reads the metadata until the authority's first list, which it
/// keeps even if an operator takes it down; the authority reads it always.
/// Mutation: drop the `NOT EXISTS` list test (in either form), or add
/// `deleted_at IS NULL` to it → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_creator_reads_only_until_the_authoritys_first_list() {
    let f = Fixture::new().await;
    let live = f.make(ChannelVisibility::Private, true).await;
    let down = f.make(ChannelVisibility::Private, true).await;
    for (made, taken_down) in [(&live, false), (&down, true)] {
        assert!(f.agree(made, &made.creator).await, "before the first list");
        f.store_list(made, taken_down).await;
        assert!(
            !f.agree(made, &made.creator).await,
            "after the first list (taken down: {taken_down})"
        );
        assert!(
            f.agree(made, made.authority.as_ref().expect("authority"))
                .await,
            "the authority always reads it"
        );
    }
}

/// An authority that is also the creator reads it always, and the first list
/// does not end that.
/// Mutation: apply the list test to the authority branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_creator_who_is_the_authority_keeps_reading() {
    let f = Fixture::new().await;
    let creator = Keys::generate();
    let channel = Uuid::new_v4();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
        .sign_with_keys(&creator)
        .expect("sign 9007");
    let key = creator.public_key().to_bytes();
    f.db.create_channel_with_event(
        Scope::Channel(f.community, channel),
        NewChannel {
            name: "self",
            channel_type: ChannelType::Stream,
            visibility: ChannelVisibility::Private,
            description: None,
            created_by: key.as_slice(),
            ttl_seconds: None,
            labels: &[],
            unlisted: false,
            admin_adds: false,
            handle: None,
            mentionable: false,
            membership_authority: Some(key.as_slice()),
            members: &[],
        },
        &event,
    )
    .await
    .expect("create");
    let made = Made {
        channel,
        creator: creator.clone(),
        authority: Some(creator.clone()),
    };
    assert!(f.agree(&made, &creator).await);
    f.store_list(&made, false).await;
    assert!(f.agree(&made, &creator).await);
}

/// The member-channel read carries the reader's metadata grants in the same
/// statement as its memberships, apart from them: a grant is in neither
/// channel set, so it never widens the reader's channels. The grants it lists
/// are the set `group_metadata_channels` lists, and
/// `get_named_access` answers the same rule for the channels it is asked about.
/// Mutation: push the grant rows into `implicit` → the authority's channel set
/// holds a channel it is no member of (RED); leave the creator's arm out of
/// the member read's grants → the creator's grants are empty (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_member_read_carries_the_grants_apart_from_the_memberships() {
    let f = Fixture::new().await;
    let sealed = f.make(ChannelVisibility::Private, true).await;
    let ordinary = f.make(ChannelVisibility::Private, false).await;
    let authority = sealed.authority.as_ref().expect("an authority channel");

    for (who, name) in [(authority, "authority"), (&sealed.creator, "creator")] {
        let read =
            f.db.get_member_channels_read_at(Scope::User(f.community, who.public_key()))
                .await
                .expect("member read")
                .value;
        assert_eq!(read.metadata_grants, vec![sealed.channel], "{name}");
        assert!(
            !read.implicit.contains(&sealed.channel)
                && !read.named_only.iter().any(|(id, _)| *id == sealed.channel),
            "{name}: a grant is in neither channel set"
        );
        assert_eq!(read.metadata_grants, f.set(who).await, "{name}: one rule");
        // The named access lookup answers the same rule for the channels it is
        // asked about, in the same statement as the readable channels, and
        // adds nothing to those.
        let named = |channels: Vec<Uuid>| {
            let who = who.public_key();
            let (db, community) = (&f.db, f.community);
            async move {
                db.get_named_access(Scope::User(community, who), &channels)
                    .await
                    .expect("named access")
            }
        };
        let access = named(vec![sealed.channel, ordinary.channel]).await;
        assert_eq!(
            access.metadata_grants,
            vec![sealed.channel],
            "{name}: only the named channel it is granted"
        );
        assert!(
            access.channels.iter().all(|c| c.id != sealed.channel),
            "{name}: a grant is no readable channel"
        );
        assert!(named(vec![ordinary.channel])
            .await
            .metadata_grants
            .is_empty());
        assert!(named(Vec::new()).await.metadata_grants.is_empty());
    }
    // An ordinary channel's creator is an owner: a member, with no grant.
    let read =
        f.db.get_member_channels_read_at(Scope::User(f.community, ordinary.creator.public_key()))
            .await
            .expect("member read")
            .value;
    assert_eq!(read.implicit, vec![ordinary.channel]);
    assert!(read.metadata_grants.is_empty());
}
