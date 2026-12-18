//! Writers bind their row ids in the application (UUIDv7), not the database
//! default. Each test drives the production writers of one area, then asks the
//! database for rows in those tables whose id is not a version 7 UUID: a
//! writer that goes back to the `gen_random_uuid()` default leaves a version 4
//! id and fails here. The tests also require at least one row per table, so
//! they cannot pass by writing nothing. Control-plane writers that are not
//! scoped to a community are checked by the id the database stored for the row
//! the writer created.

use crate::channel::create_channel;
use crate::moderation::{self, NewAction, NewReport, ReportTarget};
use crate::relay_admin_actions::{self, ClaimResult, DirectActionInput, DirectClaim, ReopenResult};
use crate::relay_invite::InviteExpiry;
use crate::workflow::{self, RunCause};
use crate::{api_token, dm, Db, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

struct Fixture {
    pool: PgPool,
    db: Db,
    community: CommunityId,
}

impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB");
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            crate::migration::run_migrations(&pool)
                .await
                .expect("migrate test DB");
        }
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(format!("row-id-{}.example.org", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        Self {
            db: Db::from_pool(pool.clone()),
            pool,
            community,
        }
    }

    async fn person(&self) -> Vec<u8> {
        let pubkey = nostr::Keys::generate().public_key().to_bytes().to_vec();
        self.db
            .ensure_user(Scope::Home(self.community), &pubkey)
            .await
            .expect("ensure user");
        pubkey
    }

    /// Rows in `table` owned by this community, and how many of them carry an
    /// id that is not a UUIDv7. `owner_column` names the community column.
    async fn id_versions(&self, table: &str, owner_column: &str) -> (i64, i64) {
        // The version is the first hex digit of the third group (text offset 15).
        let sql = format!(
            "SELECT count(*), count(*) FILTER (WHERE substr(id::text, 15, 1) <> '7') \
             FROM {table} WHERE {owner_column} = $1"
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(self.community.as_uuid())
            .fetch_one(&self.pool)
            .await
            .expect("read id versions")
    }

    async fn assert_all_v7(&self, table: &str, owner_column: &str) {
        let (rows, not_v7) = self.id_versions(table, owner_column).await;
        assert!(rows > 0, "{table}: the test wrote no rows");
        assert_eq!(not_v7, 0, "{table}: {not_v7} of {rows} ids are not UUIDv7");
    }
}

fn random_32() -> Vec<u8> {
    let mut bytes = Uuid::new_v4().as_bytes().to_vec();
    bytes.extend_from_slice(Uuid::new_v4().as_bytes());
    bytes
}

async fn new_report(f: &Fixture) -> Uuid {
    let report_event_id = random_32();
    let reporter = random_32();
    moderation::insert_report(
        &f.pool,
        f.community,
        NewReport {
            report_event_id: &report_event_id,
            reporter_pubkey: &reporter,
            target: ReportTarget::Pubkey(random_32()),
            channel_id: None,
            report_type: "spam",
            note: None,
        },
    )
    .await
    .expect("insert report")
}

fn assert_v7(what: &str, id: Uuid) {
    assert_eq!(id.get_version_num(), 7, "{what} id {id} is not a UUIDv7");
}

/// Channel and DM ids must stay UUIDv4: the relay rejects any other version
/// as a push lease `#h` value.
fn assert_push_lease_h(what: &str, id: Uuid) {
    assert_eq!(id.get_version_num(), 4, "{what} id {id} is not a UUIDv4");
}

/// Reports, audit rows and enforcement actions.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn moderation_writers_bind_uuid_v7_ids() {
    let f = Fixture::new().await;
    let actor = random_32();
    let target = random_32();

    // Reports and plain audit rows. The returned ids are the bound ids.
    assert_v7("report", new_report(&f).await);
    let action_id = moderation::insert_action(
        &f.pool,
        f.community,
        NewAction {
            actor_pubkey: &actor,
            action: "kick",
            target_pubkey: Some(&target),
            target_event_id: None,
            channel_id: None,
            reason_code: None,
            public_reason: None,
            private_reason: None,
            matched_principal: None,
            actor_authority: None,
        },
    )
    .await
    .expect("insert action");
    assert_v7("moderation action", action_id);
    // The returned id is the key of the stored row: reading the kick row back
    // by its target must give the same id the writer returned.
    let stored: Uuid = sqlx::query_scalar(
        "SELECT id FROM moderation_actions \
         WHERE community_id = $1 AND action = 'kick' AND target_pubkey = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&target)
    .fetch_one(&f.pool)
    .await
    .expect("read back kick row");
    assert_eq!(stored, action_id, "insert_action returned a different id");

    // Audit rows written by the lift paths.
    moderation::ban_member(&f.pool, f.community, &target, &actor, None, None)
        .await
        .expect("ban");
    assert!(moderation::unban_member_with_audit(
        &f.pool,
        f.community,
        &target,
        &actor,
        "community"
    )
    .await
    .expect("unban"));
    moderation::timeout_member(
        &f.pool,
        f.community,
        &target,
        &actor,
        chrono::Utc::now() + chrono::Duration::hours(1),
        None,
    )
    .await
    .expect("timeout");
    assert!(moderation::untimeout_member_with_audit(
        &f.pool,
        f.community,
        &target,
        &actor,
        "community"
    )
    .await
    .expect("untimeout"));

    // Claim: action row plus decision audit row.
    let claimed_report = new_report(&f).await;
    let claim = relay_admin_actions::claim_report(
        &f.pool,
        f.community,
        claimed_report,
        Uuid::new_v4(),
        &actor,
        "operator",
        "ban",
        None,
        None,
        "ban",
        "relay_operator",
        Some(&target),
        None,
        None,
    )
    .await
    .expect("claim report");
    let ClaimResult::Claimed(record) = claim else {
        panic!("report was not claimed: {claim:?}");
    };
    assert_v7("admin action", record.id);
    let stored: Uuid = sqlx::query_scalar(
        "SELECT id FROM relay_admin_actions \
         WHERE report_community_id = $1 AND report_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(claimed_report)
    .fetch_one(&f.pool)
    .await
    .expect("read back admin action");
    assert_eq!(stored, record.id, "claim_report returned a different id");

    // Decision-only resolve (audit row), then reopen (reopen action row).
    let resolved_report = new_report(&f).await;
    assert!(relay_admin_actions::resolve_report_decision_atomic(
        &f.pool,
        f.community,
        resolved_report,
        "dismissed",
        "dismiss_report",
        &actor,
        "relay_operator",
        None,
        None,
        None,
        None,
    )
    .await
    .expect("resolve"));
    let reopened = relay_admin_actions::reopen_report(
        &f.pool,
        f.community,
        resolved_report,
        Uuid::new_v4(),
        &actor,
        "operator",
        None,
    )
    .await
    .expect("reopen");
    assert!(matches!(reopened, ReopenResult::Reopened), "{reopened:?}");

    // Direct action: action row plus decision audit row.
    let direct = relay_admin_actions::claim_direct_action(
        &f.pool,
        &DirectActionInput {
            community_id: f.community,
            request_id: Uuid::new_v4(),
            actor_pubkey: &actor,
            actor_role: "operator",
            actor_authority: "relay_operator",
            action: "ban",
            reason: None,
            timeout_secs: None,
            timeout_until: None,
            target_pubkey: Some(&target),
            target_event_id: None,
            channel_id: None,
        },
    )
    .await
    .expect("claim direct action");
    let DirectClaim::Claimed(direct) = direct else {
        panic!("direct action was not claimed: {direct:?}");
    };
    assert_v7("direct admin action", direct.id);

    f.assert_all_v7("moderation_reports", "community_id").await;
    f.assert_all_v7("moderation_actions", "community_id").await;
    f.assert_all_v7("relay_admin_actions", "report_community_id")
        .await;
}

/// Claim a report-backed action, drive it to the state `finalize_success`
/// requires, then run the production finalizer. Returns the action id.
async fn finalize_report_action(
    f: &Fixture,
    actor: &[u8],
    action: &str,
    target: &[u8],
    target_event_id: Option<&[u8]>,
    channel_id: Option<Uuid>,
) -> Uuid {
    let report = new_report(f).await;
    let claim = relay_admin_actions::claim_report(
        &f.pool,
        f.community,
        report,
        Uuid::new_v4(),
        actor,
        "operator",
        action,
        None,
        None,
        // The audit action the production report path writes: `resolve:<action>`.
        &format!("resolve:{action}"),
        "relay_operator",
        Some(target),
        target_event_id,
        channel_id,
    )
    .await
    .expect("claim report");
    let ClaimResult::Claimed(record) = claim else {
        panic!("report was not claimed: {claim:?}");
    };
    assert!(relay_admin_actions::begin_enforcing(&f.pool, record.id)
        .await
        .expect("begin enforcing"));
    assert!(
        relay_admin_actions::commit_mutation_step(&f.pool, record.id)
            .await
            .expect("commit mutation step")
    );
    assert!(relay_admin_actions::finalize_success(
        &f.pool,
        record.id,
        f.community,
        Some(report),
        "resolved",
        actor,
        action,
        Some(target),
        target_event_id,
        channel_id,
        None,
        None,
    )
    .await
    .expect("finalize success"));
    record.id
}

/// The generic outbox items the production finalizer writes in its own
/// transaction (tombstone, system message, reporter notice, affected-user
/// notice).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn finalizer_outbox_rows_bind_uuid_v7_ids() {
    let f = Fixture::new().await;
    let owner = f.person().await;
    let actor = random_32();
    let channel = create_channel(
        &f.pool,
        f.community,
        "row-id-finalize",
        ChannelType::Stream,
        ChannelVisibility::Open,
        None,
        &owner,
        None,
        &[],
        false,
    )
    .await
    .expect("create channel");

    // Report-backed delete: tombstone, reporter notice, affected-user notice.
    let delete_id = finalize_report_action(
        &f,
        &actor,
        "delete",
        &random_32(),
        Some(&random_32()),
        Some(channel.id),
    )
    .await;
    // Kick: system message, reporter notice, affected-user notice.
    let kick_id =
        finalize_report_action(&f, &actor, "kick", &random_32(), None, Some(channel.id)).await;

    for (action_id, expected) in [
        (
            delete_id,
            ["tombstone", "reporter_notice", "affected_user_notice"],
        ),
        (
            kick_id,
            ["system_message", "reporter_notice", "affected_user_notice"],
        ),
    ] {
        let rows: Vec<(String, Uuid)> = sqlx::query_as(
            "SELECT payload->>'task_type' AS task_type, id FROM outbox \
             WHERE community_id = $1 AND kind = $2 AND payload->>'action_id' = $3 \
             ORDER BY task_type",
        )
        .bind(f.community.as_uuid())
        .bind(relay_admin_actions::ADMIN_DELIVERY_KIND)
        .bind(action_id.to_string())
        .fetch_all(&f.pool)
        .await
        .expect("read outbox rows");
        let mut want: Vec<&str> = expected.to_vec();
        want.sort_unstable();
        let got: Vec<&str> = rows.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(got, want, "outbox task types for action {action_id}");
        for (task_type, id) in &rows {
            assert_v7(&format!("{task_type} outbox"), *id);
        }
    }
}

/// Invites, API tokens, workflows and runs bind UUIDv7 ids. Channels and
/// direct messages keep UUIDv4: push leases accept only v4 `#h` values.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn tenant_writers_bind_uuid_v7_ids() {
    let f = Fixture::new().await;
    let owner = f.person().await;
    let peer = f.person().await;
    let owner_hex = hex::encode(&owner);

    let invite = crate::test_support::mint_issued_invite(
        &f.pool,
        f.community,
        &owner_hex,
        InviteExpiry::After(3600),
        Some(5),
    )
    .await
    .expect("mint invite");
    assert_v7("invite", invite.invite_id);

    let token = api_token::create_api_token(
        &f.pool,
        *f.community.as_uuid(),
        &random_32(),
        &owner,
        "plain",
        &[],
        None,
        None,
    )
    .await
    .expect("create token");
    assert_v7("api token", token);
    let limited = api_token::create_api_token_if_under_limit(
        &f.pool,
        *f.community.as_uuid(),
        &random_32(),
        &owner,
        "limited",
        &[],
        None,
        None,
    )
    .await
    .expect("create limited token")
    .expect("under the token limit");
    assert_v7("limited api token", limited);

    let channel = create_channel(
        &f.pool,
        f.community,
        "row-id-channel",
        ChannelType::Stream,
        ChannelVisibility::Open,
        None,
        &owner,
        None,
        &[],
        false,
    )
    .await
    .expect("create channel");
    assert_push_lease_h("channel", channel.id);

    let allow: crate::dm::AgentAddPolicy<'static> = &|_: &str, _: &[u8]| Ok(());
    let (dm_channel, created) = dm::open_dm(&f.pool, f.community, &[&peer], &owner, false, allow)
        .await
        .expect("open dm");
    assert!(created);
    assert_push_lease_h("dm channel", dm_channel.id);

    let workflow_id = workflow::create_workflow(
        &f.pool,
        f.community,
        None,
        &owner,
        "row-id-workflow",
        "{}",
        &random_32(),
    )
    .await
    .expect("create workflow");
    assert_v7("workflow", workflow_id);
    let run_id = workflow::create_workflow_run(
        &f.pool,
        f.community,
        workflow_id,
        None,
        None,
        &RunCause::Manual(owner.clone()),
    )
    .await
    .expect("create workflow run");
    assert_v7("workflow run", run_id);

    f.assert_all_v7("relay_invites", "community_id").await;
    f.assert_all_v7("api_tokens", "community_id").await;
    f.assert_all_v7("workflows", "community_id").await;
    f.assert_all_v7("workflow_runs", "community_id").await;
}

/// The version digit of the id the database stored for one row, so a writer
/// that fell back to the `gen_random_uuid()` default (version 4) fails even
/// when the writer's return value came from its own bound id.
async fn assert_stored_v7(f: &Fixture, table: &str, id: Uuid) {
    let sql = format!("SELECT substr(id::text, 15, 1) FROM {table} WHERE id = $1");
    let version: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap_or_else(|error| panic!("{table}: no stored row for {id}: {error}"));
    assert_eq!(version, "7", "{table}: stored id {id} is not UUIDv7");
}

/// Community directory, community deletion, lease and sweep writers.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn community_control_plane_writers_bind_uuid_v7_ids() {
    let f = Fixture::new().await;
    let suffix = Uuid::new_v4().simple();

    let ensured =
        f.db.ensure_configured_community(Scope::Fleet, &format!("cp-ensure-{suffix}.example"))
            .await
            .expect("ensure community");
    assert!(ensured.created);
    assert_stored_v7(&f, "communities", *ensured.id.as_uuid()).await;
    // A repeated ensure returns the existing row's id and writes nothing new.
    let again =
        f.db.ensure_configured_community(Scope::Fleet, &format!("cp-ensure-{suffix}.example"))
            .await
            .expect("ensure community again");
    assert_eq!(again.id, ensured.id);

    let owner_keys = nostr::Keys::generate();
    let owner_hex = hex::encode(random_32());
    let crate::community::CreateCommunityWithOwnerResult::Created(created) =
        f.db.create_community_with_owner(
            Scope::Fleet,
            &format!("cp-owned-{suffix}.example"),
            &owner_hex,
            &owner_keys,
        )
        .await
        .map(|write| write.outcome)
        .expect("create community with owner")
    else {
        panic!("expected a fresh community");
    };
    assert_stored_v7(&f, "communities", *created.id.as_uuid()).await;

    let deletions = f.db.deletion_store();
    let request = deletions
        .submit(
            Some(&format!("cp-ensure-{suffix}.example")),
            "operator",
            Some("row id test"),
            None,
        )
        .await
        .expect("submit community deletion");
    assert_stored_v7(&f, "community_deletion_requests", request.id).await;

    let lease = deletions
        .acquire_serving_write_lease(created.id, "row-id-test", "owner", Duration::from_secs(60))
        .await
        .expect("acquire serving write lease");
    assert_stored_v7(&f, "community_serving_write_leases", lease.id).await;

    let sweep = deletions
        .record_taxonomy_sweep(chrono::Utc::now(), 1, 0, &[], 100)
        .await
        .expect("record taxonomy sweep");
    assert_stored_v7(&f, "storage_taxonomy_sweeps", sweep.id).await;
}

/// User-deletion requests, previews, approvals, media backfill requests and
/// product feedback.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deletion_and_operator_writers_bind_uuid_v7_ids() {
    let f = Fixture::new().await;

    let users = f.db.user_deletion_store();
    let request = users
        .submit(
            &nostr::Keys::generate().public_key().to_hex(),
            "operator",
            None,
        )
        .await
        .expect("submit user deletion");
    assert_stored_v7(&f, "entity_deletion_requests", request.id).await;
    let preview = users.create_preview(request.id).await.expect("preview");
    assert_stored_v7(&f, "entity_deletion_requests", preview.id).await;
    f.db.entity_deletion_store()
        .approve(
            request.id,
            "approver",
            request.inventory_digest.as_deref().expect("digest"),
        )
        .await
        .expect("approve");
    let approval: Uuid =
        sqlx::query_scalar("SELECT id FROM entity_deletion_approvals WHERE request_id = $1")
            .bind(request.id)
            .fetch_one(&f.pool)
            .await
            .expect("approval row");
    assert_stored_v7(&f, "entity_deletion_approvals", approval).await;

    let backfill =
        f.db.submit_media_backfill(Scope::Fleet, "bucket", Some(1), None, None)
            .await
            .expect("submit media backfill");
    assert_stored_v7(&f, "media_backfill_requests", backfill).await;

    let tags = serde_json::json!([]);
    let feedback = crate::product_feedback::insert(
        &f.pool,
        f.community,
        crate::product_feedback::NewProductFeedback {
            event_id: &random_32(),
            submitter_pubkey: &random_32(),
            category: None,
            body: "row id",
            tags: &tags,
            event_created_at: chrono::Utc::now(),
        },
    )
    .await
    .expect("insert feedback");
    assert_stored_v7(&f, "product_feedback", feedback).await;
}

/// One mention fans out to two registered listeners: each outbox row gets its
/// own UUIDv7.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_listener_outbox_binds_a_distinct_uuid_v7_per_row() {
    let f = Fixture::new().await;
    let target = nostr::Keys::generate();
    let target_pubkey = target.public_key().to_bytes().to_vec();
    for _ in 0..2 {
        crate::operator_listener::register_pubkeys(
            &f.pool,
            nostr::Keys::generate().public_key().as_bytes(),
            std::slice::from_ref(&target_pubkey),
        )
        .await
        .expect("register listener target");
    }
    let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "mention")
        .tag(nostr::Tag::public_key(target.public_key()))
        .sign_with_keys(&nostr::Keys::generate())
        .expect("sign event");
    let (_, inserted) = crate::event::insert_event(&f.pool, f.community, &event, None)
        .await
        .expect("insert event");
    assert!(inserted);

    // Listener registrations are deployment-global and other tests add their
    // own, so count only the rows this event produced.
    let (rows, distinct, not_v7): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT id), count(*) FILTER (WHERE substr(id::text, 15, 1) <> '7') \
         FROM operator_listener_outbox WHERE community_id = $1 AND event_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("read outbox ids");
    assert!(
        rows >= 2,
        "the test target has two registrations, got {rows}"
    );
    assert_eq!(distinct, rows, "every outbox row needs its own id");
    assert_eq!(not_v7, 0, "outbox ids must be UUIDv7");
}

/// Roster audit rows bind a UUIDv7 id.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn relay_operator_audit_binds_uuid_v7_ids() {
    let f = Fixture::new().await;
    let target = random_32();
    let actor = random_32();
    let plane = f.db.control_plane();
    plane
        .upsert_relay_operator(&target, "moderator", &actor, true)
        .await
        .expect("grant");
    assert!(plane
        .remove_relay_operator(&target, &actor, true)
        .await
        .expect("revoke"));
    let (rows, not_v7): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE substr(id::text, 15, 1) <> '7') \
         FROM relay_operator_audit WHERE target_pubkey = $1",
    )
    .bind(&target)
    .fetch_one(&f.pool)
    .await
    .expect("read audit ids");
    assert_eq!(rows, 2);
    assert_eq!(not_v7, 0);
}
