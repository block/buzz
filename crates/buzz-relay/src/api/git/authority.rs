//! Repository authority is the greater of direct channel membership and a
//! live owner grant capped by the owner's channel role and the repository's
//! delegation ceiling. The read door checks community and owner admission; the
//! land rechecks under its authority locks. Announcing a repository grants no
//! authority.

use buzz_core::channel::MemberRole;
use buzz_core::governance::{GrantAction, RepoCoordinate};
use tracing::warn;
use uuid::Uuid;

/// Why a key is credited with nothing.
pub(crate) const NOT_A_MEMBER: &str = "not a channel member";

/// Raw authority snapshot for a read decision: admission, live grant level
/// before capping, the repository's delegation ceiling, and the credited role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CreditSnapshot {
    pub(crate) admitted: bool,
    pub(crate) grant_level: Option<GrantAction>,
    pub(crate) cap: Option<GrantAction>,
    pub(crate) credited: Option<MemberRole>,
}

/// Resolve the hook's channel roles with the agent's stored grants and
/// delegation ceiling. The final land rechecks them all under its locks.
pub(crate) async fn channel_role(
    db: &buzz_db::Db,
    community: buzz_core::CommunityId,
    channel: Uuid,
    repo: &RepoCoordinate,
    key: &[u8],
) -> buzz_db::Result<Result<MemberRole, &'static str>> {
    let own = db
        .get_member_role(buzz_db::Scope::Channel(community, channel), key)
        .await?;
    let (owner, grant, ceiling) = match db
        .get_agent_channel_policy(buzz_db::Scope::Home(community), key)
        .await?
    {
        Some((_, Some(owner))) => (
            Some(
                db.get_member_role(buzz_db::Scope::Channel(community, channel), &owner)
                    .await?,
            ),
            db.git_live_grant_level(community, repo, key, &owner)
                .await?,
            db.git_repo_delegation_ceiling(community, repo).await?,
        ),
        _ => (None, None, None),
    };
    let role = credit(
        own.as_deref(),
        owner.as_ref().map(|r| r.as_deref()),
        grant.map(grant_role),
        ceiling.map(grant_role),
    );
    Ok(role.ok_or(NOT_A_MEMBER))
}

/// Resolve read authority with current community and recorded-owner admission.
pub(crate) async fn credited_role(
    db: &buzz_db::Db,
    community: buzz_core::CommunityId,
    channel: Uuid,
    repo: &RepoCoordinate,
    key: &[u8],
    open: bool,
) -> buzz_db::Result<Result<MemberRole, &'static str>> {
    let mut tx = db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
        .await?;
    let facts = buzz_db::git_land::key_facts_for_read(&mut tx, channel, key).await?;
    let role = credited(&mut tx, &facts, repo, key, open, false).await?;
    tx.rollback().await?;
    Ok(role)
}

/// The raw inputs and credited role `facts` earn in `repo`: admission, live
/// grant level before capping, the repository's delegation ceiling, and the
/// resulting role.
pub(crate) async fn credited_snapshot(
    tx: &mut buzz_db::CommunityTx,
    facts: &buzz_db::git_land::KeyFacts,
    repo: &RepoCoordinate,
    key: &[u8],
    open: bool,
    lock_membership: bool,
) -> buzz_db::Result<CreditSnapshot> {
    let admitted = facts.read_admitted(tx, key, open, lock_membership).await?;
    let cap = buzz_db::governance::repo_delegation_ceiling(tx, repo).await?;
    let grant_level = match &facts.owner {
        Some((owner, _)) => buzz_db::governance::live_grant_level(tx, repo, key, owner).await?,
        None => None,
    };
    let credited = if admitted {
        credit(
            facts.key.channel_role.as_deref(),
            facts
                .owner
                .as_ref()
                .map(|(_, owner)| owner.channel_role.as_deref()),
            grant_level.map(grant_role),
            cap.map(grant_role),
        )
    } else {
        None
    };
    Ok(CreditSnapshot {
        admitted,
        grant_level,
        cap,
        credited,
    })
}

/// The role `facts`, the facts of `key`, earn in `repo`: their admission,
/// then the greater of direct membership and a live grant capped by the
/// recorded owner's role and the repository's delegation ceiling.
pub(crate) async fn credited(
    tx: &mut buzz_db::CommunityTx,
    facts: &buzz_db::git_land::KeyFacts,
    repo: &RepoCoordinate,
    key: &[u8],
    open: bool,
    lock_membership: bool,
) -> buzz_db::Result<Result<MemberRole, &'static str>> {
    Ok(
        credited_snapshot(tx, facts, repo, key, open, lock_membership)
            .await?
            .credited
            .ok_or(NOT_A_MEMBER),
    )
}

/// Translate the three delegation levels to channel authority.
pub(crate) fn grant_role(level: GrantAction) -> MemberRole {
    match level {
        GrantAction::Read => MemberRole::Guest,
        GrantAction::Push => MemberRole::Member,
        GrantAction::Manage => MemberRole::Admin,
    }
}

/// Combine direct membership with a grant capped by the recorded owner's role
/// and the repository's delegation ceiling. Admission (including owner bans)
/// is checked by the caller. A key the channel made a writer earns nothing: no
/// grant or ceiling lifts that restriction.
pub(crate) fn credit(
    own: Option<&str>,
    owner: Option<Option<&str>>,
    grant: Option<MemberRole>,
    ceiling: Option<MemberRole>,
) -> Option<MemberRole> {
    if own.is_some_and(|r| r.parse::<MemberRole>() == Ok(MemberRole::Writer)) {
        return None;
    }
    let own = own.and_then(git_role);
    let delegated = owner
        .flatten()
        .and_then(git_role)
        .zip(grant)
        .map(|(owner, grant)| {
            let role = lesser(owner, grant);
            match ceiling {
                Some(cap) => lesser(role, cap),
                None => role,
            }
        });
    own.into_iter()
        .chain(delegated)
        .max_by_key(|r| r.permission_level())
}

/// The Git role a stored channel role carries. A bot is credited as a member;
/// a writer, which may not read the channel, and an unrecognized role carry
/// nothing. A writer owner therefore caps its agent's grant to nothing too.
fn git_role(stored: &str) -> Option<MemberRole> {
    match stored.parse::<MemberRole>() {
        Ok(MemberRole::Bot) => Some(MemberRole::Member),
        Ok(MemberRole::Writer) => None,
        Ok(role) => Some(role),
        Err(_) => {
            warn!(role = %stored, "git authority: unrecognized channel role (deny)");
            None
        }
    }
}

fn lesser(a: MemberRole, b: MemberRole) -> MemberRole {
    if a.permission_level() <= b.permission_level() {
        a
    } else {
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_role_credits_bots_as_members_and_denies_writers_and_unknown_roles() {
        use MemberRole::*;
        for (stored, want) in [
            ("owner", Some(Owner)),
            ("admin", Some(Admin)),
            ("member", Some(Member)),
            ("guest", Some(Guest)),
            ("bot", Some(Member)),
            ("writer", None),
            ("superuser", None),
            ("", None),
        ] {
            assert_eq!(git_role(stored), want, "{stored:?}");
        }
    }

    #[test]
    fn a_writer_earns_no_git_role_directly_or_as_an_owner() {
        use MemberRole::*;
        assert_eq!(credit(Some("writer"), None, None, None), None);
        // A writer owner caps even a manage grant to nothing.
        assert_eq!(credit(None, Some(Some("writer")), Some(Admin), None), None);
        // A writer earns nothing even with a grant from a reading owner.
        assert_eq!(
            credit(Some("writer"), Some(Some("owner")), Some(Admin), None),
            None
        );
    }

    #[test]
    fn a_writer_earns_nothing_under_a_ceiling_that_admits_the_grant() {
        use MemberRole::*;
        // Control: a reading owner's manage grant under a manage ceiling is admitted.
        assert_eq!(
            credit(None, Some(Some("owner")), Some(Admin), Some(Admin)),
            Some(Admin)
        );
        // The same grant and ceiling earn nothing when the owner is a writer...
        assert_eq!(
            credit(None, Some(Some("writer")), Some(Admin), Some(Admin)),
            None
        );
        // ...or when the agent itself is a writer.
        assert_eq!(
            credit(
                Some("writer"),
                Some(Some("owner")),
                Some(Admin),
                Some(Admin)
            ),
            None
        );
    }

    #[test]
    fn the_read_trace_records_a_writer_as_a_writer() {
        use buzz_conformance::git_land::{Authority, ChannelRole, Role};
        let facts = |role: Option<&str>| buzz_db::git_land::Facts {
            banned: false,
            community_member: true,
            channel_role: role.map(Into::into),
        };
        let agent = |own, owner| buzz_db::git_land::KeyFacts {
            key: facts(own),
            owner: Some((vec![1u8; 32], facts(owner))),
        };
        let traced =
            |k| super::super::reads::trace_authority(&k, true, Some(MemberRole::Member), None);
        let read = |own_role, owner_role| Authority::Read {
            admitted: true,
            own_role,
            owner_role: Some(owner_role),
            grant_level: Role::Member,
            cap: Role::Admin,
        };
        let admin = ChannelRole::Ranked(Role::Admin);
        // Control: an agent with no role of its own is recorded as none.
        assert_eq!(
            traced(agent(None, Some("admin"))),
            read(ChannelRole::Ranked(Role::None), admin)
        );
        assert_eq!(
            traced(agent(Some("writer"), Some("admin"))),
            read(ChannelRole::Writer, admin)
        );
        assert_eq!(
            traced(agent(None, Some("writer"))),
            read(ChannelRole::Ranked(Role::None), ChannelRole::Writer)
        );
    }

    #[test]
    fn credit_combines_independent_membership_and_capped_delegation() {
        use MemberRole::*;
        let roles = [
            None,
            Some("guest"),
            Some("member"),
            Some("admin"),
            Some("owner"),
            Some("bot"),
            Some("writer"),
            Some("unknown"),
        ];
        for own in roles {
            for owner in std::iter::once(None).chain(roles.into_iter().map(Some)) {
                for grant in [None, Some(Guest), Some(Member), Some(Admin)] {
                    for ceiling in [None, Some(Guest), Some(Member), Some(Admin)] {
                        let direct = own.and_then(git_role);
                        let delegated =
                            owner.flatten().and_then(git_role).zip(grant).map(|(r, g)| {
                                let role = lesser(r, g);
                                ceiling.map_or(role, |cap| lesser(role, cap))
                            });
                        let got = credit(own, owner, grant, ceiling);
                        let writer = own == Some("writer");
                        for need in [Guest, Member, Admin, Owner] {
                            assert_eq!(
                                got.is_some_and(|r| r.has_at_least(need)),
                                !writer
                                    && (direct.is_some_and(|r| r.has_at_least(need))
                                        || delegated.is_some_and(|r| r.has_at_least(need))),
                                "own={own:?} owner={owner:?} grant={grant:?} ceiling={ceiling:?} need={need:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn lesser_takes_the_weaker_role_either_way() {
        use MemberRole::*;
        for (a, b, want) in [
            (Owner, Member, Member),
            (Member, Owner, Member),
            (Admin, Guest, Guest),
            (Admin, Admin, Admin),
        ] {
            assert_eq!(lesser(a, b), want, "{a:?} vs {b:?}");
        }
    }
}

/// Record grants as an accepted grant command would, for tests that judge
/// what a stored grant authorizes rather than how it is issued.
#[cfg(test)]
pub(crate) mod test_grants {
    use buzz_core::governance::RepoCoordinate;

    /// Record `owner`'s grant of `level` to `agent` over `repo` (`None`:
    /// every repository), lapsing `expires_in` seconds from now (`None`:
    /// never). Returns its ID.
    pub(crate) async fn give(
        pool: &sqlx::PgPool,
        community: buzz_core::CommunityId,
        owner: &[u8],
        agent: &[u8],
        repo: Option<&RepoCoordinate>,
        level: &str,
        expires_in: Option<i64>,
    ) -> String {
        let id = hex::encode(nostr::Keys::generate().public_key().to_bytes());
        sqlx::query(
            "INSERT INTO git_grants (community_id, grant_event_id, owner_pubkey, agent_pubkey, \
             repo_owner, repo_id, level, created_at, expires_at) \
             SELECT $1, $2, $3, $4, $5, $6, $7, t - interval '20 seconds', \
             t + make_interval(secs => $8::bigint) FROM clock_timestamp() AS t",
        )
        .bind(community.as_uuid())
        .bind(&id)
        .bind(owner)
        .bind(agent)
        .bind(repo.map(|r| &r.owner))
        .bind(repo.map(|r| &r.name))
        .bind(level)
        .bind(expires_in)
        .execute(pool)
        .await
        .expect("record grant");
        id
    }

    /// Revoke grant `id`, as its issuer would.
    pub(crate) async fn revoke(pool: &sqlx::PgPool, community: buzz_core::CommunityId, id: &str) {
        let revoked = sqlx::query(
            "UPDATE git_grants SET revoked_at = clock_timestamp(), revoked_by = owner_pubkey, \
             revoke_event_id = $2 || 'r' WHERE community_id = $1 AND grant_event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(id)
        .execute(pool)
        .await
        .expect("revoke grant");
        assert_eq!(revoked.rows_affected(), 1);
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use nostr::Keys;

    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn git_reads_require_admission_of_nested_owners() {
        use crate::api::git::reads::{self, Decision, Door};
        use crate::handlers::group_state_postgres_tests::{community, create_channel, state};

        let state = state().await;
        let tenant = community(&state, "git-read-controller").await;
        let [reader, owner, controller] = [Keys::generate(), Keys::generate(), Keys::generate()];
        let cid = tenant.community();
        let channel = create_channel(&state, &tenant, &reader, &[]).await;
        for (agent, issuer) in [(&reader, &owner), (&owner, &controller)] {
            sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3) ON CONFLICT (community_id,pubkey) DO UPDATE SET agent_owner_pubkey=EXCLUDED.agent_owner_pubkey")
                .bind(cid.as_uuid())
                .bind(agent.public_key().as_bytes())
                .bind(issuer.public_key().as_bytes())
                .execute(state.db.pool())
                .await
                .unwrap();
        }
        let repo = RepoCoordinate {
            owner: reader.public_key().to_hex(),
            name: "nested-reader".into(),
        };
        state
            .db
            .reserve_repo_name(buzz_db::Scope::Home(cid), &repo.name, &repo.owner)
            .await
            .unwrap();
        assert_eq!(
            state
                .db
                .git_repo_channel(cid, &repo, Some(channel))
                .await
                .unwrap(),
            Some(channel),
        );

        let key = reader.public_key();
        for banned in [false, true] {
            if banned {
                sqlx::query(
                    "INSERT INTO community_bans (community_id,pubkey,banned,actor_pubkey)
                     VALUES ($1,$2,true,$3)",
                )
                .bind(cid.as_uuid())
                .bind(controller.public_key().as_bytes())
                .bind(owner.public_key().as_bytes())
                .execute(state.db.pool())
                .await
                .unwrap();
            }
            let preflight = credited_role(&state.db, cid, channel, &repo, key.as_bytes(), true)
                .await
                .unwrap();
            let (snapshot, _) =
                reads::decide(&state, cid, &repo, key.as_bytes(), true, Door::Fetch, None)
                    .await
                    .unwrap();
            let mut tx = state
                .db
                .begin_event_write_transaction(buzz_db::WriteScope::Community(cid))
                .await
                .unwrap();
            let trace = reads::ReadTrace::arm(&state, &repo, key.as_bytes(), Door::Fetch);
            let locked = reads::decide_in(&mut tx, &trace, true, None).await.unwrap();
            tx.rollback().await.unwrap();
            let expected = if banned {
                Decision::Refused
            } else {
                Decision::Shown
            };
            assert_eq!(
                (preflight.is_ok(), snapshot, locked),
                (!banned, expected, expected),
                "controller banned={banned}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn read_role_requires_recorded_owner_admission() {
        let state = crate::handlers::group_state_postgres_tests::state().await;
        let tenant =
            crate::handlers::group_state_postgres_tests::community(&state, "git-read-owner").await;
        let agent = Keys::generate();
        let owner = Keys::generate();
        let channel = crate::handlers::group_state_postgres_tests::create_channel(
            &state,
            &tenant,
            &agent,
            &[],
        )
        .await;
        let cid = tenant.community();
        sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3) ON CONFLICT (community_id,pubkey) DO UPDATE SET agent_owner_pubkey=EXCLUDED.agent_owner_pubkey")
            .bind(cid.as_uuid())
            .bind(agent.public_key().as_bytes())
            .bind(owner.public_key().as_bytes())
            .execute(state.db.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')")
            .bind(cid.as_uuid())
            .bind(agent.public_key().to_hex())
            .execute(state.db.pool())
            .await
            .unwrap();
        let repo = RepoCoordinate {
            owner: agent.public_key().to_hex(),
            name: "repo".into(),
        };
        let result = credited_role(
            &state.db,
            cid,
            channel,
            &repo,
            agent.public_key().as_bytes(),
            false,
        )
        .await
        .unwrap();
        assert!(
            result.is_err(),
            "directly admitted agent must not bypass its nonmember owner: {result:?}"
        );
        for (open, owner_member, allowed) in [
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
                .bind(cid.as_uuid())
                .bind(owner.public_key().to_hex())
                .execute(state.db.pool())
                .await
                .unwrap();
            if owner_member {
                sqlx::query(
                    "INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')",
                )
                .bind(cid.as_uuid())
                .bind(owner.public_key().to_hex())
                .execute(state.db.pool())
                .await
                .unwrap();
            }
            let result = credited_role(
                &state.db,
                cid,
                channel,
                &repo,
                agent.public_key().as_bytes(),
                open,
            )
            .await
            .unwrap();
            assert_eq!(
                result.is_ok(),
                allowed,
                "open={open}, owner_member={owner_member}"
            );
        }
        // The read door is a snapshot, not a land. It must not acquire roster
        // row locks that can invert a membership-removal writer's lock order.
        let mut writer = state.db.pool().begin().await.unwrap();
        sqlx::query("SELECT 1 FROM relay_members WHERE community_id=$1 AND pubkey=$2 FOR UPDATE")
            .bind(cid.as_uuid())
            .bind(agent.public_key().to_hex())
            .fetch_one(&mut *writer)
            .await
            .unwrap();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            credited_role(
                &state.db,
                cid,
                channel,
                &repo,
                agent.public_key().as_bytes(),
                true,
            ),
        )
        .await;
        writer.rollback().await.unwrap();
        assert!(read
            .expect("read authorization must not wait for roster row locks")
            .unwrap()
            .is_ok());
    }
}
