use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_core::CommunityId;
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::{AbandonedItem, Claim, ClaimedItem, Finish, Scope};

const KIND: &str = "test.kind";

/// A queue that serves scripted scans and claims and records every call.
/// `finish` answers as the store would for a claim it still holds.
#[derive(Default)]
struct FakeQueue {
    /// `due_scopes` answers in order; an empty scan once they run out.
    scans: Mutex<VecDeque<Result<Vec<Scope>, DbError>>>,
    /// `claim` answers in order; an empty claim once they run out.
    claims: Mutex<VecDeque<Claim>>,
    /// When each scan ran, and the communities it skipped.
    scan_calls: Mutex<Vec<(Instant, Vec<CommunityId>)>>,
    /// The scope and limit of each claim.
    claim_calls: Mutex<Vec<(Scope, i64)>>,
    /// Each finish, and when it ran.
    finishes: Mutex<Vec<(Uuid, Finish, Instant)>>,
    prune_scans: AtomicUsize,
}

impl FakeQueue {
    fn new(
        scans: impl IntoIterator<Item = Result<Vec<Scope>, DbError>>,
        claims: impl IntoIterator<Item = Claim>,
    ) -> Arc<Self> {
        Arc::new(Self {
            scans: Mutex::new(scans.into_iter().collect()),
            claims: Mutex::new(claims.into_iter().collect()),
            ..Self::default()
        })
    }

    /// One scan of one scope that claims `items`.
    fn serving(items: Vec<ClaimedItem>) -> Arc<Self> {
        Self::new(
            [Ok(vec![scope(1)])],
            [Claim {
                items,
                abandoned: Vec::new(),
            }],
        )
    }

    fn finishes(&self) -> Vec<(Uuid, Finish)> {
        self.finishes
            .lock()
            .expect("finishes")
            .iter()
            .map(|(id, finish, _)| (*id, finish.clone()))
            .collect()
    }

    fn scans(&self) -> usize {
        self.scan_calls.lock().expect("scan calls").len()
    }
}

impl Queue for Arc<FakeQueue> {
    async fn due_scopes(
        &self,
        kind: &'static str,
        skip: &[CommunityId],
        _: i64,
    ) -> Result<Vec<Scope>, DbError> {
        assert_eq!(kind, KIND);
        self.scan_calls
            .lock()
            .expect("scan calls")
            .push((Instant::now(), skip.to_vec()));
        self.scans
            .lock()
            .expect("scans")
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    async fn claim(
        &self,
        scope: Scope,
        kind: &'static str,
        limit: i64,
        _: Duration,
    ) -> Result<Claim, DbError> {
        assert_eq!(kind, KIND);
        self.claim_calls
            .lock()
            .expect("claim calls")
            .push((scope, limit));
        Ok(self
            .claims
            .lock()
            .expect("claims")
            .pop_front()
            .unwrap_or_default())
    }

    async fn finish(&self, item: &ClaimedItem, finish: Finish) -> Result<Finished, DbError> {
        let finished = match &finish {
            Finish::Done { .. } => Finished::Done,
            Finish::Retry { .. } if item.attempt >= item.max_attempts => Finished::Exhausted,
            Finish::Retry { .. } => Finished::Retrying,
            Finish::Release { .. } => Finished::Released,
            Finish::Fail { .. } => Finished::Failed,
        };
        self.finishes
            .lock()
            .expect("finishes")
            .push((item.id, finish, Instant::now()));
        Ok(finished)
    }

    async fn finished_scopes(
        &self,
        _: &'static str,
        _: Duration,
        _: Duration,
        _: &[CommunityId],
        _: i64,
    ) -> Result<Vec<Scope>, DbError> {
        self.prune_scans.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }

    async fn prune(
        &self,
        _: Scope,
        _: &'static str,
        _: Duration,
        _: Duration,
        _: i64,
    ) -> Result<u64, DbError> {
        Ok(0)
    }
}

/// A handler that records when each call starts, then returns the outcome
/// scripted in the item's payload `"outcome"` after an optional
/// `"sleep_ms"`.
#[derive(Default)]
struct ScriptedHandler {
    starts: Mutex<Vec<Instant>>,
}

impl Handler for Arc<ScriptedHandler> {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        self.starts.lock().expect("starts").push(Instant::now());
        if let Some(ms) = item.payload.get("sleep_ms").and_then(|v| v.as_u64()) {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let error = || "boom".to_owned();
        match item.payload["outcome"].as_str() {
            Some("done") => Outcome::Done,
            Some("retry") => Outcome::Retry {
                error: error(),
                after: None,
            },
            Some("retry_after") => Outcome::Retry {
                error: error(),
                after: Some(Duration::from_secs(42)),
            },
            Some("defer") => Outcome::Defer {
                after: Duration::from_secs(7),
            },
            _ => Outcome::Fail { error: error() },
        }
    }
}

fn scope(n: u128) -> Scope {
    (CommunityId::from_uuid(Uuid::from_u128(n)), None)
}

fn item(outcome: &str, attempt: i32) -> ClaimedItem {
    ClaimedItem {
        community: scope(1).0,
        channel_id: None,
        id: Uuid::now_v7(),
        kind: KIND.to_owned(),
        payload: serde_json::json!({ "outcome": outcome }),
        attempt,
        max_attempts: 3,
        created_at: chrono::Utc::now() - chrono::Duration::seconds(5),
        claim_id: Uuid::now_v7(),
    }
}

fn slow(outcome: &str, attempt: i32, sleep_ms: u64) -> ClaimedItem {
    let mut slow = item(outcome, attempt);
    slow.payload = serde_json::json!({ "outcome": outcome, "sleep_ms": sleep_ms });
    slow
}

fn policy() -> Policy {
    Policy {
        keep_done: true,
        ..Policy::new(KIND)
    }
}

fn worker(queue: &Arc<FakeQueue>, policy: Policy) -> Worker<Arc<FakeQueue>, Arc<ScriptedHandler>> {
    Worker::new(
        Arc::clone(queue),
        Arc::new(ScriptedHandler::default()),
        policy,
    )
}

/// `buzz_outbox_items_total` by outcome, and the number of age samples.
fn snapshot(snapshotter: &Snapshotter) -> (BTreeMap<String, u64>, usize) {
    let mut counts = BTreeMap::new();
    let mut ages = 0;
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        let labels: BTreeMap<_, _> = key
            .key()
            .labels()
            .map(|label| (label.key().to_owned(), label.value().to_owned()))
            .collect();
        assert_eq!(labels.get("kind").map(String::as_str), Some(KIND));
        match (key.key().name(), value) {
            ("buzz_outbox_items_total", DebugValue::Counter(n)) => {
                counts.insert(labels["outcome"].clone(), n);
            }
            ("buzz_outbox_age_seconds", DebugValue::Histogram(samples)) => {
                assert!(samples.iter().all(|s| s.into_inner() >= 5.0), "{samples:?}");
                ages += samples.len();
            }
            other => panic!("unexpected metric {other:?}"),
        }
    }
    (counts, ages)
}

/// Each handler outcome becomes the matching finish, with the policy's
/// done records and backoff, and every claim end is counted by outcome.
#[tokio::test(flavor = "current_thread")]
async fn tick_records_each_outcome_as_its_finish_and_metric() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let items = vec![
        item("done", 1),
        item("retry", 2),
        item("retry_after", 1),
        item("fail", 1),
        item("retry", 3),
        item("defer", 2),
    ];
    let queue = FakeQueue::new(
        [Ok(vec![scope(1)])],
        [Claim {
            items: items.clone(),
            abandoned: vec![AbandonedItem {
                kind: KIND.to_owned(),
                reason: AbandonReason::Expired,
                created_at: chrono::Utc::now(),
            }],
        }],
    );
    let policy = policy();
    let report = worker(&queue, policy.clone())
        .tick(&CancellationToken::new())
        .await
        .expect("tick");
    assert_eq!(
        report,
        TickReport {
            claimed: 6,
            done: 1,
            retried: 2,
            deferred: 1,
            released: 0,
            failed: 2,
            abandoned: 1,
            lost: 0,
            more: false,
        }
    );
    let retry = |item: &ClaimedItem| Finish::Retry {
        after: policy.retry_delay(item.id, item.attempt),
        error: "boom".into(),
    };
    let mut finishes = queue.finishes();
    finishes.sort_by_key(|(id, _)| items.iter().position(|item| item.id == *id));
    assert_eq!(
        finishes,
        vec![
            (items[0].id, Finish::Done { keep: true }),
            (items[1].id, retry(&items[1])),
            (
                items[2].id,
                Finish::Retry {
                    after: Duration::from_secs(42),
                    error: "boom".into(),
                }
            ),
            (
                items[3].id,
                Finish::Fail {
                    error: "boom".into()
                }
            ),
            (items[4].id, retry(&items[4])),
            (
                items[5].id,
                Finish::Release {
                    after: Duration::from_secs(7)
                }
            ),
        ]
    );
    let (counts, ages) = snapshot(&snapshotter);
    let expected: BTreeMap<String, u64> = [
        ("done", 1),
        ("retry", 2),
        ("deferred", 1),
        ("failed", 1),
        ("exhausted", 1),
        ("expired", 1),
    ]
    .into_iter()
    .map(|(outcome, n)| (outcome.to_owned(), n))
    .collect();
    assert_eq!(counts, expected);
    assert_eq!(ages, 6, "one age sample per leased item");
}

/// Every item of a batch starts at once. A slow handler is abandoned at the
/// batch deadline, the lease less its margin, and retried; no finish comes
/// after the deadline; and a fast item on its last attempt finishes at once
/// instead of waiting behind its slow peers.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_batch_runs_at_once_and_finishes_before_its_lease_ends() {
    let items = vec![
        slow("done", 1, 120_000),
        slow("done", 1, 120_000),
        slow("done", 2, 120_000),
        item("done", 3),
    ];
    let queue = FakeQueue::serving(items.clone());
    let policy = policy();
    let handler = Arc::new(ScriptedHandler::default());
    let mut worker = Worker::new(Arc::clone(&queue), Arc::clone(&handler), policy.clone());
    let started = Instant::now();
    let deadline = started + Duration::from_secs(55);

    let report = worker.tick(&CancellationToken::new()).await.expect("tick");
    assert_eq!((report.done, report.retried), (1, 3));
    assert_eq!(Instant::now(), deadline, "the tick ends at the deadline");
    let starts = handler.starts.lock().expect("starts").clone();
    assert_eq!(starts, vec![started; 4], "every item starts at once");
    let finishes = queue.finishes.lock().expect("finishes").clone();
    assert_eq!(finishes.len(), 4);
    for (id, finish, at) in &finishes {
        assert!(*at <= deadline, "a finish after the deadline");
        let item = items.iter().find(|item| item.id == *id).expect("item");
        if item.attempt == 3 {
            assert_eq!(*finish, Finish::Done { keep: true });
            assert_eq!(*at, started, "a fast item does not wait for its peers");
        } else {
            assert_eq!(
                *finish,
                Finish::Retry {
                    after: policy.retry_delay(item.id, item.attempt),
                    error: "handler ran past its lease".into(),
                }
            );
            assert_eq!(*at, deadline);
        }
    }
}

/// A batch claimed after shutdown is released unattempted and keeps its
/// attempts. A shutdown while handlers run lets them finish as usual.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn shutdown_releases_unstarted_items_and_lets_started_ones_finish() {
    let items = vec![item("done", 1), item("done", 1)];
    let queue = FakeQueue::serving(items.clone());
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    let report = worker(&queue, policy())
        .tick(&shutdown)
        .await
        .expect("tick");
    assert_eq!((report.released, report.done), (2, 0));
    let release = Finish::Release {
        after: Duration::ZERO,
    };
    assert_eq!(
        queue.finishes(),
        vec![(items[0].id, release.clone()), (items[1].id, release)]
    );

    let items = vec![slow("done", 1, 1_000), slow("fail", 1, 2_000)];
    let queue = FakeQueue::serving(items.clone());
    let shutdown = CancellationToken::new();
    let cancel = {
        let shutdown = shutdown.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            shutdown.cancel();
        }
    };
    let mut worker = worker(&queue, policy());
    let (report, ()) = tokio::join!(worker.tick(&shutdown), cancel);
    let report = report.expect("tick");
    assert_eq!((report.done, report.failed, report.released), (1, 1, 0));
}

/// Claims take turns over the scanned scopes, each up to its share of the
/// batch. A scope whose claim comes back empty, such as one in a fenced
/// community, is skipped by the next scans until the poll interval passes.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn claims_share_the_batch_and_skip_empty_communities() {
    let full = |n: usize| Claim {
        items: (0..n).map(|_| item("done", 1)).collect(),
        abandoned: Vec::new(),
    };
    let queue = FakeQueue::new(
        [
            Ok(vec![scope(1), scope(2), scope(3)]),
            Ok(vec![scope(1)]),
            Ok(Vec::new()),
        ],
        [full(3), Claim::default(), full(1), full(2)],
    );
    let policy = Policy {
        batch: 10,
        poll_interval: Duration::from_secs(1),
        ..policy()
    };
    let mut worker = worker(&queue, policy);
    let shutdown = CancellationToken::new();

    let report = worker.tick(&shutdown).await.expect("first tick");
    assert_eq!(report.claimed, 4);
    assert!(report.more, "scope 1 filled its share");
    assert_eq!(
        *queue.claim_calls.lock().expect("claim calls"),
        vec![(scope(1), 3), (scope(2), 3), (scope(3), 3)]
    );
    let report = worker.tick(&shutdown).await.expect("second tick");
    assert_eq!((report.claimed, report.more), (2, false));
    tokio::time::advance(Duration::from_secs(1)).await;
    worker.tick(&shutdown).await.expect("third tick");
    let skips: Vec<Vec<CommunityId>> = queue
        .scan_calls
        .lock()
        .expect("scan calls")
        .iter()
        .map(|(_, skip)| skip.clone())
        .collect();
    assert_eq!(
        skips,
        vec![Vec::new(), vec![scope(2).0], Vec::new()],
        "the empty community is skipped until the poll interval passes"
    );
}

/// Database errors back off exponentially up to the cap, and a wake does
/// not cut that wait short but is not lost either. An idle worker polls at
/// its interval unless woken. Cancelling stops the loop.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn run_backs_off_on_database_errors_and_wakes_when_idle() {
    let errors = (0..4).map(|_| Err(DbError::InvalidData("down".into())));
    let queue = FakeQueue::new(errors, []);
    let policy = Policy {
        poll_interval: Duration::from_secs(1),
        db_backoff_max: Duration::from_secs(4),
        ..policy()
    };
    let worker = worker(&queue, policy);
    let waker = worker.waker();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(worker.run(shutdown.clone()));
    let calls = || queue.scans();
    let advance = |secs: f64| tokio::time::advance(Duration::from_secs_f64(secs));

    tokio::task::yield_now().await;
    assert_eq!(calls(), 1, "first scan fails at once");
    assert_eq!(
        queue.prune_scans.load(Ordering::SeqCst),
        1,
        "prunes at start"
    );
    waker.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(calls(), 1, "a wake does not cut a backoff short");
    // Backoffs of 1, 2 and 4 seconds.
    for (wait, total) in [(1.0, 2), (2.0, 3), (4.0, 4)] {
        advance(wait - 0.01).await;
        assert_eq!(calls(), total - 1, "still backing off before scan {total}");
        advance(0.01).await;
        tokio::task::yield_now().await;
        assert_eq!(calls(), total);
    }
    // The fourth backoff is capped at 4 seconds. The fifth scan succeeds,
    // empty, and the wake kept from the backoff ends the first idle wait at
    // once.
    advance(3.99).await;
    assert_eq!(calls(), 4, "the capped backoff is still running");
    advance(0.01).await;
    tokio::task::yield_now().await;
    assert_eq!(calls(), 6);
    // Idle now: the worker polls every second, and a wake ends the wait.
    advance(0.99).await;
    assert_eq!(calls(), 6);
    advance(0.01).await;
    tokio::task::yield_now().await;
    assert_eq!(calls(), 7);
    waker.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(calls(), 8, "a wake ends an idle wait");

    shutdown.cancel();
    task.await.expect("worker stops");
}

/// A policy of zero intervals still leaves the minimum gap between scans,
/// both after a database error and when idle, and prunes no more often
/// than the minimum interval.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_zero_policy_still_waits_between_queue_calls() {
    let queue = FakeQueue::new([Err(DbError::InvalidData("down".into()))], []);
    let policy = Policy {
        poll_interval: Duration::ZERO,
        prune_interval: Duration::ZERO,
        db_backoff_max: Duration::ZERO,
        lease: Duration::ZERO,
        batch: 0,
        ..policy()
    };
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(worker(&queue, policy).run(shutdown.clone()));
    tokio::task::yield_now().await;
    for _ in 0..5 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }
    shutdown.cancel();
    task.await.expect("worker stops");

    let times: Vec<Instant> = queue
        .scan_calls
        .lock()
        .expect("scan calls")
        .iter()
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(times.len(), 6, "{times:?}");
    for gap in times.windows(2) {
        assert_eq!(gap[1] - gap[0], crate::MIN_INTERVAL);
    }
    assert!(queue.prune_scans.load(Ordering::SeqCst) <= times.len());
}
