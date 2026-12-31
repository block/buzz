//! Postgres tests for the locks around NIP-OA role grants: a placement holding
//! the admin lookup orders every revocation after it, and two admin grants
//! for different groups cannot both become active.

use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_core::kind::KIND_AGENT_ROLE_GRANT;
use buzz_core::nip_fi::{CommunityPolicy, NipFiMode};
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

use crate::agent_grant::{GrantRefusal, GrantRole, GrantWrite, RoleGrant};
use crate::scheduled_send::{NipFiAdmissionContext, NipFiAdmissionTime};
use crate::{Db, NipFiClaimOutcome, NipFiCommandClaim, NipFiDisconnectMode, Scope};

struct Fixture {
    db: Db,
    community: CommunityId,
    owner: Keys,
    agent: [u8; 32],
    actor: [u8; 32],
    actor_keys: Keys,
}

fn key() -> [u8; 32] {
    Keys::generate().public_key().to_bytes()
}

async fn fixture() -> Fixture {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect");
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("agent-grant-{}.example", id.simple()))
        .execute(&pool)
        .await
        .expect("insert community");
    let community = CommunityId::from_uuid(id);
    let owner = Keys::generate();
    let agent = key();
    for user in [agent, owner.public_key().to_bytes()] {
        crate::user::ensure_user(&pool, community, &user)
            .await
            .expect("user");
    }
    let recorded =
        crate::user::set_agent_owner(&pool, community, &agent, &owner.public_key().to_bytes())
            .await
            .expect("record owner");
    assert!(recorded);
    let actor_keys = Keys::generate();
    Fixture {
        db: Db::from_pool(pool),
        community,
        owner,
        agent,
        actor: actor_keys.public_key().to_bytes(),
        actor_keys,
    }
}

impl Fixture {
    /// A live group with the fixture's actor on its roster.
    async fn group(&self) -> Uuid {
        let id = Uuid::new_v4();
        let creator = key();
        crate::channel::create_channel_with_id(
            &self.db.pool,
            self.community,
            id,
            &format!("g-{}", id.simple()),
            ChannelType::Group,
            ChannelVisibility::Private,
            None,
            &creator,
            None,
            &[],
        )
        .await
        .expect("create group");
        crate::channel_members::add_member(
            &self.db.pool,
            self.community,
            id,
            &self.actor,
            MemberRole::Member,
            Some(&creator),
        )
        .await
        .expect("add actor");
        id
    }

    fn grant<'a>(&'a self, group: Uuid, retires: Option<&'a [u8]>) -> RoleGrant<'a> {
        RoleGrant {
            agent_pubkey: &self.agent,
            role: GrantRole::Admin,
            group_channel_id: group,
            retires,
            nip_fi: None,
        }
    }

    fn sign(&self, grant: &RoleGrant<'_>, created_at: u64) -> nostr::Event {
        let state = if grant.retires.is_some() {
            "retired"
        } else {
            "active"
        };
        let mut tags = vec![
            Tag::parse(["d", &grant.address()]).expect("d"),
            Tag::parse(["p", &hex::encode(grant.agent_pubkey)]).expect("p"),
            Tag::parse(["role", grant.role.as_str()]).expect("role"),
            Tag::parse([
                "a",
                &format!("39000:{}:{}", hex::encode(key()), grant.group_channel_id),
            ])
            .expect("a"),
            Tag::parse(["state", state]).expect("state"),
        ];
        if let Some(retired) = grant.retires {
            tags.push(Tag::parse(["e", &hex::encode(retired)]).expect("e"));
        }
        EventBuilder::new(Kind::Custom(KIND_AGENT_ROLE_GRANT as u16), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(&self.owner)
            .expect("sign grant")
    }

    async fn store(
        db: &Db,
        community: CommunityId,
        event: &nostr::Event,
        grant: RoleGrant<'_>,
    ) -> GrantWrite {
        db.store_agent_role_grant(Scope::Home(community), event, grant)
            .await
            .expect("store grant")
    }

    /// Store an active admin grant for `group` and return its event id.
    async fn grant_admin(&self, group: Uuid) -> [u8; 32] {
        let grant = self.grant(group, None);
        let event = self.sign(&grant, 1_000);
        let written = Self::store(&self.db, self.community, &event, grant).await;
        assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
        event.id.to_bytes()
    }

    /// The agents the lookup authorizes for the actor, on `tx`.
    async fn lookup(&self, tx: &mut crate::CommunityTx) -> bool {
        crate::agent_grant::lock_agent_admin_grants(
            tx,
            &self.actor,
            &[self.agent.to_vec()],
            self.db.nip_fi_community_policy,
        )
        .await
        .expect("lookup")
        .contains(self.agent.as_slice())
    }

    async fn authorized(&self) -> bool {
        let mut tx = self.begin(&self.db.pool).await;
        let authorized = self.lookup(&mut tx).await;
        tx.commit().await.expect("commit");
        authorized
    }

    async fn begin(&self, pool: &PgPool) -> crate::CommunityTx {
        crate::begin_community_write_transaction(
            pool,
            self.community,
            crate::observability::WriterOperation::Authorization,
        )
        .await
        .expect("begin")
    }

    async fn store_fi(
        &self,
        group: Uuid,
        created_at: u64,
        admission: NipFiAdmissionContext<'_>,
    ) -> GrantWrite {
        let grant = self.grant(group, None);
        let event = self.sign(&grant, created_at);
        self.db
            .store_agent_role_grant(
                Scope::Home(self.community),
                &event,
                RoleGrant {
                    nip_fi: Some(admission),
                    ..grant
                },
            )
            .await
            .expect("store a NIP-FI grant")
    }

    /// Record another key as the grant signer's own owner, making the signer an agent.
    async fn enroll_owner_as_agent(&self) {
        let person = key();
        crate::user::ensure_user(&self.db.pool, self.community, &person)
            .await
            .expect("user");
        let enrolled = crate::user::set_agent_owner(
            &self.db.pool,
            self.community,
            &self.owner.public_key().to_bytes(),
            &person,
        )
        .await
        .expect("enroll the signer as an agent");
        assert!(enrolled);
    }

    async fn admitted_event_ids(&self) -> Vec<Vec<u8>> {
        sqlx::query_scalar("SELECT event_id FROM agent_grant_admissions WHERE community_id = $1")
            .bind(self.community.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .expect("read grant admissions")
    }
}

fn fi(issuer: &str, iat: (i64, i32), admitted_at: i64) -> NipFiAdmissionContext<'_> {
    NipFiAdmissionContext {
        issuer,
        iat_secs: iat.0,
        iat_nanos: iat.1,
        admission: NipFiAdmissionTime::Exact(admitted_at, 0),
        admission_owner: None,
        grant_generation: None,
        authority_deadline: None,
    }
}

fn issuer(owner: &[u8; 32]) -> String {
    format!("https://issuer.example.org/{}", hex::encode(owner))
}

async fn disconnect(
    db: &Db,
    mode: NipFiDisconnectMode,
    owner: [u8; 32],
    revoke_through: Option<i64>,
) {
    let jti = Uuid::new_v4().to_string();
    let claim = NipFiCommandClaim {
        issuer: &issuer(&owner),
        jti: &jti,
        ttl_secs: 60,
        target_pubkey: owner,
        revoke_through,
        until_secs: chrono::Utc::now().timestamp() + 60,
        until_nanos: 0,
        active_capacity: 100,
        retained_capacity: 100,
        max_connection_lifetime_secs: 60,
    };
    assert_eq!(
        db.control_plane()
            .claim_nip_fi_disconnect(mode, &claim)
            .await
            .expect("record disconnect"),
        NipFiClaimOutcome::Claimed
    );
}

async fn disconnect_exists(db: &Db, issuer: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM nip_fi_disconnects WHERE issuer = $1)")
        .bind(issuer)
        .fetch_one(db.pool())
        .await
        .expect("check disconnect retention")
}

async fn expire_disconnect(db: &Db, issuer: &str, now: i64) {
    sqlx::query(
        "UPDATE nip_fi_disconnects SET until_secs = $2, retain_until_secs = $2 WHERE issuer = $1",
    )
    .bind(issuer)
    .bind(now - 1)
    .execute(db.pool())
    .await
    .expect("expire retention");
}

/// Run `revoke` on its own connection while a placement transaction holds the
/// lookup's locks. It must wait for the placement to commit, and afterwards
/// the lookup must refuse.
async fn assert_waits_for_placement<F, Fut>(fixture: &Fixture, name: &str, revoke: F)
where
    F: FnOnce(Db) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let mut placement = fixture.begin(&fixture.db.pool).await;
    assert!(fixture.lookup(&mut placement).await);

    let revoking = tokio::spawn(revoke(Db::from_pool(
        crate::test_support::named_pool(name).await,
    )));
    crate::test_support::wait_for_lock_wait(&fixture.db.pool, name).await;
    assert!(
        !revoking.is_finished(),
        "{name} ran before the placement committed"
    );

    placement.commit().await.expect("commit placement");
    revoking.await.expect("revoke task");
    assert!(
        !fixture.authorized().await,
        "{name} left the admin grant usable"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_placement_holding_the_lookup_orders_a_retirement_after_it() {
    let fixture = fixture().await;
    let (community, agent) = (fixture.community, fixture.agent);
    let group = fixture.group().await;
    let head = fixture.grant_admin(group).await;
    let retirement = fixture.sign(&fixture.grant(group, Some(&head)), 1_001);
    assert_waits_for_placement(&fixture, "grant-retire", move |db| async move {
        let grant = RoleGrant {
            agent_pubkey: &agent,
            role: GrantRole::Admin,
            group_channel_id: group,
            retires: Some(&head),
            nip_fi: None,
        };
        let written = Fixture::store(&db, community, &retirement, grant).await;
        assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_placement_holding_the_lookup_orders_an_archive_after_it() {
    let fixture = fixture().await;
    let community = fixture.community;
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    assert_waits_for_placement(&fixture, "grant-archive", move |db| async move {
        db.archive_channel(Scope::Channel(community, group))
            .await
            .expect("archive");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_placement_holding_the_lookup_orders_a_roster_removal_after_it() {
    let fixture = fixture().await;
    let (community, actor) = (fixture.community, fixture.actor);
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    assert_waits_for_placement(&fixture, "grant-roster", move |db| async move {
        db.remove_member(Scope::Channel(community, group), &actor, &actor)
            .await
            .expect("leave roster");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn of_two_concurrent_admin_grants_for_different_groups_one_is_stored() {
    let fixture = fixture().await;
    let groups = [fixture.group().await, fixture.group().await];

    // Hold both groups so the two grants queue, then release them together.
    let mut holder = fixture.begin(&fixture.db.pool).await;
    sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = ANY($2) FOR UPDATE")
        .bind(fixture.community.as_uuid())
        .bind(&groups[..])
        .execute(holder.conn())
        .await
        .expect("hold groups");

    let mut grants = Vec::new();
    for (name, group) in ["grant-a", "grant-b"].into_iter().zip(groups) {
        let event = fixture.sign(&fixture.grant(group, None), 1_000);
        let db = Db::from_pool(crate::test_support::named_pool(name).await);
        let (community, agent) = (fixture.community, fixture.agent);
        grants.push(tokio::spawn(async move {
            let grant = RoleGrant {
                agent_pubkey: &agent,
                role: GrantRole::Admin,
                group_channel_id: group,
                retires: None,
                nip_fi: None,
            };
            Fixture::store(&db, community, &event, grant).await
        }));
        crate::test_support::wait_for_lock_wait(&fixture.db.pool, name).await;
    }
    holder.commit().await.expect("release groups");

    let mut stored = 0;
    let mut refused = Vec::new();
    for grant in grants {
        match grant.await.expect("grant task") {
            GrantWrite::Stored(_) => stored += 1,
            GrantWrite::Refused(refusal) => refused.push(refusal),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(stored, 1);
    assert_eq!(refused, [GrantRefusal::AdminHeldElsewhere]);
}

/// The relay's membership requirement makes the owner need a relay
/// membership, as the community's own members-only setting does.
/// Mutation: drop the `buzz.require_relay_membership` setting from the
/// lookup's admission predicate → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn under_the_relay_membership_requirement_only_a_member_owner_s_grant_places() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    let required = Db::new(&crate::DbConfig {
        database_url: crate::test_support::database_url(),
        require_relay_membership: true,
        ..crate::DbConfig::default()
    })
    .await
    .expect("connect with the requirement");
    let places = async |db: &Db| {
        db.is_agent_admin_delegate(
            Scope::Home(fixture.community),
            &fixture.agent,
            &fixture.actor,
        )
        .await
        .expect("lookup")
    };
    assert!(places(&fixture.db).await, "open community");
    assert!(!places(&required).await, "owner is not a relay member");

    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(fixture.community.as_uuid())
        .bind(fixture.owner.public_key().to_hex())
        .execute(&fixture.db.pool)
        .await
        .expect("owner joins");
    assert!(places(&required).await, "owner is a relay member");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_allowlist_requires_the_grant_owner_when_enabled() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    let required = Db::new(&crate::DbConfig {
        database_url: crate::test_support::database_url(),
        pubkey_allowlist_enabled: true,
        ..crate::DbConfig::default()
    })
    .await
    .expect("connect with the allowlist");
    let places = async |db: &Db| {
        db.is_agent_admin_delegate(
            Scope::Home(fixture.community),
            &fixture.agent,
            &fixture.actor,
        )
        .await
        .expect("placement lookup")
    };
    assert!(places(&fixture.db).await);
    assert!(!places(&required).await);

    sqlx::query("INSERT INTO pubkey_allowlist (community_id, pubkey) VALUES ($1, $2)")
        .bind(fixture.community.as_uuid())
        .bind(fixture.owner.public_key().as_bytes().as_slice())
        .execute(&fixture.db.pool)
        .await
        .expect("allow the owner");
    assert!(places(&required).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_whole_key_disconnect_orders_placement_and_stays_effective_after_pruning() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    let owner = fixture.owner.public_key().to_bytes();
    let issuer = issuer(&owner);
    let now = chrono::Utc::now().timestamp();
    let written = fixture
        .store_fi(group, 1_000, fi(&issuer, (now - 5, 0), now - 4))
        .await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");

    assert_waits_for_placement(&fixture, "grant-disconnect", move |db| async move {
        disconnect(&db, NipFiDisconnectMode::Enforce, owner, None).await;
    })
    .await;

    expire_disconnect(&fixture.db, &issuer, now).await;
    fixture
        .db
        .control_plane()
        .prune_expired_nip_fi_disconnects(100)
        .await
        .expect("prune");
    assert!(
        disconnect_exists(&fixture.db, &issuer).await,
        "sweep has not disabled the grant"
    );
    let sweep = fixture
        .db
        .disable_disconnected_grants(
            crate::scheduled_send::deferred_disconnect_modes(false),
            None,
            100,
        )
        .await
        .expect("sweep disconnected grants");
    assert_eq!(sweep.disabled, 1);
    fixture
        .db
        .control_plane()
        .prune_expired_nip_fi_disconnects(100)
        .await
        .expect("prune swept disconnect");
    assert!(!disconnect_exists(&fixture.db, &issuer).await);
    assert!(!fixture.authorized().await, "pruning reactivated the grant");

    let fresh = chrono::Utc::now().timestamp() + 1;
    let written = fixture
        .store_fi(group, 1_001, fi(&issuer, (fresh, 0), fresh))
        .await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    assert!(fixture.authorized().await, "the new grant should place");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_pruner_that_ignores_shadow_keeps_a_shadow_fence_for_an_enabled_grant() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    let owner = fixture.owner.public_key().to_bytes();
    let issuer = issuer(&owner);
    let now = chrono::Utc::now().timestamp();
    let written = fixture
        .store_fi(group, 1_000, fi(&issuer, (now - 5, 0), now - 4))
        .await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    disconnect(&fixture.db, NipFiDisconnectMode::Shadow, owner, None).await;
    expire_disconnect(&fixture.db, &issuer, now).await;

    let pruner = Db::new(&crate::DbConfig {
        database_url: crate::test_support::database_url(),
        nip_fi_accept_shadow_disconnects: false,
        ..crate::DbConfig::default()
    })
    .await
    .expect("connect a pruner that ignores shadow disconnects");
    assert_eq!(
        pruner
            .control_plane()
            .prune_expired_nip_fi_disconnects(100)
            .await
            .unwrap(),
        0
    );
    assert!(disconnect_exists(&pruner, &issuer).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_cutoff_fences_only_the_covered_iat_at_placement_and_acceptance() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    let owner = fixture.owner.public_key().to_bytes();
    let issuer = issuer(&owner);
    let now = chrono::Utc::now().timestamp();
    let admission = fi(&issuer, (now - 5, 500_000_000), now - 4);
    let written = fixture.store_fi(group, 1_000, admission).await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");

    disconnect(
        &fixture.db,
        NipFiDisconnectMode::Enforce,
        owner,
        Some(now - 5),
    )
    .await;
    assert!(
        fixture.authorized().await,
        "a cutoff before the fractional iat fenced the grant"
    );
    disconnect(
        &fixture.db,
        NipFiDisconnectMode::Enforce,
        owner,
        Some(now - 4),
    )
    .await;
    assert!(
        !fixture.authorized().await,
        "a cutoff after the iat failed to fence"
    );

    let replacement = fixture.store_fi(group, 1_001, admission).await;
    assert!(
        matches!(replacement, GrantWrite::Refused(GrantRefusal::Disconnected)),
        "{replacement:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn enforcing_nip_fi_requires_a_new_admitted_admin_grant() {
    let mut fixture = fixture().await;
    fixture.db = Db::new(&crate::DbConfig {
        database_url: crate::test_support::database_url(),
        nip_fi_community_policy: CommunityPolicy {
            mode: NipFiMode::Shadow,
            enforce_percent: 0,
        },
        ..crate::DbConfig::default()
    })
    .await
    .expect("connect in shadow mode");
    let group = fixture.group().await;
    let head = fixture.grant_admin(group).await;
    assert!(fixture.authorized().await);
    fixture.db.nip_fi_community_policy.enforce_percent = 100;
    assert!(
        !fixture.authorized().await,
        "the rollout cohort enforces NIP-FI"
    );
    fixture.db.nip_fi_community_policy.enforce_percent = 0;

    sqlx::query("UPDATE communities SET requires_nip_fi = true WHERE id = $1")
        .bind(fixture.community.as_uuid())
        .execute(fixture.db.pool())
        .await
        .expect("require NIP-FI");
    let places = fixture
        .db
        .is_agent_admin_delegate(
            Scope::Home(fixture.community),
            &fixture.agent,
            &fixture.actor,
        )
        .await
        .expect("preview agent placement");
    assert!(!places, "the existing grant has no admission");

    let retirement = fixture.grant(group, Some(&head));
    let event = fixture.sign(&retirement, 1_001);
    let written = Fixture::store(&fixture.db, fixture.community, &event, retirement).await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");

    let now = chrono::Utc::now().timestamp();
    let issuer = issuer(&fixture.owner.public_key().to_bytes());
    let written = fixture
        .store_fi(group, 1_002, fi(&issuer, (now, 0), now))
        .await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    assert!(fixture.authorized().await);
    fixture.db.nip_fi_community_policy.mode = NipFiMode::DenyProtected;
    assert!(
        !fixture.authorized().await,
        "deny-protected rejects even an admitted grant"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_use_grant_checks_its_admission_without_retaining_it() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    let owner = fixture.owner.public_key().to_bytes();
    let issuer = issuer(&owner);
    let now = chrono::Utc::now().timestamp();
    let admission = fi(&issuer, (now - 5, 0), now - 4);
    let admin = fixture.store_fi(group, 1_000, admission).await;
    let GrantWrite::Stored(admin) = admin else {
        panic!("{admin:?}")
    };
    let grant = RoleGrant {
        role: GrantRole::Use,
        nip_fi: Some(admission),
        ..fixture.grant(group, None)
    };
    let event = fixture.sign(&grant, 1_001);
    let written = Fixture::store(&fixture.db, fixture.community, &event, grant).await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    let admin_id = admin.event.id.to_bytes();
    assert_eq!(fixture.admitted_event_ids().await, [admin_id.to_vec()]);

    // An earlier relay could have left admission metadata at the use address.
    sqlx::query(
        "INSERT INTO agent_grant_admissions \
            (community_id, event_id, owner, d_tag, issuer, iat_secs, iat_nanos, admitted_at_secs, admitted_at_nanos) \
         SELECT community_id, $3, owner, $4, issuer, iat_secs, iat_nanos, admitted_at_secs, admitted_at_nanos \
         FROM agent_grant_admissions WHERE community_id = $1 AND event_id = $2",
    )
    .bind(fixture.community.as_uuid())
    .bind(admin_id.as_slice())
    .bind(event.id.as_bytes().as_slice())
    .bind(grant.address())
    .execute(fixture.db.pool())
    .await
    .expect("seed the old use admission");
    let newer = fixture.sign(&grant, 1_002);
    let written = Fixture::store(&fixture.db, fixture.community, &newer, grant).await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    assert_eq!(fixture.admitted_event_ids().await, [admin_id.to_vec()]);

    disconnect(&fixture.db, NipFiDisconnectMode::Enforce, owner, None).await;
    let newer = fixture.sign(&grant, 1_003);
    let refused = Fixture::store(&fixture.db, fixture.community, &newer, grant).await;
    assert!(
        matches!(refused, GrantWrite::Refused(GrantRefusal::Disconnected)),
        "{refused:?}"
    );

    let retirement = fixture.grant(group, Some(&admin_id));
    let event = fixture.sign(&retirement, 1_004);
    let written = Fixture::store(&fixture.db, fixture.community, &event, retirement).await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    assert!(fixture.admitted_event_ids().await.is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn user_content_deletion_removes_the_owners_grant_admissions() {
    use crate::user_deletion::{content_batches::ContentBatchOptions, ExecutionMode};

    let fixture = fixture().await;
    let group = fixture.group().await;
    let owner = fixture.owner.public_key();
    let issuer = issuer(&owner.to_bytes());
    let now = chrono::Utc::now().timestamp();
    let written = fixture
        .store_fi(group, now as u64, fi(&issuer, (now, 0), now))
        .await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
    assert_eq!(fixture.admitted_event_ids().await.len(), 1);

    fixture
        .db
        .user_deletion_store()
        .run_message_batches(
            &ContentBatchOptions {
                community: *fixture.community.as_uuid(),
                pubkey: owner.to_hex(),
                relay_pubkey: None,
                batch_size: 10,
                max_items: 100,
            },
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("delete the owner's content");
    assert!(fixture.admitted_event_ids().await.is_empty());
}

/// Only an owner, admin or member of the admin group's roster places the
/// agent. A guest or writer there holds none of the group's authority.
/// Mutation: drop the roster role filter → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_guest_or_writer_on_the_admin_group_s_roster_cannot_place() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    assert!(fixture.authorized().await, "member places");

    for role in ["guest", "writer"] {
        sqlx::query(
            "UPDATE channel_members SET role = $4::member_role \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(fixture.community.as_uuid())
        .bind(group)
        .bind(fixture.actor.as_slice())
        .bind(role)
        .execute(&fixture.db.pool)
        .await
        .expect("change the actor's role");
        assert!(!fixture.authorized().await, "a {role} placed the agent");
    }
}

/// An agent cannot sign an active grant, whether its NIP-FI admission names
/// another owner or the relay records the signer as an agent. Its retirement
/// still stores, so revocation always works.
/// Mutation: drop either write check → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agent_signer_cannot_grant_but_can_retire() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    let head = fixture.grant_admin(group).await;
    let issuer = issuer(&fixture.owner.public_key().to_bytes());
    let now = chrono::Utc::now().timestamp();
    let owned_admission = NipFiAdmissionContext {
        admission_owner: Some(key()),
        ..fi(&issuer, (now, 0), now)
    };
    let written = fixture.store_fi(group, 1_001, owned_admission).await;
    assert!(
        matches!(written, GrantWrite::Refused(GrantRefusal::SignerIsAgent)),
        "{written:?}"
    );

    fixture.enroll_owner_as_agent().await;
    let grant = fixture.grant(group, None);
    let event = fixture.sign(&grant, 1_002);
    let written = Fixture::store(&fixture.db, fixture.community, &event, grant).await;
    assert!(
        matches!(written, GrantWrite::Refused(GrantRefusal::SignerIsAgent)),
        "{written:?}"
    );

    let retirement = fixture.grant(group, Some(&head));
    let event = fixture.sign(&retirement, 1_003);
    let written = Fixture::store(&fixture.db, fixture.community, &event, retirement).await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");
}

/// A grant stored while its signer was a person stops placing once the
/// signer is enrolled as an agent.
/// Mutation: drop the signer clause from the placement lookup → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_grant_stops_placing_once_its_signer_becomes_an_agent() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    assert!(fixture.authorized().await);

    fixture.enroll_owner_as_agent().await;
    assert!(!fixture.authorized().await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_admin_delegate_cannot_remove_an_owner_role_agent() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    assert!(fixture.authorized().await);
    let channel = Uuid::new_v4();
    crate::channel::create_channel_with_id(
        &fixture.db.pool,
        fixture.community,
        channel,
        &format!("c-{}", channel.simple()),
        ChannelType::Stream,
        ChannelVisibility::Private,
        None,
        &fixture.agent,
        None,
        &[],
    )
    .await
    .expect("agent creates channel");
    crate::channel_members::add_member(
        &fixture.db.pool,
        fixture.community,
        channel,
        &fixture.actor,
        MemberRole::Member,
        Some(&fixture.agent),
    )
    .await
    .expect("add delegate");
    let removal = EventBuilder::new(Kind::Custom(9001), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).expect("h"),
            Tag::parse(["p", &hex::encode(fixture.agent)]).expect("p"),
        ])
        .sign_with_keys(&fixture.actor_keys)
        .expect("sign removal");
    let err = fixture
        .db
        .remove_member_with_event(
            Scope::Channel(fixture.community, channel),
            &fixture.agent,
            &removal,
            None,
        )
        .await
        .expect_err("a delegate may not remove an owner");
    assert!(matches!(err, crate::DbError::AccessDenied(_)), "{err:?}");
    assert_eq!(
        crate::channel_members::get_member_role(
            &fixture.db.pool,
            fixture.community,
            channel,
            &fixture.agent
        )
        .await
        .expect("role")
        .as_deref(),
        Some("owner")
    );
}

/// A virtual-issuer `kind:30181` admin grant captures `virtual_grant_generation`,
/// stops placing immediately upon key removal or allowlist disablement, is not
/// revived by a regrant, is swept durably by `disable_ungranted_grants`, and
/// refuses acceptance once `authority_deadline` has passed on the storage clock.
/// Mutations: omitting `virtual_grant_generation` in `admission::replace` or
/// `lock_and_find_disabled` leaves `authorized()` true after removal/regrant;
/// omitting `is_authority_expired` in `GrantAdmission::is_fenced` stores an
/// expired-deadline grant.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn virtual_agent_grant_fenced_on_removal_disable_regrant_and_authority_expiry() {
    use crate::nip_fi_virtual::NipFiAllowlistMutation;
    use crate::Scope;

    let fixture = fixture().await;
    let group = fixture.group().await;
    let scope = Scope::Home(fixture.community);
    let host: String = sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
        .bind(fixture.community.as_uuid())
        .fetch_one(fixture.db.pool())
        .await
        .expect("community host");
    let relay_keys = Keys::generate();
    assert!(
        fixture
            .db
            .add_relay_member(
                scope.clone(),
                &fixture.owner.public_key().to_hex(),
                "owner",
                None,
                &relay_keys,
            )
            .await
            .expect("add owner")
            .outcome
    );
    fixture
        .db
        .set_nip_fi_allowlist_enabled(scope.clone(), &host, true)
        .await
        .expect("enable allowlist")
        .expect("active");

    let now_u64 = chrono::Utc::now().timestamp() as u64;
    let owner_bytes = fixture.owner.public_key().to_bytes();
    let edit = |cmd: u8, add: bool| {
        let db = fixture.db.clone();
        let scope = scope.clone();
        async move {
            let (_, outcome) = db
                .mutate_nip_fi_allowlist(
                    scope.clone(),
                    &owner_bytes,
                    &owner_bytes,
                    &[cmd; 32],
                    now_u64,
                    add,
                )
                .await
                .expect("allowlist edit");
            assert!(matches!(outcome, NipFiAllowlistMutation::Applied { .. }));
            db.nip_fi_virtual_grant(scope, &owner_bytes)
                .await
                .expect("read grant")
        }
    };

    let g1 = edit(1, true).await.expect("initial virtual grant");
    let virt_issuer = format!("{}https://{host}", buzz_core::nip_fi::VIRTUAL_ISSUER_PREFIX);
    let storage_now = fixture.db.storage_clock_now().await.expect("storage clock");
    let vfi = |gen_id: i64, deadline: Option<(i64, i32)>| NipFiAdmissionContext {
        issuer: &virt_issuer,
        iat_secs: storage_now.0 - 10,
        iat_nanos: 0,
        admission: NipFiAdmissionTime::Exact(storage_now.0, storage_now.1),
        admission_owner: None,
        grant_generation: Some(gen_id),
        authority_deadline: deadline,
    };

    // Expired authority_deadline is refused at acceptance even while g1 is active.
    let expired_write = fixture
        .store_fi(group, 1_000, vfi(g1, Some((storage_now.0, 0))))
        .await;
    assert!(
        matches!(
            expired_write,
            GrantWrite::Refused(GrantRefusal::Disconnected)
        ),
        "expired authority_deadline must refuse acceptance: {expired_write:?}"
    );

    // Fresh virtual admission stores and authorizes agent placement.
    let stored = fixture
        .store_fi(group, 1_001, vfi(g1, Some((storage_now.0 + 300, 0))))
        .await;
    assert!(matches!(stored, GrantWrite::Stored(_)), "{stored:?}");
    assert!(fixture.authorized().await, "active g1 grant authorizes");

    // Removing owner immediately fences placement and acceptance under g1.
    assert_eq!(edit(2, false).await, None);
    assert!(
        !fixture.authorized().await,
        "removed virtual grant must stop placing immediately"
    );
    let stale_write = fixture
        .store_fi(group, 1_002, vfi(g1, Some((storage_now.0 + 300, 0))))
        .await;
    assert!(
        matches!(stale_write, GrantWrite::Refused(GrantRefusal::Disconnected)),
        "retired g1 must refuse acceptance: {stale_write:?}"
    );

    // Regranting allocates g2 != g1 and does NOT revive the g1 admin grant.
    let g2 = edit(3, true).await.expect("regrant");
    assert_ne!(g2, g1);
    assert!(
        !fixture.authorized().await,
        "regrant must not revive an admin grant admitted under retired g1"
    );

    // Sweep durably disables the retired g1 admission row.
    let (disabled, drained) = fixture
        .db
        .disable_ungranted_grants(100)
        .await
        .expect("sweep ungranted grants");
    assert_eq!((disabled, drained), (1, true));

    // Re-admitting under g2 restores authorization; disabling the community fences & sweeps it.
    let renewed = fixture
        .store_fi(group, 1_003, vfi(g2, Some((storage_now.0 + 300, 0))))
        .await;
    assert!(matches!(renewed, GrantWrite::Stored(_)), "{renewed:?}");
    assert!(fixture.authorized().await, "renewed g2 grant authorizes");

    fixture
        .db
        .set_nip_fi_allowlist_enabled(scope.clone(), &host, false)
        .await
        .expect("disable allowlist")
        .expect("active");
    assert!(
        !fixture.authorized().await,
        "disabling allowlist must stop placing immediately"
    );
    let (disabled2, drained2) = fixture
        .db
        .disable_ungranted_grants(100)
        .await
        .expect("sweep after disable");
    assert_eq!((disabled2, drained2), (1, true));
}
