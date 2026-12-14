//! Postgres-backed tests for NIP-OA kind:30181 role grants through ingest,
//! and for #10290's rule that the agent's active admin group may place and
//! remove it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, EventBuilder, EventId, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{
    community, create_channel, http_auth, make_group, req_event_ids, state, test_conn,
};
use crate::handlers::ingest::{
    ingest_event, HttpAuthMethod, IngestAuth, IngestError, IngestResult,
};
use crate::state::AppState;

/// A community with one group made by `group_owner`, and an agent owner.
struct Grants {
    state: Arc<AppState>,
    tenant: TenantContext,
    group_owner: Keys,
    owner: Keys,
    group: Uuid,
    /// `created_at` of the next grant the owner signs, so each is later.
    next: AtomicU64,
}

/// What a grant says about its address.
#[derive(Clone, Copy)]
enum GrantState {
    Active,
    Retires(EventId),
}

/// The content of a kind:30181.
struct Grant<'a> {
    agent: &'a Keys,
    role: &'a str,
    address: String,
    state: GrantState,
}

impl Grant<'_> {
    fn retiring(self, head: EventId) -> Self {
        Self {
            state: GrantState::Retires(head),
            ..self
        }
    }

    fn sign(&self, signer: &Keys, created_at: Timestamp) -> Event {
        let group = self.address.rsplit(':').next().expect("group id");
        let agent = self.agent.public_key().to_hex();
        let mut tags = vec![
            Tag::parse(["d", &format!("{agent}:{}:{group}", self.role)]).expect("d"),
            Tag::parse(["p", &agent]).expect("p"),
            Tag::parse(["role", self.role]).expect("role"),
            Tag::parse(["a", &self.address]).expect("a"),
        ];
        tags.extend(match self.state {
            GrantState::Active => vec![Tag::parse(["state", "active"]).expect("state")],
            GrantState::Retires(head) => vec![
                Tag::parse(["state", "retired"]).expect("state"),
                Tag::parse(["e", &head.to_hex()]).expect("e"),
            ],
        });
        EventBuilder::new(Kind::Custom(30181), "")
            .tags(tags)
            .custom_created_at(created_at)
            .sign_with_keys(signer)
            .expect("sign grant")
    }
}

impl Grants {
    async fn new(enabled: bool) -> Self {
        let state = with_grants(state().await, enabled);
        let tenant = community(&state, "agent-grants").await;
        let group_owner = Keys::generate();
        let group = make_group(&state, &tenant, &group_owner, &[]).await;
        Self {
            state,
            tenant,
            group_owner,
            owner: Keys::generate(),
            group,
            next: AtomicU64::new(Timestamp::now().as_secs() - 100),
        }
    }

    /// The same relay, community and keys, with grants `enabled`.
    async fn with_flag(&self, enabled: bool) -> Self {
        let mut state = Arc::try_unwrap(state().await).unwrap_or_else(|_| panic!("sole state"));
        state.relay_keypair = self.state.relay_keypair.clone();
        Self {
            state: with_grants(Arc::new(state), enabled),
            tenant: self.tenant.clone(),
            group_owner: self.group_owner.clone(),
            owner: self.owner.clone(),
            group: self.group,
            next: AtomicU64::new(self.next.load(Ordering::Relaxed)),
        }
    }

    /// The group's `a` value on this relay.
    fn address(&self, group: Uuid) -> String {
        format!(
            "39000:{}:{group}",
            self.state.relay_keypair.public_key().to_hex()
        )
    }

    /// An active grant of `role` in `group`.
    fn grant<'a>(&self, agent: &'a Keys, role: &'a str, group: Uuid) -> Grant<'a> {
        Grant {
            agent,
            role,
            address: self.address(group),
            state: GrantState::Active,
        }
    }

    /// `grant` signed by the owner, later than every grant before it.
    fn signed(&self, grant: &Grant<'_>) -> Event {
        let created_at = self.next.fetch_add(1, Ordering::Relaxed);
        grant.sign(&self.owner, Timestamp::from(created_at))
    }

    async fn publish(&self, event: Event) -> Result<IngestResult, IngestError> {
        let auth = IngestAuth::Http {
            pubkey: event.pubkey,
            scopes: vec![buzz_auth::Scope::UsersWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        ingest_event(&self.state, &self.tenant, event, auth).await
    }

    /// Publish `event`, which must be stored, and return its id.
    async fn stored(&self, event: Event) -> EventId {
        let id = event.id;
        let result = self.publish(event).await.expect("grant stored");
        assert!(result.accepted, "{}", result.message);
        id
    }

    /// Sign and store `grant`, and return its id.
    async fn store(&self, grant: &Grant<'_>) -> EventId {
        self.stored(self.signed(grant)).await
    }

    async fn grant_admin(&self, agent: &Keys, group: Uuid) -> EventId {
        self.store(&self.grant(agent, "admin", group)).await
    }

    /// An agent whose recorded owner is the fixture's owner, holding an
    /// active admin grant in the fixture's group, that only its owner and
    /// admin group may place.
    async fn delegated_agent(&self) -> (Keys, EventId) {
        let agent = self.enrolled_agent().await;
        let head = self.grant_admin(&agent, self.group).await;
        set_add_policy(self, &agent, "owner_only").await;
        (agent, head)
    }

    /// An agent the owner enrolled over NIP-42 with its NIP-OA tag, so the
    /// relay recorded the owner.
    async fn enrolled_agent(&self) -> Keys {
        use crate::connection::AuthState;
        let agent = Keys::generate();
        let (conn, mut frames) = test_conn(&self.tenant, &agent);
        let challenge = Uuid::new_v4().to_string();
        *conn.auth_state.lock().expect("auth state") = AuthState::Pending {
            challenge: challenge.clone(),
            started_at: std::time::Instant::now(),
        };
        let relay = crate::api::bridge::nip42_expected_relay_url(
            &self.state.config.relay_url,
            &self.tenant,
        );
        let owner_tag =
            buzz_sdk::nip_oa::compute_auth_tag(&self.owner, &agent.public_key(), "").expect("tag");
        let owner_tag: Vec<String> = serde_json::from_str(&owner_tag).expect("auth tag");
        let auth = EventBuilder::new(Kind::Authentication, "")
            .tags([
                Tag::parse(["challenge", &challenge]).expect("challenge"),
                Tag::parse(["relay", &relay]).expect("relay"),
                Tag::parse(owner_tag).expect("owner tag"),
            ])
            .sign_with_keys(&agent)
            .expect("sign AUTH");
        crate::handlers::auth::handle_auth(auth, conn.clone(), self.state.clone()).await;
        let axum::extract::ws::Message::Text(ok) = frames.try_recv().expect("relay response")
        else {
            panic!("expected an OK frame");
        };
        let ok: Value = serde_json::from_str(&ok).expect("OK JSON");
        assert_eq!(ok.get(2), Some(&json!(true)), "{ok}");
        agent
    }
}

/// `event` with the same time and an extra unknown tag, so a different id.
fn with_client_tag(event: &Event, signer: &Keys) -> Event {
    let mut tags = event.tags.clone().to_vec();
    tags.push(Tag::parse(["client", "example"]).expect("client"));
    EventBuilder::new(event.kind, "")
        .tags(tags)
        .custom_created_at(event.created_at)
        .sign_with_keys(signer)
        .expect("sign grant")
}

fn with_grants(state: Arc<AppState>, enabled: bool) -> Arc<AppState> {
    let mut state = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("sole state"));
    Arc::make_mut(&mut state.config).agent_bindings = enabled;
    Arc::new(state)
}

fn shown(result: &Result<IngestResult, IngestError>) -> String {
    match result {
        Ok(result) => format!("accepted={} {}", result.accepted, result.message),
        Err(error) => format!("{error:?}"),
    }
}

fn assert_refused(result: Result<IngestResult, IngestError>, reason: &str) {
    match result {
        Err(IngestError::Rejected(message)) => {
            assert_eq!(message, format!("invalid: kind 30181: {reason}"));
        }
        other => panic!("expected `{reason}`, got {}", shown(&other)),
    }
}

async fn invite(
    grants: &Grants,
    signer: &Keys,
    agent: &Keys,
    channel: Uuid,
) -> Result<IngestResult, IngestError> {
    let event = membership_event(9000, signer, agent, channel);
    ingest_event(&grants.state, &grants.tenant, event, http_auth(signer)).await
}

async fn remove(
    grants: &Grants,
    signer: &Keys,
    target: &Keys,
    channel: Uuid,
) -> Result<IngestResult, IngestError> {
    let event = membership_event(9001, signer, target, channel);
    ingest_event(&grants.state, &grants.tenant, event, http_auth(signer)).await
}

fn membership_event(kind: u16, signer: &Keys, target: &Keys, channel: Uuid) -> Event {
    EventBuilder::new(Kind::Custom(kind), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).expect("h"),
            Tag::parse(["p", &target.public_key().to_hex()]).expect("p"),
        ])
        .sign_with_keys(signer)
        .expect("sign membership event")
}

async fn set_add_policy(grants: &Grants, agent: &Keys, policy: &str) {
    grants
        .state
        .db
        .set_channel_add_policy(
            buzz_db::Scope::Home(grants.tenant.community()),
            agent.public_key().as_bytes(),
            policy,
        )
        .await
        .expect("set invite policy");
}

async fn assert_invited(grants: &Grants, signer: &Keys, agent: &Keys, channel: Uuid) {
    let result = invite(grants, signer, agent, channel)
        .await
        .expect("invite");
    assert!(result.accepted, "{}", result.message);
}

async fn assert_invite_refused(grants: &Grants, signer: &Keys, agent: &Keys, channel: Uuid) {
    let result = invite(grants, signer, agent, channel).await;
    assert!(
        matches!(&result, Err(IngestError::Rejected(reason)) if reason.contains("policy:owner_only")),
        "expected an owner-only refusal, got {}",
        shown(&result)
    );
}

/// Whether the group owner, on the agent's admin roster, may place the agent
/// in a fresh channel. Each probe uses a new channel, so an earlier accepted
/// invite never makes a later one a no-op.
async fn admin_may_place(grants: &Grants, agent: &Keys) -> bool {
    let admin = &grants.group_owner;
    let channel = create_channel(&grants.state, &grants.tenant, admin, &[]).await;
    match invite(grants, admin, agent, channel).await {
        Ok(result) => result.accepted,
        Err(IngestError::Rejected(reason)) if reason.contains("policy:owner_only") => false,
        Err(other) => panic!("unexpected refusal: {other:?}"),
    }
}

/// Each change gets its own timestamp, so a repeat of an earlier change in
/// the same second is not dropped as a duplicate of it.
async fn archive(grants: &Grants, group: Uuid, archived: bool) {
    let archived = if archived { "true" } else { "false" };
    let created_at = grants.next.fetch_add(1, Ordering::Relaxed);
    let event = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &group.to_string()]).expect("h"),
            Tag::parse(["archived", archived]).expect("archived"),
        ])
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(&grants.group_owner)
        .expect("sign 9002");
    let auth = http_auth(&grants.group_owner);
    let result = ingest_event(&grants.state, &grants.tenant, event, auth)
        .await
        .expect("archive change");
    assert!(result.accepted, "{}", result.message);
}

/// Plan test 1. Only the agent's recorded owner may publish a grant, and a
/// relay with grants off refuses new active grants but stores retirements,
/// so the owner can always revoke. Grants stored before the flag went off
/// keep working until the owner retires them.
/// Mutation: drop the owner check, or gate retirements on the flag → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_the_recorded_owner_grants_and_the_flag_stops_only_new_grants() {
    let grants = Grants::new(true).await;
    let agent = grants.enrolled_agent().await;
    let stranger = Keys::generate();
    let event = grants
        .grant(&agent, "admin", grants.group)
        .sign(&stranger, Timestamp::now());
    assert_refused(
        grants.publish(event).await,
        "the signer is not the agent's recorded owner",
    );
    let unowned = Keys::generate();
    let event = grants.signed(&grants.grant(&unowned, "admin", grants.group));
    assert_refused(
        grants.publish(event).await,
        "the signer is not the agent's recorded owner",
    );

    let head = grants.grant_admin(&agent, grants.group).await;
    set_add_policy(&grants, &agent, "owner_only").await;
    let off = grants.with_flag(false).await;
    assert!(
        admin_may_place(&off, &agent).await,
        "a stored grant stopped"
    );

    let other = make_group(&off.state, &off.tenant, &off.group_owner, &[]).await;
    let event = off.signed(&off.grant(&agent, "use", other));
    assert_refused(
        off.publish(event).await,
        "new agent role grants are disabled on this relay",
    );
    let forged = off
        .grant(&agent, "admin", off.group)
        .retiring(head)
        .sign(&stranger, Timestamp::now());
    assert_refused(
        off.publish(forged).await,
        "the retirement's e tag does not name the current grant",
    );
    off.store(&off.grant(&agent, "admin", off.group).retiring(head))
        .await;
    assert!(
        !admin_may_place(&off, &agent).await,
        "the retirement did not revoke"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_can_retire_a_grant_after_only_the_agent_is_deleted() {
    let grants = Grants::new(true).await;
    let agent = grants.enrolled_agent().await;
    let head = grants.grant_admin(&agent, grants.group).await;
    sqlx::query("DELETE FROM users WHERE community_id = $1 AND pubkey = $2")
        .bind(grants.tenant.community().as_uuid())
        .bind(agent.public_key().as_bytes().as_slice())
        .execute(grants.state.db.pool())
        .await
        .expect("delete only the agent's user row");

    grants
        .store(&grants.grant(&agent, "admin", grants.group).retiring(head))
        .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_timed_out_owner_can_retire_but_cannot_publish_an_active_grant() {
    let grants = Grants::new(true).await;
    let (agent, head) = grants.delegated_agent().await;
    let owner = grants.owner.public_key();
    grants
        .state
        .db
        .timeout_community_member(
            buzz_db::Scope::Home(grants.tenant.community()),
            owner.as_bytes(),
            grants.group_owner.public_key().as_bytes(),
            chrono::Utc::now() + chrono::Duration::hours(1),
            None,
        )
        .await
        .expect("timeout owner");
    grants
        .state
        .invalidate_restrictions_local(grants.tenant.community());

    let grant = grants.grant(&agent, "admin", grants.group);
    let result = grants.publish(grants.signed(&grant)).await;
    assert!(
        matches!(&result, Err(IngestError::AuthFailed(reason)) if reason.starts_with("restricted: you are timed out")),
        "{}",
        shown(&result),
    );
    grants.store(&grant.retiring(head)).await;
    assert!(!admin_may_place(&grants, &agent).await);
}

/// Plan test 2. An active grant must name a live group in this community on
/// this relay. A retirement needs no live group, so a deleted group's grant
/// can still be retired.
/// Mutation: drop the group check, or apply it to retirements → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_active_grant_needs_a_live_group_on_this_relay() {
    let grants = Grants::new(true).await;
    let agent = grants.enrolled_agent().await;
    let unavailable = "the group is missing, archived, deleted or not a group";

    let missing = grants.signed(&grants.grant(&agent, "use", Uuid::new_v4()));
    assert_refused(grants.publish(missing).await, unavailable);

    let archived = make_group(&grants.state, &grants.tenant, &grants.group_owner, &[]).await;
    archive(&grants, archived, true).await;
    let event = grants.signed(&grants.grant(&agent, "use", archived));
    assert_refused(grants.publish(event).await, unavailable);

    let elsewhere = community(&grants.state, "agent-grants-other").await;
    let foreign = make_group(&grants.state, &elsewhere, &grants.group_owner, &[]).await;
    let event = grants.signed(&grants.grant(&agent, "use", foreign));
    assert_refused(grants.publish(event).await, unavailable);

    let stream = create_channel(&grants.state, &grants.tenant, &grants.group_owner, &[]).await;
    let event = grants.signed(&grants.grant(&agent, "use", stream));
    assert_refused(grants.publish(event).await, unavailable);

    let other_relay = format!(
        "39000:{}:{}",
        Keys::generate().public_key().to_hex(),
        grants.group
    );
    let event = grants.signed(&Grant {
        address: other_relay,
        ..grants.grant(&agent, "use", grants.group)
    });
    assert_refused(
        grants.publish(event).await,
        "a must name a group on this relay",
    );

    let head = grants
        .store(&grants.grant(&agent, "use", grants.group))
        .await;
    let delete = EventBuilder::new(Kind::Custom(9008), "")
        .tags([Tag::parse(["h", &grants.group.to_string()]).expect("h")])
        .sign_with_keys(&grants.group_owner)
        .expect("sign delete");
    let deleted = ingest_event(
        &grants.state,
        &grants.tenant,
        delete,
        http_auth(&grants.group_owner),
    )
    .await
    .expect("delete group");
    assert!(deleted.accepted, "{}", deleted.message);
    grants
        .store(&grants.grant(&agent, "use", grants.group).retiring(head))
        .await;
}

/// Plan test 3. A retirement, an archive and a roster removal each stop the
/// admin group placing the agent. Restoring the group brings placement back
/// only while its grant is still active.
/// Mutation: drop the archived, roster or state predicate from the lookup → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn retire_archive_and_roster_removal_each_revoke_and_restore_needs_an_active_grant() {
    let grants = Grants::new(true).await;
    let (agent, head) = grants.delegated_agent().await;
    assert!(admin_may_place(&grants, &agent).await);

    archive(&grants, grants.group, true).await;
    assert!(
        !admin_may_place(&grants, &agent).await,
        "archive did not revoke"
    );
    archive(&grants, grants.group, false).await;
    assert!(
        admin_may_place(&grants, &agent).await,
        "restore did not bring it back"
    );

    let delegate = Keys::generate();
    assert_invited(&grants, &grants.group_owner, &delegate, grants.group).await;
    let channel = create_channel(&grants.state, &grants.tenant, &delegate, &[]).await;
    assert_invited(&grants, &delegate, &agent, channel).await;
    let removed = remove(&grants, &grants.group_owner, &delegate, grants.group)
        .await
        .expect("remove delegate");
    assert!(removed.accepted, "{}", removed.message);
    let channel = create_channel(&grants.state, &grants.tenant, &delegate, &[]).await;
    assert_invite_refused(&grants, &delegate, &agent, channel).await;

    archive(&grants, grants.group, true).await;
    grants
        .store(&grants.grant(&agent, "admin", grants.group).retiring(head))
        .await;
    archive(&grants, grants.group, false).await;
    assert!(
        !admin_may_place(&grants, &agent).await,
        "restore revived a retired grant"
    );
}

/// Plan test 4. One active admin group at a time: a second is refused until
/// the first is retired, and then the new group places the agent. A deleted
/// group's grant does not count.
/// Mutation: drop `admin_held_elsewhere`, or its deleted-group filter → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn moving_admin_needs_the_old_grant_retired_first() {
    let grants = Grants::new(true).await;
    let (agent, head) = grants.delegated_agent().await;
    let next_owner = Keys::generate();
    let next = make_group(&grants.state, &grants.tenant, &next_owner, &[]).await;
    let early = grants.signed(&grants.grant(&agent, "admin", next));
    assert_refused(
        grants.publish(early).await,
        "another group holds this agent's active admin grant; retire it first",
    );

    grants
        .store(&grants.grant(&agent, "admin", grants.group).retiring(head))
        .await;
    grants.grant_admin(&agent, next).await;
    let channel = create_channel(&grants.state, &grants.tenant, &next_owner, &[]).await;
    assert_invited(&grants, &next_owner, &agent, channel).await;
    assert!(
        !admin_may_place(&grants, &agent).await,
        "the old group kept admin"
    );

    let delete = EventBuilder::new(Kind::Custom(9008), "")
        .tags([Tag::parse(["h", &next.to_string()]).expect("h")])
        .sign_with_keys(&next_owner)
        .expect("sign delete");
    let deleted = ingest_event(
        &grants.state,
        &grants.tenant,
        delete,
        http_auth(&next_owner),
    )
    .await
    .expect("delete group");
    assert!(deleted.accepted, "{}", deleted.message);
    grants.grant_admin(&agent, grants.group).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_archived_group_still_holds_the_agents_admin_grant_slot() {
    let grants = Grants::new(true).await;
    let (agent, _) = grants.delegated_agent().await;
    archive(&grants, grants.group, true).await;
    let next_owner = Keys::generate();
    let next = make_group(&grants.state, &grants.tenant, &next_owner, &[]).await;
    let second = grants.signed(&grants.grant(&agent, "admin", next));

    assert_refused(
        grants.publish(second).await,
        "another group holds this agent's active admin grant; retire it first",
    );
}

/// Plan tests 5 and 5a. Many groups may hold `use`, and `use` gives no
/// placement. Members read an agent's grants by `#p` and a group's by `#a`.
/// Mutation: let the lookup match any role → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn use_grants_stack_and_give_no_placement() {
    let grants = Grants::new(true).await;
    let agent = grants.enrolled_agent().await;
    set_add_policy(&grants, &agent, "owner_only").await;
    let user = Keys::generate();
    let mut stored = Vec::new();
    for _ in 0..2 {
        let group = make_group(&grants.state, &grants.tenant, &user, &[]).await;
        let id = grants.store(&grants.grant(&agent, "use", group)).await;
        let by_group = json!({"kinds": [30181], "#a": [grants.address(group)]});
        let read = req_event_ids(&grants.state, &grants.tenant, &user, by_group).await;
        assert_eq!(read, [id.to_hex()]);
        stored.push(id.to_hex());
    }
    let by_agent = json!({"kinds": [30181], "#p": [agent.public_key().to_hex()]});
    let mut read = req_event_ids(&grants.state, &grants.tenant, &user, by_agent).await;
    read.sort();
    stored.sort();
    assert_eq!(read, stored);

    let channel = create_channel(&grants.state, &grants.tenant, &user, &[]).await;
    assert_invite_refused(&grants, &user, &agent, channel).await;
}

/// Plan test 7. A retirement must name the current grant: a losing
/// same-second retirement, one naming a grant that was re-granted since, and
/// an active grant that loses a same-second tie are refused and not acked as
/// duplicates.
/// Mutation: store retirements unconditionally, or map a refused replace to
/// a duplicate → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retirement_must_name_the_current_grant() {
    let grants = Grants::new(true).await;
    let (agent, first) = grants.delegated_agent().await;
    let winner = grants.signed(&grants.grant(&agent, "admin", grants.group).retiring(first));
    let loser = with_client_tag(&winner, &grants.owner);
    let winner = grants.stored(winner).await;
    assert_refused(
        grants.publish(loser).await,
        "the retirement's e tag does not name the current grant",
    );

    grants.grant_admin(&agent, grants.group).await;
    let stale = grants.signed(&grants.grant(&agent, "admin", grants.group).retiring(winner));
    assert_refused(
        grants.publish(stale).await,
        "the retirement's e tag does not name the current grant",
    );
    assert!(
        admin_may_place(&grants, &agent).await,
        "a stale retirement revoked"
    );

    let tie = grants.signed(&grants.grant(&agent, "admin", grants.group));
    let twin = with_client_tag(&tie, &grants.owner);
    let (kept, lost) = if tie.id < twin.id {
        (tie, twin)
    } else {
        (twin, tie)
    };
    grants.stored(kept).await;
    assert_refused(
        grants.publish(lost).await,
        "the current grant for this agent, role and group is later, \
         or of the same second with a lower id",
    );
}

/// An exact resend gets the first answer even after the group is archived and
/// new grants are disabled. A resend of a replaced grant is refused, not acked.
/// Mutation: run the flag or group check before the resend check, or ack a
/// stored but replaced id as a duplicate → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_exact_resend_is_answered_before_the_flag_and_group_checks() {
    let grants = Grants::new(true).await;
    let agent = grants.enrolled_agent().await;
    let first = grants.signed(&grants.grant(&agent, "admin", grants.group));
    let head = grants.stored(first.clone()).await;

    archive(&grants, grants.group, true).await;
    let off = grants.with_flag(false).await;
    let resend = off.publish(first.clone()).await.expect("resend");
    assert!(
        resend.accepted && resend.message == "duplicate:",
        "{}",
        resend.message
    );

    off.store(&off.grant(&agent, "admin", off.group).retiring(head))
        .await;
    assert_refused(
        off.publish(first).await,
        "this grant was replaced or deleted; publish a new one",
    );
}

/// Retirement is the only way to revoke: a NIP-09 deletion of a grant, by id
/// or by address, is refused and leaves the grant in effect.
/// Mutation: drop kind 30181 from `undeletable_by_request` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_nip09_deletion_never_revokes_a_grant() {
    let grants = Grants::new(true).await;
    let (agent, head) = grants.delegated_agent().await;
    let address = format!(
        "30181:{}:{}:admin:{}",
        grants.owner.public_key().to_hex(),
        agent.public_key().to_hex(),
        grants.group
    );
    for target in [["e", &head.to_hex()], ["a", &address]] {
        let delete = EventBuilder::new(Kind::Custom(5), "")
            .tags([Tag::parse(target).expect("target")])
            .sign_with_keys(&grants.owner)
            .expect("sign deletion");
        let result = ingest_event(
            &grants.state,
            &grants.tenant,
            delete,
            http_auth(&grants.owner),
        )
        .await;
        assert!(
            matches!(&result, Err(IngestError::Rejected(reason)) if reason.contains("not deletable")),
            "{}",
            shown(&result)
        );
    }
    assert!(admin_may_place(&grants, &agent).await, "a deletion revoked");
}

/// An owner who is banned, or who is no longer a relay member of a
/// members-only community, cannot publish a retirement, so their admin grant
/// stops placing the agent.
/// Mutation: drop the ban or admission predicate from the lookup → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_banned_or_removed_owner_s_grant_gives_no_placement() {
    let grants = Grants::new(true).await;
    let (agent, _) = grants.delegated_agent().await;
    let community = grants.tenant.community();
    let pool = grants.state.db.pool();
    let owner = grants.owner.public_key();

    sqlx::query("UPDATE communities SET require_relay_membership = true WHERE id = $1")
        .bind(community.as_uuid())
        .execute(pool)
        .await
        .expect("members only");
    assert!(
        !admin_may_place(&grants, &agent).await,
        "a non-member owner's grant placed"
    );
    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(community.as_uuid())
        .bind(owner.to_hex())
        .execute(pool)
        .await
        .expect("owner joins");
    assert!(admin_may_place(&grants, &agent).await);

    sqlx::query(
        "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
         VALUES ($1, $2, true, $2)",
    )
    .bind(community.as_uuid())
    .bind(owner.to_bytes().as_slice())
    .execute(pool)
    .await
    .expect("ban owner");
    assert!(
        !admin_may_place(&grants, &agent).await,
        "a banned owner's grant placed"
    );
}

/// A delegated add or remove still needs the destination's own ACL, and
/// `nobody` blocks the owner and admin group alike.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn delegation_never_widens_the_destination_acl_or_nobody() {
    let grants = Grants::new(true).await;
    let (agent, _) = grants.delegated_agent().await;
    let delegate = &grants.group_owner;
    let channel_owner = Keys::generate();
    let private = create_channel(
        &grants.state,
        &grants.tenant,
        &channel_owner,
        &[&["visibility", "private"]],
    )
    .await;
    let refusal = invite(&grants, delegate, &agent, private).await;
    assert!(
        matches!(refusal, Err(IngestError::Rejected(_))),
        "{}",
        shown(&refusal)
    );

    let delegate_key = delegate.public_key().to_hex();
    let admin_adds = create_channel(
        &grants.state,
        &grants.tenant,
        &channel_owner,
        &[&["admin_adds", "true"], &["p", &delegate_key]],
    )
    .await;
    let refusal = invite(&grants, delegate, &agent, admin_adds).await;
    assert!(
        matches!(&refusal, Err(IngestError::Rejected(reason)) if reason.contains("only owners and admins")),
        "{}",
        shown(&refusal)
    );

    set_add_policy(&grants, &agent, "nobody").await;
    for signer in [&grants.group_owner, &grants.owner] {
        let channel = create_channel(&grants.state, &grants.tenant, signer, &[]).await;
        let result = invite(&grants, signer, &agent, channel).await;
        assert!(
            matches!(&result, Err(IngestError::Rejected(reason)) if reason.contains("policy:nobody")),
            "{}",
            shown(&result)
        );
    }
}

fn solo_create(signer: &Keys, agent: &Keys, channel: Uuid) -> Event {
    EventBuilder::new(Kind::Custom(9007), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).expect("h"),
            Tag::parse(["name", "Agent chat"]).expect("name"),
            Tag::parse(["channel_type", "stream"]).expect("type"),
            Tag::parse(["visibility", "private"]).expect("visibility"),
            Tag::parse(["t", "buzz.solo"]).expect("solo label"),
            Tag::parse(["p", &agent.public_key().to_hex()]).expect("initial member"),
        ])
        .sign_with_keys(signer)
        .expect("sign channel create")
}

/// Only the owner and the admin group may create a channel with the agent as
/// an initial member.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_owner_and_admin_group_create_a_channel_with_the_agent() {
    let grants = Grants::new(true).await;
    let (state, tenant) = (&grants.state, &grants.tenant);
    let (agent, _) = grants.delegated_agent().await;
    let user = Keys::generate();

    let refused = Uuid::new_v4();
    let result = ingest_event(
        state,
        tenant,
        solo_create(&user, &agent, refused),
        http_auth(&user),
    )
    .await;
    assert!(
        matches!(&result, Err(IngestError::Rejected(reason)) if reason.contains("policy:owner_only")),
        "{}",
        shown(&result)
    );

    for signer in [&grants.group_owner, &grants.owner] {
        let channel = Uuid::new_v4();
        let event = solo_create(signer, &agent, channel);
        let result = ingest_event(state, tenant, event, http_auth(signer))
            .await
            .expect("authorized create");
        assert!(result.accepted, "{}", result.message);
        let member = state
            .db
            .is_member(
                buzz_db::Scope::Channel(tenant.community(), channel),
                agent.public_key().as_bytes(),
            )
            .await
            .expect("read initial membership");
        assert!(member);
    }
}

/// The create write rechecks the admin grant under its own lock, so a grant
/// retired after validation stops the create.
/// Mutation: drop the recheck from `insert_channel_rows` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_create_write_rechecks_the_grant_after_validation() {
    use buzz_db::channel::{ChannelType, ChannelVisibility, NewChannel};

    let grants = Grants::new(true).await;
    let (state, tenant) = (&grants.state, &grants.tenant);
    let (agent, head) = grants.delegated_agent().await;
    let admin = &grants.group_owner;
    let channel = Uuid::new_v4();
    let event = solo_create(admin, &agent, channel);
    crate::handlers::side_effects::validate_admin_event(tenant, 9007, &event, state)
        .await
        .expect("create authorized before the retirement");
    grants
        .store(&grants.grant(&agent, "admin", grants.group).retiring(head))
        .await;

    let scope = buzz_db::Scope::Channel(tenant.community(), channel);
    let result = state
        .db
        .create_channel_with_event(
            scope.clone(),
            NewChannel {
                name: "Agent chat",
                channel_type: ChannelType::Stream,
                visibility: ChannelVisibility::Private,
                description: None,
                created_by: admin.public_key().as_bytes(),
                ttl_seconds: None,
                labels: &["buzz.solo".into()],
                unlisted: false,
                admin_adds: false,
                handle: Default::default(),
                mentionable: false,
                membership_authority: None,
                members: &[agent.public_key().to_bytes().to_vec()],
            },
            &event,
        )
        .await;
    assert!(
        matches!(&result, Err(buzz_db::DbError::AccessDenied(reason)) if reason.contains("policy:owner_only")),
        "{result:?}"
    );
    assert!(matches!(
        state.db.get_channel(scope).await,
        Err(buzz_db::DbError::ChannelNotFound(_))
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_batch_invite_rechecks_the_agents_grant_after_validation() {
    use crate::handlers::side_effects::{persist_put_user, validate_put_user};

    let grants = Grants::new(true).await;
    let (state, tenant, admin) = (&grants.state, &grants.tenant, &grants.group_owner);
    let (agent, head) = grants.delegated_agent().await;
    let person = Keys::generate();
    let channel = create_channel(state, tenant, admin, &[]).await;
    let event = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).expect("h"),
            Tag::parse(["p", &person.public_key().to_hex()]).expect("person"),
            Tag::parse(["p", &agent.public_key().to_hex()]).expect("agent"),
        ])
        .sign_with_keys(admin)
        .expect("sign batch invite");
    let plan = validate_put_user(tenant, &event, state)
        .await
        .expect("batch invite authorized before retirement");
    grants
        .store(&grants.grant(&agent, "admin", grants.group).retiring(head))
        .await;

    let (_, _, message) = persist_put_user(tenant, &event, state, plan, None)
        .await
        .expect("write the person's invite");
    let scope = buzz_db::Scope::Channel(tenant.community(), channel);
    assert!(state
        .db
        .is_member(scope.clone(), person.public_key().as_bytes())
        .await
        .unwrap());
    assert!(
        !state
            .db
            .is_member(scope, agent.public_key().as_bytes())
            .await
            .unwrap(),
        "{message}"
    );
}

/// A member of the admin group may remove the agent from a channel they
/// belong to; a `use` holder and a non-member may not. The removal write
/// rechecks the grant under its own lock.
/// Mutation: drop `delegated_channel_removal` from the removal write → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_admin_group_removes_the_agent_and_the_write_rechecks_the_grant() {
    let grants = Grants::new(true).await;
    let (state, tenant) = (&grants.state, &grants.tenant);
    let (agent, head) = grants.delegated_agent().await;
    let admin = &grants.group_owner;
    let user = Keys::generate();
    let use_group = make_group(state, tenant, &user, &[]).await;
    grants.store(&grants.grant(&agent, "use", use_group)).await;
    let channel = create_channel(state, tenant, &grants.owner, &[]).await;
    assert_invited(&grants, &grants.owner, &agent, channel).await;
    assert_invited(&grants, &grants.owner, &user, channel).await;

    let outsider = remove(&grants, admin, &agent, channel).await;
    assert!(
        matches!(outsider, Err(IngestError::Rejected(_))),
        "{}",
        shown(&outsider)
    );
    let use_only = remove(&grants, &user, &agent, channel).await;
    assert!(
        matches!(use_only, Err(IngestError::Rejected(_))),
        "{}",
        shown(&use_only)
    );

    assert_invited(&grants, &grants.owner, admin, channel).await;
    let event = membership_event(9001, admin, &agent, channel);
    crate::handlers::side_effects::validate_admin_event(tenant, 9001, &event, state)
        .await
        .expect("removal authorized before the retirement");
    grants
        .store(&grants.grant(&agent, "admin", grants.group).retiring(head))
        .await;
    let scope = buzz_db::Scope::Channel(tenant.community(), channel);
    let result = state
        .db
        .remove_member_with_event(scope.clone(), agent.public_key().as_bytes(), &event, None)
        .await;
    assert!(
        matches!(result, Err(buzz_db::DbError::AccessDenied(_))),
        "{result:?}"
    );

    grants
        .store(&grants.grant(&agent, "admin", grants.group))
        .await;
    let removed = remove(&grants, admin, &agent, channel)
        .await
        .expect("remove agent as a non-elevated member");
    assert!(removed.accepted, "{}", removed.message);
    let member = state
        .db
        .is_member(scope, agent.public_key().as_bytes())
        .await
        .expect("read agent membership");
    assert!(!member);
}
