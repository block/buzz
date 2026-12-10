//! Writers bind their row ids in the application (UUIDv7), not the database
//! default. Each test drives the production writers of one area, then asks the
//! database for rows in those tables whose id is not a version 7 UUID: a
//! writer that goes back to the `gen_random_uuid()` default leaves a version 4
//! id and fails here. The tests also require at least one row per table, so
//! they cannot pass by writing nothing.

use crate::channel::create_channel;
use crate::moderation::{self, NewAction, NewReport, ReportTarget};
use crate::relay_admin_actions::{self, ClaimResult, DirectActionInput, DirectClaim, ReopenResult};
use crate::relay_invite::InviteExpiry;
use crate::workflow::{self, RunCause};
use crate::{api_token, dm, Db, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use sqlx::PgPool;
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

/// Reports, audit rows, enforcement actions and their outbox rows.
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

    // Outbox row for that action.
    relay_admin_actions::enqueue_outbox(
        &f.pool,
        record.id,
        "notice",
        serde_json::json!({}),
        &format!("row-id-{}", Uuid::new_v4()),
    )
    .await
    .expect("enqueue outbox");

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
    let (outbox, outbox_not_v7): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE substr(o.id::text, 15, 1) <> '7') \
         FROM relay_admin_outbox o JOIN relay_admin_actions a ON a.id = o.action_id \
         WHERE a.report_community_id = $1",
    )
    .bind(f.community.as_uuid())
    .fetch_one(&f.pool)
    .await
    .expect("outbox versions");
    assert_eq!((outbox > 0, outbox_not_v7), (true, 0), "relay_admin_outbox");
}

/// Invites, API tokens, channels, direct messages, workflows and runs. The
/// last four already bound their ids (as UUIDv4); they now share the helper.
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
    assert_v7("channel", channel.id);

    let allow: crate::dm::AgentAddPolicy<'static> = &|_: &str, _: &[u8]| Ok(());
    let (dm_channel, created) = dm::open_dm(&f.pool, f.community, &[&peer], &owner, false, allow)
        .await
        .expect("open dm");
    assert!(created);
    assert_v7("dm channel", dm_channel.id);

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
    // Creating a community-less pair of DM/channel rows does not add other
    // channels, so every channel in this community was written by the test.
    f.assert_all_v7("channels", "community_id").await;
}
