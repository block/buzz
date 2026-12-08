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
    bind_agent_to_group, group_address, AgentGroupBinding, BindOutcome, BindRefusal, BindRequest,
    BindingState,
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
            crate::channel::ChannelMetadataEvent {
                event: &event,
                edit: crate::channel::ChannelMetadataEdit {
                    archived: Some(archived),
                    ..Default::default()
                },
                system_messages: &[],
            },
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

    /// An open transaction that holds `agent`'s binding lock and has bound it
    /// to the group, not yet committed.
    async fn hold_binding(&self, agent: &[u8]) -> crate::CommunityTx {
        let mut binding = crate::begin_community_write_transaction(
            &self.pool,
            self.community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin bind");
        crate::agent_binding::lock_agent_keys(binding.conn(), self.community, &[agent])
            .await
            .expect("key lock");
        sqlx::query(
            "INSERT INTO agent_group_bindings \
             (community_id, agent_pubkey, group_channel_id, state, creator_pubkey, request_event_id) \
             VALUES ($1, $2, $3, 'active', $4, $5)",
        )
        .bind(self.community.as_uuid())
        .bind(agent)
        .bind(self.group)
        .bind(self.owner.as_slice())
        .bind(key().as_slice())
        .execute(binding.conn())
        .await
        .expect("insert binding");
        binding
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

/// Asserts `receipt` is the relay-signed kind:39010 of `binding`, protected
/// from republication by `-`.
fn assert_receipt_of(f: &Fixture, receipt: &nostr::Event, binding: &AgentGroupBinding) {
    let agent_hex = hex::encode(&binding.agent_pubkey);
    let address = group_address(&f.relay.public_key(), binding.group_channel_id);
    let binding_id = binding.binding_id.to_string();
    let rev = binding.rev.to_string();
    let creator_hex = hex::encode(&binding.creator_pubkey);
    assert_eq!(receipt.pubkey, f.relay.public_key());
    for (name, value) in [
        ("d", agent_hex.as_str()),
        ("p", agent_hex.as_str()),
        ("owner", "group"),
        ("a", address.as_str()),
        ("state", binding.state.as_str()),
        ("binding", binding_id.as_str()),
        ("rev", rev.as_str()),
        ("creator", creator_hex.as_str()),
    ] {
        assert_eq!(tag(receipt, name), Some(value), "{name}");
    }
    assert!(receipt.tags.iter().any(|t| t.kind().to_string() == "-"));
}

/// Owners, admins and members bind a fresh key, and a retry by anyone
/// returns the same binding and record.
/// Mutation: drop the `existing_binding_outcome` branch, the creator role
/// filter, or a `receipt_tags` entry → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_member_binds_a_fresh_key_once() {
    let f = fixture().await;
    let (admin, member) = (key(), key());
    f.join(&admin, MemberRole::Admin).await;
    f.join(&member, MemberRole::Member).await;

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
        assert_eq!(
            (
                binding.state,
                binding.rev,
                binding.creator_pubkey.as_slice()
            ),
            (BindingState::Active, 1, creator.as_slice())
        );
        assert_receipt_of(&f, &receipt.event, &binding);
        assert_eq!(f.receipt(&agent).await.id, receipt.event.id);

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
    }
}

/// A bound key refuses another group and stays refused once retired, and
/// only an owner, admin or member may bind.
/// Mutation: drop the conflict or retired arm of `existing_binding_outcome`,
/// or the creator role filter → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bind_refuses_a_bound_or_retired_key_and_a_non_member() {
    let f = fixture().await;
    let agent = key();
    assert!(matches!(
        f.bind(&agent, &f.owner).await,
        BindOutcome::Bound { .. }
    ));
    let other = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
    assert_eq!(
        refused(f.bind_on(&agent, other, &f.owner).await),
        BindRefusal::BindingConflict
    );
    sqlx::query("UPDATE agent_group_bindings SET state = 'retired' WHERE community_id = $1 AND agent_pubkey = $2")
        .bind(f.community.as_uuid())
        .bind(agent.as_slice())
        .execute(&f.pool)
        .await
        .expect("retire");
    assert_eq!(
        refused(f.bind(&agent, &f.owner).await),
        BindRefusal::BindingRetired
    );

    let guest = key();
    f.join(&guest, MemberRole::Guest).await;
    for creator in [guest, key()] {
        let agent = key();
        assert_eq!(
            refused(f.bind(&agent, &creator).await),
            BindRefusal::NotGroupMember
        );
        assert_eq!(f.binding_count(&agent).await, 0);
    }
}

/// A request from outside the group is refused without waiting for the
/// community's admission lock.
/// Mutation: drop the unlocked `check_group_and_creator` before
/// `lock_admission` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_non_member_bind_does_not_wait_for_admission() {
    let race = Race::new().await;
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        race.f.bind(&key(), &key()),
    )
    .await
    .expect("a non-member bind waited for admission");
    assert_eq!(refused(outcome), BindRefusal::NotGroupMember);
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

/// A bind that holds the key's lock first makes a waiting put in another
/// group find the binding and refuse it, and a later guest put is refused
/// too.
/// Mutation: drop `lock_agent_keys` from `group_bound_targets`, or the bound
/// check in `put_members_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_roster_write_in_another_group_waits_for_a_bind() {
    let f = fixture().await;
    let other_group = channel(&f.pool, f.community, ChannelType::Group, &f.owner).await;
    let agent = key();
    let binding = f.hold_binding(&agent).await;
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
        matches!(&results[..], [Err(error)] if is_people_only(error)),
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
    assert!(
        matches!(&guest[..], [Err(error)] if is_people_only(error)),
        "{guest:?}"
    );
}

fn is_people_only(error: &DbError) -> bool {
    matches!(error, DbError::AccessDenied(reason) if reason == crate::agent_binding::GROUP_PEOPLE_ONLY)
}

/// Create a group as `creator`, with `members` as its initial members.
async fn create_group(
    pool: &PgPool,
    community: CommunityId,
    creator: &[u8],
    members: &[Vec<u8>],
) -> crate::Result<crate::channel::ChannelCreate> {
    let id = Uuid::new_v4();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .sign_with_keys(&Keys::generate())
        .expect("sign kind:9007");
    crate::channel::create_channel_with_event(
        pool,
        None,
        community,
        id,
        crate::channel::NewChannel {
            name: &format!("g-{}", id.simple()),
            channel_type: ChannelType::Group,
            visibility: ChannelVisibility::Open,
            description: None,
            created_by: creator,
            ttl_seconds: None,
            labels: &[],
            unlisted: false,
            admin_adds: true,
            members,
        },
        &event,
    )
    .await
}

/// A group create that names a key a bind holds waits for the bind, then
/// refuses the key as an initial member. A bound key may not create a group
/// either, since its creator becomes the owner.
/// Mutation: drop `refuse_bound_founders` from `insert_channel_rows`, or its
/// key lock → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_new_group_waits_for_a_bind_and_refuses_the_bound_key() {
    let f = fixture().await;
    let agent = key();
    let binding = f.hold_binding(&agent).await;
    let create_pool = crate::test_support::named_pool("create-behind-bind").await;
    let (community, owner) = (f.community, f.owner);
    let create = tokio::spawn(async move {
        create_group(&create_pool, community, &owner, &[agent.to_vec()]).await
    });
    crate::test_support::wait_for_lock_wait(&f.pool, "create-behind-bind").await;
    binding.commit().await.expect("commit bind");
    let created = create.await.expect("create task");
    assert!(
        matches!(&created, Err(error) if is_people_only(error)),
        "{created:?}"
    );

    let created = create_group(&f.pool, f.community, &agent, &[]).await;
    assert!(
        matches!(&created, Err(error) if is_people_only(error)),
        "{created:?}"
    );
    let person = key();
    assert!(matches!(
        create_group(&f.pool, f.community, &person, &[]).await,
        Ok(crate::channel::ChannelCreate::Created(_))
    ));
}

#[derive(Clone, Copy, Debug)]
enum PersonalPath {
    Direct,
    Legacy,
    Invite,
}

const PERSONAL_PATHS: [PersonalPath; 3] = [
    PersonalPath::Direct,
    PersonalPath::Legacy,
    PersonalPath::Invite,
];

/// One agent key that a bind by the group owner and a personal claim by
/// `person` race for, both queued behind a held admission lock.
struct Race {
    f: Fixture,
    agent: [u8; 32],
    person: [u8; 32],
    invite: crate::relay_invite::MintedInvite,
    admission: crate::CommunityTx,
}

/// What a personal claim leaves behind: the recorded owner, relay
/// membership and invite uses.
#[derive(Debug, PartialEq, Eq)]
struct PersonalState {
    owner: Option<Vec<u8>>,
    relay_member: bool,
    invite_uses: i32,
}

impl Race {
    async fn new() -> Self {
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
        let mut admission = crate::begin_community_write_transaction(
            &f.pool,
            f.community,
            crate::observability::WriterOperation::Authorization,
        )
        .await
        .expect("begin holder");
        crate::relay_invite::lock_admission(admission.conn(), f.community)
            .await
            .expect("hold admission");
        Self {
            f,
            agent,
            person,
            invite,
            admission,
        }
    }

    /// Start a bind of the agent and wait until it queues on admission.
    async fn queue_bind(&self) -> tokio::task::JoinHandle<crate::Result<BindOutcome>> {
        let pool = crate::test_support::named_pool("race-bind").await;
        let (community, group, relay) = (self.f.community, self.f.group, self.f.relay.clone());
        let (agent, owner) = (self.agent, self.f.owner);
        let bind = tokio::spawn(async move {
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
        });
        crate::test_support::wait_for_lock_wait(&self.f.pool, "race-bind").await;
        bind
    }

    /// Start a personal claim of the agent through `path` and wait until it
    /// queues on admission.
    async fn queue_claim(&self, path: PersonalPath) -> tokio::task::JoinHandle<crate::Result<()>> {
        let pool = crate::test_support::named_pool("race-claim").await;
        let claim = PersonalClaim {
            community: self.f.community,
            agent: self.agent,
            owner: self.person,
            code: self.invite.code.clone(),
        };
        let claim = tokio::spawn(async move { claim.run(&pool, path).await });
        crate::test_support::wait_for_lock_wait(&self.f.pool, "race-claim").await;
        claim
    }

    /// Release admission so the queued writers run in the order they queued.
    async fn release(self) -> Fixture {
        self.admission.commit().await.expect("release admission");
        self.f
    }
}

impl Fixture {
    async fn personal_state(&self, agent: &[u8], invite_id: Uuid) -> PersonalState {
        let (_, owner) = crate::user::get_agent_channel_policy(&self.pool, self.community, agent)
            .await
            .expect("read owner")
            .expect("agent user");
        let relay_member =
            crate::relay_members::is_relay_member(&self.pool, self.community, &hex::encode(agent))
                .await
                .expect("read membership");
        let invite_uses = sqlx::query_scalar(
            "SELECT use_count FROM relay_invites WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(invite_id)
        .fetch_one(&self.pool)
        .await
        .expect("use count");
        PersonalState {
            owner,
            relay_member,
            invite_uses,
        }
    }
}

/// A link of `owner` to `agent`; the invite path claims `code`.
struct PersonalClaim {
    community: CommunityId,
    agent: [u8; 32],
    owner: [u8; 32],
    code: String,
}

impl PersonalClaim {
    async fn run(&self, pool: &PgPool, path: PersonalPath) -> crate::Result<()> {
        let relay = Keys::generate();
        let (agent_hex, owner_hex) = (hex::encode(self.agent), hex::encode(self.owner));
        match path {
            PersonalPath::Direct => {
                crate::user::set_agent_owner(pool, self.community, &self.agent, &self.owner)
                    .await?;
            }
            PersonalPath::Legacy => {
                let _ = crate::relay_invite::claim_relay_membership_with_owner(
                    pool,
                    self.community,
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
                    self.community,
                    &hash_v2_code(&self.code),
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
}

/// A bind queued on admission before a personal claim wins: the claim fails
/// with `AgentKeyGroupBound`, rolling back its owner, membership and invite
/// use.
/// Mutation: drop `lock_admission` from `bind_agent_to_group`, or the bound
/// check in `write_personal_owner_in_transaction` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bind_first_refuses_a_later_personal_claim() {
    for path in PERSONAL_PATHS {
        let race = Race::new().await;
        let (agent, invite_id) = (race.agent, race.invite.invite_id);
        let bind = race.queue_bind().await;
        let claim = race.queue_claim(path).await;
        let f = race.release().await;
        let bind = bind.await.expect("bind task").expect("bind");
        assert!(
            matches!(bind, BindOutcome::Bound { created: true, .. }),
            "{path:?}"
        );
        let claim = claim.await.expect("claim task");
        assert!(
            matches!(claim, Err(DbError::AgentKeyGroupBound)),
            "{path:?}: {claim:?}"
        );
        assert_eq!(
            f.personal_state(&agent, invite_id).await,
            PersonalState {
                owner: None,
                relay_member: false,
                invite_uses: 0,
            },
            "{path:?}"
        );
    }
}

/// A personal claim queued on admission before a bind wins: the bind refuses
/// the key as not fresh and writes no binding.
/// Mutation: drop `lock_admission` from `bind_agent_to_group`, or the owner
/// clause of `agent_key_is_fresh` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_personal_claim_first_refuses_a_later_bind() {
    for path in PERSONAL_PATHS {
        let race = Race::new().await;
        let (agent, person, invite_id) = (race.agent, race.person, race.invite.invite_id);
        let claim = race.queue_claim(path).await;
        let bind = race.queue_bind().await;
        let f = race.release().await;
        claim.await.expect("claim task").expect("claim");
        let bind = bind.await.expect("bind task").expect("bind");
        assert_eq!(refused(bind), BindRefusal::AgentKeyNotFresh, "{path:?}");
        let state = f.personal_state(&agent, invite_id).await;
        assert_eq!(state.owner, Some(person.to_vec()), "{path:?}");
        assert_eq!(f.binding_count(&agent).await, 0, "{path:?}");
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
