//! Postgres tests for the locks around NIP-OA role grants: a placement holding
//! the admin lookup orders every revocation after it, and two admin grants
//! for different groups cannot both become active.

use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_core::kind::KIND_AGENT_ROLE_GRANT;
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
    Fixture {
        db: Db::from_pool(pool),
        community,
        owner,
        agent,
        actor: key(),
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
        crate::agent_grant::lock_agent_admin_grants(tx, &self.actor, &[self.agent.to_vec()])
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
}

fn fi(issuer: &str, iat: (i64, i32), admitted_at: i64) -> NipFiAdmissionContext<'_> {
    NipFiAdmissionContext {
        issuer,
        iat_secs: iat.0,
        iat_nanos: iat.1,
        admission: NipFiAdmissionTime::Exact(admitted_at, 0),
        admission_owner: None,
    }
}

fn issuer(owner: &[u8; 32]) -> String {
    format!("https://issuer.example.org/{}", hex::encode(owner))
}

async fn disconnect(db: &Db, owner: [u8; 32], revoke_through: Option<i64>, until_secs: i64) {
    let jti = Uuid::new_v4().to_string();
    let claim = NipFiCommandClaim {
        issuer: &issuer(&owner),
        jti: &jti,
        ttl_secs: 60,
        target_pubkey: owner,
        revoke_through,
        until_secs,
        until_nanos: 0,
        active_capacity: 100,
        retained_capacity: 100,
        max_connection_lifetime_secs: 60,
    };
    assert_eq!(
        db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &claim)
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
        disconnect(&db, owner, None, now - 1).await;
    })
    .await;

    sqlx::query("UPDATE nip_fi_disconnects SET retain_until_secs = $2 WHERE issuer = $1")
        .bind(&issuer)
        .bind(now - 1)
        .execute(fixture.db.pool())
        .await
        .expect("expire retention");
    fixture
        .db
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
async fn a_cutoff_fences_only_the_covered_iat_at_placement_and_acceptance() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    let owner = fixture.owner.public_key().to_bytes();
    let issuer = issuer(&owner);
    let now = chrono::Utc::now().timestamp();
    let admission = fi(&issuer, (now - 5, 500_000_000), now - 4);
    let written = fixture.store_fi(group, 1_000, admission).await;
    assert!(matches!(written, GrantWrite::Stored(_)), "{written:?}");

    disconnect(&fixture.db, owner, Some(now - 5), now + 60).await;
    assert!(
        fixture.authorized().await,
        "a cutoff before the fractional iat fenced the grant"
    );
    disconnect(&fixture.db, owner, Some(now - 4), now + 60).await;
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
async fn a_grant_admitted_without_nip_fi_is_never_fenced() {
    let fixture = fixture().await;
    let group = fixture.group().await;
    fixture.grant_admin(group).await;
    let owner = fixture.owner.public_key().to_bytes();
    let now = chrono::Utc::now().timestamp();
    disconnect(&fixture.db, owner, None, now + 60).await;
    assert!(fixture.authorized().await);
    let sweep = fixture
        .db
        .disable_disconnected_grants(
            crate::scheduled_send::deferred_disconnect_modes(false),
            None,
            100,
        )
        .await
        .expect("sweep disconnected grants");
    assert_eq!(sweep.disabled, 0);
    assert!(fixture.authorized().await);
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
