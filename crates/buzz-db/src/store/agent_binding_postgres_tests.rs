//! Postgres tests for delegating an agent's roles to groups: who may bind
//! and retire, one binding per role, and the group lifecycle.

use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use uuid::Uuid;

use crate::agent_binding::{
    bind_agent_to_group, group_address, receipt_address, retire_agent_binding, AgentGroupBinding,
    BindRequest, BindingChange, BindingOutcome, BindingRefusal, BindingRole, BindingState,
    RetireRequest,
};

struct Fixture {
    pool: PgPool,
    community: CommunityId,
    relay: Keys,
    owner: [u8; 32],
    request_id: [u8; 32],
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

async fn channel(pool: &PgPool, community: CommunityId, kind: ChannelType) -> Uuid {
    let id = Uuid::new_v4();
    crate::channel::create_channel_with_id(
        pool,
        community,
        id,
        &format!("c-{}", id.simple()),
        kind,
        ChannelVisibility::Open,
        None,
        &key(),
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
    let group = channel(&pool, community, ChannelType::Group).await;
    Fixture {
        pool,
        community,
        relay: Keys::generate(),
        owner: key(),
        request_id: key(),
        group,
    }
}

impl Fixture {
    /// A key whose recorded NIP-OA owner is the fixture's owner.
    async fn owned_agent(&self) -> [u8; 32] {
        let agent = key();
        for user in [agent, self.owner] {
            crate::user::ensure_user(&self.pool, self.community, &user)
                .await
                .expect("user");
        }
        assert!(
            crate::user::set_agent_owner(&self.pool, self.community, &agent, &self.owner)
                .await
                .expect("record owner")
        );
        agent
    }

    /// The owner's request to bind `agent`'s `role` to `group`.
    fn request<'a>(&'a self, agent: &'a [u8], role: BindingRole, group: Uuid) -> BindRequest<'a> {
        BindRequest {
            agent_pubkey: agent,
            role,
            group_channel_id: group,
            creator_pubkey: &self.owner,
            request_event_id: &self.request_id,
            reference: Some("pending-1"),
        }
    }

    async fn submit(&self, request: BindRequest<'_>) -> BindingOutcome {
        bind_agent_to_group(&self.pool, self.community, request, &self.relay)
            .await
            .expect("bind")
    }

    async fn bind(&self, agent: &[u8], role: BindingRole, group: Uuid) -> BindingOutcome {
        self.submit(self.request(agent, role, group)).await
    }

    async fn retire(&self, binding: &AgentGroupBinding) -> BindingOutcome {
        retire_agent_binding(
            &self.pool,
            self.community,
            RetireRequest {
                agent_pubkey: &binding.agent_pubkey,
                role: binding.role,
                group_channel_id: binding.group_channel_id,
                binding_id: binding.binding_id,
                owner_pubkey: &self.owner,
            },
            &self.relay,
        )
        .await
        .expect("retire")
    }

    async fn set_archived(&self, archived: bool) -> Vec<BindingChange> {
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

    /// The live kind:39011 for `agent`'s `role`; asserts there is exactly one.
    async fn receipt(&self, agent: &[u8], role: BindingRole) -> nostr::Event {
        let rows: Vec<(Vec<u8>,)> = sqlx::query_as(
            "SELECT id FROM events WHERE community_id = $1 AND kind = 39011 \
             AND d_tag = $2 AND deleted_at IS NULL",
        )
        .bind(self.community.as_uuid())
        .bind(receipt_address(agent, role))
        .fetch_all(&self.pool)
        .await
        .expect("read receipts");
        assert_eq!(rows.len(), 1, "one live kind:39011 per agent and role");
        crate::event::get_event_by_id(&self.pool, self.community, &rows[0].0)
            .await
            .expect("read receipt")
            .expect("receipt")
            .event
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

fn refused(outcome: BindingOutcome) -> BindingRefusal {
    match outcome {
        BindingOutcome::Refused(refusal) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The binding and receipt of an applied outcome, and whether it changed.
fn applied(outcome: BindingOutcome) -> (AgentGroupBinding, nostr::Event, bool) {
    match outcome {
        BindingOutcome::Applied {
            binding,
            receipt,
            changed,
        } => (binding, receipt.event, changed),
        other => panic!("expected a binding, got {other:?}"),
    }
}

/// Asserts `receipt` is the relay-signed kind:39011 of `binding`, protected
/// from republication by `-`.
fn assert_receipt_of(f: &Fixture, receipt: &nostr::Event, binding: &AgentGroupBinding) {
    let address = receipt_address(&binding.agent_pubkey, binding.role);
    let agent_hex = hex::encode(&binding.agent_pubkey);
    let group = group_address(&f.relay.public_key(), binding.group_channel_id);
    let binding_id = binding.binding_id.to_string();
    let rev = binding.rev.to_string();
    let creator_hex = hex::encode(&binding.creator_pubkey);
    assert_eq!(receipt.pubkey, f.relay.public_key());
    for (name, value) in [
        ("d", address.as_str()),
        ("p", agent_hex.as_str()),
        ("a", group.as_str()),
        ("role", binding.role.as_str()),
        ("state", binding.state.as_str()),
        ("binding", binding_id.as_str()),
        ("rev", rev.as_str()),
        ("creator", creator_hex.as_str()),
    ] {
        assert_eq!(tag(receipt, name), Some(value), "{name}");
    }
    assert_eq!(tag(receipt, "ref"), binding.reference.as_deref());
    assert!(receipt.tags.iter().any(|t| t.kind().to_string() == "-"));
}

/// The owner binds both roles to one group, each with its own receipt, and
/// the same group serves another agent. A retry returns the same binding.
/// Mutation: drop the role from the slot lookup or the receipt address, or
/// the `existing_binding_outcome` branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_binds_each_role_and_a_retry_returns_it() {
    let f = fixture().await;
    let (agent, other_agent) = (f.owned_agent().await, f.owned_agent().await);

    for role in [BindingRole::Admin, BindingRole::Use] {
        let (binding, receipt, changed) = applied(f.bind(&agent, role, f.group).await);
        assert!(changed, "{role:?}");
        assert_eq!(
            (
                binding.role,
                binding.state,
                binding.rev,
                binding.creator_pubkey.as_slice()
            ),
            (role, BindingState::Active, 1, f.owner.as_slice())
        );
        assert_receipt_of(&f, &receipt, &binding);
        assert_eq!(f.receipt(&agent, role).await.id, receipt.id);

        let (retried, retried_receipt, changed) = applied(f.bind(&agent, role, f.group).await);
        assert!(!changed);
        assert_eq!((retried, retried_receipt.id), (binding, receipt.id));
    }
    assert!(applied(f.bind(&other_agent, BindingRole::Use, f.group).await).2);
    assert_eq!(f.binding_count(&agent).await, 2);
}

/// Only the agent's recorded owner binds: a key with no owner and a signer
/// that is not the owner are refused, and nothing is written.
/// Mutation: drop `is_recorded_owner` from `bind_agent_to_group` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_the_recorded_owner_binds() {
    let f = fixture().await;
    let unowned = key();
    crate::user::ensure_user(&f.pool, f.community, &unowned)
        .await
        .expect("user");
    let agent = f.owned_agent().await;
    let cases = [
        (unowned, f.owner),
        (agent, key()),
        (agent, agent),
        (key(), f.owner),
    ];
    for (agent, signer) in cases {
        assert_eq!(
            refused(
                f.submit(BindRequest {
                    creator_pubkey: &signer,
                    ..f.request(&agent, BindingRole::Admin, f.group)
                })
                .await
            ),
            BindingRefusal::NotAgentOwner
        );
        assert_eq!(f.binding_count(&agent).await, 0);
    }
}

/// Only a live group in the request's community takes a role.
/// Mutation: drop any clause of `group_is_live` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_a_live_group_in_this_community_takes_a_role() {
    let f = fixture().await;
    let agent = f.owned_agent().await;
    let stream = channel(&f.pool, f.community, ChannelType::Stream).await;
    let elsewhere = channel(&f.pool, community(&f.pool).await, ChannelType::Group).await;
    let archived = channel(&f.pool, f.community, ChannelType::Group).await;
    let deleted = channel(&f.pool, f.community, ChannelType::Group).await;
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(archived)
        .execute(&f.pool)
        .await
        .expect("archive");
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(deleted)
        .execute(&f.pool)
        .await
        .expect("delete");

    for group in [stream, elsewhere, archived, deleted, Uuid::new_v4()] {
        assert_eq!(
            refused(f.bind(&agent, BindingRole::Admin, group).await),
            BindingRefusal::GroupUnavailable
        );
    }
    assert_eq!(f.binding_count(&agent).await, 0);
}

/// Another group conflicts while a role is held, and the owner refills the
/// role after retiring it: a new binding id, and its receipt replaces the
/// retired one. A retire retry returns the retired binding unchanged.
/// Mutation: drop `state <> 'retired'` from `lock_role_binding`, or the
/// group comparison in `existing_binding_outcome` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_held_role_conflicts_until_the_owner_retires_it() {
    let f = fixture().await;
    let agent = f.owned_agent().await;
    let other = channel(&f.pool, f.community, ChannelType::Group).await;
    let (first, _, _) = applied(f.bind(&agent, BindingRole::Admin, f.group).await);
    assert_eq!(
        refused(f.bind(&agent, BindingRole::Admin, other).await),
        BindingRefusal::BindingConflict
    );

    let (retired, receipt, changed) = applied(f.retire(&first).await);
    assert!(changed);
    assert_eq!(
        (retired.binding_id, retired.state, retired.rev),
        (first.binding_id, BindingState::Retired, 2)
    );
    assert_receipt_of(&f, &receipt, &retired);
    let (again, again_receipt, changed) = applied(f.retire(&first).await);
    assert!(!changed);
    assert_eq!((again, again_receipt.id), (retired, receipt.id));

    let (refilled, refilled_receipt, changed) =
        applied(f.bind(&agent, BindingRole::Admin, other).await);
    assert!(changed);
    assert_ne!(refilled.binding_id, first.binding_id);
    assert_eq!(
        f.receipt(&agent, BindingRole::Admin).await.id,
        refilled_receipt.id
    );
    assert!(refilled_receipt.created_at > receipt.created_at);
}

/// A delayed retire of a binding the role no longer holds is refused and
/// leaves the later binding active, as are a retire that names the wrong
/// role or group and one from a signer that is not the owner.
/// Mutation: drop the `receipt_names` check, the `named` check, or
/// `is_recorded_owner` from `retire_agent_binding` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_stale_or_mismatched_retire_cannot_retire_the_current_binding() {
    let f = fixture().await;
    let agent = f.owned_agent().await;
    let (first, _, _) = applied(f.bind(&agent, BindingRole::Use, f.group).await);
    applied(f.retire(&first).await);
    let (current, current_receipt, _) = applied(f.bind(&agent, BindingRole::Use, f.group).await);

    let wrong_role = AgentGroupBinding {
        role: BindingRole::Admin,
        ..current.clone()
    };
    let wrong_group = AgentGroupBinding {
        group_channel_id: Uuid::new_v4(),
        ..current.clone()
    };
    for target in [&first, &wrong_role, &wrong_group] {
        assert_eq!(
            refused(f.retire(target).await),
            BindingRefusal::BindingNotFound
        );
    }
    let foreign = retire_agent_binding(
        &f.pool,
        f.community,
        RetireRequest {
            agent_pubkey: &agent,
            role: BindingRole::Use,
            group_channel_id: f.group,
            binding_id: current.binding_id,
            owner_pubkey: &key(),
        },
        &f.relay,
    )
    .await
    .expect("retire");
    assert_eq!(refused(foreign), BindingRefusal::NotAgentOwner);
    assert_eq!(
        f.receipt(&agent, BindingRole::Use).await.id,
        current_receipt.id
    );
}

/// Archive suspends every binding of the group, across roles and agents,
/// and restore reactivates them; delete retires them and frees the roles.
/// Another group's binding is untouched.
/// Mutation: drop a `change_group_bindings` call, the `rev` bump, or map
/// delete to `Suspend` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn archive_restore_and_delete_move_the_groups_bindings() {
    let f = fixture().await;
    let (agent, bystander) = (f.owned_agent().await, f.owned_agent().await);
    let other = channel(&f.pool, f.community, ChannelType::Group).await;
    for role in [BindingRole::Admin, BindingRole::Use] {
        applied(f.bind(&agent, role, f.group).await);
    }
    applied(f.bind(&bystander, BindingRole::Use, other).await);
    let bystander_receipt = f.receipt(&bystander, BindingRole::Use).await.id;

    let expect = |changes: Vec<BindingChange>, state: BindingState, rev: i32| {
        assert_eq!(changes.len(), 2, "{state:?}");
        for change in &changes {
            assert_eq!(change.binding.agent_pubkey, agent);
            assert_eq!((change.binding.state, change.binding.rev), (state, rev));
            assert_eq!(tag(&change.receipt.event, "state"), Some(state.as_str()));
        }
    };
    expect(f.set_archived(true).await, BindingState::Suspended, 2);
    assert_eq!(
        refused(f.bind(&agent, BindingRole::Admin, other).await),
        BindingRefusal::BindingConflict,
        "a suspended binding keeps its role"
    );
    expect(f.set_archived(false).await, BindingState::Active, 3);
    let deleted = crate::channel::soft_delete_channel_capturing_members(
        &f.pool,
        f.community,
        f.group,
        &f.relay,
    )
    .await
    .expect("delete")
    .expect("deleted");
    expect(deleted.binding_changes, BindingState::Retired, 4);
    assert_eq!(
        tag(&f.receipt(&agent, BindingRole::Admin).await, "state"),
        Some("retired")
    );
    assert_eq!(
        f.receipt(&bystander, BindingRole::Use).await.id,
        bystander_receipt
    );
    assert!(applied(f.bind(&agent, BindingRole::Admin, other).await).2);
}

/// The owner retires a binding while its group is archived, and restoring the
/// group leaves it retired.
/// Mutation: retire only active bindings in `retire_agent_binding` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_retires_a_suspended_binding() {
    let f = fixture().await;
    let agent = f.owned_agent().await;
    let (bound, _, _) = applied(f.bind(&agent, BindingRole::Admin, f.group).await);
    f.set_archived(true).await;
    let (retired, receipt, changed) = applied(f.retire(&bound).await);
    assert_eq!((retired.state, changed), (BindingState::Retired, true));
    assert_receipt_of(&f, &receipt, &retired);
    assert!(f.set_archived(false).await.is_empty());
}

/// A bind waits for an archive that holds the group row, then sees it.
/// Mutation: drop `FOR SHARE` from `group_is_live` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bind_waits_for_and_sees_a_concurrent_archive() {
    let f = fixture().await;
    let agent = f.owned_agent().await;
    let mut archive = crate::begin_community_write_transaction(
        &f.pool,
        f.community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin archive");
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(f.group)
        .execute(archive.conn())
        .await
        .expect("archive");

    let bind_pool = crate::test_support::named_pool("bind-after-archive").await;
    let (community, group, relay, owner) = (f.community, f.group, f.relay.clone(), f.owner);
    let bind = tokio::spawn(async move {
        bind_agent_to_group(
            &bind_pool,
            community,
            BindRequest {
                agent_pubkey: &agent,
                role: BindingRole::Admin,
                group_channel_id: group,
                creator_pubkey: &owner,
                request_event_id: &key(),
                reference: None,
            },
            &relay,
        )
        .await
    });
    crate::test_support::wait_for_lock_wait(&f.pool, "bind-after-archive").await;
    archive.commit().await.expect("commit archive");
    assert_eq!(
        refused(bind.await.expect("bind task").expect("bind")),
        BindingRefusal::GroupUnavailable
    );
}
