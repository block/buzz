use std::collections::{BTreeMap, VecDeque};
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
    /// `due_scopes` answers in order, less skipped communities; an empty
    /// scan once they run out.
    scans: Mutex<VecDeque<Result<Vec<Scope>, DbError>>>,
    /// `claim` answers in order; an empty claim once they run out.
    claims: Mutex<VecDeque<Claim>>,
    /// How long each `claim` takes, in order; no time once they run out.
    claim_delays: Mutex<VecDeque<Duration>>,
    /// When each scan ran, and the communities it skipped.
    scan_calls: Mutex<Vec<(Instant, Vec<CommunityId>)>>,
    /// The scope and limit of each claim.
    claim_calls: Mutex<Vec<(Scope, i64)>>,
    /// Each finish, and when it ran.
    finishes: Mutex<Vec<(Uuid, Finish, Instant)>>,
    /// `finished_scopes` answers in order, less skipped communities; an
    /// empty scan once they run out.
    finished: Mutex<VecDeque<Result<Vec<Scope>, DbError>>>,
    /// The communities each `finished_scopes` call skipped.
    prune_scan_calls: Mutex<Vec<Vec<CommunityId>>>,
    /// `prune` answers in order; `Ok(0)` once they run out.
    prunes: Mutex<VecDeque<Result<u64, DbError>>>,
    /// The scope of each prune.
    prune_calls: Mutex<Vec<Scope>>,
    /// A token each `prune` cancels, to stop the worker mid-pass.
    cancel_on_prune: Mutex<Option<CancellationToken>>,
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
                ..Claim::default()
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

    fn prune_scans(&self) -> usize {
        self.prune_scan_calls
            .lock()
            .expect("prune scan calls")
            .len()
    }

    fn skips(&self) -> Vec<Vec<CommunityId>> {
        self.scan_calls
            .lock()
            .expect("scan calls")
            .iter()
            .map(|(_, skip)| skip.clone())
            .collect()
    }
}

/// `scopes` less those in a community in `skip`, as the store scans.
fn unskipped(scopes: Vec<Scope>, skip: &[CommunityId]) -> Vec<Scope> {
    scopes
        .into_iter()
        .filter(|scope| !scope.community().is_some_and(|c| skip.contains(&c)))
        .collect()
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
        let scan = self
            .scans
            .lock()
            .expect("scans")
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()));
        scan.map(|scopes| unskipped(scopes, skip))
    }

    async fn claim(
        &self,
        scope: &Scope,
        kind: &'static str,
        limit: i64,
        _: Duration,
    ) -> Result<Claim, DbError> {
        assert_eq!(kind, KIND);
        self.claim_calls
            .lock()
            .expect("claim calls")
            .push((scope.clone(), limit));
        let delay = self.claim_delays.lock().expect("claim delays").pop_front();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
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
        kind: &'static str,
        _: Duration,
        _: Duration,
        skip: &[CommunityId],
        _: i64,
    ) -> Result<Vec<Scope>, DbError> {
        assert_eq!(kind, KIND);
        self.prune_scan_calls
            .lock()
            .expect("prune scan calls")
            .push(skip.to_vec());
        let scan = self
            .finished
            .lock()
            .expect("finished")
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()));
        scan.map(|scopes| unskipped(scopes, skip))
    }

    async fn prune(
        &self,
        scope: &Scope,
        kind: &'static str,
        _: Duration,
        _: Duration,
        _: i64,
    ) -> Result<u64, DbError> {
        assert_eq!(kind, KIND);
        self.prune_calls
            .lock()
            .expect("prune calls")
            .push(scope.clone());
        if let Some(token) = &*self.cancel_on_prune.lock().expect("cancel on prune") {
            token.cancel();
        }
        self.prunes
            .lock()
            .expect("prunes")
            .pop_front()
            .unwrap_or(Ok(0))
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
            Some("defer0") => Outcome::Defer {
                after: Duration::ZERO,
            },
            _ => Outcome::Fail { error: error() },
        }
    }
}

fn community(n: u128) -> CommunityId {
    CommunityId::from_uuid(Uuid::from_u128(n))
}

/// The home scope of community `n`.
fn scope(n: u128) -> Scope {
    Scope::Home(community(n))
}

fn item(outcome: &str, attempt: i32) -> ClaimedItem {
    ClaimedItem {
        community: community(1),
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
            refused: false,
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

/// With `timeout_defer` a handler abandoned at the batch deadline defers its
/// item for that long and keeps the attempt, where without it the item is
/// retried (`a_batch_runs_at_once_and_finishes_before_its_lease_ends`).
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn an_abandoned_handler_defers_when_the_policy_says_so() {
    let queue = FakeQueue::serving(vec![slow("done", 1, 120_000), item("done", 1)]);
    let policy = Policy {
        timeout_defer: Some(Duration::from_secs(7)),
        ..policy()
    };
    let mut worker = worker(&queue, policy.clone());
    let deadline = Instant::now() + Duration::from_secs(55);

    let report = worker.tick(&CancellationToken::new()).await.expect("tick");

    assert_eq!((report.done, report.retried, report.deferred), (1, 0, 1));
    let finishes = queue.finishes.lock().expect("finishes").clone();
    let abandoned: Vec<_> = finishes
        .iter()
        .filter(|(_, finish, _)| !matches!(finish, Finish::Done { .. }))
        .collect();
    assert_eq!(abandoned.len(), 1);
    assert_eq!(
        abandoned[0].1,
        Finish::Release {
            after: Duration::from_secs(7)
        }
    );
    assert_eq!(abandoned[0].2, deadline);
}

/// A shutdown while handlers run lets them finish as usual.
/// `a_cancelled_worker_starts_no_new_claim_or_prune_round` covers the items
/// of a claim that returns after shutdown.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn shutdown_lets_started_items_finish() {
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
/// batch. A community whose claim admission refuses, such as a fenced one,
/// is left out of scans for `refused_skip`, across ticks, and the tick scans
/// again at once without it.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn claims_share_the_batch_and_skip_refused_communities() {
    let full = |n: usize| Claim {
        items: (0..n).map(|_| item("done", 1)).collect(),
        ..Claim::default()
    };
    let refused = Claim {
        refused: true,
        ..Claim::default()
    };
    let queue = FakeQueue::new(
        [Ok(vec![scope(1), scope(2), scope(3)]), Ok(vec![scope(1)])],
        [full(3), refused, full(1), full(2)],
    );
    let policy = Policy {
        batch: 10,
        poll_interval: Duration::from_secs(1),
        ..policy()
    };
    let mut worker = worker(&queue, policy);
    let shutdown = CancellationToken::new();

    let report = worker.tick(&shutdown).await.expect("first tick");
    assert_eq!(report.claimed, 6);
    assert!(report.more, "scope 1 filled its share");
    assert_eq!(
        *queue.claim_calls.lock().expect("claim calls"),
        vec![(scope(1), 3), (scope(2), 3), (scope(3), 3), (scope(1), 6)],
        "the refusal makes the tick scan again with the rest of the batch"
    );
    let report = worker.tick(&shutdown).await.expect("second tick");
    assert_eq!((report.claimed, report.more), (0, false));
    tokio::time::advance(Duration::from_secs(30)).await;
    worker.tick(&shutdown).await.expect("third tick");
    tokio::time::advance(Duration::from_secs(30)).await;
    worker.tick(&shutdown).await.expect("fourth tick");
    let skipped = vec![community(2)];
    assert_eq!(
        queue.skips(),
        vec![
            Vec::new(),
            skipped.clone(),
            skipped.clone(),
            skipped,
            Vec::new()
        ],
        "the refused community is skipped for a minute, across ticks"
    );
}

/// The scan reads a bounded number of rows before it groups them, so a
/// refused community with many old rows can fill a scan that returns only
/// its own scope. The tick still scans again at once without it.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_refusal_on_a_short_page_scans_again() {
    let ready = item("done", 1);
    let refused = Claim {
        refused: true,
        ..Claim::default()
    };
    let queue = FakeQueue::new(
        [Ok(vec![scope(1)]), Ok(vec![scope(2)])],
        [
            refused,
            Claim {
                items: vec![ready.clone()],
                ..Claim::default()
            },
        ],
    );
    let mut worker = worker(&queue, policy());

    let report = worker.tick(&CancellationToken::new()).await.expect("tick");
    assert_eq!(report.done, 1);
    assert_eq!(queue.skips(), vec![Vec::new(), vec![community(1)]]);
    assert_eq!(
        queue.finishes(),
        vec![(ready.id, Finish::Done { keep: true })]
    );
}

/// Once shutdown is cancelled the worker starts no new claim: a claim in
/// flight completes and its items are released, and later scopes are not
/// claimed. A cancelled worker starts no tick or prune round.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_cancelled_worker_starts_no_new_claim_or_prune_round() {
    let first = item("done", 1);
    let queue = FakeQueue::new(
        [Ok(vec![scope(1), scope(2)])],
        [Claim {
            items: vec![first.clone()],
            ..Claim::default()
        }],
    );
    queue
        .claim_delays
        .lock()
        .expect("claim delays")
        .push_back(Duration::from_millis(10));
    let mut worker = worker(&queue, policy());
    let shutdown = CancellationToken::new();
    let cancel = shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        cancel.cancel();
    });

    let report = worker.tick(&shutdown).await.expect("tick");
    assert_eq!((report.claimed, report.released), (1, 1));
    assert_eq!(
        *queue.claim_calls.lock().expect("claim calls"),
        vec![(scope(1), 50)],
        "scope 2 is not claimed after the cancel"
    );
    assert_eq!(
        queue.finishes(),
        vec![(
            first.id,
            Finish::Release {
                after: Duration::ZERO
            }
        )]
    );

    worker.tick(&shutdown).await.expect("cancelled tick");
    worker.prune(&shutdown).await;
    assert_eq!(queue.scans(), 1);
    assert_eq!(queue.prune_scans(), 0);
    worker.run(shutdown).await;
    assert_eq!((queue.scans(), queue.prune_scans()), (1, 0));
}

/// A prune pass scans for scopes with old records and prunes each. A
/// community whose prune deletes nothing is skipped for the rest of the
/// pass, and the pass stops after its round cap.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_prune_pass_skips_empty_communities_and_stops_at_its_round_cap() {
    let queue = FakeQueue::new([], []);
    queue
        .finished
        .lock()
        .expect("finished")
        .extend((0..20).map(|_| Ok(vec![scope(1), scope(2)])));
    queue
        .prunes
        .lock()
        .expect("prunes")
        .extend(std::iter::once(Ok(0)).chain((0..20).map(|_| Ok(5))));
    let worker = worker(&queue, policy());

    worker.prune(&CancellationToken::new()).await;
    let rounds = PRUNE_ROUNDS_PER_PASS;
    let mut skips = vec![Vec::new()];
    skips.extend(std::iter::repeat_n(vec![community(1)], rounds - 1));
    assert_eq!(
        *queue.prune_scan_calls.lock().expect("prune scan calls"),
        skips
    );
    let mut pruned = vec![scope(1)];
    pruned.extend(std::iter::repeat_n(scope(2), rounds));
    assert_eq!(*queue.prune_calls.lock().expect("prune calls"), pruned);
}

/// A cancel during a prune pass stops it before the next scope's prune.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_cancel_stops_a_prune_pass_between_scopes() {
    let shutdown = CancellationToken::new();
    let queue = FakeQueue::new([], []);
    queue
        .finished
        .lock()
        .expect("finished")
        .push_back(Ok(vec![scope(1), scope(2)]));
    *queue.cancel_on_prune.lock().expect("cancel on prune") = Some(shutdown.clone());

    worker(&queue, policy()).prune(&shutdown).await;
    assert_eq!(
        *queue.prune_calls.lock().expect("prune calls"),
        vec![scope(1)],
        "scope 2 is not pruned after the cancel"
    );
}

/// A prune pass ends when a scan finds nothing or a call fails; the next
/// pass tries again.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_prune_pass_ends_on_an_empty_scan_or_an_error() {
    let shutdown = CancellationToken::new();
    fn down<T>() -> Result<T, DbError> {
        Err(DbError::InvalidData("down".into()))
    }

    let queue = FakeQueue::new([], []);
    queue
        .finished
        .lock()
        .expect("finished")
        .extend([Ok(vec![scope(1), scope(2)]), Ok(vec![scope(1), scope(2)])]);
    queue.prunes.lock().expect("prunes").push_back(down());
    worker(&queue, policy()).prune(&shutdown).await;
    assert_eq!(queue.prune_scans(), 1);
    assert_eq!(
        *queue.prune_calls.lock().expect("prune calls"),
        vec![scope(1)],
        "a failed prune ends the pass"
    );

    let queue = FakeQueue::new([], []);
    queue
        .finished
        .lock()
        .expect("finished")
        .extend([down(), Ok(vec![scope(1)])]);
    worker(&queue, policy()).prune(&shutdown).await;
    assert_eq!(queue.prune_scans(), 1, "a failed scan ends the pass");
    assert!(queue.prune_calls.lock().expect("prune calls").is_empty());

    let queue = FakeQueue::new([], []);
    worker(&queue, policy()).prune(&shutdown).await;
    assert_eq!(queue.prune_scans(), 1, "an empty scan ends the pass");
}

/// An empty claim that admission did not refuse means another worker took
/// the scope's items, so it skips only that scope, only for the tick: a due
/// item in a sibling channel of the same community is claimed on the next
/// tick, well before `refused_skip`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn an_empty_claim_skips_only_its_scope_for_the_tick() {
    let community = community(1);
    let (a, b) = (
        Scope::Channel(community, Uuid::from_u128(1)),
        Scope::Channel(community, Uuid::from_u128(2)),
    );
    let ready = item("done", 1);
    let queue = FakeQueue::new(
        [Ok(vec![a.clone()]), Ok(vec![b.clone()])],
        [
            Claim::default(),
            Claim {
                items: vec![ready.clone()],
                ..Claim::default()
            },
        ],
    );
    let policy = Policy {
        poll_interval: Duration::from_secs(1),
        ..policy()
    };
    let mut worker = worker(&queue, policy);
    let shutdown = CancellationToken::new();

    let report = worker.tick(&shutdown).await.expect("first tick");
    assert_eq!((report.claimed, report.more), (0, false));
    tokio::time::advance(Duration::from_secs(1)).await;
    let report = worker.tick(&shutdown).await.expect("second tick");
    assert_eq!(report.done, 1, "the sibling channel's item is claimed");
    let claimed: Vec<Scope> = queue
        .claim_calls
        .lock()
        .expect("claim calls")
        .iter()
        .map(|(scope, _)| scope.clone())
        .collect();
    assert_eq!(claimed, vec![a, b]);
    assert_eq!(queue.skips(), vec![Vec::<CommunityId>::new(); 2]);
    assert_eq!(
        queue.finishes(),
        vec![(ready.id, Finish::Done { keep: true })]
    );
}

/// A scope's items start as soon as its claim returns, while later scopes
/// are still being claimed. With 16 scopes whose claims each take an eighth
/// of the lease, the first scope's item would pass its deadline if it waited
/// for every claim; instead every item runs and is done.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn slow_claims_do_not_use_up_earlier_scopes_leases() {
    let scopes: Vec<Scope> = (1..=16).map(scope).collect();
    let items: Vec<ClaimedItem> = (0..16).map(|_| item("done", 1)).collect();
    let queue = FakeQueue::new(
        [Ok(scopes)],
        items.iter().map(|item| Claim {
            items: vec![item.clone()],
            ..Claim::default()
        }),
    );
    let policy = policy();
    queue
        .claim_delays
        .lock()
        .expect("claim delays")
        .extend(std::iter::repeat_n(policy.lease / 8, 16));
    let handler = Arc::new(ScriptedHandler::default());
    let mut worker = Worker::new(Arc::clone(&queue), Arc::clone(&handler), policy.clone());
    let started = Instant::now();

    let report = worker.tick(&CancellationToken::new()).await.expect("tick");
    assert_eq!((report.claimed, report.done, report.released), (16, 16, 0));
    let finishes = queue.finishes.lock().expect("finishes").clone();
    let (id, finish, at) = &finishes[0];
    assert_eq!(*id, items[0].id);
    assert_eq!(*finish, Finish::Done { keep: true });
    assert_eq!(
        *at,
        started + policy.lease / 8,
        "the first scope's item runs while the second scope is claimed"
    );
}

/// A claim that comes back after its deadline starts no handler: its items
/// are released at once, so an item on its last attempt keeps that attempt
/// and runs on the next claim instead of being exhausted.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_late_claim_releases_its_items_without_running_them() {
    let first = item("done", 1);
    let last = item("done", 3);
    let queue = FakeQueue::new(
        [Ok(vec![scope(1)]), Ok(vec![scope(1)])],
        [
            Claim {
                items: vec![first.clone(), last.clone()],
                ..Claim::default()
            },
            // The store hands the released item back on the same attempt.
            Claim {
                items: vec![last.clone()],
                ..Claim::default()
            },
        ],
    );
    // The lease is 60 seconds and its margin 5, so a claim that takes the
    // whole lease returns after the deadline.
    queue
        .claim_delays
        .lock()
        .expect("claim delays")
        .push_back(Duration::from_secs(60));
    let handler = Arc::new(ScriptedHandler::default());
    let mut worker = Worker::new(Arc::clone(&queue), Arc::clone(&handler), policy());
    let shutdown = CancellationToken::new();

    let report = worker.tick(&shutdown).await.expect("late tick");
    assert_eq!(
        (report.claimed, report.released, report.more),
        (2, 2, false)
    );
    assert!(
        handler.starts.lock().expect("starts").is_empty(),
        "no handler is polled after the deadline"
    );
    let release = Finish::Release {
        after: Duration::ZERO,
    };
    assert_eq!(
        queue.finishes(),
        vec![(first.id, release.clone()), (last.id, release)]
    );

    let report = worker.tick(&shutdown).await.expect("next tick");
    assert_eq!((report.done, report.failed), (1, 0));
    assert_eq!(handler.starts.lock().expect("starts").len(), 1);
    assert_eq!(queue.finishes()[2], (last.id, Finish::Done { keep: true }));
}

/// A zero-delay deferral waits at least the poll interval and
/// `MIN_DEFER`, and a batch of deferrals is no reason to claim again at
/// once.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_deferral_waits_its_floor_and_does_not_hurry_the_loop() {
    for (poll_interval, floor) in [
        (Duration::from_secs(5), Duration::from_secs(5)),
        (Duration::from_millis(100), crate::MIN_DEFER),
    ] {
        let items = vec![item("defer0", 1), item("defer0", 2)];
        let queue = FakeQueue::serving(items.clone());
        let policy = Policy {
            batch: 2,
            poll_interval,
            ..policy()
        };
        let report = worker(&queue, policy)
            .tick(&CancellationToken::new())
            .await
            .expect("tick");
        assert_eq!((report.claimed, report.deferred), (2, 2));
        assert!(!report.more, "a full batch of deferrals is not more work");
        let release = Finish::Release { after: floor };
        assert_eq!(
            queue.finishes(),
            vec![(items[0].id, release.clone()), (items[1].id, release)]
        );
    }
}

/// A queue whose 16 oldest due scopes belong to a fenced community, whose
/// claims admission refuses, and whose 17th scope, in another community,
/// holds one due item. Scans honour `skip` and the page limit, as the store
/// does.
struct FencedQueue {
    fenced: Vec<Scope>,
    ready: Scope,
    item: ClaimedItem,
    finishes: Mutex<Vec<Uuid>>,
}

impl Queue for Arc<FencedQueue> {
    async fn due_scopes(
        &self,
        _: &'static str,
        skip: &[CommunityId],
        limit: i64,
    ) -> Result<Vec<Scope>, DbError> {
        let finished = !self.finishes.lock().expect("finishes").is_empty();
        let ready = (!finished).then(|| self.ready.clone());
        let scopes = self.fenced.iter().cloned().chain(ready).collect();
        Ok(unskipped(scopes, skip)
            .into_iter()
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .collect())
    }

    async fn claim(
        &self,
        scope: &Scope,
        _: &'static str,
        _: i64,
        _: Duration,
    ) -> Result<Claim, DbError> {
        let finished = !self.finishes.lock().expect("finishes").is_empty();
        let items = if *scope == self.ready && !finished {
            vec![self.item.clone()]
        } else {
            Vec::new()
        };
        Ok(Claim {
            items,
            abandoned: Vec::new(),
            refused: self.fenced.contains(scope),
        })
    }

    async fn finish(&self, item: &ClaimedItem, _: Finish) -> Result<Finished, DbError> {
        self.finishes.lock().expect("finishes").push(item.id);
        Ok(Finished::Done)
    }

    async fn finished_scopes(
        &self,
        _: &'static str,
        _: Duration,
        _: Duration,
        _: &[CommunityId],
        _: i64,
    ) -> Result<Vec<Scope>, DbError> {
        Ok(Vec::new())
    }

    async fn prune(
        &self,
        _: &Scope,
        _: &'static str,
        _: Duration,
        _: Duration,
        _: i64,
    ) -> Result<u64, DbError> {
        Ok(0)
    }
}

/// A full page of scopes in a fenced community does not hide a ready scope
/// behind it: the running worker scans again at once without the fenced
/// community and runs the ready item while the fenced rows remain.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_fenced_community_does_not_starve_other_scopes() {
    let fenced = community(1);
    let mut ready_item = item("done", 1);
    ready_item.community = community(2);
    ready_item.channel_id = Some(Uuid::from_u128(17));
    let queue = Arc::new(FencedQueue {
        fenced: (0..16)
            .map(|n| Scope::Channel(fenced, Uuid::from_u128(n + 1)))
            .collect(),
        ready: Scope::Channel(community(2), Uuid::from_u128(17)),
        item: ready_item.clone(),
        finishes: Mutex::new(Vec::new()),
    });
    let handler = Arc::new(ScriptedHandler::default());
    let worker = Worker::new(Arc::clone(&queue), Arc::clone(&handler), policy());
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(worker.run(shutdown.clone()));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        *queue.finishes.lock().expect("finishes"),
        vec![ready_item.id],
        "the ready item runs in the first tick, with no time passing"
    );
    assert_eq!(handler.starts.lock().expect("starts").len(), 1);
    assert_eq!(
        queue.due_scopes(KIND, &[], 16).await.expect("scan"),
        queue.fenced,
        "the fenced rows remain due"
    );
    shutdown.cancel();
    task.await.expect("worker stops");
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
    assert_eq!(queue.prune_scans(), 1, "prunes at start");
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
    assert!(queue.prune_scans() <= times.len());
}
