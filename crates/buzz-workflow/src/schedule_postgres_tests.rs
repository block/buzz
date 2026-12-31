//! Postgres-backed tests for schedule workflows on the outbox: the writer
//! queues an item, a due item fires once and queues the next, and every way a
//! workflow can change leaves an item the handler safely ignores.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::workflow::{
    schedule_generation, ScheduledRunRequest, ScheduledRunStart, WORKFLOW_SCHEDULE_KIND,
};
use buzz_db::{Db, Scope};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::postgres_tests::{setup_channel, setup_db};
use crate::{next_fire_instant, schema, ScheduleFire, WorkflowConfig, WorkflowEngine};

struct Fixture {
    db: Db,
    engine: Arc<WorkflowEngine>,
    community: CommunityId,
    channel: Uuid,
    creator: Vec<u8>,
    owner: Vec<u8>,
}

async fn fixture() -> Fixture {
    let db = setup_db().await;
    let creator = nostr::Keys::generate().public_key().to_bytes().to_vec();
    let owner = nostr::Keys::generate().public_key().to_bytes().to_vec();
    let (community, channel) = setup_channel(&db, &creator, &owner).await;
    let engine = Arc::new(WorkflowEngine::new(db.clone(), WorkflowConfig::default()));
    Fixture {
        db,
        engine,
        community,
        channel,
        creator,
        owner,
    }
}

fn definition(name: &str, trigger: serde_json::Value) -> (String, Vec<u8>) {
    let json = serde_json::json!({
        "name": name,
        "trigger": trigger,
        "steps": [{"id": "s1", "action": "send_message", "text": "tick"}],
        "enabled": true,
    })
    .to_string();
    // Any distinct 32 bytes stand in for the definition hash.
    let mut hash = vec![0_u8; 32];
    for (i, byte) in json.bytes().enumerate() {
        hash[i % 32] ^= byte.wrapping_add(i as u8);
    }
    (json, hash)
}

fn cron(expr: &str) -> serde_json::Value {
    serde_json::json!({"on": "schedule", "cron": expr})
}

fn interval(dur: &str) -> serde_json::Value {
    serde_json::json!({"on": "schedule", "interval": dur})
}

fn trigger_of(json: &serde_json::Value) -> schema::TriggerDef {
    serde_json::from_value(json.clone()).expect("trigger")
}

/// `Utc::now()` plus `secs`, at whole-second precision (a payload instant).
fn instant(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(Utc::now().timestamp() + secs, 0).expect("instant")
}

fn payload(id: Uuid, hash: &[u8], generation: &str, at: DateTime<Utc>) -> serde_json::Value {
    serde_json::json!({
        "workflow_id": id.to_string(),
        "scheduled_for": at.timestamp(),
        "definition_hash": hex::encode(hash),
        "generation": generation,
    })
}

impl Fixture {
    fn scope(&self) -> Scope {
        Scope::Channel(self.community, self.channel)
    }

    /// Store a workflow through the writer the relay uses, queuing `first_fire`.
    async fn store(
        &self,
        id: Uuid,
        name: &str,
        trigger: &serde_json::Value,
        first_fire: Option<DateTime<Utc>>,
    ) -> Vec<u8> {
        let (json, hash) = definition(name, trigger.clone());
        self.db
            .upsert_workflow_scheduled(
                self.scope(),
                id,
                &self.owner,
                name,
                &json,
                &hash,
                first_fire,
            )
            .await
            .expect("store workflow");
        hash
    }

    /// The creation generation of the stored workflow; empty when it has no row.
    async fn generation(&self, id: Uuid) -> String {
        let created: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT created_at FROM workflows WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(id)
        .fetch_optional(self.db.pool())
        .await
        .expect("generation");
        created.map(schedule_generation).unwrap_or_default()
    }

    /// Fire the item of the stored workflow's current generation.
    async fn fire(&self, id: Uuid, hash: &[u8], at: DateTime<Utc>) -> ScheduleFire {
        let generation = self.generation(id).await;
        self.fire_generation(id, hash, &generation, at).await
    }

    async fn fire_generation(
        &self,
        id: Uuid,
        hash: &[u8],
        generation: &str,
        at: DateTime<Utc>,
    ) -> ScheduleFire {
        self.engine
            .fire_schedule_item(self.community, &payload(id, hash, generation, at))
            .await
    }

    async fn runs(&self, id: Uuid) -> usize {
        self.db
            .list_workflow_runs(Scope::Community(self.community), id, 50)
            .await
            .expect("list runs")
            .len()
    }

    async fn queued(&self, id: Uuid, hash: &[u8], at: DateTime<Utc>) -> bool {
        let generation = self.generation(id).await;
        self.db
            .schedule_item_exists(self.scope(), id, &generation, hash, at)
            .await
            .expect("item lookup")
    }

    async fn item_count(&self, id: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM outbox WHERE community_id = $1 AND kind = $2 \
             AND payload->>'workflow_id' = $3",
        )
        .bind(self.community.as_uuid())
        .bind(WORKFLOW_SCHEDULE_KIND)
        .bind(id.to_string())
        .fetch_one(self.db.pool())
        .await
        .expect("count items")
    }

    async fn fire_instants(&self, id: Uuid) -> Vec<i64> {
        let rows: Vec<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT scheduled_for FROM scheduled_workflow_fires \
             WHERE community_id = $1 AND workflow_id = $2 ORDER BY scheduled_for",
        )
        .bind(self.community.as_uuid())
        .bind(id)
        .fetch_all(self.db.pool())
        .await
        .expect("fires");
        rows.iter().map(DateTime::timestamp).collect()
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn storing_a_schedule_workflow_queues_one_item_in_its_channel() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let trigger = cron("0 3 * * *");
    let first = next_fire_instant(&trigger_of(&trigger), Utc::now()).expect("next");
    let hash = f.store(id, "queued", &trigger, Some(first)).await;
    assert!(f.queued(id, &hash, first).await);
    assert_eq!(f.item_count(id).await, 1);
    let channel: Uuid = sqlx::query_scalar(
        "SELECT channel_id FROM outbox WHERE community_id = $1 AND kind = $2 \
         AND payload->>'workflow_id' = $3",
    )
    .bind(f.community.as_uuid())
    .bind(WORKFLOW_SCHEDULE_KIND)
    .bind(id.to_string())
    .fetch_one(f.db.pool())
    .await
    .expect("channel");
    assert_eq!(channel, f.channel, "the item is in the workflow's channel");

    // The same version stored again queues nothing more.
    f.store(id, "queued", &trigger, Some(first)).await;
    assert_eq!(f.item_count(id).await, 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_workflow_without_a_schedule_or_that_is_disabled_queues_nothing() {
    let f = fixture().await;
    let message = Uuid::new_v4();
    f.store(
        message,
        "event",
        &serde_json::json!({"on": "message_posted"}),
        None,
    )
    .await;
    assert_eq!(f.item_count(message).await, 0);

    // An existing workflow that is disabled stays disabled when its definition
    // is stored again, so no item is queued for it.
    let id = Uuid::new_v4();
    let trigger = cron("0 3 * * *");
    let first = instant(3600);
    f.store(id, "disabled", &trigger, Some(first)).await;
    f.db.set_workflow_enabled(Scope::Community(f.community), id, false)
        .await
        .expect("disable");
    let edited = f
        .store(id, "disabled edited", &trigger, Some(instant(7200)))
        .await;
    assert_eq!(
        f.item_count(id).await,
        1,
        "only the item of the first write"
    );
    assert!(!f.queued(id, &edited, instant(7200)).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_rejected_write_queues_nothing() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let trigger = cron("0 3 * * *");
    f.store(id, "mine", &trigger, Some(instant(3600))).await;
    let (json, hash) = definition("theirs", trigger.clone());
    let stranger = nostr::Keys::generate().public_key().to_bytes().to_vec();
    f.db.ensure_user(Scope::Home(f.community), &stranger)
        .await
        .expect("user");
    let denied =
        f.db.upsert_workflow_scheduled(
            f.scope(),
            id,
            &stranger,
            "theirs",
            &json,
            &hash,
            Some(instant(7200)),
        )
        .await;
    assert!(denied.is_err(), "another owner cannot overwrite");
    assert_eq!(f.item_count(id).await, 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_due_item_fires_once_and_queues_the_next_instant() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let trigger = cron("0 3 * * *");
    let due = instant(-10);
    let hash = f.store(id, "cron", &trigger, Some(due)).await;

    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1);
    let next = next_fire_instant(&trigger_of(&trigger), Utc::now()).expect("next");
    assert!(
        f.queued(id, &hash, next).await,
        "the next instant is queued"
    );
    assert_eq!(f.fire_instants(id).await, vec![due.timestamp()]);

    // A retry of the same item (a crash after the claim, a lost finish) fires
    // nothing more and still queues the next item.
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1);
    assert_eq!(f.item_count(id).await, 2);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn racing_workers_fire_one_instant_once() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let hash = f.store(id, "race", &cron("0 3 * * *"), Some(due)).await;
    let (a, b, c) = tokio::join!(
        f.fire(id, &hash, due),
        f.fire(id, &hash, due),
        f.fire(id, &hash, due)
    );
    assert_eq!(
        (a, b, c),
        (ScheduleFire::Done, ScheduleFire::Done, ScheduleFire::Done)
    );
    assert_eq!(f.runs(id).await, 1);
}

/// During a rolling deploy an older relay still fires from its tick, which
/// claims the instant `floor(now / interval) * interval` before it creates a
/// run. The queue and that tick compute the same instant, so whichever claims
/// first fires it and the other fires nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_queue_and_an_older_relays_tick_fire_one_instant_once() {
    let f = fixture().await;
    let trigger = interval("60s");
    let bucket =
        DateTime::from_timestamp(Utc::now().timestamp().div_euclid(60) * 60, 0).expect("bucket");
    assert_eq!(
        next_fire_instant(&trigger_of(&trigger), bucket - chrono::Duration::seconds(1)),
        Some(bucket),
        "the queue's instant is the tick's bucket"
    );

    // The older relay claims first: the queue fires nothing.
    let tick_first = Uuid::new_v4();
    let hash = f
        .store(tick_first, "tick first", &trigger, Some(bucket))
        .await;
    let claimed =
        f.db.claim_scheduled_workflow_fire(f.scope(), tick_first, bucket)
            .await
            .expect("claim");
    assert!(claimed.is_some());
    assert_eq!(f.fire(tick_first, &hash, bucket).await, ScheduleFire::Done);
    assert_eq!(f.runs(tick_first).await, 0, "the tick owns this instant");

    // The queue fires first: the older relay's claim is refused.
    let queue_first = Uuid::new_v4();
    let hash = f
        .store(queue_first, "queue first", &trigger, Some(bucket))
        .await;
    assert_eq!(f.fire(queue_first, &hash, bucket).await, ScheduleFire::Done);
    assert_eq!(f.runs(queue_first).await, 1);
    assert!(f
        .db
        .claim_scheduled_workflow_fire(f.scope(), queue_first, bucket)
        .await
        .expect("claim")
        .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_edit_queues_its_own_item_and_the_old_version_fires_nothing() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let first = instant(3600);
    let old = f.store(id, "edited", &cron("0 3 * * *"), Some(first)).await;
    let edited = f.store(id, "edited", &cron("0 4 * * *"), Some(first)).await;
    assert_ne!(old, edited);
    assert!(
        f.queued(id, &old, first).await && f.queued(id, &edited, first).await,
        "an edit that keeps the next instant still queues its own item"
    );

    let due = instant(-5);
    assert_eq!(f.fire(id, &old, due).await, ScheduleFire::Done);
    assert_eq!(
        f.runs(id).await,
        0,
        "the replaced version's item fires nothing"
    );
    assert_eq!(f.fire(id, &edited, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_disabled_workflow_fires_nothing_and_queues_nothing_more() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let hash = f.store(id, "off", &cron("0 3 * * *"), Some(due)).await;

    f.db.set_workflow_enabled(Scope::Community(f.community), id, false)
        .await
        .expect("disable");
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 0);
    assert_eq!(
        f.item_count(id).await,
        1,
        "no next item for a disabled workflow"
    );

    // Archived by status is the same.
    f.db.set_workflow_enabled(Scope::Community(f.community), id, true)
        .await
        .expect("enable");
    f.db.update_workflow_status(
        Scope::Community(f.community),
        id,
        buzz_db::workflow::WorkflowStatus::Archived,
    )
    .await
    .expect("archive");
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn losing_the_owners_membership_disables_the_workflow_for_its_item() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let hash = f
        .store(id, "owner leaves", &cron("0 3 * * *"), Some(due))
        .await;
    let disabled =
        f.db.disable_workflows_for_owner_in_channel(f.scope(), &f.owner)
            .await
            .expect("disable");
    assert_eq!(disabled, 1);
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_deleted_workflow_fires_nothing_and_its_fires_go_with_it() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let hash = f.store(id, "gone", &cron("0 3 * * *"), Some(due)).await;
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.fire_instants(id).await.len(), 1);

    let outcome =
        f.db.delete_workflow_by_coordinate(
            Scope::Community(f.community),
            &f.owner,
            &id.to_string(),
            Utc::now().timestamp() + 10,
        )
        .await
        .expect("delete");
    assert!(outcome.changed);
    assert!(f.fire_instants(id).await.is_empty());
    let next = instant(-1);
    assert_eq!(f.fire(id, &hash, next).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 0);
    assert_eq!(
        f.item_count(id).await,
        2,
        "nothing is queued for a deleted workflow"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_workflow_with_the_home_channel_or_none_fires_nothing() {
    let f = fixture().await;
    let (json, hash) = definition("no channel", cron("0 3 * * *"));
    let none =
        f.db.create_workflow(
            Scope::Home(f.community),
            &f.owner,
            "no channel",
            &json,
            &hash,
        )
        .await
        .expect("create");
    let nil = Uuid::new_v4();
    f.store(nil, "home channel", &cron("0 3 * * *"), None).await;
    sqlx::query("UPDATE workflows SET channel_id = $3 WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(nil)
        .bind(buzz_db::HOME_CHANNEL_ID)
        .execute(f.db.pool())
        .await
        .expect("store the home channel");
    let due = instant(-5);
    for id in [none, nil] {
        let stored =
            f.db.get_workflow(Scope::Community(f.community), id)
                .await
                .expect("workflow");
        assert_eq!(stored.channel_id, None);
        assert_eq!(
            f.fire(id, &stored.definition_hash, due).await,
            ScheduleFire::Done
        );
        assert_eq!(f.runs(id).await, 0, "a run needs a channel");
        assert!(f.fire_instants(id).await.is_empty());
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn banned_owners_do_not_consume_the_instants_claim() {
    let f = fixture().await;
    let human = nostr::Keys::generate().public_key().to_bytes().to_vec();
    let agent = nostr::Keys::generate().public_key().to_bytes().to_vec();
    for user in [&human, &agent] {
        f.db.ensure_user(Scope::Home(f.community), user)
            .await
            .expect("user");
    }
    assert!(f
        .db
        .set_agent_owner(Scope::Home(f.community), &agent, &human)
        .await
        .expect("set agent owner"));
    f.db.add_member(
        f.scope(),
        &agent,
        buzz_db::channel::MemberRole::Member,
        Some(&f.creator),
    )
    .await
    .expect("add agent member");

    let due = instant(-5);
    let mut ids = Vec::new();
    for (owner, name) in [
        (&f.owner, "banned owner"),
        (&agent, "banned agent owner"),
        (&f.creator, "control"),
    ] {
        let id = Uuid::new_v4();
        let (json, hash) = definition(name, cron("0 3 * * *"));
        f.db.upsert_workflow_scheduled(f.scope(), id, owner, name, &json, &hash, Some(due))
            .await
            .expect("store");
        ids.push((id, hash));
    }
    f.db.ban_community_member(Scope::Home(f.community), &f.owner, &f.creator, None, None)
        .await
        .expect("ban owner");
    f.db.ban_community_member(Scope::Home(f.community), &human, &f.creator, None, None)
        .await
        .expect("ban the agent's human owner");
    for (id, hash) in &ids {
        assert_eq!(f.fire(*id, hash, due).await, ScheduleFire::Done);
    }
    assert_eq!(f.runs(ids[0].0).await, 0, "a banned owner must not fire");
    assert_eq!(
        f.runs(ids[1].0).await,
        0,
        "a banned human owner must not fire"
    );
    assert_eq!(f.runs(ids[2].0).await, 1, "the control fires");

    for pubkey in [&f.owner, &human] {
        assert!(f
            .db
            .unban_community_member(Scope::Home(f.community), pubkey, &f.creator)
            .await
            .expect("unban"));
    }
    for (id, hash) in &ids {
        assert_eq!(f.fire(*id, hash, due).await, ScheduleFire::Done);
    }
    assert_eq!(f.runs(ids[0].0).await, 1, "the denial left the claim free");
    assert_eq!(f.runs(ids[1].0).await, 1);
    assert_eq!(f.runs(ids[2].0).await, 1, "its claim was already taken");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_instant_more_than_five_minutes_late_is_skipped_and_the_chain_continues() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let trigger = cron("0 3 * * *");
    let late = instant(-600);
    let hash = f.store(id, "late", &trigger, Some(late)).await;
    assert_eq!(f.fire(id, &hash, late).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 0);
    let next = next_fire_instant(&trigger_of(&trigger), Utc::now()).expect("next");
    assert!(f.queued(id, &hash, next).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_early_item_is_deferred_and_fires_nothing() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let at = instant(3600);
    let hash = f.store(id, "early", &cron("0 3 * * *"), Some(at)).await;
    match f.fire(id, &hash, at).await {
        ScheduleFire::Defer(after) => assert!(after > Duration::from_secs(3500)),
        other => panic!("expected a deferral, got {other:?}"),
    }
    assert_eq!(f.runs(id).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_archived_community_defers_its_items_until_restored() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let hash = f.store(id, "archived", &cron("0 3 * * *"), Some(due)).await;
    sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
        .bind(f.community.as_uuid())
        .execute(f.db.pool())
        .await
        .expect("archive");
    assert_eq!(
        f.fire(id, &hash, due).await,
        ScheduleFire::Defer(Duration::from_secs(600))
    );
    assert_eq!(f.runs(id).await, 0);
    sqlx::query("UPDATE communities SET archived_at = NULL WHERE id = $1")
        .bind(f.community.as_uuid())
        .execute(f.db.pool())
        .await
        .expect("restore");
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_malformed_payload_fails_and_a_missing_workflow_is_done() {
    let f = fixture().await;
    assert!(matches!(
        f.engine
            .fire_schedule_item(f.community, &serde_json::json!({"workflow_id": "x"}))
            .await,
        ScheduleFire::Fail(_)
    ));
    assert_eq!(
        f.fire(Uuid::new_v4(), &[1; 32], instant(-1)).await,
        ScheduleFire::Done
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn each_fire_prunes_only_its_workflows_old_claims() {
    let f = fixture().await;
    let (id, other) = (Uuid::new_v4(), Uuid::new_v4());
    let due = instant(-5);
    let hash = f.store(id, "prune", &cron("0 3 * * *"), Some(due)).await;
    f.store(other, "other", &cron("0 3 * * *"), None).await;
    let old = instant(-10 * 24 * 3600);
    let recent = instant(-24 * 3600);
    for (workflow, at) in [(id, old), (id, recent), (other, old)] {
        f.db.claim_scheduled_workflow_fire(f.scope(), workflow, at)
            .await
            .expect("claim")
            .expect("won");
    }
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(
        f.fire_instants(id).await,
        vec![recent.timestamp(), due.timestamp()],
        "the ten-day-old claim went, the day-old claim and the new one stay"
    );
    assert_eq!(f.fire_instants(other).await, vec![old.timestamp()]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_sweep_queues_a_missing_item_once_and_fires_nothing() {
    let f = fixture().await;
    let trigger = cron("0 3 * * *");
    let (json, hash) = definition("old relay write", trigger.clone());
    let id =
        f.db.create_workflow(f.scope(), &f.owner, "old relay write", &json, &hash)
            .await
            .expect("create");
    let off =
        f.db.create_workflow(f.scope(), &f.owner, "off", &json, &[9; 32])
            .await
            .expect("create");
    f.db.set_workflow_enabled(Scope::Community(f.community), off, false)
        .await
        .expect("disable");
    assert_eq!(f.item_count(id).await, 0);

    let now = Utc::now();
    f.engine.queue_missing_schedule_items(now, None, 500).await;
    f.engine.queue_missing_schedule_items(now, None, 500).await;
    let next = next_fire_instant(&trigger_of(&trigger), now).expect("next");
    assert!(f.queued(id, &hash, next).await);
    assert_eq!(f.item_count(id).await, 1, "two passes queue one item");
    assert_eq!(f.item_count(off).await, 0, "a disabled workflow gets none");
    assert_eq!(f.runs(id).await, 0, "the sweep never fires");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_sweep_and_the_queue_agree_on_the_next_instant_after_a_fire() {
    let f = fixture().await;
    let trigger = interval("60s");
    let due =
        DateTime::from_timestamp(Utc::now().timestamp().div_euclid(60) * 60, 0).expect("bucket");
    let id = Uuid::new_v4();
    let hash = f.store(id, "chain", &trigger, Some(due)).await;
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    // The sweep runs between the fire and the next instant.
    f.engine
        .queue_missing_schedule_items(Utc::now(), None, 500)
        .await;
    assert_eq!(
        f.item_count(id).await,
        2,
        "the fired item and one next item"
    );
}

impl Fixture {
    /// What the worker would hand `start_scheduled_run` for version `hash` of
    /// the stored workflow, read now.
    async fn request_for(&self, id: Uuid, hash: &[u8], at: DateTime<Utc>) -> OwnedRequest {
        OwnedRequest {
            workflow_id: id,
            scheduled_for: at,
            hash: hash.to_vec(),
            generation: self.generation(id).await,
            owner: self.owner.clone(),
            channel: self.channel,
            context: serde_json::json!({"channel_id": self.channel.to_string()}),
        }
    }

    async fn start(&self, request: &OwnedRequest) -> ScheduledRunStart {
        self.db
            .start_scheduled_run(
                self.scope(),
                &ScheduledRunRequest {
                    workflow_id: request.workflow_id,
                    scheduled_for: request.scheduled_for,
                    definition_hash: &request.hash,
                    generation: &request.generation,
                    owner_pubkey: &request.owner,
                    channel_id: request.channel,
                    trigger_context: &request.context,
                },
            )
            .await
            .expect("start run")
    }
}

struct OwnedRequest {
    workflow_id: Uuid,
    scheduled_for: DateTime<Utc>,
    hash: Vec<u8>,
    generation: String,
    owner: Vec<u8>,
    channel: Uuid,
    context: serde_json::Value,
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_edit_that_commits_after_the_lookup_cannot_fire_the_old_definition() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let old = f.store(id, "edited", &cron("0 3 * * *"), Some(due)).await;
    // The worker validated version A and now waits; an edit commits for the
    // same boundary before it claims.
    let request = f.request_for(id, &old, due).await;
    let edited = f.store(id, "edited", &cron("0 4 * * *"), Some(due)).await;
    assert_eq!(f.start(&request).await, ScheduledRunStart::Stale);
    assert_eq!(f.runs(id).await, 0, "no run of the old definition");
    assert!(
        f.fire_instants(id).await.is_empty(),
        "the stale attempt claimed nothing, so the new version owns the instant"
    );
    assert_eq!(f.fire(id, &edited, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1, "the new version fires the instant");

    // A disable in between is the same.
    let off = Uuid::new_v4();
    let hash = f.store(off, "off", &cron("0 3 * * *"), Some(due)).await;
    let request = f.request_for(off, &hash, due).await;
    f.db.set_workflow_enabled(Scope::Community(f.community), off, false)
        .await
        .expect("disable");
    assert_eq!(f.start(&request).await, ScheduledRunStart::Stale);
    assert_eq!(f.runs(off).await, 0);
    assert!(f.fire_instants(off).await.is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_worker_waiting_on_a_row_lock_sees_the_edit_that_commits_first() {
    a_worker_waiting_on_the_row_lock_sees_the_change(false).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_worker_waiting_on_a_row_lock_sees_the_disable_that_commits_first() {
    a_worker_waiting_on_the_row_lock_sees_the_change(true).await;
}

async fn a_worker_waiting_on_the_row_lock_sees_the_change(disable: bool) {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let old = f.store(id, "locked", &cron("0 3 * * *"), Some(due)).await;
    let generation = f.generation(id).await;

    // An edit (or a disable) is in flight and holds the row.
    let mut tx = f.db.pool().begin().await.expect("begin");
    let editor: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .expect("backend pid");
    if disable {
        sqlx::query("UPDATE workflows SET enabled = FALSE WHERE community_id = $1 AND id = $2")
            .bind(f.community.as_uuid())
            .bind(id)
            .execute(&mut *tx)
            .await
            .expect("disable");
    } else {
        sqlx::query(
            "UPDATE workflows SET definition_hash = $3 WHERE community_id = $1 AND id = $2",
        )
        .bind(f.community.as_uuid())
        .bind(id)
        .bind(vec![7_u8; 32])
        .execute(&mut *tx)
        .await
        .expect("edit");
    }
    let engine = f.engine.clone();
    let community = f.community;
    let payload = payload(id, &old, &generation, due);
    let worker = tokio::spawn(async move { engine.fire_schedule_item(community, &payload).await });
    // The worker read the old row and passed its checks: wait, within a
    // bound, until its claim of the row is blocked behind the editor.
    let mut blocked = false;
    for _ in 0..200 {
        blocked = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity a \
             WHERE a.datname = current_database() AND $1 = ANY(pg_blocking_pids(a.pid)) \
             AND a.query LIKE '%FOR SHARE%')",
        )
        .bind(editor)
        .fetch_one(f.db.pool())
        .await
        .expect("blocking pids");
        if blocked || worker.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        blocked,
        "disable={disable}: the worker's claim never waited on the row lock"
    );
    tx.commit().await.expect("commit");
    assert_eq!(worker.await.expect("worker"), ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 0, "disable={disable}: no stale run");
    assert!(f.fire_instants(id).await.is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_run_insert_leaves_no_claim_and_the_retry_fires_once() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let hash = f.store(id, "crash", &cron("0 3 * * *"), Some(due)).await;
    sqlx::query(
        "CREATE FUNCTION fail_run() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'run insert failed'; END $$",
    )
    .execute(f.db.pool())
    .await
    .expect("function");
    sqlx::query(
        "CREATE TRIGGER fail_run BEFORE INSERT ON workflow_runs \
         FOR EACH ROW EXECUTE FUNCTION fail_run()",
    )
    .execute(f.db.pool())
    .await
    .expect("trigger");

    assert!(matches!(
        f.fire(id, &hash, due).await,
        ScheduleFire::Retry(_)
    ));
    assert_eq!(f.runs(id).await, 0);
    assert!(
        f.fire_instants(id).await.is_empty(),
        "the claim rolled back with the run"
    );

    sqlx::query("DROP TRIGGER fail_run ON workflow_runs")
        .execute(f.db.pool())
        .await
        .expect("drop trigger");
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1, "the retry fires the instant");
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1, "and only once");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_recreated_workflow_does_not_run_off_the_old_rows_delayed_item() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let trigger = cron("0 3 * * *");
    let due = instant(-5);
    let hash = f.store(id, "phoenix", &trigger, Some(due)).await;
    let old_generation = f.generation(id).await;

    f.db.delete_workflow_by_coordinate(
        Scope::Community(f.community),
        &f.owner,
        &id.to_string(),
        Utc::now().timestamp() + 10,
    )
    .await
    .expect("delete");
    // The same id and the same definition, back before its first instant.
    let again = f.store(id, "phoenix", &trigger, Some(instant(3600))).await;
    assert_eq!(hash, again, "identical definition");
    assert_ne!(f.generation(id).await, old_generation);

    assert_eq!(
        f.fire_generation(id, &hash, &old_generation, due).await,
        ScheduleFire::Done
    );
    assert_eq!(f.runs(id).await, 0, "the old row's item fires nothing");
    assert!(f.fire_instants(id).await.is_empty());
    assert_eq!(
        f.fire(id, &hash, due).await,
        ScheduleFire::Done,
        "the new row's own item is a separate item"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_authority_read_is_retried_and_fires_once_when_it_recovers() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let due = instant(-5);
    let hash = f.store(id, "flaky", &cron("0 3 * * *"), Some(due)).await;

    sqlx::query("ALTER TABLE channel_members RENAME TO channel_members_away")
        .execute(f.db.pool())
        .await
        .expect("rename away");
    assert!(
        matches!(f.fire(id, &hash, due).await, ScheduleFire::Retry(_)),
        "a failed lookup is not a denial"
    );
    assert_eq!(f.runs(id).await, 0);
    assert!(f.fire_instants(id).await.is_empty(), "nothing was claimed");

    sqlx::query("ALTER TABLE channel_members_away RENAME TO channel_members")
        .execute(f.db.pool())
        .await
        .expect("rename back");
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1);
    assert_eq!(f.fire(id, &hash, due).await, ScheduleFire::Done);
    assert_eq!(f.runs(id).await, 1, "fired once");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_sweep_reaches_an_uncovered_workflow_behind_a_full_page_of_covered_ones() {
    let f = fixture().await;
    let trigger = cron("0 3 * * *");
    let now = Utc::now();
    let next = next_fire_instant(&trigger_of(&trigger), now).expect("next");
    // Four workflows with one `created_at`; the greatest id is the uncovered
    // one, behind a page of three covered ones.
    let mut ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
    ids.sort();
    let tied = DateTime::from_timestamp(now.timestamp() - 3600, 0).expect("created_at");
    let mut hashes = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        hashes.push(f.store(*id, &format!("tied {i}"), &trigger, None).await);
    }
    sqlx::query("UPDATE workflows SET created_at = $2 WHERE community_id = $1")
        .bind(f.community.as_uuid())
        .bind(tied)
        .execute(f.db.pool())
        .await
        .expect("tie created_at");
    for (id, hash) in ids.iter().zip(&hashes).take(3) {
        f.db.enqueue_workflow_schedule(f.scope(), *id, &schedule_generation(tied), hash, next)
            .await
            .expect("cover");
    }
    assert_eq!(f.item_count(ids[3]).await, 0);

    // A page of three would be all covered workflows if they were not left out.
    let resume = f.engine.queue_missing_schedule_items(now, None, 3).await;
    assert_eq!(f.item_count(ids[3]).await, 1, "the uncovered one is queued");
    assert!(resume.is_none(), "a short page starts the next pass over");
    for id in &ids[..3] {
        assert_eq!(f.item_count(*id).await, 1, "covered ones are left alone");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_workflow_the_sweep_cannot_queue_does_not_pin_the_page() {
    let f = fixture().await;
    let (json, hash) = definition("bad cron", cron("not a cron"));
    let broken =
        f.db.create_workflow(f.scope(), &f.owner, "bad cron", &json, &hash)
            .await
            .expect("create");
    let (json, hash) = definition("good", cron("0 3 * * *"));
    let good =
        f.db.create_workflow(f.scope(), &f.owner, "good", &json, &hash)
            .await
            .expect("create");
    let now = Utc::now();

    // The broken workflow is first in order and fills the page of one.
    let resume = f.engine.queue_missing_schedule_items(now, None, 1).await;
    assert_eq!(f.item_count(broken).await, 0);
    assert_eq!(f.item_count(good).await, 0);
    assert!(resume.is_some(), "a full page resumes after its last row");
    // The next pass moves past it.
    let resume = f
        .engine
        .queue_missing_schedule_items(now, resume.as_ref(), 1)
        .await;
    assert_eq!(f.item_count(good).await, 1, "the page moved on");
    assert!(
        resume.is_some(),
        "page full again, wrap happens on the next read"
    );
}
