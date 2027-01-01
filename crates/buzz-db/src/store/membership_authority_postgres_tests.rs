//! A channel that names a membership authority (NIP-MA) starts with no
//! members, and nothing but the authority's own list (a later change) ever
//! writes its membership. Every writer of `channel_members` refuses such a
//! channel here, in the database layer, so a caller added later cannot
//! unseal one by forgetting a check. The rows these tests inspect are written
//! through the production writers; where a test needs a member row on a
//! sealed channel to prove a removal is refused, it inserts the row directly.

use crate::channel::{ChannelCreate, ChannelUpdate, NewChannel};
use crate::channel_members::{MemberPut, MemberPutEventWrite, SoloMemberRoleChange};
use crate::membership_authority::ListGrant;
use crate::relay_admin_actions::{
    acquire_action_lease, begin_enforcing, claim_report, execute_kick_with_marker, ClaimResult,
    KickWithMarkerResult, LeaseResult,
};
use crate::{Db, DbError, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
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

    /// Writes an active member row straight into the table, so a test can
    /// prove a removal is refused on a channel no writer would have filled.
    async fn plant_member(&self, channel: Uuid, pubkey: &[u8], role: &str) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, $4::member_role)",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(pubkey)
        .bind(role)
        .execute(&self.pool)
        .await
        .expect("plant member");
    }

    /// A signed event of `kind` tagged for `channel`, by a fresh author.
    fn command(kind: u16, channel: Uuid, author: &Keys) -> nostr::Event {
        nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
            .tags([nostr::Tag::parse(["h", &channel.to_string()]).expect("h tag")])
            .sign_with_keys(author)
            .expect("sign command")
    }

    /// Makes a sealed channel and marks it open, so only the authority rule
    /// (not privacy or a role check) can be what refuses a writer.
    async fn open_sealed(&self) -> Uuid {
        let channel = self
            .create(ChannelType::Stream, Some(&Self::key()), &[])
            .await
            .expect("create sealed channel");
        sqlx::query("UPDATE channels SET visibility = 'open' WHERE community_id = $1 AND id = $2")
            .bind(self.community.as_uuid())
            .bind(channel)
            .execute(&self.pool)
            .await
            .expect("open channel");
        channel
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

fn assert_refused<T: std::fmt::Debug>(what: &str, result: crate::Result<T>) {
    assert!(
        matches!(&result, Err(DbError::AccessDenied(m)) if m == buzz_core::membership_authority::MEMBERSHIP_SET_BY_AUTHORITY),
        "{what}: {result:?}"
    );
}

/// No writer adds a member to a channel with an authority, and each writes
/// nothing: not the plain add, the role-deciding put, the first-join, the
/// kind:9000 path, or the transaction-level auto-membership insert.
/// Mutation: drop the guard from `put_members_on` or from
/// `insert_auto_membership` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn no_writer_adds_a_member_to_an_authority_channel() {
    let f = Fixture::new().await;
    let sealed = f.open_sealed().await;
    let scope = || Scope::Channel(f.community, sealed);
    let person = Fixture::key();
    let actor = Fixture::key();

    assert_refused(
        "add_member",
        f.db.add_member(scope(), &person, MemberRole::Member, Some(&actor))
            .await,
    );
    assert_refused(
        "put_member",
        f.db.put_member(scope(), &person, None, Some(&actor)).await,
    );
    assert_refused(
        "put_first_member",
        f.db.put_first_member(scope(), &person).await,
    );

    let author = Keys::generate();
    let event = Fixture::command(9000, sealed, &author);
    let targets = [MemberPut {
        pubkey: &person,
        requested: None,
    }];
    match f
        .db
        .put_members_with_event(scope(), &event, &targets, None)
        .await
        .expect("the write returns per-target refusals")
    {
        MemberPutEventWrite::Refused(errors) => {
            assert_eq!(errors.len(), 1);
            assert_refused::<()>(
                "put_members_with_event",
                Err(errors.into_iter().next().unwrap()),
            );
        }
        _ => panic!("a kind:9000 for a sealed channel must be refused and not stored"),
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE id = $1")
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&f.pool)
        .await
        .expect("count events");
    assert_eq!(stored, 0, "the refused command is not stored");

    let mut tx = crate::begin_community_write_transaction(
        &f.pool,
        f.community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin");
    let mut locks =
        crate::channel_members::lock_channel_memberships_in_transaction(&mut tx, &[sealed])
            .await
            .expect("lock");
    assert_refused(
        "insert_auto_membership",
        locks.insert_auto_membership(sealed, &person, &actor).await,
    );
    drop(locks);
    tx.rollback().await.expect("rollback");

    assert!(f.active_members(sealed).await.is_empty());
}

/// No writer removes a member from a channel with an authority, however the
/// row got there: a self-leave, an admin removal, the kind:9001 path, the
/// deployment kick, and the Solo role change all leave it in place.
/// Mutation: drop the guard from `remove_member_on`, `deploy_kick_member`, or
/// the Solo check in `change_solo_member_role_with_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn no_writer_removes_a_member_from_an_authority_channel() {
    let f = Fixture::new().await;
    let sealed = f.open_sealed().await;
    let scope = || Scope::Channel(f.community, sealed);
    let owner = Keys::generate();
    let person = Keys::generate();
    let (owner_bytes, person_bytes) = (
        owner.public_key().to_bytes().to_vec(),
        person.public_key().to_bytes().to_vec(),
    );
    f.plant_member(sealed, &owner_bytes, "owner").await;
    f.plant_member(sealed, &person_bytes, "member").await;
    let before = f.active_members(sealed).await;
    assert_eq!(before.len(), 2);

    assert_refused(
        "self leave",
        f.db.remove_member(scope(), &person_bytes, &person_bytes)
            .await,
    );
    assert_refused(
        "owner removes",
        f.db.remove_member(scope(), &person_bytes, &owner_bytes)
            .await,
    );
    assert_refused(
        "remove_member_with_event",
        f.db.remove_member_with_event(
            scope(),
            &person_bytes,
            &Fixture::command(9001, sealed, &owner),
            None,
        )
        .await,
    );
    assert_refused(
        "deploy_kick_member",
        f.db.deploy_kick_member(scope(), &person_bytes, &owner_bytes)
            .await,
    );

    // A Solo label does not make a channel a Solo chat once it has an
    // authority: the role change would otherwise be a roster write.
    sqlx::query(
        "UPDATE channels SET visibility = 'private', labels = ARRAY['buzz.solo'] \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(sealed)
    .execute(&f.pool)
    .await
    .expect("label channel");
    let relay = Keys::generate();
    let result =
        f.db.change_solo_member_role_with_event(
            scope(),
            SoloMemberRoleChange {
                target: person.public_key(),
                expected_role: MemberRole::Member,
                role: MemberRole::Guest,
            },
            &Fixture::command(9002, sealed, &owner),
            &relay,
        )
        .await;
    assert!(
        matches!(&result, Err(DbError::AccessDenied(m)) if m == "channel is not a Solo chat"),
        "{:?}",
        result.map(|_| ())
    );

    assert_eq!(f.active_members(sealed).await, before);
}

/// A moderation kick on a channel with an authority fails and is neither
/// marked done nor turned into anything else: the member stays, and the
/// action keeps no step marker.
/// Mutation: drop the guard from `execute_kick_with_marker` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_moderation_kick_fails_on_an_authority_channel() {
    let f = Fixture::new().await;
    let sealed = f.open_sealed().await;
    let operator = Fixture::key();
    let target = Fixture::key();
    f.plant_member(sealed, &target, "member").await;

    let report_id: Uuid = sqlx::query_scalar(
        "INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, \
         target_kind, target_pubkey, channel_id, report_type) \
         VALUES ($1, $2, $3, 'pubkey', $4, $5, 'harassment') RETURNING id",
    )
    .bind(f.community.as_uuid())
    .bind(Uuid::new_v4().as_bytes().repeat(2))
    .bind(Fixture::key())
    .bind(&target)
    .bind(sealed)
    .fetch_one(&f.pool)
    .await
    .expect("insert report");
    let action = match claim_report(
        &f.pool,
        f.community,
        report_id,
        Uuid::new_v4(),
        &operator,
        "operator",
        "kick",
        None,
        None,
        "resolve:kick",
        "relay_operator",
        Some(&target),
        None,
        Some(sealed),
    )
    .await
    .expect("claim")
    {
        ClaimResult::Claimed(action) => action.id,
        other => panic!("expected Claimed, got {other:?}"),
    };
    begin_enforcing(&f.pool, action).await.expect("enforcing");
    let lease = match acquire_action_lease(
        &f.pool,
        action,
        chrono::Utc::now() + chrono::Duration::seconds(60),
    )
    .await
    .expect("lease")
    {
        LeaseResult::Acquired(token) => token,
        other => panic!("expected Acquired, got {other:?}"),
    };

    let result: crate::Result<KickWithMarkerResult> = execute_kick_with_marker(
        &f.pool,
        action,
        lease,
        f.community,
        sealed,
        &target,
        &operator,
    )
    .await;
    assert_refused("execute_kick_with_marker", result.map(|_| ()));
    assert_eq!(f.active_members(sealed).await, vec![target.clone()]);
    let marker: Option<String> =
        sqlx::query_scalar("SELECT step_marker FROM relay_admin_actions WHERE id = $1")
            .bind(action)
            .fetch_one(&f.pool)
            .await
            .expect("read marker");
    assert_eq!(marker, None);
}

/// The relay never joins anyone into a channel with an authority on its own:
/// neither default-channel list returns one, even if its `auto_join` flag is
/// set by hand.
/// Mutation: drop `membership_authority IS NULL` from either list → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn auto_join_lists_leave_out_an_authority_channel() {
    let f = Fixture::new().await;
    let sealed = f.open_sealed().await;
    sqlx::query("UPDATE channels SET auto_join = true WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(sealed)
        .execute(&f.pool)
        .await
        .expect("force auto_join");
    let ordinary =
        f.db.create_channel(
            Scope::Home(f.community),
            &format!("default-{}", Uuid::new_v4().simple()),
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &Fixture::key(),
            None,
        )
        .await
        .expect("create ordinary channel")
        .id;
    sqlx::query("UPDATE channels SET auto_join = true WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(ordinary)
        .execute(&f.pool)
        .await
        .expect("set auto_join");

    let listed: Vec<Uuid> =
        f.db.list_auto_join_channels(Scope::Home(f.community))
            .await
            .expect("list")
            .into_iter()
            .map(|channel| channel.id)
            .collect();
    assert_eq!(listed, vec![ordinary]);

    let newcomer = Keys::generate().public_key();
    let never_joined =
        f.db.list_never_joined_auto_join_channels(Scope::User(f.community, newcomer))
            .await
            .expect("list never joined");
    assert_eq!(never_joined, vec![ordinary]);
}

/// No general event writer stores a kind:39002 for a channel with an
/// authority: the relay signs none, and the roster check that would pass an
/// empty list for a channel with no members must not let one in. The same
/// roster for an ordinary channel is stored.
/// Mutation: drop the authority check from `guard_channel_roster_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_general_event_writers_store_no_member_list_for_an_authority_channel() {
    let f = Fixture::new().await;
    let relay = Keys::generate();
    let sealed = f
        .create(ChannelType::Stream, Some(&Fixture::key()), &[])
        .await
        .expect("create sealed channel");
    let ordinary = f
        .create(ChannelType::Stream, None, &[])
        .await
        .expect("create ordinary channel");
    for (channel, stored) in [(sealed, false), (ordinary, true)] {
        let roster = {
            let snapshot =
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
            snapshot.release().await.expect("release");
            nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
                .tags(tags)
                .sign_with_keys(&relay)
                .expect("sign roster")
        };
        let result =
            f.db.replace_addressable_event(Scope::Channel(f.community, channel), &roster)
                .await;
        if stored {
            assert!(result.expect("ordinary roster stored").1);
        } else {
            assert!(
                matches!(result, Err(DbError::AccessDenied(_))),
                "{:?}",
                result.map(|_| ())
            );
        }
    }
}

/// The startup roster repair never picks a channel with an authority, even
/// when its member rows outnumber a live list the relay's own key signed (an
/// authority may name the relay's key). An ordinary channel in the same state
/// is picked.
/// Mutation: drop `membership_authority IS NULL` from
/// `list_large_channel_rosters_needing_reconciliation` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_roster_repair_leaves_an_authority_channel_alone() {
    let f = Fixture::new().await;
    let relay = Keys::generate();
    let relay_bytes = relay.public_key().to_bytes().to_vec();
    let sealed = f
        .create(ChannelType::Stream, Some(&relay_bytes), &[])
        .await
        .expect("create sealed channel");
    let ordinary = f
        .create(ChannelType::Stream, None, &[])
        .await
        .expect("create ordinary channel");
    for channel in [sealed, ordinary] {
        for _ in 0..2 {
            f.plant_member(channel, &Fixture::key(), "member").await;
        }
        // A live list the relay key signed that names nobody.
        let list = nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
            .tags([nostr::Tag::identifier(channel.to_string())])
            .sign_with_keys(&relay)
            .expect("sign list");
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id) \
             VALUES ($1, $2, $3, now(), 39002, $4, '', $5, $6)",
        )
        .bind(f.community.as_uuid())
        .bind(list.id.to_bytes().as_slice())
        .bind(relay_bytes.as_slice())
        .bind(serde_json::to_value(&list.tags).expect("tags"))
        .bind(list.sig.serialize().as_slice())
        .bind(channel)
        .execute(&f.pool)
        .await
        .expect("insert list");
    }

    let picked: Vec<Uuid> =
        f.db.list_large_channel_rosters_needing_reconciliation(Scope::Fleet, 1, &relay_bytes)
            .await
            .expect("list")
            .into_iter()
            .filter(|roster| roster.community_id == f.community)
            .map(|roster| roster.channel_id)
            .collect();
    assert_eq!(picked, vec![ordinary]);
}

// ── The authority's list (apply) ─────────────────────────────────────────────

mod authority_list {
    use super::*;
    use crate::membership_authority::{AuthorityListWrite, RoleChange};
    use buzz_core::membership_authority::{ListRejection, MalformedList};
    use nostr::{Event, Kind, Tag, Timestamp};
    use std::time::Duration;

    fn now() -> u64 {
        Timestamp::now().as_secs()
    }

    /// A sealed channel: its authority, id and creator.
    struct Sealed {
        authority: Keys,
        channel: Uuid,
        creator: String,
    }

    impl Fixture {
        async fn sealed(&self, channel_type: ChannelType) -> Sealed {
            self.sealed_by(channel_type, Keys::generate()).await
        }

        /// A sealed channel whose authority is `authority`.
        async fn sealed_by(&self, channel_type: ChannelType, authority: Keys) -> Sealed {
            let channel = self
                .create(channel_type, Some(&authority.public_key().to_bytes()), &[])
                .await
                .expect("create sealed channel");
            let creator: Vec<u8> = sqlx::query_scalar(
                "SELECT created_by FROM channels WHERE community_id = $1 AND id = $2",
            )
            .bind(self.community.as_uuid())
            .bind(channel)
            .fetch_one(&self.pool)
            .await
            .expect("creator");
            Sealed {
                authority,
                channel,
                creator: hex::encode(creator),
            }
        }

        /// A list for `sealed` dated `at`, naming `members` (hex key, role).
        fn list(&self, sealed: &Sealed, at: u64, members: &[(&str, &str)]) -> Event {
            self.list_with(sealed, &sealed.authority, at, members, |_| {})
        }

        /// [`Self::list`] signed by `signer`, with `edit` applied to its tags.
        fn list_with(
            &self,
            sealed: &Sealed,
            signer: &Keys,
            at: u64,
            members: &[(&str, &str)],
            edit: impl FnOnce(&mut Vec<Vec<String>>),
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
            edit(&mut tags);
            // Not `EventBuilder`, which drops a `p` tag naming the signer: the
            // authority may name itself.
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

        async fn apply(&self, channel: Uuid, event: &Event) -> AuthorityListWrite {
            self.db
                .apply_authority_list(
                    Scope::Channel(self.community, channel),
                    event,
                    now(),
                    crate::membership_authority::test_policy(),
                )
                .await
                .expect("apply list")
        }

        /// Active members as (hex key, role), in key order.
        async fn roster(&self, channel: Uuid) -> Vec<(String, String)> {
            sqlx::query_as::<_, (Vec<u8>, String)>(
                "SELECT pubkey, role::text FROM channel_members WHERE community_id = $1 \
                 AND channel_id = $2 AND removed_at IS NULL ORDER BY pubkey",
            )
            .bind(self.community.as_uuid())
            .bind(channel)
            .fetch_all(&self.pool)
            .await
            .expect("roster")
            .into_iter()
            .map(|(key, role)| (hex::encode(key), role))
            .collect()
        }

        /// The live kind:39002 rows of the channel, by id.
        async fn stored_lists(&self, channel: Uuid) -> Vec<Vec<u8>> {
            sqlx::query_scalar(
                "SELECT id FROM events WHERE community_id = $1 AND channel_id = $2 \
                 AND kind = 39002 AND deleted_at IS NULL ORDER BY id",
            )
            .bind(self.community.as_uuid())
            .bind(channel)
            .fetch_all(&self.pool)
            .await
            .expect("stored lists")
        }
    }

    fn key() -> String {
        Keys::generate().public_key().to_hex()
    }

    fn applied(
        write: AuthorityListWrite,
    ) -> Box<crate::membership_authority::AppliedAuthorityList> {
        match write {
            AuthorityListWrite::Applied(applied) => applied,
            other => panic!("expected the list to be applied, got {other:?}"),
        }
    }

    /// A removal records the list that made it, so only that list's removals
    /// are the key's to read: after a newer list, a key the older one removed
    /// is not among them, a writer is never among them, and a key the list
    /// names again has no removal left.
    /// Mutation: stop recording the list in `write_membership`, or match any
    /// recorded list in `member_list_readers`, or let a writer through
    /// → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_removal_records_the_list_that_made_it() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (owner, early, late, writer, back) = (key(), key(), key(), key(), key());
        let t = now();
        let everyone = [
            (&owner, "owner"),
            (&early, "member"),
            (&late, "member"),
            (&writer, "writer"),
            (&back, "member"),
        ];
        let named = |people: &[(&String, &str)]| -> Vec<(String, String)> {
            people
                .iter()
                .map(|(k, r)| ((*k).clone(), (*r).to_string()))
                .collect()
        };
        let apply = |at: u64, people: Vec<(String, String)>| {
            let list = f.list(
                &sealed,
                at,
                &people
                    .iter()
                    .map(|(k, r)| (k.as_str(), r.as_str()))
                    .collect::<Vec<_>>(),
            );
            let f = &f;
            let channel = sealed.channel;
            async move {
                applied(f.apply(channel, &list).await);
                list
            }
        };
        let removed_by = |list: &Event, keys: &[&String]| {
            let keys: Vec<Vec<u8>> = keys
                .iter()
                .map(|k| hex::decode(k).expect("hex key"))
                .collect();
            let (f, id, channel) = (&f, list.id, sealed.channel);
            let tags = list.tags.clone();
            async move {
                // The readers that are not named by the list are the keys it
                // removed.
                let named: Vec<String> = tags
                    .iter()
                    .filter(|tag| tag.kind().to_string() == "p")
                    .filter_map(|tag| tag.content().map(str::to_owned))
                    .collect();
                let mut found: Vec<String> = f
                    .db
                    .member_list_readers(Scope::Channel(f.community, channel), id.as_bytes(), &keys)
                    .await
                    .expect("lookup")
                    .into_iter()
                    .map(hex::encode)
                    .filter(|key| !named.contains(key))
                    .collect();
                found.sort();
                found
            }
        };
        let sorted = |keys: &[&String]| {
            let mut v: Vec<String> = keys.iter().map(|k| (*k).clone()).collect();
            v.sort();
            v
        };
        let all = [&owner, &early, &late, &writer, &back];

        apply(t - 100, named(&everyone)).await;
        let second = apply(
            t - 60,
            named(&[
                (&owner, "owner"),
                (&late, "member"),
                (&writer, "writer"),
                (&back, "member"),
            ]),
        )
        .await;
        assert_eq!(removed_by(&second, &all).await, sorted(&[&early]));

        let third = apply(t - 30, named(&[(&owner, "owner"), (&back, "member")])).await;
        assert_eq!(
            removed_by(&third, &all).await,
            sorted(&[&late]),
            "this list's removals only: not the earlier one's, and not the writer's"
        );
        assert_eq!(
            removed_by(&second, &all).await,
            Vec::<String>::new(),
            "a replaced list is no longer kept, and has no readers"
        );

        // Named again, a key is a member and nobody's removal.
        let fourth = apply(
            t - 10,
            named(&[(&owner, "owner"), (&back, "member"), (&late, "member")]),
        )
        .await;
        assert_eq!(removed_by(&fourth, &all).await, Vec::<String>::new());
        let recorded: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT removed_by_event FROM channel_members WHERE community_id = $1 \
             AND channel_id = $2 AND pubkey = $3",
        )
        .bind(f.community.as_uuid())
        .bind(sealed.channel)
        .bind(hex::decode(&late).unwrap())
        .fetch_one(&f.pool)
        .await
        .expect("row");
        assert_eq!(recorded, None, "a return clears the record");
    }

    /// `Db::member_list_grants` is the up-front set of channels whose list a
    /// user reads without the channel, in one query: the channels the user
    /// authors (unless the current list names it a writer or removed it while
    /// one) and the channels whose current list removed the user (unless it
    /// was a writer). A removal by an earlier list, another channel's
    /// authority, an ordinary reader and a deleted channel give nothing.
    /// Mutation: drop the authority arm, the removed arm, the live-list match
    /// of `removed_by_event`, or either writer exclusion → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_up_front_set_holds_exactly_the_lists_a_user_reads_without_the_channel() {
        let f = Fixture::new().await;
        let t = now();
        let owner = key();
        let hex = |k: &Keys| k.public_key().to_hex();
        async fn put(f: &Fixture, sealed: &Sealed, at: u64, members: &[(&str, &str)]) {
            applied(f.apply(sealed.channel, &f.list(sealed, at, members)).await);
        }
        let set = |user: &Keys| {
            let (f, user) = (&f, user.public_key());
            async move {
                let mut channels: Vec<Uuid> =
                    f.db.member_list_grants(Scope::User(f.community, user))
                        .await
                        .expect("up-front set")
                        .into_iter()
                        .map(|grant| grant.channel)
                        .collect();
                channels.sort();
                channels.dedup();
                channels
            }
        };
        let sorted = |mut ids: Vec<Uuid>| {
            ids.sort();
            ids
        };

        // One key is the authority of three channels: absent from the lists
        // of two, and on the third's list as a writer.
        let shared = Keys::generate();
        let me = hex(&shared);
        let own_a = f.sealed_by(ChannelType::Stream, shared.clone()).await;
        let own_b = f.sealed_by(ChannelType::Stream, shared.clone()).await;
        let named = f.sealed_by(ChannelType::Stream, shared.clone()).await;
        put(&f, &own_a, t - 100, &[(&owner, "owner")]).await;
        put(&f, &own_b, t - 100, &[(&owner, "owner")]).await;
        put(&f, &named, t - 100, &[(&owner, "owner"), (&me, "writer")]).await;
        assert_eq!(
            set(&shared).await,
            sorted(vec![own_a.channel, own_b.channel]),
            "the authority of two channels, not the one that names it a writer"
        );
        // Named at any other role, the authority reads the list.
        put(&f, &named, t - 50, &[(&owner, "owner"), (&me, "guest")]).await;
        assert_eq!(
            set(&shared).await,
            sorted(vec![own_a.channel, own_b.channel, named.channel]),
            "named at any role but writer"
        );
        // Named a writer, then removed while one: still no.
        put(&f, &named, t - 40, &[(&owner, "owner"), (&me, "writer")]).await;
        put(&f, &named, t - 30, &[(&owner, "owner")]).await;
        assert_eq!(
            set(&shared).await,
            sorted(vec![own_a.channel, own_b.channel]),
            "removed while a writer by the current list"
        );
        // A renewal that does not name it: that removal is an earlier list's.
        put(&f, &named, t - 20, &[(&owner, "owner")]).await;
        assert_eq!(
            set(&shared).await,
            sorted(vec![own_a.channel, own_b.channel, named.channel]),
            "a removal by an earlier list no longer excludes the authority"
        );

        // Removed keys: by the current list (a member, and a writer), and by
        // an earlier one.
        let plain = f.sealed(ChannelType::Stream).await;
        let (member, writer, early, nobody) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        put(
            &f,
            &plain,
            t - 100,
            &[
                (&owner, "owner"),
                (&hex(&member), "member"),
                (&hex(&writer), "writer"),
                (&hex(&early), "member"),
            ],
        )
        .await;
        put(
            &f,
            &plain,
            t - 90,
            &[
                (&owner, "owner"),
                (&hex(&member), "member"),
                (&hex(&writer), "writer"),
            ],
        )
        .await;
        put(&f, &plain, t - 80, &[(&owner, "owner")]).await;
        assert_eq!(
            set(&member).await,
            vec![plain.channel],
            "removed by the current list"
        );
        // The grant covers the one list that removed the key, by its event
        // id; the authority's covers whichever list is current.
        let grants = |user: &Keys| {
            let (f, user) = (&f, user.public_key());
            async move {
                f.db.member_list_grants(Scope::User(f.community, user))
                    .await
                    .expect("grants")
            }
        };
        let removing: Vec<u8> = sqlx::query_scalar(
            "SELECT removed_by_event FROM channel_members WHERE community_id = $1 \
             AND channel_id = $2 AND pubkey = $3",
        )
        .bind(f.community.as_uuid())
        .bind(plain.channel)
        .bind(member.public_key().to_bytes().as_slice())
        .fetch_one(&f.pool)
        .await
        .expect("the removal's list");
        assert_eq!(
            grants(&member).await,
            vec![ListGrant {
                channel: plain.channel,
                list_id: removing.clone(),
                as_authority: false,
            }],
            "a removed reader's grant is bound to the list that removed it"
        );
        // The named access lookup answers the same rule for the channels it is
        // asked about, in the same statement as the readable channels.
        let lookup =
            f.db.get_named_access(
                Scope::User(f.community, member.public_key()),
                &[plain.channel, own_a.channel],
            )
            .await
            .expect("named access");
        assert_eq!(
            lookup.list_grants,
            grants(&member).await,
            "the lookup finds the removed reader's grant among the named channels"
        );
        assert!(
            lookup.channels.iter().all(|c| c.id != plain.channel),
            "a grant is no readable channel"
        );
        // The authority's grants are each of the channel's kept lists, by id,
        // held as its authority; the list that removed the member is one.
        let authority_grants = grants(&plain.authority).await;
        assert!(
            !authority_grants.is_empty()
                && authority_grants
                    .iter()
                    .all(|g| g.channel == plain.channel && g.as_authority),
            "{authority_grants:?}"
        );
        assert!(
            authority_grants.iter().any(|g| g.list_id == removing),
            "the authority reads the list that removed the member"
        );
        assert!(set(&writer).await.is_empty(), "a writer");
        assert!(set(&early).await.is_empty(), "removed by an earlier list");
        assert!(set(&nobody).await.is_empty(), "an unrelated key");
        assert_eq!(
            set(&plain.authority).await,
            vec![plain.channel],
            "a channel's own authority"
        );
        // Named again, a key is a member and nobody's removal.
        put(
            &f,
            &plain,
            t - 70,
            &[(&owner, "owner"), (&hex(&member), "member")],
        )
        .await;
        assert!(set(&member).await.is_empty(), "named again");

        // A deleted channel gives nothing.
        sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(f.community.as_uuid())
            .bind(own_a.channel)
            .execute(&f.pool)
            .await
            .expect("delete");
        assert_eq!(
            set(&shared).await,
            sorted(vec![own_b.channel, named.channel])
        );
    }

    /// The first list adds people at their roles, a newer one changes a role,
    /// drops a member and adds another, and the channel's membership is each
    /// time exactly the list. The dropped member's row stays, removed by the
    /// authority, so history survives; only the newest list is stored.
    /// Mutation: skip the diff's adds, role changes or removals in
    /// `write_membership` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_accepted_list_makes_membership_exactly_the_list() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b, c, d) = (key(), key(), key(), key());
        let t = now();

        let first = f.list(
            &sealed,
            t - 100,
            &[(&a, "owner"), (&b, "member"), (&c, "writer")],
        );
        let applied_first = applied(f.apply(sealed.channel, &first).await);
        assert_eq!(applied_first.changes.added.len(), 3);
        assert!(applied_first.changes.role_changed.is_empty());
        assert!(applied_first.changes.removed.is_empty());
        assert_eq!(applied_first.channel_type, "stream");
        let mut expected = vec![
            (a.clone(), "owner".to_string()),
            (b.clone(), "member".to_string()),
            (c.clone(), "writer".to_string()),
        ];
        expected.sort();
        assert_eq!(f.roster(sealed.channel).await, expected);

        let second = f.list(
            &sealed,
            t - 50,
            &[(&a, "owner"), (&b, "admin"), (&d, "guest")],
        );
        let applied_second = applied(f.apply(sealed.channel, &second).await);
        assert_eq!(
            applied_second.changes.added,
            vec![(hex::decode(&d).unwrap(), MemberRole::Guest)]
        );
        assert_eq!(
            applied_second.changes.role_changed,
            vec![RoleChange {
                pubkey: hex::decode(&b).unwrap(),
                from: MemberRole::Member,
                to: MemberRole::Admin,
            }]
        );
        assert_eq!(
            applied_second.changes.removed,
            vec![(hex::decode(&c).unwrap(), MemberRole::Writer)]
        );
        let mut expected = vec![
            (a.clone(), "owner".to_string()),
            (b.clone(), "admin".to_string()),
            (d.clone(), "guest".to_string()),
        ];
        expected.sort();
        assert_eq!(f.roster(sealed.channel).await, expected);

        // History stays: the dropped member's row is soft-deleted by the
        // authority, not gone.
        let (removed_at, removed_by): (Option<chrono::DateTime<chrono::Utc>>, Option<Vec<u8>>) =
            sqlx::query_as(
                "SELECT removed_at, removed_by FROM channel_members \
                 WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
            )
            .bind(f.community.as_uuid())
            .bind(sealed.channel)
            .bind(hex::decode(&c).unwrap())
            .fetch_one(&f.pool)
            .await
            .expect("dropped row");
        assert!(removed_at.is_some());
        assert_eq!(
            removed_by.as_deref(),
            Some(sealed.authority.public_key().to_bytes().as_slice())
        );
        assert_eq!(
            f.stored_lists(sealed.channel).await,
            vec![second.id.as_bytes().to_vec()],
            "only the newest list is stored"
        );

        // A dropped member who returns is added again.
        let third = f.list(&sealed, t - 10, &[(&a, "owner"), (&c, "member")]);
        let applied_third = applied(f.apply(sealed.channel, &third).await);
        assert_eq!(
            applied_third.changes.added,
            vec![(hex::decode(&c).unwrap(), MemberRole::Member)]
        );
        assert_eq!(applied_third.changes.removed.len(), 2);
    }

    /// A list that changes nothing (a renewal) writes no member row but still
    /// replaces the stored list with the newer event.
    /// Mutation: write every row on each list, or skip the replacement when
    /// the diff is empty → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_renewal_writes_no_member_rows_but_replaces_the_list() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b) = (key(), key());
        let t = now();
        applied(
            f.apply(
                sealed.channel,
                &f.list(&sealed, t - 100, &[(&a, "owner"), (&b, "member")]),
            )
            .await,
        );
        let versions = || async {
            sqlx::query_as::<_, (Vec<u8>, String, String)>(
                "SELECT pubkey, xmin::text, sync_modified_at::text FROM channel_members \
                 WHERE community_id = $1 AND channel_id = $2 ORDER BY pubkey",
            )
            .bind(f.community.as_uuid())
            .bind(sealed.channel)
            .fetch_all(&f.pool)
            .await
            .expect("row versions")
        };
        let before = versions().await;
        let renewal = f.list(&sealed, t - 50, &[(&a, "owner"), (&b, "member")]);
        let applied_renewal = applied(f.apply(sealed.channel, &renewal).await);
        assert!(applied_renewal.changes.is_empty());
        assert_eq!(versions().await, before, "no member row is written");
        assert_eq!(
            f.stored_lists(sealed.channel).await,
            vec![renewal.id.as_bytes().to_vec()]
        );
    }

    /// One member row's `(joined_at, member_since)`.
    async fn membership_start(
        f: &Fixture,
        channel: Uuid,
        member: &str,
    ) -> (
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) {
        sqlx::query_as(
            "SELECT joined_at, member_since FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(f.community.as_uuid())
        .bind(channel)
        .bind(hex::decode(member).expect("member key"))
        .fetch_one(&f.pool)
        .await
        .expect("member row")
    }

    /// A list that names a removed member again starts a new membership:
    /// `member_since` is stamped, so a group mention from before the return
    /// does not count, and `joined_at` keeps the first join.
    /// Mutation: drop the `member_since` assignment from `upsert_member_roles`,
    /// or reset `joined_at` there → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_list_that_readds_a_removed_member_starts_a_new_membership() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b) = (key(), key());
        let t = now();
        let both = [(a.as_str(), "owner"), (b.as_str(), "member")];

        applied(
            f.apply(sealed.channel, &f.list(&sealed, t - 100, &both))
                .await,
        );
        let (joined, since) = membership_start(&f, sealed.channel, &b).await;
        assert_eq!(since, None, "a first join leaves member_since unset");

        applied(
            f.apply(sealed.channel, &f.list(&sealed, t - 50, &[(&a, "owner")]))
                .await,
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        applied(
            f.apply(sealed.channel, &f.list(&sealed, t - 10, &both))
                .await,
        );

        let (kept, since) = membership_start(&f, sealed.channel, &b).await;
        assert_eq!(kept, joined, "joined_at keeps the first join");
        assert!(since.expect("the return stamps member_since") > joined);
    }

    /// A list that keeps a member, unchanged or with another role, continues
    /// their membership: neither `joined_at` nor `member_since` moves.
    /// Mutation: stamp `member_since` in `upsert_member_roles` on a row that
    /// was not removed, or reset `joined_at` there → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_list_that_keeps_a_member_keeps_their_membership_start() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b) = (key(), key());
        let t = now();
        let both = [(a.as_str(), "owner"), (b.as_str(), "member")];

        // `b` has rejoined once, so there is a `member_since` to keep.
        applied(
            f.apply(sealed.channel, &f.list(&sealed, t - 100, &both))
                .await,
        );
        applied(
            f.apply(sealed.channel, &f.list(&sealed, t - 80, &[(&a, "owner")]))
                .await,
        );
        applied(
            f.apply(sealed.channel, &f.list(&sealed, t - 60, &both))
                .await,
        );
        let owner = membership_start(&f, sealed.channel, &a).await;
        let member = membership_start(&f, sealed.channel, &b).await;
        assert!(member.1.is_some());
        tokio::time::sleep(Duration::from_millis(20)).await;

        let same = f.list(&sealed, t - 40, &both);
        assert!(applied(f.apply(sealed.channel, &same).await)
            .changes
            .is_empty());
        assert_eq!(membership_start(&f, sealed.channel, &a).await, owner);
        assert_eq!(membership_start(&f, sealed.channel, &b).await, member);

        let promoted = f.list(&sealed, t - 20, &[(&a, "owner"), (&b, "admin")]);
        let changes = applied(f.apply(sealed.channel, &promoted).await).changes;
        assert_eq!(changes.role_changed.len(), 1);
        assert_eq!(membership_start(&f, sealed.channel, &a).await, owner);
        assert_eq!(membership_start(&f, sealed.channel, &b).await, member);
    }

    /// An operator can take the channel's kind:39002 down (NIP-MA), through
    /// the same delete the moderation actions run. That changes nobody's
    /// membership, and the next list must still be newer than the one taken
    /// down: an older list is refused as not newer, a resend is a duplicate, and
    /// a newer list applies.
    /// Mutation: read the head from live rows only in `newest_member_list` (add
    /// `deleted_at IS NULL`) → the older list is applied and the resend is
    /// refused as not newer, RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_list_taken_down_still_orders_the_next_one() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b, c) = (key(), key(), key());
        let t = now();
        let taken = f.list(&sealed, t - 50, &[(&a, "owner"), (&b, "member")]);
        applied(f.apply(sealed.channel, &taken).await);
        let roster = f.roster(sealed.channel).await;
        assert_eq!(roster.len(), 2);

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
        assert!(f.stored_lists(sealed.channel).await.is_empty());
        assert_eq!(f.roster(sealed.channel).await, roster, "membership stays");

        let older = f.list(&sealed, t - 60, &[(&a, "owner")]);
        assert!(matches!(
            f.apply(sealed.channel, &older).await,
            AuthorityListWrite::Refused(ListRejection::NotNewer)
        ));
        // The same list again is a duplicate, and does not bring it back.
        assert!(matches!(
            f.apply(sealed.channel, &taken).await,
            AuthorityListWrite::Duplicate
        ));
        assert_eq!(f.roster(sealed.channel).await, roster);
        assert!(f.stored_lists(sealed.channel).await.is_empty());

        let newer = f.list(
            &sealed,
            t - 40,
            &[(&a, "owner"), (&b, "member"), (&c, "member")],
        );
        applied(f.apply(sealed.channel, &newer).await);
        assert_eq!(f.roster(sealed.channel).await.len(), 3);
        assert_eq!(
            f.stored_lists(sealed.channel).await,
            vec![newer.id.as_bytes().to_vec()]
        );
    }

    /// A resend of the stored current list (a retry after a lost OK) is a
    /// duplicate: it writes no member row and does not touch the stored list.
    /// A different list at the head's second with a higher id is still not
    /// newer than it.
    /// Mutation: judge the head itself by the accept rule (no id check) → the
    /// resend is refused as `NotNewer` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_resend_of_the_current_list_is_a_duplicate_and_writes_nothing() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b) = (key(), key());
        let t = now();
        let head = f.list(&sealed, t - 50, &[(&a, "owner"), (&b, "member")]);
        applied(f.apply(sealed.channel, &head).await);
        let roster = f.roster(sealed.channel).await;
        assert!(matches!(
            f.apply(sealed.channel, &head).await,
            AuthorityListWrite::Duplicate
        ));
        assert_eq!(f.roster(sealed.channel).await, roster);
        assert_eq!(
            f.stored_lists(sealed.channel).await,
            vec![head.id.as_bytes().to_vec()]
        );
        let rival = (0..)
            .map(|_| f.list(&sealed, t - 50, &[(&a, "owner"), (&key(), "member")]))
            .find(|rival| rival.id.as_bytes() > head.id.as_bytes())
            .expect("a rival with a higher id");
        assert!(matches!(
            f.apply(sealed.channel, &rival).await,
            AuthorityListWrite::Refused(ListRejection::NotNewer)
        ));
        assert_eq!(f.roster(sealed.channel).await, roster);
    }

    /// The authority has the final say: a list is applied past every relay
    /// policy. Here the channel is private with `admin_adds`, the list adds a
    /// guest and an admin, and it swaps the only owner for another, which a
    /// kind:9001 or kind:9000 would refuse.
    /// Mutation: route the writes through `put_members_on` or
    /// `remove_member_on` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_list_bypasses_relay_policy() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        sqlx::query(
            "UPDATE channels SET visibility = 'private', admin_adds = true, join_role = 'member' \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(f.community.as_uuid())
        .bind(sealed.channel)
        .execute(&f.pool)
        .await
        .expect("tighten channel");
        let (owner, next, guest, admin) = (key(), key(), key(), key());
        let t = now();
        applied(
            f.apply(
                sealed.channel,
                &f.list(&sealed, t - 100, &[(&owner, "owner")]),
            )
            .await,
        );
        let swapped = applied(
            f.apply(
                sealed.channel,
                &f.list(
                    &sealed,
                    t - 50,
                    &[(&next, "owner"), (&guest, "guest"), (&admin, "admin")],
                ),
            )
            .await,
        );
        assert_eq!(swapped.changes.removed.len(), 1);
        let mut expected = vec![
            (next, "owner".to_string()),
            (guest, "guest".to_string()),
            (admin, "admin".to_string()),
        ];
        expected.sort();
        assert_eq!(f.roster(sealed.channel).await, expected);
    }

    /// An archived channel takes a list, so its authority can still remove
    /// someone or name an owner who can unarchive it. A deleted channel takes
    /// none and nothing is written.
    /// Mutation: refuse archived channels, or drop the `deleted_at` filter on
    /// the channel read → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_archived_channel_accepts_a_list_and_a_deleted_one_does_not() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b) = (key(), key());
        let t = now();
        applied(
            f.apply(
                sealed.channel,
                &f.list(&sealed, t - 100, &[(&a, "owner"), (&b, "member")]),
            )
            .await,
        );
        f.db.archive_channel(Scope::Channel(f.community, sealed.channel))
            .await
            .expect("archive");
        let removal = f.list(&sealed, t - 50, &[(&a, "owner")]);
        let applied_removal = applied(f.apply(sealed.channel, &removal).await);
        assert_eq!(applied_removal.changes.removed.len(), 1);
        assert_eq!(
            f.roster(sealed.channel).await,
            vec![(a.clone(), "owner".into())]
        );

        sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(f.community.as_uuid())
            .bind(sealed.channel)
            .execute(&f.pool)
            .await
            .expect("delete channel");
        let after = f.list(&sealed, t - 10, &[(&a, "owner"), (&b, "member")]);
        assert!(matches!(
            f.apply(sealed.channel, &after).await,
            AuthorityListWrite::NotAuthorityChannel
        ));
        assert_eq!(f.roster(sealed.channel).await, vec![(a, "owner".into())]);
    }

    /// Each list the accept rule or the channel pin refuses writes nothing:
    /// the roster and the stored list stay as they were.
    /// Mutation: drop the matching pin field (`channel_type`, `creator`,
    /// `community`, the signer check or the held head) → the matching row goes
    /// RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn every_refused_list_writes_nothing() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let other = f.sealed(ChannelType::Stream).await;
        let ordinary = f
            .create(ChannelType::Stream, None, &[])
            .await
            .expect("ordinary");
        let (a, b) = (key(), key());
        let t = now();
        let current = f.list(&sealed, t - 100, &[(&a, "owner")]);
        applied(f.apply(sealed.channel, &current).await);
        let roster = f.roster(sealed.channel).await;
        let stored = f.stored_lists(sealed.channel).await;

        let members: &[(&str, &str)] = &[(&a, "owner"), (&b, "member")];
        let stranger = Keys::generate();
        let tag_edit = |name: &'static str, value: String| {
            move |tags: &mut Vec<Vec<String>>| {
                for tag in tags.iter_mut().filter(|tag| tag[0] == name) {
                    tag[1] = value.clone();
                }
            }
        };
        let refusals: Vec<(&str, Event, Option<ListRejection>)> = vec![
            (
                "malformed: no owner",
                f.list(&sealed, t - 50, &[(&b, "member")]),
                Some(ListRejection::Malformed(MalformedList::NoOwner)),
            ),
            (
                "other channel id",
                f.list_with(
                    &sealed,
                    &sealed.authority,
                    t - 50,
                    members,
                    tag_edit("d", other.channel.to_string()),
                ),
                Some(ListRejection::Malformed(MalformedList::Channel)),
            ),
            (
                "other community",
                f.list_with(
                    &sealed,
                    &sealed.authority,
                    t - 50,
                    members,
                    tag_edit("community", Uuid::new_v4().to_string()),
                ),
                Some(ListRejection::Malformed(MalformedList::Community)),
            ),
            (
                "other type",
                f.list_with(
                    &sealed,
                    &sealed.authority,
                    t - 50,
                    members,
                    tag_edit("t", "forum".into()),
                ),
                Some(ListRejection::Malformed(MalformedList::ChannelType)),
            ),
            (
                "other creator",
                f.list_with(
                    &sealed,
                    &sealed.authority,
                    t - 50,
                    members,
                    tag_edit("P", key()),
                ),
                Some(ListRejection::Malformed(MalformedList::Creator)),
            ),
            (
                "from the future",
                f.list(&sealed, t + 3600, members),
                Some(ListRejection::FromFuture),
            ),
            (
                "older than the current list",
                f.list(&sealed, t - 200, members),
                Some(ListRejection::NotNewer),
            ),
            (
                "signed by someone else",
                f.list_with(&sealed, &stranger, t - 50, members, |_| {}),
                None,
            ),
            (
                "the relay-style list of an ordinary channel",
                f.list_with(
                    &Sealed {
                        authority: sealed.authority.clone(),
                        channel: ordinary,
                        creator: sealed.creator.clone(),
                    },
                    &sealed.authority,
                    t - 50,
                    members,
                    |_| {},
                ),
                None,
            ),
        ];
        for (label, event, expected) in refusals {
            let channel = if label.starts_with("the relay-style") {
                ordinary
            } else {
                sealed.channel
            };
            let write = f.apply(channel, &event).await;
            match (expected, write) {
                (Some(expected), AuthorityListWrite::Refused(actual)) => {
                    assert_eq!(actual, expected, "{label}")
                }
                (None, AuthorityListWrite::NotAuthorityChannel) => {}
                (_, other) => panic!("{label}: unexpected {other:?}"),
            }
            assert_eq!(f.roster(sealed.channel).await, roster, "{label}");
            assert_eq!(f.stored_lists(sealed.channel).await, stored, "{label}");
        }
        // The ordinary channel keeps its one owner: the list wrote nothing there.
        assert_eq!(f.roster(ordinary).await.len(), 1);
    }

    /// The list is judged against the list stored under the locks: while
    /// another writer holds the channel's membership lock, or the list's
    /// replacement lock, applying waits for it. Two lists racing end with the
    /// newer one stored, whatever the order they got in.
    /// Mutation: drop either lock from `apply_authority_list` → the matching
    /// wait assertion goes RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn applying_waits_for_the_channels_locks_and_racing_lists_end_newest() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (a, b) = (key(), key());
        let t = now();
        let event = f.list(&sealed, t - 50, &[(&a, "owner")]);

        for lock in ["membership", "replacement"] {
            let mut holder = crate::begin_community_event_write_transaction(
                &f.pool,
                crate::WriteScope::Channel(f.community, sealed.channel),
                crate::observability::WriterOperation::EventWrite,
            )
            .await
            .expect("begin holder");
            match lock {
                "membership" => crate::channel_members::acquire_channel_membership_lock(
                    holder.conn(),
                    f.community,
                    sealed.channel,
                )
                .await
                .expect("hold membership lock"),
                _ => crate::replaceable::take_replacement_lock(
                    &mut holder,
                    39002,
                    &sealed.authority.public_key().to_bytes(),
                    Some(sealed.channel),
                )
                .await
                .expect("hold replacement lock"),
            }
            let db = f.db.clone();
            let community = f.community;
            let channel = sealed.channel;
            let waiting = event.clone();
            let mut task = tokio::spawn(async move {
                db.apply_authority_list(
                    Scope::Channel(community, channel),
                    &waiting,
                    now(),
                    crate::membership_authority::test_policy(),
                )
                .await
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(400), &mut task)
                    .await
                    .is_err(),
                "applying must wait for the {lock} lock"
            );
            holder.rollback().await.expect("release");
            let write = task.await.expect("join").expect("apply");
            assert!(
                matches!(
                    write,
                    AuthorityListWrite::Applied(_)
                        | AuthorityListWrite::Duplicate
                        | AuthorityListWrite::Refused(ListRejection::NotNewer)
                ),
                "{lock}: {write:?}"
            );
        }

        // Two lists racing: the newer is stored, the older either applied
        // first or is refused as not newer.
        for _ in 0..8 {
            let racing = f.sealed(ChannelType::Stream).await;
            let older = f.list(&racing, t - 100, &[(&a, "owner"), (&b, "member")]);
            let newer = f.list(&racing, t - 50, &[(&a, "owner")]);
            let (first, second) = tokio::join!(
                f.db.apply_authority_list(
                    Scope::Channel(f.community, racing.channel),
                    &older,
                    now(),
                    crate::membership_authority::test_policy()
                ),
                f.db.apply_authority_list(
                    Scope::Channel(f.community, racing.channel),
                    &newer,
                    now(),
                    crate::membership_authority::test_policy()
                ),
            );
            let (first, second) = (first.expect("older"), second.expect("newer"));
            assert!(
                matches!(second, AuthorityListWrite::Applied(_)),
                "{second:?}"
            );
            assert!(
                matches!(
                    first,
                    AuthorityListWrite::Applied(_)
                        | AuthorityListWrite::Refused(ListRejection::NotNewer)
                ),
                "{first:?}"
            );
            assert_eq!(
                f.stored_lists(racing.channel).await,
                vec![newer.id.as_bytes().to_vec()]
            );
            assert_eq!(
                f.roster(racing.channel).await,
                vec![(a.clone(), "owner".into())]
            );
        }
    }
    impl Fixture {
        /// An enabled workflow of `owner` in `channel`.
        async fn plant_workflow(&self, channel: Uuid, owner: &str) -> Uuid {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO workflows (community_id, id, name, owner_pubkey, channel_id, \
                 definition, definition_hash) VALUES ($1, $2, 'w', $3, $4, '{}'::jsonb, '\\x00')",
            )
            .bind(self.community.as_uuid())
            .bind(id)
            .bind(hex::decode(owner).expect("hex key"))
            .bind(channel)
            .execute(&self.pool)
            .await
            .expect("plant workflow");
            id
        }

        async fn workflow_enabled(&self, id: Uuid) -> bool {
            sqlx::query_scalar("SELECT enabled FROM workflows WHERE community_id = $1 AND id = $2")
                .bind(self.community.as_uuid())
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .expect("workflow")
        }
    }

    /// A list that removes a person, or leaves one unable to write, disables
    /// that person's workflows in the channel in the list's own transaction:
    /// the people it keeps, and the same person's workflows in other channels,
    /// keep theirs, and a renewal disables nothing.
    /// Mutation: leave the disable out of `apply_authority_list` → the removed
    /// and the demoted person's workflows stay enabled (RED).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_list_disables_the_workflows_of_who_it_removes_or_demotes() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let other = f.sealed(ChannelType::Stream).await;
        let (owner, removed, demoted, kept) = (key(), key(), key(), key());
        let t = now() - 100;
        let roster = [
            (&owner, "owner"),
            (&removed, "member"),
            (&demoted, "member"),
            (&kept, "member"),
        ];
        let named = |people: &[(&String, &str)]| -> Vec<(String, String)> {
            people
                .iter()
                .map(|(k, r)| ((*k).clone(), (*r).into()))
                .collect()
        };
        let _ = named;
        let pairs: Vec<(&str, &str)> = roster.iter().map(|(k, r)| (k.as_str(), *r)).collect();
        applied(f.apply(sealed.channel, &f.list(&sealed, t, &pairs)).await);
        let mut flows = Vec::new();
        for who in [&owner, &removed, &demoted, &kept] {
            flows.push(f.plant_workflow(sealed.channel, who).await);
        }
        let elsewhere = f.plant_workflow(other.channel, &removed).await;

        let next = f.list(
            &sealed,
            t + 10,
            &[(&owner, "owner"), (&demoted, "guest"), (&kept, "member")],
        );
        let done = applied(f.apply(sealed.channel, &next).await);
        assert_eq!(done.workflows_disabled, 2);
        let state = [
            f.workflow_enabled(flows[0]).await,
            f.workflow_enabled(flows[1]).await,
            f.workflow_enabled(flows[2]).await,
            f.workflow_enabled(flows[3]).await,
        ];
        assert_eq!(
            state,
            [true, false, false, true],
            "owner, removed, demoted, kept"
        );
        assert!(f.workflow_enabled(elsewhere).await, "another channel's");

        // A renewal changes nothing and disables nothing.
        let renewal = f.list(
            &sealed,
            t + 20,
            &[(&owner, "owner"), (&demoted, "guest"), (&kept, "member")],
        );
        assert_eq!(
            applied(f.apply(sealed.channel, &renewal).await).workflows_disabled,
            0
        );
    }

    /// The disable is part of the list, not a step after it: when it fails, the
    /// list is not accepted (nothing about the channel changes), and a resend
    /// once the fault is gone is accepted and disables the workflows, instead
    /// of being answered as already applied with the workflows left enabled.
    /// Mutation: run the disable after the commit, or drop its error → the
    /// failing list is accepted with the workflow enabled (RED).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_failed_workflow_disable_leaves_the_list_unaccepted_and_a_resend_applies_it() {
        let f = Fixture::new().await;
        let sealed = f.sealed(ChannelType::Stream).await;
        let (owner, removed) = (key(), key());
        let t = now() - 100;
        let first = f.list(&sealed, t, &[(&owner, "owner"), (&removed, "member")]);
        applied(f.apply(sealed.channel, &first).await);
        let flow = f.plant_workflow(sealed.channel, &removed).await;
        let before = f.roster(sealed.channel).await;

        // The fault: any update of a workflow raises, as a database failure would.
        sqlx::query(
            "CREATE FUNCTION fail_workflow_update() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'injected fault: workflow disable'; END $$",
        )
        .execute(&f.pool)
        .await
        .expect("fault function");
        sqlx::query(
            "CREATE TRIGGER fail_workflow_update BEFORE UPDATE ON workflows \
             FOR EACH ROW EXECUTE FUNCTION fail_workflow_update()",
        )
        .execute(&f.pool)
        .await
        .expect("fault trigger");

        let next = f.list(&sealed, t + 10, &[(&owner, "owner")]);
        let failed =
            f.db.apply_authority_list(
                Scope::Channel(f.community, sealed.channel),
                &next,
                now(),
                crate::membership_authority::test_policy(),
            )
            .await;
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(
            f.roster(sealed.channel).await,
            before,
            "membership is as it was"
        );
        assert_eq!(
            f.stored_lists(sealed.channel).await,
            vec![first.id.as_bytes().to_vec()],
            "the first list is still the current one"
        );
        assert!(f.workflow_enabled(flow).await);

        sqlx::query("DROP TRIGGER fail_workflow_update ON workflows")
            .execute(&f.pool)
            .await
            .expect("lift the fault");
        let done = applied(f.apply(sealed.channel, &next).await);
        assert_eq!(done.workflows_disabled, 1);
        assert!(!f.workflow_enabled(flow).await);
    }
}
