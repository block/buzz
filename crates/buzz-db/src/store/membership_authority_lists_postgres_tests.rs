//! What a channel with a membership authority (NIP-MA) keeps about the lists
//! it accepted, so a decision can cite one a newer list replaced: written in
//! the transaction that accepts the list, pruned to what a pending request
//! can still cite, and gone with the channel.

use crate::channel::{ChannelCreate, NewChannel};
use crate::membership_authority::AuthorityListWrite;
use crate::{Db, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Fixture {
    pub(super) pool: PgPool,
    pub(super) db: Db,
    pub(super) community: CommunityId,
}

/// A channel that names `authority`.
#[derive(Clone)]
pub(super) struct Sealed {
    pub(super) authority: Keys,
    pub(super) channel: Uuid,
    pub(super) creator: String,
    /// The creator's keys: the channel's first owner.
    pub(super) creator_keys: Keys,
}

pub(super) fn now() -> u64 {
    Timestamp::now().as_secs()
}

pub(super) fn key() -> String {
    Keys::generate().public_key().to_hex()
}

impl Fixture {
    pub(super) async fn new() -> Self {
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
            .bind(format!("authority-lists-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        Self {
            db: Db::from_pool(pool.clone()),
            pool,
            community,
        }
    }

    /// Another community of the same database, with its own fixture.
    pub(super) async fn another_community(&self) -> Self {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
            .bind(community.as_uuid())
            .bind(format!("authority-lists-{}.test", community.as_uuid()))
            .execute(&self.pool)
            .await
            .expect("insert community");
        Self {
            db: self.db.clone(),
            pool: self.pool.clone(),
            community,
        }
    }

    pub(super) async fn sealed(&self) -> Sealed {
        let authority = Keys::generate();
        self.channel_of(Some(authority.clone()), authority).await
    }

    /// A channel with the given id that names `authority`: the same id and
    /// authority can exist in two communities.
    pub(super) async fn sealed_as(&self, channel: Uuid, authority: Keys) -> Sealed {
        self.channel_in(channel, Some(authority.clone()), authority)
            .await
    }

    /// A channel with no membership authority, as one the relay decides
    /// membership of. Its `authority` is a key that has no part in it.
    pub(super) async fn ordinary(&self) -> Sealed {
        self.channel_of(None, Keys::generate()).await
    }

    async fn channel_of(&self, named: Option<Keys>, authority: Keys) -> Sealed {
        self.channel_in(Uuid::new_v4(), named, authority).await
    }

    async fn channel_in(&self, channel: Uuid, named: Option<Keys>, authority: Keys) -> Sealed {
        let named_key = named.map(|keys| keys.public_key().to_bytes());
        let creator = Keys::generate();
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).expect("h tag"),
                Tag::parse(["name", "sealed"]).expect("name tag"),
            ])
            .sign_with_keys(&creator)
            .expect("sign 9007");
        let outcome = self
            .db
            .create_channel_with_event(
                Scope::Channel(self.community, channel),
                NewChannel {
                    name: &format!("sealed-{}", channel.simple()),
                    channel_type: ChannelType::Stream,
                    visibility: ChannelVisibility::Private,
                    description: None,
                    created_by: &creator_bytes,
                    ttl_seconds: None,
                    labels: &[],
                    unlisted: false,
                    admin_adds: false,
                    handle: None,
                    mentionable: false,
                    membership_authority: named_key.as_ref().map(<[u8; 32]>::as_slice),
                    members: &[],
                },
                &event,
            )
            .await
            .expect("create");
        assert!(matches!(outcome, ChannelCreate::Created(..)));
        Sealed {
            authority,
            channel,
            creator: creator.public_key().to_hex(),
            creator_keys: creator,
        }
    }

    /// A list dated `at` naming `members` (hex key, role).
    pub(super) fn list(&self, sealed: &Sealed, at: u64, members: &[(&str, &str)]) -> Event {
        self.list_naming(sealed, at, members, None)
    }

    /// [`Self::list`], carrying a `membership_authority` tag naming
    /// `next_authority`: another key or `none`, which makes it a handoff.
    pub(super) fn list_naming(
        &self,
        sealed: &Sealed,
        at: u64,
        members: &[(&str, &str)],
        next_authority: Option<&str>,
    ) -> Event {
        self.list_as(sealed, &sealed.authority, at, members, next_authority)
    }

    /// [`Self::list_naming`], signed by `signer`.
    pub(super) fn list_as(
        &self,
        sealed: &Sealed,
        signer: &Keys,
        at: u64,
        members: &[(&str, &str)],
        next_authority: Option<&str>,
    ) -> Event {
        let mut tags: Vec<Vec<String>> = vec![
            vec!["d".into(), sealed.channel.to_string()],
            vec!["t".into(), "stream".into()],
            vec!["P".into(), sealed.creator.clone()],
            vec!["community".into(), self.community.as_uuid().to_string()],
        ];
        for (key, role) in members {
            tags.push(vec![
                "p".into(),
                (*key).into(),
                String::new(),
                (*role).into(),
            ]);
        }
        if let Some(next) = next_authority {
            tags.push(vec!["membership_authority".into(), next.into()]);
        }
        // Not `EventBuilder`, which drops a `p` tag naming the signer: a list
        // may name its own signer.
        nostr::UnsignedEvent::new(
            signer.public_key(),
            Timestamp::from(at),
            Kind::Custom(39002),
            tags.into_iter().map(|tag| Tag::parse(tag).expect("tag")),
            "",
        )
        .sign_with_keys(signer)
        .expect("sign list")
    }

    pub(super) async fn apply(
        &self,
        sealed: &Sealed,
        event: &Event,
    ) -> crate::Result<AuthorityListWrite> {
        self.apply_with(sealed, event, crate::membership_authority::test_policy())
            .await
    }

    /// [`Self::apply`] under `policy`.
    pub(super) async fn apply_with(
        &self,
        sealed: &Sealed,
        event: &Event,
        policy: crate::membership_authority::AuthorityListPolicy<'_>,
    ) -> crate::Result<AuthorityListWrite> {
        self.db
            .apply_authority_list(
                Scope::Channel(self.community, sealed.channel),
                event,
                now(),
                policy,
            )
            .await
    }

    /// Apply a list that must be accepted; returns its id.
    pub(super) async fn accept(
        &self,
        sealed: &Sealed,
        at: u64,
        members: &[(&str, &str)],
    ) -> Vec<u8> {
        let event = self.list(sealed, at, members);
        let write = self.apply(sealed, &event).await.expect("apply");
        assert!(matches!(write, AuthorityListWrite::Applied(_)), "{write:?}");
        event.id.as_bytes().to_vec()
    }

    /// The kept lists as (seq, list id, member keys in hex), in `seq` order.
    pub(super) async fn kept(&self, channel: Uuid) -> Vec<(i64, Vec<u8>, Vec<String>)> {
        sqlx::query_as::<_, (i64, Vec<u8>, Vec<Vec<u8>>)>(
            "SELECT seq, list_id, members FROM membership_authority_lists \
             WHERE community_id = $1 AND channel_id = $2 ORDER BY seq",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_all(&self.pool)
        .await
        .expect("kept lists")
        .into_iter()
        .map(|(seq, id, members)| (seq, id, members.iter().map(hex::encode).collect()))
        .collect()
    }

    /// A pending request stored `after_seq` lists in.
    pub(super) async fn plant_request(&self, channel: Uuid, after_seq: i64) -> Vec<u8> {
        let id = Keys::generate().public_key().to_bytes().to_vec();
        sqlx::query(
            "INSERT INTO membership_authority_requests \
             (community_id, channel_id, request_id, pubkey, after_seq) VALUES ($1, $2, $3, $3, $4)",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(&id)
        .bind(after_seq)
        .execute(&self.pool)
        .await
        .expect("plant request");
        id
    }
}

/// Each accepted list leaves its id, its place in the channel's order and its
/// keys, sorted, whatever the roles. A renewal is a list like any other.
/// Mutation: skip `record_list` in `apply_authority_list` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_accepted_list_is_recorded_with_its_keys_and_place() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (a, b) = (key(), key());
    let t = now() - 100;
    let first = f.accept(&sealed, t, &[(&a, "owner"), (&b, "member")]).await;
    let mut keys = vec![a.clone(), b.clone()];
    keys.sort();
    // Nothing pending, so only the current list is kept, as the first.
    assert_eq!(f.kept(sealed.channel).await, vec![(1, first, keys.clone())]);

    // A renewal with the same keys is a new list and takes the next place.
    let renewal = f
        .accept(&sealed, t + 1, &[(&a, "owner"), (&b, "member")])
        .await;
    assert_eq!(f.kept(sealed.channel).await, vec![(2, renewal, keys)]);

    // Roles don't matter to the key set: a role change keeps the same keys.
    let promoted = f
        .accept(&sealed, t + 2, &[(&a, "owner"), (&b, "admin")])
        .await;
    let kept = f.kept(sealed.channel).await;
    assert_eq!(kept.len(), 1);
    assert_eq!((kept[0].0, &kept[0].1), (3, &promoted));
}

/// A list that is refused, or already held, leaves nothing behind.
/// Mutation: record before the accept rule runs → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_list_is_not_recorded() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let a = key();
    let t = now() - 100;
    f.accept(&sealed, t, &[(&a, "owner")]).await;
    let older = f.list(&sealed, t - 10, &[(&a, "owner")]);
    let write = f.apply(&sealed, &older).await.expect("apply");
    assert!(matches!(write, AuthorityListWrite::Refused(_)), "{write:?}");
    let no_owner = f.list(&sealed, t + 10, &[(&a, "member")]);
    let write = f.apply(&sealed, &no_owner).await.expect("apply");
    assert!(matches!(write, AuthorityListWrite::Refused(_)), "{write:?}");
    assert_eq!(f.kept(sealed.channel).await.len(), 1);
}

/// A handoff list is refused whole: it is not recorded, and the requests
/// waiting on the authority stay pending.
/// Mutation: record the list before the `Handoff` refusal in
/// `apply_authority_list` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_handoff_is_not_recorded_and_leaves_requests_pending() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (a, b) = (key(), key());
    let t = now() - 100;
    f.accept(&sealed, t, &[(&a, "owner")]).await;
    let request = f.plant_request(sealed.channel, 1).await;
    let before = f.kept(sealed.channel).await;

    let next = key();
    for value in [next.as_str(), "none"] {
        let handoff = f.list_naming(
            &sealed,
            t + 10,
            &[(&a, "owner"), (&b, "member")],
            Some(value),
        );
        let policy = crate::membership_authority::AuthorityListPolicy {
            allow_handoff: false,
            ..crate::membership_authority::test_policy()
        };
        let write = f
            .apply_with(&sealed, &handoff, policy)
            .await
            .expect("apply");
        assert!(matches!(write, AuthorityListWrite::Handoff), "{write:?}");
        assert_eq!(f.kept(sealed.channel).await, before, "{value}");
        let decided: (Option<Vec<u8>>,) = sqlx::query_as(
            "SELECT decision_id FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2 AND request_id = $3",
        )
        .bind(f.community.as_uuid())
        .bind(sealed.channel)
        .bind(&request)
        .fetch_one(&f.pool)
        .await
        .expect("request row");
        assert_eq!(decided.0, None, "{value}");
    }

    // The next ordinary list is still recorded, in the next place.
    f.accept(&sealed, t + 20, &[(&a, "owner"), (&b, "member")])
        .await;
    let kept = f.kept(sealed.channel).await;
    assert_eq!(kept.last().map(|row| row.0), Some(2));
}

/// An operator can take the channel's kind:39002 down (NIP-MA). That changes
/// nobody's membership, and the next list must still be newer than the one
/// taken down: an older one is refused, a resend is a duplicate, a newer one
/// applies. The kept lists hold that position, so it survives even if the
/// taken-down event's row is later purged outright.
/// Mutation: read the head from the kind:39002 events alone in `newest_member_list`
/// (skip the kept-lists arm) → RED once the row is purged.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn taking_the_current_list_down_keeps_membership_and_ordering() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (a, b, c) = (key(), key(), key());
    let t = now() - 100;
    let taken = f.list(&sealed, t, &[(&a, "owner"), (&b, "member")]);
    f.apply(&sealed, &taken).await.expect("apply");
    let live = |f: &Fixture| {
        let (pool, community, channel) = (f.pool.clone(), f.community, sealed.channel);
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2 \
                 AND kind = 39002 AND deleted_at IS NULL",
            )
            .bind(community.as_uuid())
            .bind(channel)
            .fetch_one(&pool)
            .await
            .expect("live lists")
        }
    };
    let active = |f: &Fixture| {
        let (pool, community, channel) = (f.pool.clone(), f.community, sealed.channel);
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM channel_members WHERE community_id = $1 \
                 AND channel_id = $2 AND removed_at IS NULL AND removed_by_event IS NULL",
            )
            .bind(community.as_uuid())
            .bind(channel)
            .fetch_one(&pool)
            .await
            .expect("active members")
        }
    };
    assert_eq!((live(&f).await, active(&f).await), (1, 2));

    assert!(f
        .db
        .soft_delete_event_and_update_thread(
            Scope::Channel(f.community, sealed.channel),
            taken.id.as_bytes(),
            None,
            None,
        )
        .await
        .expect("take the list down"));
    assert_eq!((live(&f).await, active(&f).await), (0, 2));
    // Nothing in the relay purges a soft-deleted list while its channel lives
    // today; the kept lists don't depend on that staying true.
    sqlx::query("DELETE FROM events WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(taken.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("purge the taken-down row");

    // Older than the list taken down: refused. The same list again: nothing
    // to do. Neither brings the taken-down list back.
    let older = f.list(&sealed, t - 10, &[(&a, "owner")]);
    assert!(matches!(
        f.apply(&sealed, &older).await.expect("apply"),
        AuthorityListWrite::Refused(buzz_core::membership_authority::ListRejection::NotNewer)
    ));
    assert!(matches!(
        f.apply(&sealed, &taken).await.expect("apply"),
        AuthorityListWrite::Duplicate
    ));
    assert_eq!((live(&f).await, active(&f).await), (0, 2));

    // A newer list applies, and is served again.
    let newer = f.list(
        &sealed,
        t + 10,
        &[(&a, "owner"), (&b, "member"), (&c, "member")],
    );
    assert!(matches!(
        f.apply(&sealed, &newer).await.expect("apply"),
        AuthorityListWrite::Applied(_)
    ));
    assert_eq!((live(&f).await, active(&f).await), (1, 3));
}

/// The history is written in the list's own transaction: when it can't be,
/// neither the membership nor the list is.
/// Mutation: record after `commit`, or ignore its error → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_whose_history_cannot_be_written_is_not_accepted() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let a = key();
    let event = f.list(&sealed, now() - 100, &[(&a, "owner")]);
    // A kept list at the largest `seq`, long before this one, leaves the new
    // list no `seq` to take, so the history insert fails.
    sqlx::query(
        "INSERT INTO membership_authority_lists \
         (community_id, channel_id, list_id, seq, created_at, members) \
         VALUES ($1, $2, $3, 9223372036854775807, to_timestamp(0), '{}')",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .bind(Keys::generate().public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("plant a row that exhausts seq");
    f.apply(&sealed, &event)
        .await
        .expect_err("the history write fails the list");
    let members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_members WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .fetch_one(&f.pool)
    .await
    .expect("count members");
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = 39002",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .fetch_one(&f.pool)
    .await
    .expect("count lists");
    assert_eq!((members, stored), (0, 0));
}

/// A pending request keeps every list it could cite: those accepted after it
/// was stored (`seq > after_seq`), plus the current one. Older lists go, and
/// once nothing is pending only the current list stays.
/// Mutations: prune with `<` for `<=` on the oldest pending `after_seq`, or
/// prune nothing → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pruning_keeps_what_a_pending_request_can_cite() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let a = key();
    let t = now() - 100;
    let mut seqs = Vec::new();
    for n in 0..2 {
        f.accept(&sealed, t + n, &[(&a, "owner")]).await;
    }
    // Stored under the second list; a later request, under the third.
    let oldest = f.plant_request(sealed.channel, 2).await;
    f.plant_request(sealed.channel, 3).await;
    for n in 2..6 {
        f.accept(&sealed, t + n, &[(&a, "owner")]).await;
    }
    for (seq, _, _) in f.kept(sealed.channel).await {
        seqs.push(seq);
    }
    // Lists 3 to 6 can be cited by the oldest pending request. List 2 and
    // earlier were accepted before it was stored.
    assert_eq!(seqs, vec![3, 4, 5, 6]);

    // The oldest request stops being pending: the rest raise the bound.
    sqlx::query(
        "UPDATE membership_authority_requests SET decision_id = request_id \
         WHERE community_id = $1 AND request_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&oldest)
    .execute(&f.pool)
    .await
    .expect("decide");
    f.accept(&sealed, t + 6, &[(&a, "owner")]).await;
    let seqs: Vec<i64> = f
        .kept(sealed.channel)
        .await
        .into_iter()
        .map(|(seq, _, _)| seq)
        .collect();
    assert_eq!(seqs, vec![4, 5, 6, 7]);

    // Nothing pending: the current list alone.
    sqlx::query(
        "UPDATE membership_authority_requests SET decision_id = request_id \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .execute(&f.pool)
    .await
    .expect("decide the rest");
    f.accept(&sealed, t + 7, &[(&a, "owner")]).await;
    let seqs: Vec<i64> = f
        .kept(sealed.channel)
        .await
        .into_iter()
        .map(|(seq, _, _)| seq)
        .collect();
    assert_eq!(seqs, vec![8]);
}

/// Another channel's lists and requests are not touched.
/// Mutation: drop `channel_id` from the prune → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pruning_one_channel_leaves_another_alone() {
    let f = Fixture::new().await;
    let (one, other) = (f.sealed().await, f.sealed().await);
    let a = key();
    let t = now() - 100;
    f.accept(&other, t, &[(&a, "owner")]).await;
    f.plant_request(other.channel, 0).await;
    f.accept(&other, t + 1, &[(&a, "owner")]).await;
    f.accept(&one, t, &[(&a, "owner")]).await;
    f.accept(&one, t + 1, &[(&a, "owner")]).await;
    assert_eq!(f.kept(one.channel).await.len(), 1);
    assert_eq!(f.kept(other.channel).await.len(), 2, "pending request pins");
}

/// Deleting the channel removes its lists and its requests, and nobody
/// else's.
/// Mutation: drop `clear_channel` from the channel delete → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_a_channel_takes_its_requests_and_lists_with_it() {
    let f = Fixture::new().await;
    let (gone, kept) = (f.sealed().await, f.sealed().await);
    let a = key();
    let t = now() - 100;
    for sealed in [&gone, &kept] {
        f.accept(sealed, t, &[(&a, "owner")]).await;
        f.plant_request(sealed.channel, 0).await;
        f.accept(sealed, t + 1, &[(&a, "owner")]).await;
    }
    let deleted =
        f.db.soft_delete_channel_capturing_members(Scope::Channel(f.community, gone.channel))
            .await
            .expect("delete");
    assert!(deleted.is_some());
    for (channel, lists, requests) in [(gone.channel, 0, 0), (kept.channel, 2, 1)] {
        let lists_left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM membership_authority_lists \
             WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(f.community.as_uuid())
        .bind(channel)
        .fetch_one(&f.pool)
        .await
        .expect("count lists");
        let requests_left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(f.community.as_uuid())
        .bind(channel)
        .fetch_one(&f.pool)
        .await
        .expect("count requests");
        assert_eq!((lists_left, requests_left), (lists, requests), "{channel}");
    }
}
