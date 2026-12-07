//! Postgres tests for group bindings of agent keys: who may bind, what a
//! fresh key is, mutual exclusion with personal owners, and the group
//! lifecycle.

use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_core::invite::hash_v2_code;
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use uuid::Uuid;

use crate::agent_binding::{
    bind_agent_to_group, group_address, BindOutcome, BindRefusal, BindRequest, BindingState,
};
use crate::relay_invite::InviteExpiry;
use crate::DbError;

struct Fixture {
    pool: PgPool,
    community: CommunityId,
    relay: Keys,
    owner: [u8; 32],
    group: Uuid,
}

fn key() -> [u8; 32] {
    Keys::generate().public_key().to_bytes()
}

async fn community(pool: &PgPool) -> CommunityId {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("agent-binding-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    CommunityId::from_uuid(id)
}

async fn channel(pool: &PgPool, community: CommunityId, kind: ChannelType, owner: &[u8]) -> Uuid {
    let id = Uuid::new_v4();
    crate::channel::create_channel_with_id(
        pool,
        community,
        id,
        &format!("c-{}", id.simple()),
        kind,
        ChannelVisibility::Open,
        None,
        owner,
        None,
        &[],
    )
    .await
    .expect("create channel");
    id
}

async fn fixture() -> Fixture {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect");
    let community = community(&pool).await;
    let owner = key();
    let group = channel(&pool, community, ChannelType::Group, &owner).await;
    Fixture {
        pool,
        community,
        relay: Keys::generate(),
        owner,
        group,
    }
}

impl Fixture {
    async fn join(&self, pubkey: &[u8], role: MemberRole) {
        crate::channel_members::add_member(
            &self.pool,
            self.community,
            self.group,
            pubkey,
            role,
            Some(&self.owner),
        )
        .await
        .expect("add member");
    }

    async fn bind_on(&self, agent: &[u8], group: Uuid, creator: &[u8]) -> BindOutcome {
        bind_agent_to_group(
            &self.pool,
            self.community,
            BindRequest {
                agent_pubkey: agent,
                group_channel_id: group,
                creator_pubkey: creator,
                request_event_id: &key(),
                reference: Some("pending-1"),
            },
            &self.relay,
        )
        .await
        .expect("bind")
    }

    async fn bind(&self, agent: &[u8], creator: &[u8]) -> BindOutcome {
        self.bind_on(agent, self.group, creator).await
    }

    async fn set_archived(&self, archived: bool) -> Vec<crate::agent_binding::BindingChange> {
        let event = EventBuilder::new(Kind::Custom(9002), "")
            .tags([Tag::parse(["h", &self.group.to_string()]).expect("h tag")])
            .sign_with_keys(&Keys::generate())
            .expect("sign kind:9002");
        crate::channel::apply_channel_metadata_event(
            &self.pool,
            None,
            self.community,
            self.group,
            &event,
            crate::channel::ChannelMetadataEdit {
                archived: Some(archived),
                ..Default::default()
            },
            &[],
            &self.relay,
        )
        .await
        .expect("archive change")
        .binding_changes
    }

    /// The live kind:39010 for `agent`; asserts there is exactly one.
    async fn receipt(&self, agent: &[u8]) -> nostr::Event {
        let rows: Vec<(Vec<u8>,)> = sqlx::query_as(
            "SELECT id FROM events WHERE community_id = $1 AND kind = 39010 \
             AND d_tag = $2 AND deleted_at IS NULL",
        )
        .bind(self.community.as_uuid())
        .bind(hex::encode(agent))
        .fetch_all(&self.pool)
        .await
        .expect("read receipts");
        assert_eq!(rows.len(), 1, "one live kind:39010 per agent");
        let stored = crate::event::get_event_by_id(&self.pool, self.community, &rows[0].0)
            .await
            .expect("read receipt")
            .expect("receipt");
        stored.event
    }

    async fn binding_count(&self, agent: &[u8]) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM agent_group_bindings WHERE community_id = $1 AND agent_pubkey = $2",
        )
        .bind(self.community.as_uuid())
        .bind(agent)
        .fetch_one(&self.pool)
        .await
        .expect("count bindings")
    }
}

fn tag<'a>(event: &'a nostr::Event, name: &str) -> Option<&'a str> {
    event
        .tags
        .iter()
        .find(|t| t.kind().to_string() == name)
        .and_then(|t| t.content())
}

fn refused(outcome: BindOutcome) -> BindRefusal {
    match outcome {
        BindOutcome::Refused(refusal) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Owners, admins and members bind a fresh key; a retry returns the same
/// binding and record; another group conflicts; a retired key stays retired.
/// Mutation: drop the `existing_binding_outcome` branch, the creator role
/// filter, or a `receipt_tags` entry → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_member_binds_a_fresh_key_once() {
    let f = fixture().await;
    let (admin, member, guest) = (key(), key(), key());
    f.join(&admin, MemberRole::Admin).await;
    f.join(&member, MemberRole::Member).await;
    f.join(&guest, MemberRole::Guest).await;

    for creator in [f.owner, admin, member] {
        let agent = key();
        let BindOutcome::Bound {
            binding,
            receipt,
            created: true,
        } = f.bind(&agent, &creator).await
        else {
            panic!("first bind must create");
        };
        assert_eq!(binding.state, BindingState::Active);
        assert_eq!(binding.rev, 1);
        assert_eq!(binding.creator_pubkey, creator);
        let event = &receipt.event;
        assert_eq!(event.pubkey, f.relay.public_key());
        assert_eq!(f.receipt(&agent).await.id, event.id);
        let agent_hex = hex::encode(agent);
        let address = group_address(&f.relay.public_key(), f.group);
        let binding_id = binding.binding_id.to_string();
        let creator_hex = hex::encode(creator);
        for (name, value) in [
            ("d", agent_hex.as_str()),
            ("p", agent_hex.as_str()),
            ("owner", "group"),
            ("a", address.as_str()),
            ("state", "active"),
            ("binding", binding_id.as_str()),
            ("rev", "1"),
            ("creator", creator_hex.as_str()),
        ] {
            assert_eq!(tag(event, name), Some(value), "{name}");
        }
        assert!(event.tags.iter().any(|t| t.kind().to_string() == "-"));

        let BindOutcome::Bound {
            binding: retried,
            receipt: retried_receipt,
            created: false,
        } = f.bind(&agent, &member).await
        else {
            panic!("a retry returns the binding");
        };
        assert_eq!(retried, binding);
        assert_eq!(retried_receipt.event.id, receipt.event.id);

        let other = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
        assert_eq!(
            refused(f.bind_on(&agent, other, &f.owner).await),
            BindRefusal::BindingConflict
        );
    }

    let retired = key();
    assert!(matches!(
        f.bind(&retired, &f.owner).await,
        BindOutcome::Bound { .. }
    ));
    sqlx::query("UPDATE agent_group_bindings SET state = 'retired' WHERE community_id = $1 AND agent_pubkey = $2")
        .bind(f.community.as_uuid())
        .bind(retired.as_slice())
        .execute(&f.pool)
        .await
        .expect("retire");
    assert_eq!(
        refused(f.bind(&retired, &f.owner).await),
        BindRefusal::BindingRetired
    );

    for creator in [guest, key()] {
        let agent = key();
        assert_eq!(
            refused(f.bind(&agent, &creator).await),
            BindRefusal::NotGroupMember
        );
        assert_eq!(f.binding_count(&agent).await, 0);
    }
}

/// Mutation: drop the live-group predicate, or any clause of
/// `agent_key_is_fresh` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_a_live_group_in_this_community_binds_only_a_fresh_key() {
    let f = fixture().await;
    let elsewhere = community(&f.pool).await;
    let foreign_group = channel(&f.pool, elsewhere, ChannelType::Group, &f.owner).await;
    let stream = channel(&f.pool, f.community, ChannelType::Stream, &f.owner).await;
    let archived = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
    crate::channel::archive_channel(&f.pool, f.community, archived)
        .await
        .expect("archive");
    let deleted = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
    crate::channel::soft_delete_channel(&f.pool, f.community, deleted, &f.relay)
        .await
        .expect("delete");
    for group in [foreign_group, stream, archived, deleted, Uuid::new_v4()] {
        assert_eq!(
            refused(f.bind_on(&key(), group, &f.owner).await),
            BindRefusal::GroupUnavailable,
            "{group}"
        );
    }

    let community_id = f.community.as_uuid();
    let claimed: [(&str, [u8; 32]); 5] = [
        ("INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)", key()),
        ("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, encode($2, 'hex'), 'member')", key()),
        ("INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $4, $2, 'member')", key()),
        ("INSERT INTO archived_identities (community_id, pubkey, consent_path, actor, request_event_id) \
          VALUES ($1, encode($2, 'hex'), 'self', encode($2, 'hex'), 'r')", key()),
        ("INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) VALUES ($1, $2, true, $3)", key()),
    ];
    for (sql, agent) in claimed {
        let query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community_id)
            .bind(agent.as_slice());
        let query = if sql.contains("$4") {
            query.bind(f.owner.as_slice()).bind(stream)
        } else if sql.contains("$3") {
            query.bind(f.owner.as_slice())
        } else {
            query
        };
        query.execute(&f.pool).await.expect(sql);
        assert_eq!(
            refused(f.bind(&agent, &f.owner).await),
            BindRefusal::AgentKeyNotFresh,
            "{sql}"
        );
        assert_eq!(f.binding_count(&agent).await, 0);
    }

    // A users row alone, with no owner, is still fresh.
    let bare = key();
    crate::user::ensure_user(&f.pool, f.community, &bare)
        .await
        .expect("bare user");
    assert!(matches!(
        f.bind(&bare, &f.owner).await,
        BindOutcome::Bound { .. }
    ));
}

/// A bind decides on the creator's role at commit: a removal holding the
/// group's membership lock makes the waiting bind refuse.
/// Mutation: drop the membership lock from `bind_agent_to_group` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bind_waits_for_and_sees_a_concurrent_role_removal() {
    let f = fixture().await;
    let member = key();
    f.join(&member, MemberRole::Member).await;
    let mut removal = crate::begin_community_write_transaction(
        &f.pool,
        f.community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin removal");
    crate::channel_members::acquire_channel_membership_lock(removal.conn(), f.community, f.group)
        .await
        .expect("membership lock");
    sqlx::query("UPDATE channel_members SET removed_at = now() WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3")
        .bind(f.community.as_uuid())
        .bind(f.group)
        .bind(member.as_slice())
        .execute(removal.conn())
        .await
        .expect("remove member");

    let bind_pool = crate::test_support::named_pool("bind-after-removal").await;
    let (community, group, relay) = (f.community, f.group, f.relay.clone());
    let agent = key();
    let bind = tokio::spawn(async move {
        bind_agent_to_group(
            &bind_pool,
            community,
            BindRequest {
                agent_pubkey: &agent,
                group_channel_id: group,
                creator_pubkey: &member,
                request_event_id: &key(),
                reference: None,
            },
            &relay,
        )
        .await
    });
    crate::test_support::wait_for_lock_wait(&f.pool, "bind-after-removal").await;
    removal.commit().await.expect("commit removal");
    assert_eq!(
        refused(bind.await.expect("bind task").expect("bind")),
        BindRefusal::NotGroupMember
    );
}

/// A roster write in another group that holds the key's lock first makes a
/// waiting bind find the key in a roster and refuse it.
/// Mutation: drop `lock_agent_keys` from `bind_agent_to_group` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bind_waits_for_a_roster_write_in_another_group() {
    let f = fixture().await;
    let other_group = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
    let member = key();
    f.join(&member, MemberRole::Member).await;
    let holder = || {
        crate::begin_community_write_transaction(
            &f.pool,
            f.community,
            crate::observability::WriterOperation::EventWrite,
        )
    };

    let agent = key();
    let mut roster = holder().await.expect("begin roster write");
    crate::agent_binding::lock_agent_keys(roster.conn(), f.community, &[&agent])
        .await
        .expect("key lock");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         VALUES ($1, $2, $3, 'admin')",
    )
    .bind(f.community.as_uuid())
    .bind(other_group)
    .bind(agent.as_slice())
    .execute(roster.conn())
    .await
    .expect("put admin");
    let bind_pool = crate::test_support::named_pool("bind-behind-roster").await;
    let (community, group, relay) = (f.community, f.group, f.relay.clone());
    let bind = tokio::spawn(async move {
        bind_agent_to_group(
            &bind_pool,
            community,
            BindRequest {
                agent_pubkey: &agent,
                group_channel_id: group,
                creator_pubkey: &member,
                request_event_id: &key(),
                reference: None,
            },
            &relay,
        )
        .await
    });
    crate::test_support::wait_for_lock_wait(&f.pool, "bind-behind-roster").await;
    roster.commit().await.expect("commit roster write");
    assert_eq!(
        refused(bind.await.expect("bind task").expect("bind")),
        BindRefusal::AgentKeyNotFresh
    );
}

/// A bind that holds the key's lock first makes a waiting admin put in
/// another group find the binding and refuse it; a guest put is allowed.
/// Mutation: drop `lock_agent_keys` from `group_bound_targets`, or the bound
/// check in `put_members_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_roster_write_in_another_group_waits_for_a_bind() {
    let f = fixture().await;
    let other_group = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
    let member = key();
    f.join(&member, MemberRole::Member).await;
    let holder = || {
        crate::begin_community_write_transaction(
            &f.pool,
            f.community,
            crate::observability::WriterOperation::EventWrite,
        )
    };

    let agent = key();
    let mut binding = holder().await.expect("begin bind");
    crate::agent_binding::lock_agent_keys(binding.conn(), f.community, &[&agent])
        .await
        .expect("key lock");
    sqlx::query(
        "INSERT INTO agent_group_bindings \
         (community_id, agent_pubkey, group_channel_id, state, creator_pubkey, request_event_id) \
         VALUES ($1, $2, $3, 'active', $4, $5)",
    )
    .bind(f.community.as_uuid())
    .bind(agent.as_slice())
    .bind(f.group)
    .bind(member.as_slice())
    .bind(key().as_slice())
    .execute(binding.conn())
    .await
    .expect("insert binding");
    let roster_pool = crate::test_support::named_pool("roster-behind-bind").await;
    let (community, owner) = (f.community, f.owner);
    let put = tokio::spawn(async move {
        crate::channel_members::put_members(
            &roster_pool,
            community,
            other_group,
            &[crate::channel_members::MemberPut {
                pubkey: &agent,
                requested: Some(MemberRole::Admin),
            }],
            Some(&owner),
        )
        .await
    });
    crate::test_support::wait_for_lock_wait(&f.pool, "roster-behind-bind").await;
    binding.commit().await.expect("commit bind");
    let results = put.await.expect("put task").expect("put");
    assert!(
        matches!(&results[..], [Err(DbError::AccessDenied(reason))] if reason == crate::agent_binding::AGENT_GUEST_ONLY),
        "{results:?}"
    );
    let guest = crate::channel_members::put_members(
        &f.pool,
        f.community,
        other_group,
        &[crate::channel_members::MemberPut {
            pubkey: &agent,
            requested: Some(MemberRole::Guest),
        }],
        Some(&f.owner),
    )
    .await
    .expect("put guest");
    assert!(matches!(&guest[..], [Ok(_)]), "{guest:?}");
}

#[derive(Clone, Copy, Debug)]
enum PersonalPath {
    Direct,
    Legacy,
    Invite,
}

/// Link `owner` to `agent` through `path`; `code` is the invite the v2 path
/// claims.
async fn personal_claim(
    pool: &PgPool,
    community: CommunityId,
    path: PersonalPath,
    agent: &[u8],
    owner: &[u8],
    code: &str,
) -> crate::Result<()> {
    let relay = Keys::generate();
    let (agent_hex, owner_hex) = (hex::encode(agent), hex::encode(owner));
    match path {
        PersonalPath::Direct => {
            crate::user::set_agent_owner(pool, community, agent, owner).await?;
        }
        PersonalPath::Legacy => {
            let _ = crate::relay_invite::claim_relay_membership_with_owner(
                pool,
                community,
                &agent_hex,
                "member",
                None,
                Some(&owner_hex),
                &relay,
            )
            .await?;
        }
        PersonalPath::Invite => {
            let _ = crate::relay_invite::claim_relay_invite_with_owner(
                pool,
                community,
                &hash_v2_code(code),
                &agent_hex,
                None,
                Some(&owner_hex),
                &relay,
            )
            .await?;
        }
    }
    Ok(())
}

/// A bind and a personal claim of one key wait on the same admission lock,
/// and whichever commits first wins: the bind refuses a key that now has a
/// personal owner, and a personal claim of a bound key fails with
/// `AgentKeyGroupBound`, rolling back its membership and invite use.
/// Mutation: drop `lock_admission` from `bind_agent_to_group`, or the bound
/// check in `write_personal_owner_in_transaction` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_binding_and_a_personal_owner_exclude_each_other_in_either_order() {
    for path in [
        PersonalPath::Direct,
        PersonalPath::Legacy,
        PersonalPath::Invite,
    ] {
        for bind_first in [true, false] {
            let f = fixture().await;
            let (agent, person) = (key(), key());
            for user in [&agent, &person] {
                crate::user::ensure_user(&f.pool, f.community, user)
                    .await
                    .expect("seed user");
            }
            let invite = crate::test_support::mint_issued_invite(
                &f.pool,
                f.community,
                &hex::encode(key()),
                InviteExpiry::After(3600),
                Some(1),
            )
            .await
            .expect("mint");

            let mut holder = crate::begin_community_write_transaction(
                &f.pool,
                f.community,
                crate::observability::WriterOperation::Authorization,
            )
            .await
            .expect("begin holder");
            crate::relay_invite::lock_admission(holder.conn(), f.community)
                .await
                .expect("hold admission");

            let bind_pool = crate::test_support::named_pool("race-bind").await;
            let claim_pool = crate::test_support::named_pool("race-claim").await;
            let (community, group, relay, owner) = (f.community, f.group, f.relay.clone(), f.owner);
            let spawn_bind = || {
                let (pool, relay) = (bind_pool.clone(), relay.clone());
                tokio::spawn(async move {
                    bind_agent_to_group(
                        &pool,
                        community,
                        BindRequest {
                            agent_pubkey: &agent,
                            group_channel_id: group,
                            creator_pubkey: &owner,
                            request_event_id: &key(),
                            reference: None,
                        },
                        &relay,
                    )
                    .await
                })
            };
            let spawn_claim = || {
                let (pool, code) = (claim_pool.clone(), invite.code.clone());
                tokio::spawn(async move {
                    personal_claim(&pool, community, path, &agent, &person, &code).await
                })
            };
            let (bind, claim) = if bind_first {
                let bind = spawn_bind();
                crate::test_support::wait_for_lock_wait(&f.pool, "race-bind").await;
                let claim = spawn_claim();
                crate::test_support::wait_for_lock_wait(&f.pool, "race-claim").await;
                (bind, claim)
            } else {
                let claim = spawn_claim();
                crate::test_support::wait_for_lock_wait(&f.pool, "race-claim").await;
                let bind = spawn_bind();
                crate::test_support::wait_for_lock_wait(&f.pool, "race-bind").await;
                (bind, claim)
            };
            holder.commit().await.expect("release admission");
            let bind = bind.await.expect("bind task").expect("bind");
            let claim = claim.await.expect("claim task");

            let (_, recorded_owner) =
                crate::user::get_agent_channel_policy(&f.pool, f.community, &agent)
                    .await
                    .expect("read owner")
                    .expect("agent user");
            let member =
                crate::relay_members::is_relay_member(&f.pool, f.community, &hex::encode(agent))
                    .await
                    .expect("read membership");
            let uses: i32 = sqlx::query_scalar(
                "SELECT use_count FROM relay_invites WHERE community_id = $1 AND id = $2",
            )
            .bind(f.community.as_uuid())
            .bind(invite.invite_id)
            .fetch_one(&f.pool)
            .await
            .expect("use count");
            let case = format!("{path:?} bind_first={bind_first}");
            if bind_first {
                assert!(
                    matches!(bind, BindOutcome::Bound { created: true, .. }),
                    "{case}"
                );
                assert!(
                    matches!(claim, Err(DbError::AgentKeyGroupBound)),
                    "{case}: {claim:?}"
                );
                assert_eq!(recorded_owner, None, "{case}");
                assert!(!member, "{case}");
                assert_eq!(uses, 0, "{case}");
            } else {
                claim.expect("claim");
                assert_eq!(refused(bind), BindRefusal::AgentKeyNotFresh, "{case}");
                assert_eq!(recorded_owner, Some(person.to_vec()), "{case}");
                assert_eq!(f.binding_count(&agent).await, 0, "{case}");
            }
        }
    }
}

/// Archive suspends a group's active bindings, restore reactivates them and
/// delete suspends them again, each with a new kind:39010 that replaces the
/// last. Another group's binding is untouched.
/// Mutation: drop a `change_group_bindings` call, or the `rev` bump → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn group_archive_restore_and_delete_move_its_bindings() {
    let f = fixture().await;
    let (agent, bystander) = (key(), key());
    let BindOutcome::Bound { binding, .. } = f.bind(&agent, &f.owner).await else {
        panic!("bind");
    };
    let other = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
    assert!(matches!(
        f.bind_on(&bystander, other, &f.owner).await,
        BindOutcome::Bound { .. }
    ));
    let bystander_receipt = f.receipt(&bystander).await.id;

    let expect =
        |changes: Vec<crate::agent_binding::BindingChange>, state: BindingState, rev: i32| {
            assert_eq!(changes.len(), 1, "{state:?}");
            let change = &changes[0];
            assert_eq!(change.binding.agent_pubkey, agent);
            assert_eq!(change.binding.binding_id, binding.binding_id);
            assert_eq!((change.binding.state, change.binding.rev), (state, rev));
            assert_eq!(tag(&change.receipt.event, "state"), Some(state.as_str()));
            assert_eq!(
                tag(&change.receipt.event, "rev"),
                Some(rev.to_string().as_str())
            );
            change.receipt.event.id
        };
    let archived = expect(f.set_archived(true).await, BindingState::Suspended, 2);
    assert_eq!(f.receipt(&agent).await.id, archived);
    let restored = expect(f.set_archived(false).await, BindingState::Active, 3);
    assert_eq!(f.receipt(&agent).await.id, restored);
    let deleted = crate::channel::soft_delete_channel_capturing_members(
        &f.pool,
        f.community,
        f.group,
        &f.relay,
    )
    .await
    .expect("delete")
    .expect("deleted");
    let deleted = expect(deleted.binding_changes, BindingState::Suspended, 4);
    assert_eq!(f.receipt(&agent).await.id, deleted);
    assert_eq!(f.receipt(&bystander).await.id, bystander_receipt);
    assert_eq!(
        refused(f.bind(&agent, &f.owner).await),
        BindRefusal::GroupUnavailable
    );
}
