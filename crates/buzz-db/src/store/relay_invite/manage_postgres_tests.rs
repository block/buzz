use super::revocation_postgres_tests::{
    claim_relay_invite_outcome, fixture, named_pool, wait_for_lock,
};
use super::*;
use crate::moderation::ban_member;
use crate::relay_members::{
    add_relay_member, remove_relay_member, transfer_ownership, update_relay_member_role,
};
use crate::test_support::ScratchDb;
use crate::Scope;

async fn add_member(pool: &PgPool, community: CommunityId, pubkey: &str, role: &str) {
    add_relay_member(
        pool,
        community,
        pubkey,
        role,
        None,
        &nostr::Keys::generate(),
    )
    .await
    .map(|write| write.outcome)
    .unwrap();
}

async fn revoke(
    pool: &PgPool,
    community: CommunityId,
    actor: &str,
    selector: InviteSelector<'_>,
) -> Result<Option<RevokedInvite>> {
    revoke_relay_invite(pool, community, actor, selector).await
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn revoke_by_code_targets_exactly_that_invite_and_is_idempotent() {
    let (pool, community, admin, claimant) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    // Two invites that differ only in their secret.
    let first = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        Some(5),
    )
    .await
    .unwrap();
    let second = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        Some(5),
    )
    .await
    .unwrap();

    let hash = hash_v2_code(&first.code);
    let revoked = revoke(&pool, community, &admin, InviteSelector::TokenHash(&hash))
        .await
        .unwrap()
        .expect("revoked");
    assert_eq!(revoked.id, first.invite_id);
    let again = revoke(
        &pool,
        community,
        &admin,
        InviteSelector::Id(first.invite_id),
    )
    .await
    .unwrap()
    .expect("still revoked");
    assert_eq!(again, revoked, "a second revoke keeps the first time");

    assert_eq!(
        claim_relay_invite_outcome(&pool, community, &hash, &claimant, None)
            .await
            .unwrap(),
        ClaimOutcome::Revoked
    );
    assert!(matches!(
        claim_relay_invite_outcome(
            &pool,
            community,
            &hash_v2_code(&second.code),
            &claimant,
            None
        )
        .await
        .unwrap(),
        ClaimOutcome::Joined { .. }
    ));
    // Revoking never removes the member a claim already added.
    revoke(
        &pool,
        community,
        &admin,
        InviteSelector::Id(second.invite_id),
    )
    .await
    .unwrap()
    .expect("revoked");
    assert!(
        crate::relay_members::is_relay_member(&pool, community, &claimant)
            .await
            .unwrap()
    );

    let listed = list_relay_invites(&pool, community, 50, None)
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed
        .iter()
        .all(|invite| invite.status(Utc::now()) == InviteStatus::Revoked));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn revoke_is_scoped_to_the_community() {
    let (pool, community, admin, _) = fixture().await;
    let (_, other, other_admin, _) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    add_member(&pool, other, &other_admin, "admin").await;
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();
    let hash = hash_v2_code(&invite.code);

    for selector in [
        InviteSelector::Id(invite.invite_id),
        InviteSelector::TokenHash(&hash),
    ] {
        assert_eq!(
            revoke(&pool, other, &other_admin, selector).await.unwrap(),
            None
        );
    }
    assert_eq!(
        revoke(&pool, community, &admin, InviteSelector::Id(Uuid::new_v4()))
            .await
            .unwrap(),
        None
    );
    assert!(list_relay_invites(&pool, other, 50, None)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        list_relay_invites(&pool, community, 50, None)
            .await
            .unwrap()[0]
            .revoked_at,
        None
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn creator_or_admin_may_revoke_and_other_members_may_not() {
    let (pool, community, creator, other_member) = fixture().await;
    let admin = hex::encode([4; 32]);
    let other_admin = hex::encode([6; 32]);
    add_member(&pool, community, &creator, "admin").await;
    add_member(&pool, community, &other_member, "member").await;
    add_member(&pool, community, &admin, "admin").await;
    add_member(&pool, community, &other_admin, "admin").await;
    let mint = |issuer: String| {
        let pool = pool.clone();
        async move {
            crate::test_support::mint_issued_invite(
                &pool,
                community,
                &issuer,
                InviteExpiry::After(3600),
                None,
            )
            .await
            .unwrap()
        }
    };
    let mine = mint(creator.clone()).await;
    let theirs = mint(other_admin.clone()).await;

    // Demotion revokes the creator's invites, and they may still revoke theirs.
    update_relay_member_role(
        &pool,
        community,
        &creator,
        "member",
        &nostr::Keys::generate(),
    )
    .await
    .map(|write| write.outcome)
    .unwrap();
    assert!(revoked_at(&pool, community, mine.invite_id).await.is_some());
    assert!(revoke(
        &pool,
        community,
        &creator,
        InviteSelector::Id(mine.invite_id)
    )
    .await
    .unwrap()
    .is_some());

    // A member who did not create it is refused and the row is untouched.
    assert!(matches!(
        revoke(
            &pool,
            community,
            &other_member,
            InviteSelector::Id(theirs.invite_id)
        )
        .await,
        Err(crate::DbError::InviteRevokeForbidden)
    ));
    assert_eq!(revoked_at(&pool, community, theirs.invite_id).await, None);

    // A creator who left the community is refused.
    remove_relay_member(&pool, community, &creator, &nostr::Keys::generate())
        .await
        .map(|write| write.outcome)
        .unwrap();
    assert!(matches!(
        revoke(
            &pool,
            community,
            &creator,
            InviteSelector::Id(mine.invite_id)
        )
        .await,
        Err(crate::DbError::InviteRevokeForbidden)
    ));

    // Any admin can revoke an invite someone else made.
    assert!(revoke(
        &pool,
        community,
        &admin,
        InviteSelector::Id(theirs.invite_id)
    )
    .await
    .unwrap()
    .is_some());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn restricted_admin_cannot_revoke() {
    let (pool, community, admin, _) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    ban_member(&pool, community, &[1; 32], &[3; 32], None, None)
        .await
        .unwrap();
    // Another admin's invite, so only the actor's restriction can refuse.
    let other_admin = hex::encode([5; 32]);
    add_member(&pool, community, &other_admin, "admin").await;
    let other = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &other_admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        revoke(
            &pool,
            community,
            &admin,
            InviteSelector::Id(other.invite_id)
        )
        .await,
        Err(crate::DbError::InviteRestricted)
    ));
}

async fn revoked_at(pool: &PgPool, community: CommunityId, id: Uuid) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("SELECT revoked_at FROM relay_invites WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Start a revoke on its own named connection.
async fn queued_revoke(
    community: CommunityId,
    actor: &str,
    id: Uuid,
) -> (
    tokio::task::JoinHandle<Result<Option<RevokedInvite>>>,
    String,
) {
    let (pool, name) = named_pool().await;
    let actor = actor.to_owned();
    let task = tokio::spawn(async move {
        revoke_relay_invite(&pool, community, &actor, InviteSelector::Id(id)).await
    });
    (task, name)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn demotion_that_wins_the_role_row_refuses_the_revoke() {
    let (pool, community, admin, other_admin) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    add_member(&pool, community, &other_admin, "admin").await;
    // Minted by someone else, so a demoted actor loses the right to revoke it.
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &other_admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();

    let mut demotion = pool.begin().await.unwrap();
    sqlx::query("UPDATE relay_members SET role = 'member' WHERE community_id = $1 AND pubkey = $2")
        .bind(community.as_uuid())
        .bind(&admin)
        .execute(&mut *demotion)
        .await
        .unwrap();
    let (revoking, name) = queued_revoke(community, &admin, invite.invite_id).await;
    // The revoke's role read `FOR SHARE` waits on the demotion's row lock.
    wait_for_lock(&pool, &name, "transactionid", &revoking).await;
    demotion.commit().await.unwrap();
    assert!(matches!(
        revoking.await.unwrap(),
        Err(crate::DbError::InviteRevokeForbidden)
    ));
    assert_eq!(revoked_at(&pool, community, invite.invite_id).await, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn restriction_that_wins_admission_refuses_the_revoke() {
    let (pool, community, admin, other_admin) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    add_member(&pool, community, &other_admin, "admin").await;
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &other_admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();

    // A restriction writer holds the admission lock and bans the actor.
    let mut restriction = pool.begin().await.unwrap();
    lock_admission(&mut restriction, community).await.unwrap();
    let (revoking, name) = queued_revoke(community, &admin, invite.invite_id).await;
    wait_for_lock(&pool, &name, "advisory", &revoking).await;
    sqlx::query(
        "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
         VALUES ($1, $2, true, $3)",
    )
    .bind(community.as_uuid())
    .bind(hex::decode(&admin).unwrap())
    .bind([3u8; 32].as_slice())
    .execute(&mut *restriction)
    .await
    .unwrap();
    restriction.commit().await.unwrap();
    assert!(matches!(
        revoking.await.unwrap(),
        Err(crate::DbError::InviteRestricted)
    ));
    assert_eq!(revoked_at(&pool, community, invite.invite_id).await, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unknown_invite_is_answered_without_waiting_for_admission() {
    let (pool, community, admin, _) = fixture().await;
    let (_, other, other_admin, _) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    add_member(&pool, other, &other_admin, "admin").await;
    let known = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();
    let foreign = crate::test_support::mint_issued_invite(
        &pool,
        other,
        &other_admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();
    let unknown_hash = [7u8; 32];
    let foreign_hash = hash_v2_code(&foreign.code);

    // A claim-like holder of the admission lock.
    let mut holder = pool.begin().await.unwrap();
    lock_admission(&mut holder, community).await.unwrap();
    for selector in [
        InviteSelector::Id(Uuid::new_v4()),
        InviteSelector::TokenHash(&unknown_hash),
        InviteSelector::Id(foreign.invite_id),
        InviteSelector::TokenHash(&foreign_hash),
    ] {
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            revoke(&pool, community, &admin, selector),
        )
        .await
        .expect("an unknown invite does not wait for admission");
        assert_eq!(answer.unwrap(), None);
    }

    // A known invite still queues behind the holder.
    let (revoking, name) = queued_revoke(community, &admin, known.invite_id).await;
    wait_for_lock(&pool, &name, "advisory", &revoking).await;
    holder.commit().await.unwrap();
    assert!(revoking.await.unwrap().unwrap().is_some());
    assert_eq!(revoked_at(&pool, other, foreign.invite_id).await, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unknown_invite_keeps_the_refusals_for_nonmembers_and_restricted_actors() {
    let (pool, community, admin, outsider) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    let unknown = InviteSelector::Id(Uuid::new_v4());
    assert!(matches!(
        revoke(&pool, community, &outsider, unknown).await,
        Err(crate::DbError::InviteRevokeForbidden)
    ));
    ban_member(&pool, community, &[1; 32], &[3; 32], None, None)
        .await
        .unwrap();
    assert!(matches!(
        revoke(&pool, community, &admin, unknown).await,
        Err(crate::DbError::InviteRestricted)
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn invite_deleted_after_the_existence_check_is_not_found() {
    let (pool, community, admin, _) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();

    // The revoke sees the invite, then waits for admission while it is deleted.
    let mut holder = pool.begin().await.unwrap();
    lock_admission(&mut holder, community).await.unwrap();
    let (revoking, name) = queued_revoke(community, &admin, invite.invite_id).await;
    wait_for_lock(&pool, &name, "advisory", &revoking).await;
    sqlx::query("DELETE FROM relay_invites WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(invite.invite_id)
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();
    assert_eq!(revoking.await.unwrap().unwrap(), None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn claim_and_revoke_serialize_and_the_claim_keeps_its_member() {
    let (pool, community, admin, claimant) = fixture().await;
    add_member(&pool, community, &admin, "admin").await;
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        Some(2),
    )
    .await
    .unwrap();
    let hash = hash_v2_code(&invite.code);

    // The claim pauses holding the admission lock and the invite row.
    let (arrived, release) = super::test_hook::arm_before_membership_insert(community);
    let claim = tokio::spawn({
        let pool = pool.clone();
        let claimant = claimant.clone();
        async move { claim_relay_invite_outcome(&pool, community, &hash, &claimant, None).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), arrived)
        .await
        .expect("claim reaches the hook")
        .expect("hook fires");
    let (revoking, name) = queued_revoke(community, &admin, invite.invite_id).await;
    wait_for_lock(&pool, &name, "advisory", &revoking).await;
    release.notify_one();

    assert!(matches!(
        claim.await.unwrap().unwrap(),
        ClaimOutcome::Joined { use_count: 1, .. }
    ));
    assert!(revoking.await.unwrap().unwrap().is_some());
    assert!(
        crate::relay_members::is_relay_member(&pool, community, &claimant)
            .await
            .unwrap()
    );
    assert_eq!(
        claim_relay_invite_outcome(&pool, community, &hash, &hex::encode([9; 32]), None)
            .await
            .unwrap(),
        ClaimOutcome::Revoked
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn revoke_is_refused_while_the_community_is_quiescing() {
    let scratch =
        ScratchDb::create(&crate::test_support::database_url(), "invite_revoke_fence").await;
    let db = crate::Db::new(&crate::DbConfig {
        database_url: scratch.url().to_owned(),
        max_connections: 5,
        min_connections: 0,
        ..crate::DbConfig::default()
    })
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool.clone();
    let host = format!("invite-revoke-fence-{}.example", Uuid::new_v4().simple());
    let community = db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let admin = hex::encode([6; 32]);
    add_member(&pool, community, &admin, "admin").await;
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();
    super::postgres_tests::quiesce(&db, &host, community).await;

    assert!(matches!(
        revoke(
            &pool,
            community,
            &admin,
            InviteSelector::Id(invite.invite_id)
        )
        .await,
        Err(crate::DbError::AccessDenied(_))
    ));
    // The lifecycle fence also wins over the unknown-invite answer.
    assert!(matches!(
        revoke(&pool, community, &admin, InviteSelector::Id(Uuid::new_v4())).await,
        Err(crate::DbError::AccessDenied(_))
    ));
    assert_eq!(revoked_at(&pool, community, invite.invite_id).await, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn list_pages_newest_first_even_when_the_cursor_row_is_gone() {
    let (pool, community, admin, _) = fixture().await;
    let mut minted = Vec::new();
    for _ in 0..3 {
        minted.push(
            crate::test_support::mint_issued_invite(
                &pool,
                community,
                &admin,
                InviteExpiry::After(3600),
                None,
            )
            .await
            .unwrap()
            .invite_id,
        );
    }
    let first = list_relay_invites(&pool, community, 2, None).await.unwrap();
    assert_eq!(
        first.iter().map(|i| i.id).collect::<Vec<_>>(),
        [minted[2], minted[1]]
    );
    let cursor = (first[1].created_at, first[1].id);
    sqlx::query("DELETE FROM relay_invites WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(cursor.1)
        .execute(&pool)
        .await
        .unwrap();
    let rest = list_relay_invites(&pool, community, 2, Some(cursor))
        .await
        .unwrap();
    assert_eq!(rest.iter().map(|i| i.id).collect::<Vec<_>>(), [minted[0]]);
}

/// The next release writes invites with no expiry. Readers in this release
/// must already accept them, so this test drops `NOT NULL` on its own
/// database and reads a row with no expiry.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn readers_accept_an_invite_without_expiry() {
    let (pool, _scratch) =
        ScratchDb::migrated(&crate::test_support::database_url(), "invite_null_expiry").await;
    let host = format!("null-expiry-{}.example", Uuid::new_v4().simple());
    let community = crate::Db::from_pool(pool.clone())
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let admin = hex::encode([6; 32]);
    let claimant = hex::encode([7; 32]);
    add_member(&pool, community, &admin, "admin").await;
    sqlx::query("ALTER TABLE relay_invites ALTER COLUMN expires_at DROP NOT NULL")
        .execute(&pool)
        .await
        .unwrap();
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &admin,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE relay_invites SET expires_at = NULL WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(invite.invite_id)
        .execute(&pool)
        .await
        .unwrap();

    let listed = list_relay_invites(&pool, community, 50, None)
        .await
        .unwrap();
    assert_eq!(listed[0].expires_at, None);
    assert_eq!(listed[0].status(Utc::now()), InviteStatus::Active);
    assert!(matches!(
        claim_relay_invite_outcome(
            &pool,
            community,
            &hash_v2_code(&invite.code),
            &claimant,
            None
        )
        .await
        .unwrap(),
        ClaimOutcome::Joined { .. }
    ));
    assert_eq!(
        reap_expired_relay_invites(&pool, Utc::now()).await.unwrap(),
        0
    );
    revoke(
        &pool,
        community,
        &admin,
        InviteSelector::Id(invite.invite_id),
    )
    .await
    .unwrap()
    .expect("revoked");
    assert_eq!(
        claim_relay_invite_outcome(
            &pool,
            community,
            &hash_v2_code(&invite.code),
            &hex::encode([8; 32]),
            None
        )
        .await
        .unwrap(),
        ClaimOutcome::Revoked
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn losing_the_admin_role_revokes_issued_invites_for_good() {
    let (pool, community, issuer, claimant) = fixture().await;
    let keys = nostr::Keys::generate();
    add_member(&pool, community, &issuer, "admin").await;
    let finite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &issuer,
        InviteExpiry::After(3600),
        None,
    )
    .await
    .unwrap();
    let permanent = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &issuer,
        InviteExpiry::Never,
        None,
    )
    .await
    .unwrap();

    let _ = update_relay_member_role(&pool, community, &issuer, "member", &keys)
        .await
        .unwrap();
    // Re-promotion does not revive them.
    let _ = update_relay_member_role(&pool, community, &issuer, "admin", &keys)
        .await
        .unwrap();
    for invite in [&finite, &permanent] {
        assert!(revoked_at(&pool, community, invite.invite_id)
            .await
            .is_some());
        assert_eq!(
            claim_relay_invite_outcome(
                &pool,
                community,
                &hash_v2_code(&invite.code),
                &claimant,
                None
            )
            .await
            .unwrap(),
            ClaimOutcome::Revoked
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn removal_and_ownership_transfer_revoke_issued_invites() {
    let (pool, community, issuer, new_owner) = fixture().await;
    let keys = nostr::Keys::generate();
    let owner = hex::encode([7; 32]);
    add_member(&pool, community, &issuer, "admin").await;
    add_member(&pool, community, &owner, "owner").await;
    let removed = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &issuer,
        InviteExpiry::Never,
        None,
    )
    .await
    .unwrap();
    let transferred = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &owner,
        InviteExpiry::Never,
        None,
    )
    .await
    .unwrap();

    let _ = remove_relay_member(&pool, community, &issuer, &keys)
        .await
        .unwrap();
    assert!(revoked_at(&pool, community, removed.invite_id)
        .await
        .is_some());
    assert_eq!(
        revoked_at(&pool, community, transferred.invite_id).await,
        None
    );

    assert!(matches!(
        transfer_ownership(
            &pool,
            community,
            &new_owner,
            &owner,
            &keys,
            crate::relay_members::MAX_COMMUNITIES_PER_OWNER
        )
        .await
        .unwrap()
        .outcome,
        crate::relay_members::TransferResult::Transferred { .. }
    ));
    assert!(revoked_at(&pool, community, transferred.invite_id)
        .await
        .is_some());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn claim_revokes_an_older_invite_whose_issuer_is_no_longer_an_admin() {
    let (pool, community, issuer, claimant) = fixture().await;
    let invite = crate::test_support::mint_issued_invite(
        &pool,
        community,
        &issuer,
        InviteExpiry::Never,
        None,
    )
    .await
    .unwrap();
    // A demotion from before the role writers revoked, written directly.
    sqlx::query("UPDATE relay_members SET role = 'member' WHERE community_id = $1 AND pubkey = $2")
        .bind(community.as_uuid())
        .bind(&issuer)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(revoked_at(&pool, community, invite.invite_id).await, None);

    assert_eq!(
        claim_relay_invite_outcome(
            &pool,
            community,
            &hash_v2_code(&invite.code),
            &claimant,
            None
        )
        .await
        .unwrap(),
        ClaimOutcome::Revoked
    );
    assert!(revoked_at(&pool, community, invite.invite_id)
        .await
        .is_some());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn reap_removes_invites_revoked_before_the_cutoff_only() {
    let (pool, community, issuer, claimant) = fixture().await;
    add_member(&pool, community, &issuer, "admin").await;
    let mint = |max_uses| {
        crate::test_support::mint_issued_invite(
            &pool,
            community,
            &issuer,
            InviteExpiry::Never,
            max_uses,
        )
    };
    let [active, old, recent] =
        [mint(None).await, mint(None).await, mint(None).await].map(Result::unwrap);
    let exhausted = mint(Some(1)).await.unwrap();
    assert!(matches!(
        claim_relay_invite_outcome(
            &pool,
            community,
            &hash_v2_code(&exhausted.code),
            &claimant,
            None
        )
        .await
        .unwrap(),
        ClaimOutcome::Joined { .. }
    ));
    let cutoff = Utc::now();
    for (invite, at) in [
        (&old, cutoff - chrono::Duration::minutes(1)),
        (&recent, cutoff + chrono::Duration::minutes(1)),
    ] {
        sqlx::query("UPDATE relay_invites SET revoked_at = $3 WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(invite.invite_id)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
    }

    reap_expired_relay_invites(&pool, cutoff).await.unwrap();
    let left: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM relay_invites WHERE community_id = $1 ORDER BY created_at",
    )
    .bind(community.as_uuid())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        vec![active.invite_id, recent.invite_id, exhausted.invite_id]
    );
    assert_eq!(
        revoked_at(&pool, community, exhausted.invite_id).await,
        None
    );
}
