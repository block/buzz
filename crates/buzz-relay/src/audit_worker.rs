//! Batched background audit-log worker.
//!
//! Drains ready [`NewAuditEntry`] values from the relay's bounded audit channel,
//! groups each drained batch by [`CommunityId`] while preserving per-community
//! FIFO order, and flushes each community in a single bulk transaction via
//! [`AuditService::log_batch`]. Distinct communities within a batch are flushed
//! concurrently up to [`AUDIT_WORKER_MAX_CONCURRENT_COMMUNITIES`], staying below
//! the 5-connection audit pool limit while avoiding cross-tenant head-of-line
//! blocking.

use std::collections::HashMap;
use std::sync::Arc;

use buzz_audit::{AuditError, AuditService, NewAuditEntry};
use buzz_core::CommunityId;
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Maximum audit entries drained into a single flush cycle.
///
/// Bounds in-memory batch size, transaction duration, and per-community advisory
/// lock hold time while amortizing the 7 SQL round-trips per append transaction.
pub(crate) const AUDIT_WORKER_MAX_BATCH: usize = 128;

/// Maximum distinct communities flushed concurrently within one drained batch.
///
/// Kept strictly below `AuditLog::connect`'s 5-connection pool size so operator
/// verification/read queries retain connection headroom.
pub(crate) const AUDIT_WORKER_MAX_CONCURRENT_COMMUNITIES: usize = 4;

/// Run the background audit worker until the channel closes or cancellation
/// completes and all buffered entries have been drained.
pub(crate) async fn run_audit_worker(
    audit: Option<Arc<AuditService>>,
    mut audit_rx: mpsc::Receiver<NewAuditEntry>,
    cancel: CancellationToken,
) {
    let Some(audit) = audit else {
        cancel.cancelled().await;
        return;
    };

    // Normal operation: await the first entry, immediately drain any additional
    // ready entries up to `AUDIT_WORKER_MAX_BATCH`, and flush per community.
    loop {
        tokio::select! {
            entry = audit_rx.recv() => {
                match entry {
                    Some(first) => {
                        let batch = drain_ready_audit_entries(
                            &mut audit_rx,
                            first,
                            AUDIT_WORKER_MAX_BATCH,
                        );
                        flush_audit_batch(&audit, batch).await;
                    }
                    None => break, // channel closed
                }
            }
            _ = cancel.cancelled() => {
                // Close the receiver: rejects future sends and lets us
                // drain everything already buffered without a race.
                audit_rx.close();
                break;
            }
        }
    }

    // Drain: recv() returns buffered entries, then None once empty.
    let mut drained = 0usize;
    while let Some(first) = audit_rx.recv().await {
        let batch = drain_ready_audit_entries(&mut audit_rx, first, AUDIT_WORKER_MAX_BATCH);
        drained += batch.len();
        flush_audit_batch(&audit, batch).await;
    }
    if drained > 0 {
        tracing::info!(drained, "audit worker flushed remaining entries");
    }
    tracing::warn!("audit log worker exited (expected on shutdown)");
}

/// Drain up to `max_batch` ready entries starting with `first` without waiting
/// for future arrivals.
pub(crate) fn drain_ready_audit_entries(
    rx: &mut mpsc::Receiver<NewAuditEntry>,
    first: NewAuditEntry,
    max_batch: usize,
) -> Vec<NewAuditEntry> {
    let cap = max_batch.max(1);
    let mut batch = Vec::with_capacity(cap.min(16));
    batch.push(first);
    while batch.len() < cap {
        match rx.try_recv() {
            Ok(entry) => batch.push(entry),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                break;
            }
        }
    }
    batch
}

/// Group a drained batch by `community_id`, preserving first-seen community
/// order and strict per-community FIFO order.
pub(crate) fn group_audit_entries_by_community(
    entries: Vec<NewAuditEntry>,
) -> Vec<(CommunityId, Vec<NewAuditEntry>)> {
    let mut groups: Vec<(CommunityId, Vec<NewAuditEntry>)> = Vec::new();
    let mut indices: HashMap<CommunityId, usize> = HashMap::new();
    for entry in entries {
        if let Some(&idx) = indices.get(&entry.community_id) {
            groups[idx].1.push(entry);
        } else {
            let idx = groups.len();
            indices.insert(entry.community_id, idx);
            groups.push((entry.community_id, vec![entry]));
        }
    }
    groups
}

/// Group `entries` by community and flush each community's contiguous batch.
/// Distinct communities flush concurrently up to
/// [`AUDIT_WORKER_MAX_CONCURRENT_COMMUNITIES`].
pub(crate) async fn flush_audit_batch(audit: &AuditService, entries: Vec<NewAuditEntry>) {
    let groups = group_audit_entries_by_community(entries);
    match groups.len() {
        0 => {}
        1 => {
            if let Some((community, community_entries)) = groups.into_iter().next() {
                log_audit_batch(audit, community, &community_entries).await;
            }
        }
        _ => {
            futures_util::stream::iter(groups)
                .for_each_concurrent(
                    AUDIT_WORKER_MAX_CONCURRENT_COMMUNITIES,
                    |(community, community_entries)| async move {
                        log_audit_batch(audit, community, &community_entries).await;
                    },
                )
                .await;
        }
    }
}

/// Append one community's batch with retry-on-timeout and metrics.
///
/// Shared by the normal worker loop and the post-cancel shutdown drain.
pub(crate) async fn log_audit_batch(
    audit: &AuditService,
    community: CommunityId,
    entries: &[NewAuditEntry],
) {
    if entries.is_empty() {
        return;
    }
    let batch_size = entries.len();
    let t = std::time::Instant::now();
    let mut retry_delay_ms = 50u64;
    let mut retries = 0u64;
    loop {
        match audit.log_batch(community, entries).await {
            Ok(_) => {
                metrics::histogram!("buzz_audit_log_seconds").record(t.elapsed().as_secs_f64());
                metrics::histogram!("buzz_audit_log_batch_size").record(batch_size as f64);
                return;
            }
            Err(error) if is_retryable_append_failure(&error) => {
                retries += 1;
                metrics::counter!("buzz_audit_log_lock_retries_total").increment(1);
                tracing::warn!(
                    batch_size,
                    retries,
                    retry_delay_ms,
                    "Audit append timed out; preserving batch for retry: {error}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(retry_delay_ms)).await;
                retry_delay_ms = (retry_delay_ms * 2).min(1_000);
            }
            Err(error) => {
                metrics::counter!("buzz_audit_log_errors_total").increment(batch_size as u64);
                tracing::error!(batch_size, "Audit log failed: {error}");
                return;
            }
        }
    }
}

/// Single-entry helper for lock-timeout retry tests in `state.rs`.
#[cfg(test)]
pub(crate) async fn log_audit_entry(audit: &AuditService, entry: NewAuditEntry) {
    let community = entry.community_id;
    log_audit_batch(audit, community, &[entry]).await;
}

/// Whether an audit append was rolled back by a timeout: `lock_timeout`
/// (`55P03`) while waiting on the audit-chain lock or the community admission
/// lock taken before it, or `statement_timeout` (`57014`) on any statement of
/// the append transaction — a lock wait when the lock timeout is disabled or
/// longer than the writer cap, or a slow head read or insert. The whole
/// append is one transaction, so either code means nothing was written; the
/// batch is kept and retried. `buzz_audit_log_lock_retries_total` keeps its
/// name for dashboard continuity and counts both codes.
/// Admission refusal (`AccessDenied`) is terminal: a quiescing or fenced
/// community refuses for good.
fn is_retryable_append_failure(error: &AuditError) -> bool {
    match error {
        AuditError::Database(e) | AuditError::Admission(e) => {
            e.is_lock_timeout() || e.is_statement_cancelled()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_audit::AuditAction;
    use uuid::Uuid;

    fn entry(community: CommunityId, label: &str) -> NewAuditEntry {
        NewAuditEntry {
            community_id: community,
            action: AuditAction::EventCreated,
            actor_pubkey: Some(vec![0xab; 32]),
            object_id: Some(label.to_owned()),
            detail: serde_json::json!({"label": label}),
        }
    }

    #[test]
    fn group_audit_entries_by_community_preserves_fifo_and_first_seen_order() {
        let a = CommunityId::from_uuid(Uuid::new_v4());
        let b = CommunityId::from_uuid(Uuid::new_v4());
        let c = CommunityId::from_uuid(Uuid::new_v4());

        let inputs = vec![
            entry(a, "a1"),
            entry(b, "b1"),
            entry(a, "a2"),
            entry(c, "c1"),
            entry(b, "b2"),
            entry(a, "a3"),
        ];

        let groups = group_audit_entries_by_community(inputs);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].0, a);
        assert_eq!(groups[1].0, b);
        assert_eq!(groups[2].0, c);

        fn labels(entries: &[NewAuditEntry]) -> Vec<&str> {
            entries
                .iter()
                .map(|e| e.object_id.as_deref().unwrap())
                .collect()
        }
        assert_eq!(labels(&groups[0].1), vec!["a1", "a2", "a3"]);
        assert_eq!(labels(&groups[1].1), vec!["b1", "b2"]);
        assert_eq!(labels(&groups[2].1), vec!["c1"]);
    }

    #[test]
    fn group_audit_entries_by_community_handles_empty_and_singleton() {
        assert!(group_audit_entries_by_community(Vec::new()).is_empty());

        let a = CommunityId::from_uuid(Uuid::new_v4());
        let groups = group_audit_entries_by_community(vec![entry(a, "only")]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, a);
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(groups[0].1[0].object_id.as_deref(), Some("only"));
    }

    #[tokio::test]
    async fn drain_ready_audit_entries_respects_max_batch_and_fifo_order() {
        let a = CommunityId::from_uuid(Uuid::new_v4());
        let (tx, mut rx) = mpsc::channel(16);
        for i in 0..5 {
            tx.send(entry(a, &format!("e{i}"))).await.unwrap();
        }

        let first = rx.recv().await.unwrap();
        let batch_1 = drain_ready_audit_entries(&mut rx, first, 3);
        let labels_1: Vec<&str> = batch_1
            .iter()
            .map(|e| e.object_id.as_deref().unwrap())
            .collect();
        assert_eq!(labels_1, vec!["e0", "e1", "e2"]);

        let next = rx.recv().await.unwrap();
        let batch_2 = drain_ready_audit_entries(&mut rx, next, 3);
        let labels_2: Vec<&str> = batch_2
            .iter()
            .map(|e| e.object_id.as_deref().unwrap())
            .collect();
        assert_eq!(labels_2, vec!["e3", "e4"]);
    }

    #[tokio::test]
    async fn drain_ready_audit_entries_returns_singleton_when_empty_or_zero_cap() {
        let a = CommunityId::from_uuid(Uuid::new_v4());
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(entry(a, "first")).await.unwrap();
        tx.send(entry(a, "second")).await.unwrap();

        let first = rx.recv().await.unwrap();
        let zero_cap = drain_ready_audit_entries(&mut rx, first, 0);
        assert_eq!(zero_cap.len(), 1);
        assert_eq!(zero_cap[0].object_id.as_deref(), Some("first"));

        let second = rx.recv().await.unwrap();
        let singleton = drain_ready_audit_entries(&mut rx, second, 128);
        assert_eq!(singleton.len(), 1);
        assert_eq!(singleton[0].object_id.as_deref(), Some("second"));
    }

    mod postgres_tests {
        use super::*;

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn audit_worker_drains_multi_community_backlog_and_flushes_on_shutdown() {
            let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(5)
                .connect(&database_url)
                .await
                .expect("connect test database");

            let mut communities = Vec::new();
            for i in 0..3 {
                let id = Uuid::new_v4();
                sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                    .bind(id)
                    .bind(format!("audit-worker-{i}-{id}.example"))
                    .execute(&pool)
                    .await
                    .expect("insert test community");
                communities.push(CommunityId::from_uuid(id));
            }

            let audit = Arc::new(AuditService::new(buzz_db::AuditLog::from_pool(
                pool.clone(),
            )));
            let (tx, rx) = mpsc::channel(1000);
            let cancel = CancellationToken::new();

            // Pre-fill channel with 180 interleaved entries (> AUDIT_WORKER_MAX_BATCH)
            // across 3 communities before spawning the worker so both multi-batch
            // draining and shutdown drain are exercised deterministically.
            let mut expected_counts = [0usize; 3];
            for i in 0..180usize {
                let c_idx = i % 3;
                let per_c_seq = expected_counts[c_idx];
                expected_counts[c_idx] += 1;
                tx.send(entry(
                    communities[c_idx],
                    &format!("c{c_idx}-{per_c_seq:04}"),
                ))
                .await
                .expect("enqueue audit entry");
            }

            let worker = tokio::spawn(run_audit_worker(
                Some(Arc::clone(&audit)),
                rx,
                cancel.clone(),
            ));

            // Request shutdown immediately; the worker must drain all buffered
            // entries before exiting.
            cancel.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(10), worker)
                .await
                .expect("audit worker timed out during drain")
                .expect("audit worker panicked");

            for (c_idx, &community) in communities.iter().enumerate() {
                let rows = audit
                    .get_entries(community, 1, 200)
                    .await
                    .expect("read community audit rows");
                assert_eq!(rows.len(), expected_counts[c_idx]);
                for (offset, row) in rows.iter().enumerate() {
                    assert_eq!(row.seq, (offset + 1) as i64);
                    assert_eq!(
                        row.object_id.as_deref(),
                        Some(format!("c{c_idx}-{offset:04}").as_str()),
                        "per-community FIFO order must be preserved"
                    );
                }
                let head = audit
                    .verify_from_genesis(community)
                    .await
                    .expect("verify community hash chain");
                assert_eq!(
                    head.map(|(seq, _)| seq),
                    Some(expected_counts[c_idx] as i64)
                );
            }
        }
    }
}
