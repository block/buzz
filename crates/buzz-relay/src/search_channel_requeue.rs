//! The worker that re-queues a channel's messages for the search index when
//! whether every reader reads the channel changes, from the outbox items the
//! channel writes queue (`buzz_db::search_outbox::CHANNEL_REQUEUE_KIND`).

use std::time::Duration;

use buzz_db::search_outbox::{ChannelRequeuer, CHANNEL_REQUEUE_KIND};
use buzz_db::{Db, DbError};
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Items one batch runs at once. Each run reads and queues one bounded chunk
/// of a channel's events in one transaction, so this caps how many of those
/// transactions run at a time.
const BATCH: i64 = 4;

struct RequeueHandler(ChannelRequeuer);

impl Handler for RequeueHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        outcome(self.0.apply(item).await)
    }
}

/// An unreadable item can never succeed; any other error may later.
fn outcome(result: Result<(), DbError>) -> Outcome {
    match result {
        Ok(()) => Outcome::Done,
        Err(DbError::InvalidData(error)) => Outcome::Fail { error },
        Err(error) => Outcome::Retry {
            error: error.to_string(),
            after: None,
        },
    }
}

/// The worker's settings. Items carry no attempt limit and no expiry, so a
/// failure only delays them, at the policy's capped backoff.
fn policy() -> Policy {
    let mut policy = Policy::new(CHANNEL_REQUEUE_KIND);
    policy.batch = BATCH;
    policy.poll_interval = Duration::from_secs(2);
    policy
}

/// Start the worker; it stops once `shutdown` is cancelled. Every pod of a
/// relay with a search index runs it; a claim leases an item to one worker.
pub fn spawn(db: &Db, shutdown: CancellationToken) -> JoinHandle<()> {
    let worker = Worker::new(
        db.outbox_store(),
        RequeueHandler(db.search_channel_requeuer()),
        policy(),
    );
    tokio::spawn(worker.run(shutdown))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unreadable_item_fails_for_good() {
        assert_eq!(outcome(Ok(())), Outcome::Done);
        assert!(matches!(
            outcome(Err(DbError::InvalidData("bad payload".into()))),
            Outcome::Fail { .. }
        ));
        assert!(matches!(
            outcome(Err(DbError::InvalidTimestamp(-1))),
            Outcome::Retry { after: None, .. }
        ));
    }
}
