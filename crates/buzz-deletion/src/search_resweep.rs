//! Late search-index re-sweep of finished community deletions.
//!
//! Verification in `cache_purged` waits out the indexer's write budget before
//! it counts the community's documents. A bulk request that timed out on the
//! relay but that OpenSearch applies even later still brings documents back,
//! and nothing else would remove them: `retention_pending` is terminal, and
//! the scheduled consistency check samples messages from Postgres. So once a
//! request has been `retention_pending` for [`SEARCH_INDEX_RESWEEP_DELAY`], the
//! drain purges the community's documents once more and records the count.
//!
//! This narrows the gap rather than closing it. The indexer's bulk timeout
//! bounds how long it waits for a response, not how long OpenSearch keeps the
//! request queued, so a write OpenSearch applies after the re-sweep stays: the
//! re-sweep runs once per request.

use std::time::Duration;

use anyhow::Result;
use buzz_db::deletion::{ClaimedDeletion, DeletionStage};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    purge_search_index, require_search_index_if_maintained, run_with_heartbeat,
    search_index_targets, stop_claim_executor, LoopMode, Services, StageOutcome, RETRY_DELAY,
};

/// How long a request stays `retention_pending` before its re-sweep: far
/// longer than the indexer's bulk timeout (60 s) and the verification settle
/// window (90 s), so a bulk request OpenSearch queued for that long is still
/// removed. Nothing bounds how long OpenSearch can hold one; see the module
/// docs. If indexer claims become leases, it must exceed the lease.
pub(crate) const SEARCH_INDEX_RESWEEP_DELAY: Duration = Duration::from_secs(15 * 60);

/// One re-sweep's result, printed by the drain.
#[derive(Debug, Serialize)]
pub(crate) struct ResweepOutput {
    request_id: Uuid,
    stage: DeletionStage,
    resweep: &'static str,
    /// Whether a search index was maintained and purged.
    search_index: bool,
    deleted_search_documents: u64,
    /// The failure, recorded on the request's re-sweep checkpoint.
    pub(crate) error: Option<String>,
}

/// Purge `claim`'s community from the search index once more, record the
/// count on its re-sweep checkpoint and release the lease.
///
/// A failure is recorded on the checkpoint and retried by a later drain. A
/// shutdown releases the lease without recording anything.
pub(crate) async fn resweep_search_index(
    services: &Services,
    mode: LoopMode,
    claim: ClaimedDeletion,
    shutdown: &CancellationToken,
) -> Result<ResweepOutput> {
    let token = claim.lease;
    let community = token.community_id;
    let mut output = ResweepOutput {
        request_id: token.request_id,
        stage: DeletionStage::RetentionPending,
        resweep: buzz_db::deletion::SEARCH_INDEX_RESWEEP_UNIT,
        search_index: false,
        deleted_search_documents: 0,
        error: None,
    };
    let outcome = run_with_heartbeat(services, mode, &token, shutdown, |heartbeat_lost| {
        let token = &token;
        async move {
            let Some(search) = require_search_index_if_maintained(services).await? else {
                return Ok(None);
            };
            // Every generation, like the stage purge: a late write may have
            // landed in any of them.
            let mut deleted = 0;
            for index in search_index_targets(services, search).await? {
                deleted += purge_search_index(
                    services,
                    &index,
                    token,
                    DeletionStage::RetentionPending,
                    &heartbeat_lost,
                )
                .await?;
            }
            Ok(Some(deleted))
        }
    })
    .await;
    let result = match outcome {
        StageOutcome::Completed(purged) => {
            output.search_index = purged.is_some();
            // The store counts every attempt's deletions, so documents a
            // failed attempt removed are reported here rather than lost.
            let completed = services
                .store
                .complete_search_index_resweep(&token, output.search_index)
                .await;
            if let Ok(deleted) = completed {
                output.deleted_search_documents = deleted;
                // The drain exports no metrics, so this line is the alert.
                if deleted > 0 {
                    tracing::warn!(
                        request_id = %token.request_id,
                        community_id = %community,
                        deleted,
                        "community deletion search re-sweep removed documents written after verification"
                    );
                }
            }
            completed.map(drop)
        }
        StageOutcome::Shutdown => {
            stop_claim_executor(services, mode, &token).await?;
            return Ok(output);
        }
        StageOutcome::Failed(error) => {
            let message = format!("{error:#}");
            tracing::warn!(
                request_id = %token.request_id,
                community_id = %community,
                error = %message,
                "community deletion search re-sweep failed; retrying on a later drain"
            );
            output.error = Some(message.clone());
            services
                .store
                .record_search_index_resweep_failure(&token, &message, RETRY_DELAY)
                .await
        }
    };
    match result {
        Ok(()) => {}
        // A successor owns the re-sweep now, and an unfinished one stays due.
        Err(error) if buzz_db::deletion::is_stale_deletion_lease(&error) => {
            output.error.get_or_insert_with(|| error.to_string());
        }
        Err(error) => return Err(error.into()),
    }
    Ok(output)
}

#[cfg(test)]
mod postgres_tests;
