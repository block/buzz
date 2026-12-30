//! Signed Git grant commands (`kind:9062`) through real ingest: who may
//! issue and revoke, what they cover, and how they order against a land.
use super::group_state_postgres_tests::{community, create_channel, state};
use super::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
use crate::api::git::authority::credited_role;
use buzz_auth::Scope;
use buzz_core::channel::MemberRole;
use buzz_core::governance::{
    grant_command_builder, revoke_command_builder, GrantAction, GrantScope, RepoCoordinate,
};
use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use std::sync::Arc;
use uuid::Uuid;

type State = Arc<crate::state::AppState>;

struct F {
    state: State,
    tenant: TenantContext,
    owner: Keys,
    agent: Keys,
    channel: Uuid,
    repo: RepoCoordinate,
}

/// A repository announced into `channel`, which `by` owns.
async fn repo(state: &State, tenant: &TenantContext, by: &Keys, channel: Uuid) -> RepoCoordinate {
    let repo = RepoCoordinate {
        owner: by.public_key().to_hex(),
        name: format!("grants-{}", Uuid::new_v4().simple()),
    };
    buzz_db::git_repo::reserve_repo_name(
        state.db.pool(),
        tenant.community(),
        &repo.name,
        &repo.owner,
    )
    .await
    .unwrap();
    let announcement = EventBuilder::new(Kind::Custom(30617), "")
        .tags([
            Tag::parse(["d", &repo.name]).unwrap(),
            Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
        ])
        .sign_with_keys(by)
        .unwrap();
    state
        .db
        .insert_event(
            buzz_db::Scope::Channel(tenant.community(), channel),
            &announcement,
        )
        .await
        .unwrap();
    repo
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn grant_list_limits_visible_rows_after_filtering_wildcards() {
    let f = F::new().await;
    let community = f.tenant.community();
    // Newer invisible wildcard rows must not displace the visible repository grants.
    sqlx::query("INSERT INTO git_grants
        (community_id, grant_event_id, owner_pubkey, agent_pubkey, repo_owner, repo_id, level, created_at)
        SELECT $1, lpad(n::text,64,'0'), $2, $2, CASE WHEN n <= 203 THEN $3::text END,
               CASE WHEN n <= 203 THEN $4::text END, 'read', to_timestamp(n)
        FROM generate_series(1,405) n")
        .bind(community.as_uuid()).bind(f.agent.public_key().to_bytes().to_vec())
        .bind(&f.repo.owner).bind(&f.repo.name).execute(f.state.db.pool()).await.unwrap();
    let mut tx = f
        .state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
        .await
        .unwrap();
    let rows = buzz_db::git_grants::list(&mut tx, &f.repo, f.owner.public_key().as_bytes(), true)
        .await
        .unwrap();
    assert_eq!(rows.len(), 201);
    assert_eq!(rows.first().unwrap().id, format!("{:064}", 203));
    assert_eq!(rows.last().unwrap().id, format!("{:064}", 3));
}

impl F {
    /// An owner who owns a repository's channel and has recorded an agent.
    async fn new() -> Self {
        let state = state().await;
        let tenant = community(&state, "git-grants").await;
        let owner = Keys::generate();
        let channel = create_channel(&state, &tenant, &owner, &[]).await;
        let repo = repo(&state, &tenant, &owner, channel).await;
        let f = Self {
            state,
            tenant,
            owner,
            agent: Keys::generate(),
            channel,
            repo,
        };
        f.link(&f.agent, Some(&f.owner)).await;
        f
    }

    async fn link(&self, agent: &Keys, owner: Option<&Keys>) {
        sqlx::query(
            "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3) \
             ON CONFLICT (community_id, pubkey) DO UPDATE SET agent_owner_pubkey = EXCLUDED.agent_owner_pubkey",
        )
        .bind(self.tenant.community().as_uuid())
        .bind(agent.public_key().as_bytes().as_slice())
        .bind(owner.map(|o| o.public_key().as_bytes().to_vec()))
        .execute(self.state.db.pool())
        .await
        .unwrap();
    }

    async fn recorded_owner(&self, agent: &Keys) -> Option<Vec<u8>> {
        sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(self.tenant.community().as_uuid())
        .bind(agent.public_key().as_bytes().as_slice())
        .fetch_optional(self.state.db.pool())
        .await
        .unwrap()
        .flatten()
    }

    /// Set `key`'s role in `channel` (`None`: not a member).
    async fn role(&self, channel: Uuid, key: &Keys, role: Option<&str>) {
        let pool = self.state.db.pool();
        sqlx::query(
            "DELETE FROM channel_members WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3",
        )
        .bind(self.tenant.community().as_uuid())
        .bind(channel)
        .bind(key.public_key().as_bytes().as_slice())
        .execute(pool)
        .await
        .unwrap();
        if let Some(role) = role {
            sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) VALUES ($1,$2,$3,$4::member_role)")
                .bind(self.tenant.community().as_uuid()).bind(channel)
                .bind(key.public_key().as_bytes().as_slice()).bind(role)
                .execute(pool).await.unwrap();
        }
    }

    fn scope(&self) -> GrantScope {
        GrantScope::Repo(self.repo.clone())
    }

    fn grant_event(
        &self,
        by: &Keys,
        agent: &Keys,
        scope: &GrantScope,
        level: GrantAction,
        expires_in: Option<u64>,
    ) -> nostr::Event {
        let at = expires_in.map(|s| Timestamp::now().as_secs() + s);
        grant_command_builder(
            *self.tenant.community().as_uuid(),
            scope,
            &agent.public_key(),
            level,
            at,
        )
        .unwrap()
        .sign_with_keys(by)
        .unwrap()
    }

    fn revoke_event(&self, by: &Keys, scope: &GrantScope, id: &str) -> nostr::Event {
        revoke_command_builder(*self.tenant.community().as_uuid(), scope, id)
            .unwrap()
            .sign_with_keys(by)
            .unwrap()
    }

    async fn submit(&self, event: &nostr::Event) -> Result<(), IngestError> {
        let auth = IngestAuth::Http {
            pubkey: event.pubkey,
            scopes: vec![Scope::ReposWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        ingest_event(&self.state, &self.tenant, event.clone(), auth)
            .await
            .map(|_| ())
    }

    /// Grant as `by` and return the grant's ID.
    async fn grant(&self, by: &Keys, scope: &GrantScope, level: GrantAction) -> String {
        let event = self.grant_event(by, &self.agent, scope, level, Some(600));
        self.submit(&event).await.expect("grant accepted");
        event.id.to_hex()
    }

    /// The agent's credited role in `repo`, bound to `channel`.
    async fn credited(&self, channel: Uuid, repo: &RepoCoordinate) -> Option<MemberRole> {
        credited_role(
            &self.state.db,
            self.tenant.community(),
            channel,
            repo,
            self.agent.public_key().as_bytes(),
            !self.state.config.require_relay_membership,
        )
        .await
        .unwrap()
        .ok()
    }

    async fn audit(&self, op: &str) -> Vec<serde_json::Value> {
        sqlx::query_scalar(
            "SELECT detail FROM audit_log WHERE community_id = $1 \
             AND action = 'git_grant_changed' AND detail->>'op' = $2 ORDER BY seq",
        )
        .bind(self.tenant.community().as_uuid())
        .bind(op)
        .fetch_all(self.state.db.pool())
        .await
        .unwrap()
    }
}

fn denied(result: Result<(), IngestError>, why: &str) {
    assert!(
        matches!(result, Err(IngestError::AuthFailed(_))),
        "{why}: {result:?}"
    );
}

fn rejected(result: Result<(), IngestError>, why: &str) {
    assert!(
        matches!(result, Err(IngestError::Rejected(_))),
        "{why}: {result:?}"
    );
}

/// Only an agent's recorded owner, unowned, admitted, and holding the level
/// in the repository, may grant it; a grant never records an owner. A
/// replay changes nothing, and a stale command is refused.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn only_the_recorded_owner_grants_within_its_role() {
    let f = F::new().await;
    let scope = f.scope();
    // The creator is the channel's owner. An unrecorded key is refused, and
    // the refusal records no owner for it.
    let stranger = Keys::generate();
    let unowned = f.grant_event(&f.owner, &stranger, &scope, GrantAction::Push, Some(600));
    denied(f.submit(&unowned).await, "unrecorded agent");
    assert_eq!(
        f.recorded_owner(&stranger).await,
        None,
        "grant minted an owner"
    );
    // Another owner's agent is refused, and its owner stays.
    let other = Keys::generate();
    f.role(f.channel, &other, Some("admin")).await;
    denied(
        f.submit(&f.grant_event(&other, &f.agent, &scope, GrantAction::Push, Some(600)))
            .await,
        "another owner's agent",
    );
    assert_eq!(
        f.recorded_owner(&f.agent).await,
        Some(f.owner.public_key().as_bytes().to_vec())
    );
    // An owned key cannot delegate onward.
    let sub = Keys::generate();
    f.link(&sub, Some(&f.agent)).await;
    f.role(f.channel, &f.agent, Some("admin")).await;
    let onward = grant_command_builder(
        *f.tenant.community().as_uuid(),
        &scope,
        &sub.public_key(),
        GrantAction::Read,
        Some(Timestamp::now().as_secs() + 600),
    )
    .unwrap()
    .sign_with_keys(&f.agent)
    .unwrap();
    denied(f.submit(&onward).await, "owned issuer");
    f.role(f.channel, &f.agent, None).await;
    // The issuer's role must cover the level in the repository.
    for (role, read, push, manage) in [
        (None, false, false, false),
        (Some("guest"), true, false, false),
        (Some("member"), true, true, false),
        (Some("admin"), true, true, true),
    ] {
        f.role(f.channel, &f.owner, role).await;
        for (level, allowed) in [
            (GrantAction::Read, read),
            (GrantAction::Push, push),
            (GrantAction::Manage, manage),
        ] {
            let result = f
                .submit(&f.grant_event(&f.owner, &f.agent, &scope, level, Some(600)))
                .await;
            assert_eq!(
                result.is_ok(),
                allowed,
                "{role:?} grants {level:?}: {result:?}"
            );
        }
    }
    // A wildcard's level is a ceiling, so any admitted owner may issue it.
    f.role(f.channel, &f.owner, None).await;
    f.submit(&f.grant_event(
        &f.owner,
        &f.agent,
        &GrantScope::Community,
        GrantAction::Manage,
        None,
    ))
    .await
    .expect("wildcard grant");
    // A replay is accepted once: one row, one audit entry.
    f.role(f.channel, &f.owner, Some("admin")).await;
    // (An identical command in the same second is the same event.)
    let event = f.grant_event(&f.owner, &f.agent, &scope, GrantAction::Push, Some(599));
    f.submit(&event).await.unwrap();
    let audits = f.audit("grant").await.len();
    f.submit(&event).await.expect("replay");
    assert_eq!(f.audit("grant").await.len(), audits, "replay audited twice");
    let detail = f.audit("grant").await.pop().unwrap();
    assert_eq!(detail["grant_id"], event.id.to_hex());
    assert_eq!(detail["agent"], f.agent.public_key().to_hex());
    assert_eq!(detail["level"], "push");
    assert_eq!(detail["scope"], f.repo.to_string());
    // A stale command is refused.
    let stale = grant_command_builder(
        *f.tenant.community().as_uuid(),
        &scope,
        &f.agent.public_key(),
        GrantAction::Read,
        None,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(Timestamp::now().as_secs() - 121))
    .sign_with_keys(&f.owner)
    .unwrap();
    rejected(f.submit(&stale).await, "stale grant");
}

/// Under a floor, a grant must end within its cap; without one, a grant may
/// be unbounded. The same stored unbounded grant counts until a floor is
/// installed, and stops counting the moment it is.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn the_floor_caps_a_grant_at_issuance() {
    let mut f = F::new().await;
    super::governance_postgres_tests::use_empty_git_store(&mut f.state).await;
    let scope = f.scope();
    f.role(f.channel, &f.owner, Some("admin")).await;
    f.submit(&f.grant_event(&f.owner, &f.agent, &scope, GrantAction::Push, None))
        .await
        .expect("unbounded without a floor");
    assert_eq!(
        f.credited(f.channel, &f.repo).await,
        Some(MemberRole::Member),
        "an unbounded grant counts with no floor"
    );
    community_admin(&f, &f.owner).await;
    let floor = buzz_core::governance::command_builder(
        *f.tenant.community().as_uuid(),
        &buzz_core::governance::DocumentId::Floor,
        &buzz_core::governance::ExpectedHead::Absent,
        r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{},"max_grant_seconds":600}}"#,
    )
    .unwrap()
    .sign_with_keys(&f.owner)
    .unwrap();
    f.submit(&floor).await.expect("floor");
    assert_eq!(
        f.credited(f.channel, &f.repo).await,
        None,
        "the same unbounded grant stops counting under a floor"
    );
    for (expires_in, ok) in [(None, false), (Some(660), false), (Some(590), true)] {
        let result = f
            .submit(&f.grant_event(&f.owner, &f.agent, &scope, GrantAction::Read, expires_in))
            .await;
        assert_eq!(result.is_ok(), ok, "{expires_in:?}: {result:?}");
    }
}

async fn community_admin(f: &F, key: &Keys) {
    sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'admin') ON CONFLICT (community_id,pubkey) DO UPDATE SET role='admin'")
        .bind(f.tenant.community().as_uuid())
        .bind(key.public_key().to_hex())
        .execute(f.state.db.pool())
        .await
        .unwrap();
}

/// The issuer always may revoke. Otherwise a repository grant takes an
/// unowned direct admin of that repository, and a wildcard a community
/// admin. A revoke names its grant's scope; once revoked, a second revoke
/// conflicts, and a replay changes nothing.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn revocation_follows_the_grants_scope() {
    let f = F::new().await;
    f.role(f.channel, &f.owner, Some("admin")).await;
    let scope = f.scope();
    let all = GrantScope::Community;
    let repo_grant = f.grant(&f.owner, &scope, GrantAction::Push).await;
    let wildcard = f.grant(&f.owner, &all, GrantAction::Push).await;
    // The scope must match the grant's.
    denied(
        f.submit(&f.revoke_event(&f.owner, &all, &repo_grant)).await,
        "repo grant named as a wildcard",
    );
    denied(
        f.submit(&f.revoke_event(&f.owner, &scope, &wildcard)).await,
        "wildcard named as a repo grant",
    );
    // A channel member, or a community admin, cannot revoke a repo grant.
    let member = Keys::generate();
    f.role(f.channel, &member, Some("member")).await;
    community_admin(&f, &member).await;
    denied(
        f.submit(&f.revoke_event(&member, &scope, &repo_grant))
            .await,
        "member revokes a repo grant",
    );
    // A repo admin cannot revoke a wildcard; a community admin can.
    let repo_admin = Keys::generate();
    f.role(f.channel, &repo_admin, Some("admin")).await;
    denied(
        f.submit(&f.revoke_event(&repo_admin, &all, &wildcard))
            .await,
        "repo admin revokes a wildcard",
    );
    // An owned repo admin cannot revoke either.
    let owned_admin = Keys::generate();
    f.link(&owned_admin, Some(&f.owner)).await;
    f.role(f.channel, &owned_admin, Some("admin")).await;
    denied(
        f.submit(&f.revoke_event(&owned_admin, &scope, &repo_grant))
            .await,
        "owned admin revokes",
    );
    let revoke = f.revoke_event(&repo_admin, &scope, &repo_grant);
    f.submit(&revoke)
        .await
        .expect("repo admin revokes a repo grant");
    f.submit(&revoke).await.expect("replay");
    assert_eq!(f.audit("revoke").await.len(), 1, "replay audited twice");
    rejected(
        f.submit(&f.revoke_event(&f.owner, &scope, &repo_grant))
            .await,
        "already revoked",
    );
    f.submit(&f.revoke_event(&member, &all, &wildcard))
        .await
        .expect("community admin revokes a wildcard");
    // The issuer revokes its own grant even with no role left.
    let mine = f.grant(&f.owner, &scope, GrantAction::Read).await;
    f.role(f.channel, &f.owner, None).await;
    f.submit(&f.revoke_event(&f.owner, &scope, &mine))
        .await
        .expect("issuer revokes");
    let detail = f.audit("revoke").await.pop().unwrap();
    assert_eq!(detail["grant_id"], mine);
    assert_eq!(f.credited(f.channel, &f.repo).await, None);
}

/// A wildcard reaches every repository its owner can currently reach, at
/// most at the owner's role there, and a repository's list shows it only
/// where its owner can read. Overlapping grants count independently.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_wildcard_follows_the_owners_current_role_in_each_repository() {
    let f = F::new().await;
    let other = Keys::generate();
    let (read_ch, hidden_ch) = (
        create_channel(&f.state, &f.tenant, &other, &[]).await,
        create_channel(&f.state, &f.tenant, &other, &[]).await,
    );
    let reads = repo(&f.state, &f.tenant, &other, read_ch).await;
    let hidden = repo(&f.state, &f.tenant, &other, hidden_ch).await;
    f.role(f.channel, &f.owner, Some("admin")).await;
    f.role(read_ch, &f.owner, Some("guest")).await;
    let wildcard = f
        .grant(&f.owner, &GrantScope::Community, GrantAction::Manage)
        .await;
    assert_eq!(
        f.credited(f.channel, &f.repo).await,
        Some(MemberRole::Admin)
    );
    assert_eq!(f.credited(read_ch, &reads).await, Some(MemberRole::Guest));
    assert_eq!(f.credited(hidden_ch, &hidden).await, None);
    let listed = |repo: RepoCoordinate, by: Keys| {
        let f = &f;
        async move {
            let mut tx = f
                .state
                .db
                .begin_event_write_transaction(buzz_db::WriteScope::Community(f.tenant.community()))
                .await
                .unwrap();
            let list = buzz_db::git_grants::list(&mut tx, &repo, by.public_key().as_bytes(), true)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
            list.into_iter()
                .map(|g| (g.id, g.scope))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        listed(reads.clone(), other.clone()).await,
        [(wildcard.clone(), "*".to_string())]
    );
    assert!(listed(hidden.clone(), other.clone()).await.is_empty());
    // An issuer's visibility is read once and holds for each of its grants.
    let second = f
        .grant(&f.owner, &GrantScope::Community, GrantAction::Push)
        .await;
    let mut both = listed(reads.clone(), other.clone()).await;
    both.sort();
    let mut expected = [
        (wildcard.clone(), "*".to_string()),
        (second.clone(), "*".to_string()),
    ];
    expected.sort();
    assert_eq!(both, expected);
    assert!(listed(hidden.clone(), other.clone()).await.is_empty());
    f.submit(&f.revoke_event(&f.owner, &GrantScope::Community, &second))
        .await
        .unwrap();
    // Wildcard read plus repo push: revoking the push leaves the read.
    f.role(read_ch, &f.owner, Some("admin")).await;
    f.submit(&f.revoke_event(&f.owner, &GrantScope::Community, &wildcard))
        .await
        .unwrap();
    f.grant(&f.owner, &GrantScope::Community, GrantAction::Read)
        .await;
    let push = f
        .grant(
            &f.owner,
            &GrantScope::Repo(reads.clone()),
            GrantAction::Push,
        )
        .await;
    assert_eq!(f.credited(read_ch, &reads).await, Some(MemberRole::Member));
    f.submit(&f.revoke_event(&f.owner, &GrantScope::Repo(reads.clone()), &push))
        .await
        .unwrap();
    assert_eq!(f.credited(read_ch, &reads).await, Some(MemberRole::Guest));
    // And so does expiring it.
    crate::api::git::authority::test_grants::give(
        f.state.db.pool(),
        f.tenant.community(),
        f.owner.public_key().as_bytes(),
        f.agent.public_key().as_bytes(),
        Some(&reads),
        "push",
        Some(1),
    )
    .await;
    assert_eq!(f.credited(read_ch, &reads).await, Some(MemberRole::Member));
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(f.credited(read_ch, &reads).await, Some(MemberRole::Guest));
    // An agent's own admin role stands when its owner is only a member.
    f.role(f.channel, &f.agent, Some("admin")).await;
    f.role(f.channel, &f.owner, Some("member")).await;
    assert_eq!(
        f.credited(f.channel, &f.repo).await,
        Some(MemberRole::Admin)
    );
}

/// On a members-only relay, a grant stops with its owner's admission even
/// while the agent stays a member itself.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_grant_ends_when_its_owner_leaves_a_members_only_relay() {
    let mut f = F::new().await;
    let mut configured = (*f.state).clone();
    std::sync::Arc::make_mut(&mut configured.config).require_relay_membership = true;
    f.state = Arc::new(configured);
    for key in [&f.owner, &f.agent] {
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')")
            .bind(f.tenant.community().as_uuid())
            .bind(key.public_key().to_hex())
            .execute(f.state.db.pool())
            .await
            .unwrap();
    }
    f.role(f.channel, &f.owner, Some("admin")).await;
    f.grant(&f.owner, &f.scope(), GrantAction::Read).await;
    assert_eq!(
        f.credited(f.channel, &f.repo).await,
        Some(MemberRole::Guest)
    );
    sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
        .bind(f.tenant.community().as_uuid())
        .bind(f.owner.public_key().to_hex())
        .execute(f.state.db.pool())
        .await
        .unwrap();
    assert_eq!(f.credited(f.channel, &f.repo).await, None);
}

/// A revocation waits for a land already holding the repository, so the
/// land decides under the grant it started with, and a land after the
/// revocation sees it gone. Both scopes.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_revocation_orders_against_a_land() {
    let f = F::new().await;
    f.role(f.channel, &f.owner, Some("admin")).await;
    for scope in [f.scope(), GrantScope::Community] {
        let id = f.grant(&f.owner, &scope, GrantAction::Push).await;
        let mut land = f
            .state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(f.tenant.community()))
            .await
            .unwrap();
        buzz_db::git_land::hold(&mut land, &f.repo)
            .await
            .unwrap()
            .unwrap();
        let revoke = f.revoke_event(&f.owner, &scope, &id);
        let mut writer = Box::pin(f.submit(&revoke));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut writer)
                .await
                .is_err(),
            "{scope}: revocation passed the held land"
        );
        assert_eq!(live(&f, &mut land).await, 1, "{scope}: land lost its grant");
        land.commit().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), writer)
            .await
            .unwrap()
            .unwrap();
        let mut after = f
            .state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(f.tenant.community()))
            .await
            .unwrap();
        buzz_db::git_land::hold(&mut after, &f.repo)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            live(&f, &mut after).await,
            0,
            "{scope}: revoked grant still live"
        );
        after.rollback().await.unwrap();
    }
}

/// The other order: a revocation that holds its locks first makes a land on
/// a covered repo wait, and the land then sees no grant.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_land_orders_behind_a_revocation() {
    let f = F::new().await;
    f.role(f.channel, &f.owner, Some("admin")).await;
    for scope in [f.scope(), GrantScope::Community] {
        let id = f.grant(&f.owner, &scope, GrantAction::Push).await;
        let mut revoking = f
            .state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(f.tenant.community()))
            .await
            .unwrap();
        let revoke = f.revoke_event(&f.owner, &scope, &id);
        let outcome = buzz_db::git_grants::prepare_command(&mut revoking, &revoke, true)
            .await
            .unwrap();
        assert!(
            matches!(
                outcome,
                buzz_db::git_grants::GrantOutcome::Revoked { replay: false, .. }
            ),
            "{scope}: {outcome:?}"
        );
        let land = async {
            let mut land = f
                .state
                .db
                .begin_event_write_transaction(buzz_db::WriteScope::Community(f.tenant.community()))
                .await
                .unwrap();
            buzz_db::git_land::hold(&mut land, &f.repo)
                .await
                .unwrap()
                .unwrap();
            let n = live(&f, &mut land).await;
            land.rollback().await.unwrap();
            n
        };
        let mut land = Box::pin(land);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut land)
                .await
                .is_err(),
            "{scope}: land passed the held revocation"
        );
        revoking.commit().await.unwrap();
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), land)
            .await
            .unwrap();
        assert_eq!(n, 0, "{scope}: land saw a revoked grant");
    }
}

async fn live(f: &F, tx: &mut buzz_db::CommunityTx) -> usize {
    buzz_db::git_grants::live(
        tx,
        &f.repo,
        f.agent.public_key().as_bytes(),
        f.owner.public_key().as_bytes(),
    )
    .await
    .unwrap()
    .len()
}

/// Floor per-label `max_grant` caps are enforced at repo-scoped admission,
/// per repository at use for wildcard grants, and on `repo_admin` governance
/// writes (`rules:<repo>`, `bind:<repo>`) while leaving direct admins unaffected.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn delegation_cap_enforced_at_admission_wildcards_and_repo_admin_writes() {
    use buzz_core::governance::{command_builder, ExpectedHead};

    let state = state().await;
    let tenant = community(&state, "git-grants-cap").await;
    let community_id = tenant.community();
    let pool = state.db.pool();
    let owner = Keys::generate();
    let agent = Keys::generate();

    // Make owner a relay admin so it can write Floor before any repository is
    // announced (keeps this test Postgres-only without an S3 adoption sweep).
    sqlx::query(
        "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'admin') \
         ON CONFLICT (community_id, pubkey) DO UPDATE SET role = 'admin'",
    )
    .bind(community_id.as_uuid())
    .bind(owner.public_key().to_hex())
    .execute(pool)
    .await
    .unwrap();

    let submit = |event: &nostr::Event| {
        let auth = IngestAuth::Http {
            pubkey: event.pubkey,
            scopes: vec![Scope::ReposWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        let state = state.clone();
        let tenant = tenant.clone();
        let event = event.clone();
        async move { ingest_event(&state, &tenant, event, auth).await.map(|_| ()) }
    };
    let govern = |by: &Keys, document: &str, expected: &ExpectedHead, body: &str| {
        let event = command_builder(
            *community_id.as_uuid(),
            &document.parse().unwrap(),
            expected,
            body,
        )
        .unwrap()
        .sign_with_keys(by)
        .unwrap();
        submit(&event)
    };
    let latest_head = |document: &str| {
        let document = document.to_string();
        async move {
            let head: String = sqlx::query_scalar(
                "SELECT detail->'state'->>'id' FROM audit_log WHERE community_id = $1 \
                 AND action = 'governance_changed' AND detail->>'document' = $2 \
                 ORDER BY seq DESC LIMIT 1",
            )
            .bind(community_id.as_uuid())
            .bind(document)
            .fetch_one(pool)
            .await
            .unwrap();
            head
        }
    };

    // Floor: label `tier` with values prod/dev, default dev; prod capped at push, dev uncapped.
    let floor_v1 = r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["prod","dev"],"default":"dev","max_grant":{"prod":"push"}}},"max_grant_seconds":3600}}"#;
    govern(&owner, "floor", &ExpectedHead::Absent, floor_v1)
        .await
        .expect("floor v1");
    let floor_v1_head = latest_head("floor").await;

    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let prod_repo = repo(&state, &tenant, &owner, channel).await;
    let f = F {
        state: state.clone(),
        tenant: tenant.clone(),
        owner,
        agent,
        channel,
        repo: prod_repo,
    };
    f.link(&f.agent, Some(&f.owner)).await;
    f.role(f.channel, &f.owner, Some("admin")).await;

    // A second channel + repo so we can test wildcard per-repo capping.
    let other_channel = create_channel(&f.state, &f.tenant, &f.owner, &[]).await;
    f.role(other_channel, &f.owner, Some("admin")).await;
    let other_repo = repo(&f.state, &f.tenant, &f.owner, other_channel).await;

    // Label f.repo as tier=prod (capped at push); leave other_repo on default dev (uncapped).
    let prod_labels = r#"{"version":1,"body":{"type":"labels","values":{"tier":"prod"}}}"#;
    govern(
        &f.owner,
        &format!("labels:{}", f.repo),
        &ExpectedHead::Absent,
        prod_labels,
    )
    .await
    .expect("prod labels");

    // 1. Repo-scoped admission: manage above push ceiling on f.repo is refused.
    denied(
        f.submit(&f.grant_event(
            &f.owner,
            &f.agent,
            &f.scope(),
            GrantAction::Manage,
            Some(600),
        ))
        .await,
        "repo-scoped manage grant above push ceiling must be refused at admission",
    );

    // 2. Wildcard '*' manage grant is admitted uncapped and capped per repo at use.
    f.grant(&f.owner, &GrantScope::Community, GrantAction::Manage)
        .await;
    assert_eq!(
        f.credited(f.channel, &f.repo).await,
        Some(MemberRole::Member),
        "wildcard manage grant is capped at push on prod repo"
    );
    assert_eq!(
        f.credited(other_channel, &other_repo).await,
        Some(MemberRole::Admin),
        "wildcard manage grant stays admin on uncapped dev repo"
    );

    // Only now add repo grants, which would mask a missing wildcard above.
    f.grant(&f.owner, &f.scope(), GrantAction::Push).await;
    f.grant(
        &f.owner,
        &GrantScope::Repo(other_repo.clone()),
        GrantAction::Manage,
    )
    .await;

    // 3. repo_admin governance writes: agent with manage grant capped at push is
    // refused on both rules:<repo> and bind:<repo>, while uncapped repo and direct
    // channel admin succeed.
    let rules_body = r#"{"version":1,"body":{"type":"rules","rules":[]}}"#;
    denied(
        govern(
            &f.agent,
            &format!("rules:{}", f.repo),
            &ExpectedHead::Absent,
            rules_body,
        )
        .await,
        "manage grant capped at push must be refused on rules:<repo>",
    );
    // Both signers administer the destination directly. Only the capped
    // authority on the current channel can deny the agent's bind.
    let destination = create_channel(&f.state, &f.tenant, &f.owner, &[]).await;
    f.role(destination, &f.owner, Some("admin")).await;
    f.role(destination, &f.agent, Some("admin")).await;
    let bind_body = format!(
        r#"{{"version":1,"body":{{"type":"bind","channel":"{}"}}}}"#,
        destination
    );
    denied(
        govern(
            &f.agent,
            &format!("bind:{}", f.repo),
            &ExpectedHead::Absent,
            &bind_body,
        )
        .await,
        "manage grant capped at push must be refused on bind:<repo>",
    );
    govern(
        &f.agent,
        &format!("rules:{other_repo}"),
        &ExpectedHead::Absent,
        rules_body,
    )
    .await
    .expect("uncapped manage grant can still write rules:<other_repo>");

    // Direct channel admin (no grant) still succeeds on both rules:<repo> and bind:<repo>.
    govern(
        &f.owner,
        &format!("rules:{}", f.repo),
        &ExpectedHead::Absent,
        rules_body,
    )
    .await
    .expect("direct channel admin writes rules:<repo> under delegation cap");
    govern(
        &f.owner,
        &format!("bind:{}", f.repo),
        &ExpectedHead::Absent,
        &bind_body,
    )
    .await
    .expect("direct channel admin writes bind:<repo> under delegation cap");

    // 4. Lowering the floor cap to push on `dev` immediately cuts down the existing
    // repo-scoped manage grant on `other_repo` on its next governance write.
    let floor_v2 = r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["prod","dev"],"default":"dev","max_grant":{"prod":"push","dev":"push"}}},"max_grant_seconds":3600}}"#;
    govern(
        &f.owner,
        "floor",
        &ExpectedHead::Event(floor_v1_head),
        floor_v2,
    )
    .await
    .expect("floor v2");
    assert_eq!(
        f.credited(other_channel, &other_repo).await,
        Some(MemberRole::Member),
        "existing manage grant on other_repo cut down to member after floor lowering"
    );
    let other_rules_head = latest_head(&format!("rules:{other_repo}")).await;
    denied(
        govern(
            &f.agent,
            &format!("rules:{other_repo}"),
            &ExpectedHead::Event(other_rules_head.clone()),
            rules_body,
        )
        .await,
        "existing manage grant capped at push must be refused on subsequent rules write",
    );
    govern(
        &f.owner,
        &format!("rules:{other_repo}"),
        &ExpectedHead::Event(other_rules_head),
        rules_body,
    )
    .await
    .expect("direct channel admin still writes rules:<other_repo> after cap lowering");
}
