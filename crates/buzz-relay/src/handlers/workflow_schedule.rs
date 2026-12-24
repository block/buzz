//! Due-time firing of schedule-triggered workflows.
//!
//! [`ScheduleHandler`], run by [`run_worker`], drains the `workflow.schedule`
//! items the relay queues when it stores a schedule workflow
//! ([`buzz_db::workflow`]), and each fire queues the next. The firing, the
//! at-most-once claim and the next-instant math live in `buzz-workflow`
//! ([`buzz_workflow::WorkflowEngine::fire_schedule_item`]); this module is the
//! queue seam. The engine's repair sweep queues the items that are missing.

use std::sync::Arc;
use std::time::Duration;

use buzz_db::workflow::WORKFLOW_SCHEDULE_KIND;
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use buzz_workflow::{ScheduleFire, WorkflowEngine};
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

/// Fires the workflow a `workflow.schedule` item names.
pub struct ScheduleHandler {
    engine: Arc<WorkflowEngine>,
}

impl ScheduleHandler {
    /// A handler that fires through `engine`.
    pub fn new(engine: Arc<WorkflowEngine>) -> Self {
        Self { engine }
    }
}

impl Handler for ScheduleHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        match self
            .engine
            .fire_schedule_item(item.community, &item.payload)
            .await
        {
            ScheduleFire::Done => Outcome::Done,
            ScheduleFire::Defer(after) => Outcome::Defer { after },
            ScheduleFire::Retry(error) => Outcome::Retry { error, after: None },
            ScheduleFire::Fail(error) => Outcome::Fail { error },
        }
    }
}

/// The worker for `workflow.schedule` items: batches of 100, polled every 5
/// seconds, with the outbox's default retry backoff.
pub async fn run_worker(state: Arc<AppState>, shutdown: CancellationToken) {
    let queue = state.db.outbox_store();
    let policy = Policy {
        backoff_base: Duration::from_secs(5),
        backoff_max: Duration::from_secs(300),
        ..Policy::new(WORKFLOW_SCHEDULE_KIND)
    };
    Worker::new(
        queue,
        ScheduleHandler::new(Arc::clone(&state.workflow_engine)),
        policy,
    )
    .run(shutdown)
    .await;
}
