//! Schedule-triggered workflows: the next fire instant, firing one due item,
//! and the sweep that queues the items that are missing.
//!
//! Every enabled workflow with a `schedule` trigger has one `workflow.schedule`
//! outbox item ([`buzz_db::workflow::WORKFLOW_SCHEDULE_KIND`]) per definition
//! version, due at its next fire instant. A relay worker hands each due item
//! to [`WorkflowEngine::fire_schedule_item`], which fires the workflow and
//! queues the item of the instant after. [`WorkflowEngine::run`] is a repair
//! sweep over the workflows that have no item for their next instant (rows an
//! older relay wrote or edited); it fires nothing.
//!
//! Every fire is claimed in `scheduled_workflow_fires` under
//! `(community, workflow, instant)` before it creates a run, so relays that
//! still fire from their own tick (rolling deploy) and this queue cannot both
//! fire one instant: both compute the same instants, [`next_fire_instant`].

use std::sync::Arc;
use std::time::Duration;

use buzz_core::tenant::CommunityId;
use buzz_db::workflow::{ScheduleItemTarget, ScheduleWorkflow, WorkflowRecord, WorkflowStatus};
use buzz_db::Scope;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::{executor, schema, WorkflowEngine};

/// How late a due item may fire. A later one is skipped, as a cron instant
/// missed while no relay ran always was, and the next instant is queued.
const MAX_FIRE_LATENESS: chrono::Duration = chrono::Duration::minutes(5);

/// How long an item of an archived community waits before it looks again.
const ARCHIVED_RECHECK: Duration = Duration::from_secs(600);

/// How long a workflow's fire claims are kept, for audit. The claim of an
/// instant is the at-most-once boundary only while the instant can still come
/// due, so any age beyond the lateness window is safe.
const FIRE_RETENTION: chrono::Duration = chrono::Duration::days(7);

/// How often the repair sweep looks for workflows with no item.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// What the queue should do with a due schedule item after
/// [`WorkflowEngine::fire_schedule_item`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleFire {
    /// The item is finished: fired, skipped, or no longer matches its workflow.
    Done,
    /// Not due yet, or not deliverable yet: look again after the delay.
    Defer(Duration),
    /// Something failed before the fire was claimed: try again with backoff.
    Retry(String),
    /// The item can never succeed.
    Fail(String),
}

/// The first fire instant of `trigger` strictly after `after`, or `None` for
/// a trigger that is not a valid schedule.
///
/// A cron expression fires at the cron crate's own next time, in UTC (so a
/// daylight-saving change never moves a fire in UTC). An interval fires on
/// epoch-aligned boundaries, `floor(t / interval) * interval`: the same
/// instants every relay computes, which is what lets them collide on one claim.
/// An interval of zero or unparseable is `None`.
pub fn next_fire_instant(
    trigger: &schema::TriggerDef,
    after: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match trigger {
        schema::TriggerDef::Schedule {
            cron: Some(expr),
            interval: None,
        } => {
            let normalized = schema::normalize_cron(expr);
            let schedule = normalized.parse::<cron::Schedule>().ok()?;
            schedule.after(&after).next()
        }
        schema::TriggerDef::Schedule {
            cron: None,
            interval: Some(dur),
        } => {
            let secs = i64::try_from(executor::parse_duration_secs(dur).ok()?).ok()?;
            if secs <= 0 {
                return None;
            }
            let boundary = after
                .timestamp()
                .div_euclid(secs)
                .checked_add(1)?
                .checked_mul(secs)?;
            DateTime::from_timestamp(boundary, 0)
        }
        _ => None,
    }
}

/// A live, enabled schedule workflow with a channel, parsed.
struct LiveSchedule {
    workflow: WorkflowRecord,
    def: schema::WorkflowDef,
    channel_id: Uuid,
}

/// The workflow as a schedule that may fire, or `None` when it may not: it is
/// not active and enabled, its definition does not parse or is disabled, it
/// has no schedule, or it has no channel (a run needs one).
fn live_schedule(workflow: WorkflowRecord) -> Option<LiveSchedule> {
    if workflow.status != WorkflowStatus::Active || !workflow.enabled {
        return None;
    }
    let def: schema::WorkflowDef = match serde_json::from_value(workflow.definition.clone()) {
        Ok(def) => def,
        Err(e) => {
            tracing::warn!(workflow_id = %workflow.id, "Schedule: unparseable definition: {e}");
            return None;
        }
    };
    if !def.enabled || !matches!(def.trigger, schema::TriggerDef::Schedule { .. }) {
        return None;
    }
    let Some(channel_id) = workflow.channel_id else {
        tracing::warn!(
            workflow_id = %workflow.id,
            "Schedule: skipping schedule workflow with no channel_id"
        );
        return None;
    };
    Some(LiveSchedule {
        workflow,
        def,
        channel_id,
    })
}

impl WorkflowEngine {
    /// Repair sweep, every 60 seconds: queue the fire item of every enabled
    /// schedule workflow that has none for its next instant. Fires nothing.
    ///
    /// A workflow written or edited by a relay that predates the queue has no
    /// item, and neither has one re-enabled by a direct write. Once every
    /// writer queues its item this sweep, and its read of every community's
    /// workflows, goes.
    pub async fn run(self: &Arc<Self>) {
        tracing::info!("WorkflowEngine schedule sweep started (60s)");
        loop {
            tokio::time::sleep(SWEEP_INTERVAL).await;
            self.queue_missing_schedule_items(Utc::now()).await;
        }
    }

    /// One pass of the sweep at `now`.
    pub(crate) async fn queue_missing_schedule_items(&self, now: DateTime<Utc>) {
        let workflows = match self.db.list_all_enabled_workflows(Scope::Fleet).await {
            Ok(workflows) => workflows,
            Err(e) => {
                tracing::error!("Schedule sweep: failed to load workflows: {e}");
                return;
            }
        };
        for workflow in workflows {
            let Some(live) = live_schedule(workflow) else {
                continue;
            };
            let Some(next) = next_fire_instant(&live.def.trigger, now) else {
                continue;
            };
            let workflow = &live.workflow;
            let scope = workflow.scope();
            match self
                .db
                .schedule_item_exists(scope.clone(), workflow.id, &workflow.definition_hash, next)
                .await
            {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(workflow_id = %workflow.id, "Schedule sweep: item lookup failed: {e}");
                    continue;
                }
            }
            if let Err(e) = self
                .db
                .enqueue_workflow_schedule(scope, workflow.id, &workflow.definition_hash, next)
                .await
            {
                tracing::warn!(workflow_id = %workflow.id, "Schedule sweep: queuing an item failed: {e}");
            }
        }
    }

    /// Fire the workflow a due `workflow.schedule` item names, then queue the
    /// item of its next instant.
    ///
    /// The item resolves to the live workflow, and finishes without firing when
    /// the workflow was deleted, disabled, edited (its definition hash is not
    /// the item's) or is no longer a schedule. The fire is claimed under its
    /// instant before a run is created, so another relay or a retry of this
    /// item never fires it twice; a retry that finds the claim taken still
    /// queues the next item, so the chain survives a crash after the claim.
    /// An instant more than five minutes late is skipped, not fired.
    pub async fn fire_schedule_item(
        self: &Arc<Self>,
        community_id: CommunityId,
        payload: &serde_json::Value,
    ) -> ScheduleFire {
        let Some(target) = ScheduleItemTarget::from_payload(payload) else {
            return ScheduleFire::Fail("schedule item payload names no workflow".to_owned());
        };
        let found = match self
            .db
            .get_schedule_workflow(Scope::Community(community_id), target.workflow_id)
            .await
        {
            Ok(found) => found,
            Err(e) => return ScheduleFire::Retry(format!("workflow lookup failed: {e}")),
        };
        let Some(ScheduleWorkflow {
            workflow,
            community_archived,
        }) = found
        else {
            return ScheduleFire::Done;
        };
        // An edit queued its own item for the new version.
        if workflow.definition_hash != target.definition_hash {
            return ScheduleFire::Done;
        }
        let Some(live) = live_schedule(workflow) else {
            return ScheduleFire::Done;
        };
        if community_archived {
            return ScheduleFire::Defer(ARCHIVED_RECHECK);
        }
        let now = Utc::now();
        if let Ok(early) = (target.scheduled_for - now).to_std() {
            // The item's clock is the database's: this relay's is behind it, or
            // the delay was capped.
            return ScheduleFire::Defer(early);
        }
        if now - target.scheduled_for <= MAX_FIRE_LATENESS {
            if let Err(retry) = self.fire(&live, target.scheduled_for, now).await {
                return retry;
            }
        } else {
            tracing::debug!(
                workflow_id = %live.workflow.id,
                "Schedule: skipping an instant more than five minutes late"
            );
        }
        let scope = live.workflow.scope();
        if let Err(e) = self
            .db
            .prune_workflow_fires(scope.clone(), live.workflow.id, now - FIRE_RETENTION)
            .await
        {
            tracing::warn!(workflow_id = %live.workflow.id, "Schedule: pruning old fires failed: {e}");
        }
        if let Some(next) = next_fire_instant(&live.def.trigger, now.max(target.scheduled_for)) {
            if let Err(e) = self
                .db
                .enqueue_workflow_schedule(
                    scope,
                    live.workflow.id,
                    &live.workflow.definition_hash,
                    next,
                )
                .await
            {
                return ScheduleFire::Retry(format!("queuing the next fire failed: {e}"));
            }
        }
        ScheduleFire::Done
    }

    /// Claim the fire of `scheduled_for` and start its run. `Ok` when the
    /// instant was fired, was already claimed, or was denied; `Err` when a
    /// failure left it unclaimed and the item should be tried again.
    async fn fire(
        self: &Arc<Self>,
        live: &LiveSchedule,
        scheduled_for: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), ScheduleFire> {
        let LiveSchedule {
            workflow,
            def,
            channel_id,
        } = live;
        let community_id = workflow.community_id;
        let trigger_type = match def.trigger {
            schema::TriggerDef::Schedule { cron: Some(_), .. } => "cron",
            _ => "interval",
        };
        // SEC-006: recheck the owner's current channel authority BEFORE the
        // claim. A claim made after the gate would let a revoked owner's
        // workflow consume the at-most-once slot of an instant.
        if let Err(e) = self
            .check_owner_authority(community_id, *channel_id, &workflow.owner_pubkey, def)
            .await
        {
            self.log_owner_denial(community_id, workflow.id, trigger_type, &e);
            return Ok(());
        }
        match self
            .db
            .claim_scheduled_workflow_fire(workflow.scope(), workflow.id, scheduled_for)
            .await
        {
            Ok(Some(_)) => {}
            // Another relay, or an earlier attempt of this item, fired it.
            Ok(None) => return Ok(()),
            Err(e) => return Err(ScheduleFire::Retry(format!("fire claim failed: {e}"))),
        }
        let trigger_ctx = executor::TriggerContext {
            channel_id: channel_id.to_string(),
            timestamp: now.timestamp().to_string(),
            ..Default::default()
        };
        let trigger_ctx_json = match serde_json::to_value(&trigger_ctx) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::error!(workflow_id = %workflow.id, "Schedule: failed to serialize trigger context: {e}");
                return Ok(());
            }
        };
        let run_id = match self
            .db
            .create_workflow_run(
                workflow.scope(),
                workflow.id,
                None, // no trigger event for a schedule
                trigger_ctx_json.as_ref(),
                &buzz_db::workflow::RunCause::Schedule,
            )
            .await
        {
            Ok(id) => id,
            Err(e) => {
                // The claim stays, its `workflow_run_id` NULL, so this instant
                // is not fired again: at-most-once over exactly-once.
                tracing::error!(workflow_id = %workflow.id, "Schedule: failed to create workflow run: {e}");
                return Ok(());
            }
        };
        // Link the claim to its run for forensics; the claim is the dedupe.
        if let Err(e) = self
            .db
            .attach_scheduled_workflow_run(workflow.scope(), workflow.id, scheduled_for, run_id)
            .await
        {
            tracing::warn!(
                workflow_id = %workflow.id,
                run_id = %run_id,
                "Schedule: failed to attach run to scheduled-fire claim: {e}"
            );
        }
        tracing::info!(
            workflow_id = %workflow.id,
            run_id = %run_id,
            trigger = trigger_type,
            "Schedule trigger fired"
        );
        let engine = Arc::clone(self);
        let def = def.clone();
        tokio::spawn(async move {
            let result =
                executor::execute_run(&engine, community_id, run_id, &def, &trigger_ctx).await;
            engine
                .finalize_run(community_id, run_id, result, None)
                .await;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s)
            .expect("timestamp")
            .with_timezone(&Utc)
    }

    fn cron(expr: &str) -> schema::TriggerDef {
        schema::TriggerDef::Schedule {
            cron: Some(expr.to_owned()),
            interval: None,
        }
    }

    fn interval(dur: &str) -> schema::TriggerDef {
        schema::TriggerDef::Schedule {
            cron: None,
            interval: Some(dur.to_owned()),
        }
    }

    #[test]
    fn cron_next_is_the_crons_own_time_strictly_after() {
        let trigger = cron("0 9 * * *");
        assert_eq!(
            next_fire_instant(&trigger, at("2026-06-15T08:59:59Z")),
            Some(at("2026-06-15T09:00:00Z"))
        );
        assert_eq!(
            next_fire_instant(&trigger, at("2026-06-15T09:00:00Z")),
            Some(at("2026-06-16T09:00:00Z")),
            "strictly after: the instant just fired is not next"
        );
        assert_eq!(
            next_fire_instant(&cron("* * * * *"), at("2026-06-15T12:00:30Z")),
            Some(at("2026-06-15T12:01:00Z"))
        );
    }

    #[test]
    fn cron_is_evaluated_in_utc_so_daylight_saving_never_moves_a_fire() {
        // US spring-forward (2026-03-08) and fall-back (2026-11-01): a daily
        // 09:00 cron stays at 09:00 UTC on both sides.
        let trigger = cron("0 9 * * *");
        for (after, expected) in [
            ("2026-03-07T10:00:00Z", "2026-03-08T09:00:00Z"),
            ("2026-03-08T10:00:00Z", "2026-03-09T09:00:00Z"),
            ("2026-10-31T10:00:00Z", "2026-11-01T09:00:00Z"),
            ("2026-11-01T10:00:00Z", "2026-11-02T09:00:00Z"),
        ] {
            assert_eq!(
                next_fire_instant(&trigger, at(after)),
                Some(at(expected)),
                "after {after}"
            );
        }
    }

    #[test]
    fn cron_skips_to_the_next_valid_calendar_day() {
        assert_eq!(
            next_fire_instant(&cron("0 0 29 2 *"), at("2026-03-01T00:00:00Z")),
            Some(at("2028-02-29T00:00:00Z"))
        );
        assert_eq!(
            next_fire_instant(&cron("0 0 1 1 *"), at("2026-06-15T00:00:00Z")),
            Some(at("2027-01-01T00:00:00Z"))
        );
    }

    #[test]
    fn invalid_or_non_schedule_triggers_have_no_next_instant() {
        let now = at("2026-06-15T12:00:00Z");
        assert_eq!(next_fire_instant(&cron("not-a-cron"), now), None);
        assert_eq!(next_fire_instant(&interval("not-a-duration"), now), None);
        assert_eq!(next_fire_instant(&interval("0s"), now), None);
        assert_eq!(next_fire_instant(&schema::TriggerDef::Webhook, now), None);
        assert_eq!(
            next_fire_instant(
                &schema::TriggerDef::Schedule {
                    cron: None,
                    interval: None
                },
                now
            ),
            None
        );
    }

    #[test]
    fn interval_next_is_the_next_epoch_aligned_boundary() {
        let trigger = interval("1h");
        assert_eq!(
            next_fire_instant(&trigger, at("2026-06-15T12:00:00Z")),
            Some(at("2026-06-15T13:00:00Z")),
            "strictly after a boundary"
        );
        assert_eq!(
            next_fire_instant(&trigger, at("2026-06-15T12:00:01Z")),
            Some(at("2026-06-15T13:00:00Z"))
        );
        assert_eq!(
            next_fire_instant(&trigger, at("2026-06-15T12:59:59Z")),
            Some(at("2026-06-15T13:00:00Z"))
        );
        let after = at("2026-06-15T12:00:00Z");
        let next = next_fire_instant(&interval("90s"), after).expect("next");
        assert_eq!(
            next.timestamp() % 90,
            0,
            "boundaries are multiples of the interval from the epoch"
        );
        assert!(next > after && next <= after + chrono::Duration::seconds(90));
    }

    /// The instants an older relay's tick claims: the cron's own time inside a
    /// 60 s window, and the interval bucket `floor(now / interval) * interval`.
    /// The queue must compute the same ones, or the two paths would not collide
    /// on one claim during a rolling deploy.
    #[test]
    fn next_instants_are_the_instants_the_old_tick_claimed() {
        let now = at("2026-06-15T12:34:56Z");
        let bucket = |secs: i64| {
            DateTime::from_timestamp(now.timestamp().div_euclid(secs) * secs, 0).expect("bucket")
        };
        for (dur, secs) in [("60s", 60), ("15m", 900), ("1h", 3600), ("6h", 21_600)] {
            let boundary = bucket(secs);
            assert_eq!(
                next_fire_instant(&interval(dur), boundary - chrono::Duration::seconds(1)),
                Some(boundary),
                "interval {dur}"
            );
        }
        let window_start = now - chrono::Duration::seconds(60);
        let old_tick = schema::normalize_cron("* * * * *")
            .parse::<cron::Schedule>()
            .expect("cron")
            .after(&window_start)
            .next()
            .filter(|t| *t <= now)
            .expect("an instant in the window");
        assert_eq!(
            next_fire_instant(&cron("* * * * *"), window_start),
            Some(old_tick)
        );
    }
}
