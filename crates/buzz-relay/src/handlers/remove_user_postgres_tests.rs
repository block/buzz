//! A removal's receipt, membership write and publication must agree.

use buzz_db::Scope;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use buzz_db::channel::MemberRole;
use nostr::{EventBuilder, Keys, Kind, Tag};

use super::group_state_postgres_tests::{community, create_channel, http_auth};
use super::ingest::{ingest_event, IngestError};
use crate::nip_fi_test_hooks::event_publish_counter;

/// Hold the membership lock until ingest has passed admission, then promote
/// its target or delete the channel. Refusal must roll back the command
/// and never reach dispatch.
/// The same command can subsequently remove a member, but its replay cannot
/// remove someone who rejoined. Restoring the old post-insert path fails here.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn removal_receipt_tracks_the_locked_membership_write() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    enum Change {
        PromoteMember,
        PromoteOwnedAgent,
        DeleteChannel,
    }
    // The owned agent's removal skipped the owner-removal locks, so its
    // late promotion must refuse the removal with a retry.
    for change in [
        Change::PromoteMember,
        Change::PromoteOwnedAgent,
        Change::DeleteChannel,
    ] {
        let owned = matches!(change, Change::PromoteOwnedAgent);
        let label = match change {
            Change::PromoteMember => "remove-user-locked-refusal",
            Change::PromoteOwnedAgent => "remove-user-owned-promotion",
            Change::DeleteChannel => "remove-user-deleted-channel",
        };
        let tenant = community(&state, label).await;
        let (owner, admin, target) = (Keys::generate(), Keys::generate(), Keys::generate());
        let owner_key = owner.public_key().to_bytes();
        let admin_key = admin.public_key().to_bytes();
        let target_key = target.public_key().to_bytes();
        let channel = create_channel(
            &state,
            &tenant,
            &owner,
            &[
                &["visibility", "private"],
                &["p", &admin.public_key().to_hex()],
                &["p", &target.public_key().to_hex()],
            ],
        )
        .await;
        let community = tenant.community();
        if owned {
            for key in [&admin_key, &target_key] {
                state
                    .db
                    .ensure_user(Scope::Home(community), key)
                    .await
                    .expect("ensure user");
            }
            assert!(state
                .db
                .set_agent_owner(Scope::Home(community), &target_key, &admin_key)
                .await
                .expect("record owner"));
        }
        state
            .db
            .add_member(
                Scope::Channel(community, channel),
                &admin_key,
                MemberRole::Admin,
                Some(&owner_key),
            )
            .await
            .expect("promote admin");
        let removal = EventBuilder::new(Kind::Custom(9001), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["p", &target.public_key().to_hex()]).unwrap(),
            ])
            .sign_with_keys(&admin)
            .expect("sign removal");
        let published = event_publish_counter::register(community);
        let lock_key = format!("buzz_channel_membership:{}:{channel}", community.as_uuid());
        let pool = state.db.pool();
        let mut holder = pool.begin().await.expect("begin concurrent change");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *holder)
            .await
            .expect("hold membership lock");
        let task = tokio::spawn({
            let state = Arc::clone(&state);
            let tenant = tenant.clone();
            let event = removal.clone();
            let auth = http_auth(&admin);
            async move { ingest_event(&state, &tenant, event, auth).await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                 AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0))",
            )
            .bind(&lock_key)
            .fetch_one(pool)
            .await
            .expect("observe removal waiting after admission");
                if waiting {
                    break;
                }
                assert!(
                    !task.is_finished(),
                    "removal never waited on the membership lock"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("removal reaches membership lock");
        if matches!(change, Change::DeleteChannel) {
            sqlx::query(
                "UPDATE channels SET deleted_at = NOW() WHERE community_id = $1 AND id = $2",
            )
            .bind(community.as_uuid())
            .bind(channel)
            .execute(&mut *holder)
            .await
            .expect("delete channel after admission");
        } else {
            sqlx::query("UPDATE channel_members SET role = 'owner' WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3")
                .bind(community.as_uuid())
                .bind(channel)
                .bind(target_key.as_slice())
                .execute(&mut *holder)
                .await
                .expect("promote target after admission");
        }
        holder.commit().await.expect("commit concurrent change");
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("removal returns")
            .expect("removal task");
        match result {
            Err(IngestError::Rejected(reason)) => assert_eq!(
                reason,
                match change {
                    Change::DeleteChannel => "invalid: channel not found",
                    Change::PromoteOwnedAgent =>
                        "invalid: the agent's role changed; retry the removal",
                    Change::PromoteMember => "invalid: only owners may remove another owner",
                },
                "{label}"
            ),
            Err(error) => panic!("expected locked refusal, got {error:?}"),
            Ok(result) => panic!(
                "locked refusal reported accepted:{} {}",
                result.accepted, result.message
            ),
        }
        assert!(state
            .db
            .get_event_by_id(Scope::Community(community), &removal.id.to_bytes())
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            published.load(Ordering::Relaxed),
            0,
            "refusal must never reach publication"
        );

        if matches!(change, Change::DeleteChannel) {
            event_publish_counter::deregister(community);
            continue;
        }
        assert_eq!(
            state
                .db
                .get_member_role(Scope::Channel(community, channel), &target_key)
                .await
                .unwrap()
                .as_deref(),
            Some("owner")
        );
        assert_eq!(
            state
                .db
                .get_member_role(Scope::Channel(community, channel), &admin_key)
                .await
                .unwrap()
                .as_deref(),
            Some("admin")
        );

        // A refused command was not stored: it can succeed once authorized. The
        // owned agent stays an owner: the retry takes the owner-removal locks.
        if !owned {
            state
                .db
                .add_member(
                    Scope::Channel(community, channel),
                    &target_key,
                    MemberRole::Member,
                    Some(&owner_key),
                )
                .await
                .unwrap();
        }
        let accepted = ingest_event(&state, &tenant, removal.clone(), http_auth(&admin))
            .await
            .unwrap();
        assert!(accepted.accepted);
        assert!(state
            .db
            .get_member_role(Scope::Channel(community, channel), &target_key)
            .await
            .unwrap()
            .is_none());
        assert!(state
            .db
            .get_event_by_id(Scope::Community(community), &removal.id.to_bytes())
            .await
            .unwrap()
            .is_some());
        let after_removal = published.load(Ordering::Relaxed);
        assert!(
            after_removal > 0,
            "a committed removal must reach publication"
        );

        // A recorded command remains complete even after its target rejoins.
        state
            .db
            .add_member(
                Scope::Channel(community, channel),
                &target_key,
                MemberRole::Member,
                Some(&owner_key),
            )
            .await
            .unwrap();
        let duplicate = ingest_event(&state, &tenant, removal, http_auth(&admin))
            .await
            .unwrap();
        assert!(duplicate.accepted);
        assert_eq!(duplicate.message, "duplicate:");
        assert_eq!(
            state
                .db
                .get_member_role(Scope::Channel(community, channel), &target_key)
                .await
                .unwrap()
                .as_deref(),
            Some("member")
        );
        assert_eq!(
            published.load(Ordering::Relaxed),
            after_removal,
            "duplicate must not publish again"
        );
        event_publish_counter::deregister(community);
    }
}

/// A channel the agent created and alone owns, with its verified owner as a
/// member. Returns `(tenant, channel, removal signed by the owner)`.
async fn last_owner_agent_channel(
    state: &Arc<crate::state::AppState>,
    label: &str,
    agent: &Keys,
    human: &Keys,
) -> (buzz_core::TenantContext, uuid::Uuid, nostr::Event) {
    let tenant = community(state, label).await;
    for keys in [agent, human] {
        state
            .db
            .ensure_user(
                Scope::Home(tenant.community()),
                &keys.public_key().to_bytes(),
            )
            .await
            .expect("ensure user");
    }
    // Created before the owner is recorded, so the agent is the only owner.
    let channel = create_channel(
        state,
        &tenant,
        agent,
        &[
            &["visibility", "private"],
            &["p", &human.public_key().to_hex()],
        ],
    )
    .await;
    assert!(state
        .db
        .set_agent_owner(
            Scope::Home(tenant.community()),
            &agent.public_key().to_bytes(),
            &human.public_key().to_bytes(),
        )
        .await
        .expect("record owner"));
    let removal = EventBuilder::new(Kind::Custom(9001), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["p", &agent.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(human)
        .expect("sign removal");
    (tenant, channel, removal)
}

/// The stuck-delete case: an owner removes its banned agent from a channel
/// the agent alone owns, and becomes the channel's owner.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_owner_removes_its_banned_last_owner_agent() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let (agent, human) = (Keys::generate(), Keys::generate());
    let (tenant, channel, removal) =
        last_owner_agent_channel(&state, "remove-banned-agent", &agent, &human).await;
    let scope = Scope::Channel(tenant.community(), channel);
    state
        .db
        .ban_community_member(
            Scope::Home(tenant.community()),
            &agent.public_key().to_bytes(),
            &human.public_key().to_bytes(),
            None,
            None,
        )
        .await
        .expect("ban agent");
    let accepted = ingest_event(&state, &tenant, removal, http_auth(&human))
        .await
        .expect("owner removes its agent");
    assert!(accepted.accepted, "{}", accepted.message);
    assert!(state
        .db
        .get_member_role(scope.clone(), &agent.public_key().to_bytes())
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        state
            .db
            .get_member_role(scope, &human.public_key().to_bytes())
            .await
            .unwrap()
            .as_deref(),
        Some("owner")
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_banned_owner_cannot_remove_its_agent() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let (agent, human) = (Keys::generate(), Keys::generate());
    let (tenant, channel, removal) =
        last_owner_agent_channel(&state, "remove-by-banned-owner", &agent, &human).await;
    state
        .db
        .ban_community_member(
            Scope::Home(tenant.community()),
            &human.public_key().to_bytes(),
            &agent.public_key().to_bytes(),
            None,
            None,
        )
        .await
        .expect("ban owner");
    assert!(
        ingest_event(&state, &tenant, removal, http_auth(&human))
            .await
            .is_err(),
        "a banned signer is refused"
    );
    assert_eq!(
        state
            .db
            .get_member_role(
                Scope::Channel(tenant.community(), channel),
                &agent.public_key().to_bytes()
            )
            .await
            .unwrap()
            .as_deref(),
        Some("owner")
    );
}

/// An agent's kind:9007 makes its verified owner a co-owner.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agents_channel_has_its_owner_as_co_owner() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let (agent, human) = (Keys::generate(), Keys::generate());
    let tenant = community(&state, "agent-create-co-owner").await;
    for keys in [&agent, &human] {
        state
            .db
            .ensure_user(
                Scope::Home(tenant.community()),
                &keys.public_key().to_bytes(),
            )
            .await
            .expect("ensure user");
    }
    assert!(state
        .db
        .set_agent_owner(
            Scope::Home(tenant.community()),
            &agent.public_key().to_bytes(),
            &human.public_key().to_bytes(),
        )
        .await
        .expect("record owner"));
    let channel = create_channel(&state, &tenant, &agent, &[&["visibility", "private"]]).await;
    let scope = Scope::Channel(tenant.community(), channel);
    for keys in [&agent, &human] {
        assert_eq!(
            state
                .db
                .get_member_role(scope.clone(), &keys.public_key().to_bytes())
                .await
                .unwrap()
                .as_deref(),
            Some("owner")
        );
    }
}

/// How a restriction on the owner commits while its removal waits.
#[derive(Clone, Copy, Debug)]
enum Restriction {
    /// A ban, which takes invitation admission exclusively.
    Ban,
    /// A timeout, written under invitation admission.
    Timeout,
    /// A relay-seat revocation, which takes the community fence exclusively.
    SeatRevoked,
}

/// A ban, timeout or relay-seat revocation that commits after ingest's
/// checks but before the removal's write still refuses it, for a co-owner
/// and a member alike: no role changes, no event is stored and nothing is
/// published.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_restriction_committed_while_the_owner_removal_waits_refuses_it() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    for (label, restriction, human_role) in [
        ("remove-ban-race", Restriction::Ban, "member"),
        ("remove-ban-coowner-race", Restriction::Ban, "owner"),
        ("remove-timeout-race", Restriction::Timeout, "member"),
        ("remove-revoked-race", Restriction::SeatRevoked, "member"),
    ] {
        let (agent, human) = (Keys::generate(), Keys::generate());
        let (tenant, channel, removal) =
            last_owner_agent_channel(&state, label, &agent, &human).await;
        let community = tenant.community();
        let pool = state.db.pool();
        let human_key = human.public_key().to_bytes();
        sqlx::query(
            "UPDATE channel_members SET role = $4::member_role \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(human_key.as_slice())
        .bind(human_role)
        .execute(pool)
        .await
        .expect("seat the owner");
        if let Restriction::SeatRevoked = restriction {
            sqlx::query("UPDATE communities SET require_relay_membership = true WHERE id = $1")
                .bind(community.as_uuid())
                .execute(pool)
                .await
                .expect("require relay membership");
            sqlx::query(
                "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')",
            )
            .bind(community.as_uuid())
            .bind(human.public_key().to_hex())
            .execute(pool)
            .await
            .expect("seat the owner on the relay");
        }
        let published = event_publish_counter::register(community);
        let lock_key = match restriction {
            Restriction::SeatRevoked => format!("buzz_git_authority:{}", community.as_uuid()),
            Restriction::Ban | Restriction::Timeout => {
                format!("invite-admission:{}", community.as_uuid())
            }
        };
        let mut holder = pool.begin().await.expect("begin restriction");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *holder)
            .await
            .expect("hold the lock");
        let task = tokio::spawn({
            let state = Arc::clone(&state);
            let tenant = tenant.clone();
            let event = removal.clone();
            let auth = http_auth(&human);
            async move { ingest_event(&state, &tenant, event, auth).await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                     AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                     AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0))",
                )
                .bind(&lock_key)
                .fetch_one(pool)
                .await
                .expect("observe the removal waiting");
                if waiting {
                    break;
                }
                assert!(!task.is_finished(), "{label}: removal never waited on {lock_key}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("removal reaches the lock");
        let restrict = match restriction {
            Restriction::Ban => sqlx::query(
                "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
                 VALUES ($1, $2, true, $3)",
            ),
            Restriction::Timeout => sqlx::query(
                "INSERT INTO community_bans (community_id, pubkey, banned, muted_until, actor_pubkey) \
                 VALUES ($1, $2, false, now() + interval '1 hour', $3)",
            ),
            Restriction::SeatRevoked => sqlx::query(
                "DELETE FROM relay_members WHERE community_id = $1 AND pubkey = encode($2, 'hex') \
                 AND $3::bytea IS NOT NULL",
            ),
        };
        restrict
            .bind(community.as_uuid())
            .bind(human_key.as_slice())
            .bind(agent.public_key().to_bytes().as_slice())
            .execute(&mut *holder)
            .await
            .expect("restrict the owner");
        holder.commit().await.expect("commit the restriction");
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("removal returns")
            .expect("removal task");
        let refusal = match &result {
            Ok(_) => "accepted".to_string(),
            Err(IngestError::AuthFailed(m)) => format!("auth failed: {m}"),
            Err(IngestError::Rejected(m)) => format!("rejected: {m}"),
            Err(IngestError::Ban { .. }) => "ban".to_string(),
            Err(_) => "another error".to_string(),
        };
        match restriction {
            Restriction::Ban | Restriction::Timeout => assert!(
                matches!(
                    result,
                    Err(IngestError::AuthFailed(_) | IngestError::Ban { .. })
                ),
                "{label}: a restricted owner's removal is a 403: {refusal:?}"
            ),
            Restriction::SeatRevoked => assert!(
                matches!(
                    &result,
                    Err(IngestError::AuthFailed(m)) if m.starts_with("relay_membership_required:")
                ),
                "{label}: a revoked owner's removal is refused: {refusal:?}"
            ),
        }
        let scope = Scope::Channel(community, channel);
        assert_eq!(
            state
                .db
                .get_member_role(scope.clone(), &agent.public_key().to_bytes())
                .await
                .unwrap()
                .as_deref(),
            Some("owner"),
            "{label}"
        );
        assert_eq!(
            state
                .db
                .get_member_role(scope, &human_key)
                .await
                .unwrap()
                .as_deref(),
            Some(human_role),
            "{label}"
        );
        assert!(state
            .db
            .get_event_by_id(Scope::Community(community), &removal.id.to_bytes())
            .await
            .unwrap()
            .is_none());
        assert_eq!(published.load(Ordering::Relaxed), 0, "{label}");
        event_publish_counter::deregister(community);
    }
}
