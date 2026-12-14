//! A channel that names a membership authority (NIP-MA) starts with no
//! members, and nothing but the authority's own list (a later change) ever
//! writes its membership. Every writer of `channel_members` refuses such a
//! channel here, in the database layer, so a caller added later cannot
//! unseal one by forgetting a check. The rows these tests inspect are written
//! through the production writers; where a test needs a member row on a
//! sealed channel to prove a removal is refused, it inserts the row directly.

use crate::channel::{ChannelCreate, ChannelUpdate, NewChannel};
use crate::channel_members::{MemberPut, MemberPutEventWrite, SoloMemberRoleChange};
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
