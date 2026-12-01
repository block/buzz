use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_core::CommunityId;
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::{AbandonedItem, Claim, ClaimedItem, Finish};

const KIND: &str = "test.kind";

/// A queue that serves scripted claims and records every finish. `finish`
/// answers as the store would for a claim it still holds.
#[derive(Default)]
struct FakeQueue {
    claims: Mutex<VecDeque<Result<Claim, DbError>>>,
    claim_calls: AtomicUsize,
    finishes: Mutex<Vec<(Uuid, Finish)>>,
    prunes: AtomicUsize,
}

impl FakeQueue {
    fn with_claims(claims: impl IntoIterator<Item = Result<Claim, DbError>>) -> Arc<Self> {
        Arc::new(Self {
            claims: Mutex::new(claims.into_iter().collect()),
            ..Self::default()
        })
    }

    fn finishes(&self) -> Vec<(Uuid, Finish)> {
        self.finishes.lock().expect("finishes").clone()
    }
}

impl Queue for Arc<FakeQueue> {
    async fn claim(&self, kind: &'static str, _: i64, _: Duration) -> Result<Claim, DbError> {
        assert_eq!(kind, KIND);
        self.claim_calls.fetch_add(1, Ordering::SeqCst);
        self.claims
            .lock()
            .expect("claims")
            .pop_front()
            .unwrap_or_else(|| Ok(Claim::default()))
    }

    async fn finish(&self, item: &ClaimedItem, finish: Finish) -> Result<Finished, DbError> {
        let finished = match &finish {
            Finish::Done { .. } => Finished::Done,
            Finish::Retry { .. } if item.attempt >= item.max_attempts => Finished::Exhausted,
            Finish::Retry { .. } => Finished::Retrying,
            Finish::Release => Finished::Released,
            Finish::Fail { .. } => Finished::Failed,
        };
        self.finishes
            .lock()
            .expect("finishes")
            .push((item.id, finish));
        Ok(finished)
    }

    async fn prune(
        &self,
        _: &'static str,
        _: Duration,
        _: Duration,
        _: i64,
    ) -> Result<u64, DbError> {
        self.prunes.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
}

/// A handler that returns the outcome scripted for each item's payload
/// `"outcome"`, after an optional `"sleep_ms"`, and cancels `cancel_on_handle`
/// once it has handled an item.
struct ScriptedHandler {
    cancel_on_handle: Option<CancellationToken>,
}

impl Handler for ScriptedHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        if let Some(ms) = item.payload.get("sleep_ms").and_then(|v| v.as_u64()) {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if let Some(token) = &self.cancel_on_handle {
            token.cancel();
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
            _ => Outcome::Fail { error: error() },
        }
    }
}

fn item(outcome: &str, attempt: i32) -> ClaimedItem {
    ClaimedItem {
        community: CommunityId::from_uuid(Uuid::new_v4()),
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

fn policy() -> Policy {
    Policy {
        keep_done: true,
        ..Policy::new(KIND)
    }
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
    ];
    let queue = FakeQueue::with_claims([Ok(Claim {
        items: items.clone(),
        abandoned: vec![AbandonedItem {
            kind: KIND.to_owned(),
            reason: AbandonReason::Expired,
            created_at: chrono::Utc::now(),
        }],
    })]);
    let policy = policy();
    let worker = Worker::new(
        Arc::clone(&queue),
        ScriptedHandler {
            cancel_on_handle: None,
        },
        policy.clone(),
    );
    let report = worker.tick(&CancellationToken::new()).await.expect("tick");
    assert_eq!(
        report,
        TickReport {
            claimed: 5,
            done: 1,
            retried: 2,
            released: 0,
            failed: 2,
            abandoned: 1,
            lost: 0,
        }
    );
    let retry = |item: &ClaimedItem| Finish::Retry {
        after: policy.retry_delay(item.id, item.attempt),
        error: "boom".into(),
    };
    assert_eq!(
        queue.finishes(),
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
        ]
    );
    let (counts, ages) = snapshot(&snapshotter);
    let expected: BTreeMap<String, u64> = [
        ("done", 1),
        ("retry", 2),
        ("failed", 1),
        ("exhausted", 1),
        ("expired", 1),
    ]
    .into_iter()
    .map(|(outcome, n)| (outcome.to_owned(), n))
    .collect();
    assert_eq!(counts, expected);
    assert_eq!(ages, 5, "one age sample per leased item");
}

/// A cancel during a batch lets the item in hand finish and releases the
/// rest unattempted.
#[tokio::test(flavor = "current_thread")]
async fn cancel_mid_batch_releases_unattempted_items() {
    let items = vec![item("done", 1), item("done", 1), item("done", 1)];
    let queue = FakeQueue::with_claims([Ok(Claim {
        items: items.clone(),
        abandoned: Vec::new(),
    })]);
    let shutdown = CancellationToken::new();
    let worker = Worker::new(
        Arc::clone(&queue),
        ScriptedHandler {
            cancel_on_handle: Some(shutdown.clone()),
        },
        policy(),
    );
    let report = worker.tick(&shutdown).await.expect("tick");
    assert_eq!((report.done, report.released), (1, 2));
    assert_eq!(
        queue.finishes(),
        vec![
            (items[0].id, Finish::Done { keep: true }),
            (items[1].id, Finish::Release),
            (items[2].id, Finish::Release),
        ]
    );
}

/// A handler that runs past the lease is abandoned and the item retried,
/// so the worker never finishes an item another claim may hold.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn handler_past_its_lease_is_retried() {
    let mut slow = item("done", 1);
    slow.payload = serde_json::json!({ "outcome": "done", "sleep_ms": 120_000 });
    let queue = FakeQueue::with_claims([Ok(Claim {
        items: vec![slow.clone()],
        abandoned: Vec::new(),
    })]);
    let policy = policy();
    let worker = Worker::new(
        Arc::clone(&queue),
        ScriptedHandler {
            cancel_on_handle: None,
        },
        policy.clone(),
    );
    let report = worker.tick(&CancellationToken::new()).await.expect("tick");
    assert_eq!(report.retried, 1);
    let finishes = queue.finishes();
    assert!(
        matches!(&finishes[..], [(id, Finish::Retry { after, .. })]
            if *id == slow.id && *after == policy.retry_delay(slow.id, 1)),
        "{finishes:?}"
    );
}

/// Database errors back off exponentially up to the cap, and a wake does
/// not cut that wait short but is not lost either. An idle worker polls at
/// its interval unless woken. Cancelling stops the loop.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn run_backs_off_on_database_errors_and_wakes_when_idle() {
    let errors = (0..4).map(|_| Err(DbError::InvalidData("down".into())));
    let queue = FakeQueue::with_claims(errors);
    let policy = Policy {
        poll_interval: Duration::from_secs(1),
        db_backoff_max: Duration::from_secs(4),
        ..policy()
    };
    let worker = Worker::new(
        Arc::clone(&queue),
        ScriptedHandler {
            cancel_on_handle: None,
        },
        policy,
    );
    let waker = worker.waker();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(worker.run(shutdown.clone()));
    let calls = || queue.claim_calls.load(Ordering::SeqCst);
    let advance = |secs: f64| tokio::time::advance(Duration::from_secs_f64(secs));

    tokio::task::yield_now().await;
    assert_eq!(calls(), 1, "first claim fails at once");
    assert_eq!(queue.prunes.load(Ordering::SeqCst), 1, "prunes at start");
    waker.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(calls(), 1, "a wake does not cut a backoff short");
    // Backoffs of 1, 2 and 4 seconds.
    for (wait, total) in [(1.0, 2), (2.0, 3), (4.0, 4)] {
        advance(wait - 0.01).await;
        assert_eq!(calls(), total - 1, "still backing off before claim {total}");
        advance(0.01).await;
        tokio::task::yield_now().await;
        assert_eq!(calls(), total);
    }
    // The fourth backoff is capped at 4 seconds. The fifth claim succeeds,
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
