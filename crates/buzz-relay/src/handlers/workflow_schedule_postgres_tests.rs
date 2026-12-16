//! Postgres-backed tests for schedule workflows through the relay: a stored
//! definition queues a `workflow.schedule` item, and the worker fires it once,
//! queues the next, and ignores the item of a version that was replaced.

use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::workflow::WORKFLOW_SCHEDULE_KIND;
use buzz_db::Scope;
use buzz_outbox::{Policy, TickReport, Worker};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, http_auth, state};
use super::reminder_delivery_postgres_tests::OneCommunity;
use super::workflow_schedule::ScheduleHandler;
use crate::state::AppState;

/// Store a schedule workflow definition (kind 30620) through the command
/// executor, as a client does. Returns the workflow id.
async fn define(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    owner: &Keys,
    channel: Uuid,
    workflow_id: Uuid,
    trigger: &str,
    age_secs: u64,
) -> Uuid {
    let yaml = format!(
        "name: scheduled\ntrigger:\n  on: schedule\n  {trigger}\nsteps:\n  - id: send\n    action: send_message\n    text: tick\n"
    );
    let event = EventBuilder::new(Kind::Custom(30620), yaml)
        .custom_created_at(Timestamp::from_secs(
            Timestamp::now().as_secs().saturating_sub(age_secs),
        ))
        .tags([
            Tag::parse(["d", workflow_id.to_string().as_str()]).expect("tag"),
            Tag::parse(["h", channel.to_string().as_str()]).expect("tag"),
            Tag::parse(["name", "scheduled"]).expect("tag"),
        ])
        .sign_with_keys(owner)
        .expect("sign");
    super::command_executor::handle_command(tenant, state, event, http_auth(owner))
        .await
        .unwrap_or_else(|error| panic!("store the workflow: {error:?}"));
    workflow_id
}

async fn items(state: &AppState, tenant: &TenantContext, workflow_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM outbox WHERE community_id = $1 AND kind = $2 \
         AND payload->>'workflow_id' = $3",
    )
    .bind(tenant.community().as_uuid())
    .bind(WORKFLOW_SCHEDULE_KIND)
    .bind(workflow_id.to_string())
    .fetch_one(state.db.pool())
    .await
    .expect("count items")
}

/// Move every pending item of the workflow (its due time, payload and dedup
/// key, which names the instant) to five seconds ago, as if the time had come, then run one worker tick with the relay's own handler.
async fn tick_when_due(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    workflow_id: Uuid,
) -> TickReport {
    sqlx::query(
        "UPDATE outbox SET next_attempt_at = now() - interval '5 seconds', \
         dedup_key = split_part(dedup_key, ':', 1) || ':' || split_part(dedup_key, ':', 2) \
                     || ':' || split_part(dedup_key, ':', 3) || ':' || (extract(epoch FROM now())::bigint - 5)::text, \
         payload = jsonb_set(payload, '{scheduled_for}', \
                             to_jsonb(extract(epoch FROM now())::bigint - 5)) \
         WHERE community_id = $1 AND kind = $2 AND state = 'pending' \
         AND payload->>'workflow_id' = $3",
    )
    .bind(tenant.community().as_uuid())
    .bind(WORKFLOW_SCHEDULE_KIND)
    .bind(workflow_id.to_string())
    .execute(state.db.pool())
    .await
    .expect("make due");
    let queue = OneCommunity {
        store: state.db.outbox_store(),
        community: tenant.community(),
    };
    Worker::new(
        queue,
        ScheduleHandler::new(Arc::clone(&state.workflow_engine)),
        Policy::new(WORKFLOW_SCHEDULE_KIND),
    )
    .tick(&CancellationToken::new())
    .await
    .expect("worker tick")
}

async fn runs(state: &AppState, tenant: &TenantContext, workflow_id: Uuid) -> usize {
    state
        .db
        .list_workflow_runs(Scope::Community(tenant.community()), workflow_id, 50)
        .await
        .expect("list runs")
        .len()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_stored_schedule_workflow_is_fired_once_by_the_worker_which_queues_the_next() {
    let state = state().await;
    let tenant = community(&state, "workflow-schedule").await;
    let owner = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let id = define(
        &state,
        &tenant,
        &owner,
        channel,
        Uuid::new_v4(),
        "cron: \"0 3 * * *\"",
        0,
    )
    .await;
    assert_eq!(
        items(&state, &tenant, id).await,
        1,
        "storing queued the first fire"
    );
    assert_eq!(runs(&state, &tenant, id).await, 0, "nothing is due yet");

    let report = tick_when_due(&state, &tenant, id).await;
    assert_eq!(report.claimed, 1);
    assert_eq!(runs(&state, &tenant, id).await, 1);
    assert_eq!(
        items(&state, &tenant, id).await,
        1,
        "the next fire is queued"
    );

    // Nothing more is due, so a second tick fires nothing.
    let queue = OneCommunity {
        store: state.db.outbox_store(),
        community: tenant.community(),
    };
    let report = Worker::new(
        queue,
        ScheduleHandler::new(Arc::clone(&state.workflow_engine)),
        Policy::new(WORKFLOW_SCHEDULE_KIND),
    )
    .tick(&CancellationToken::new())
    .await
    .expect("worker tick");
    assert_eq!(report.claimed, 0);
    assert_eq!(runs(&state, &tenant, id).await, 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn editing_the_schedule_leaves_only_the_new_versions_fire() {
    let state = state().await;
    let tenant = community(&state, "workflow-schedule-edit").await;
    let owner = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let id = define(
        &state,
        &tenant,
        &owner,
        channel,
        Uuid::new_v4(),
        "cron: \"0 3 * * *\"",
        30,
    )
    .await;
    define(&state, &tenant, &owner, channel, id, "interval: 6h", 0).await;
    assert_eq!(items(&state, &tenant, id).await, 2, "one item per version");

    let report = tick_when_due(&state, &tenant, id).await;
    assert_eq!(report.claimed, 2);
    assert_eq!(
        runs(&state, &tenant, id).await,
        1,
        "only the new version fires"
    );
}
