//! The worker that fills the per-user channel index (`user_channels`) from the
//! outbox items that membership changes queue.

use std::time::Duration;

use buzz_db::user_channels::{Applied, UserChannelIndexer, OUTBOX_KIND};
use buzz_db::{Db, DbError};
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Items one batch runs at once. Each applies at most `USERS_PER_ITEM` users a
/// few at a time under the indexer's own cap, so this bounds the claim, not
/// the database load.
const BATCH: i64 = 32;

/// How long an idle worker waits before it looks for due items again.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

struct UserChannelsHandler(UserChannelIndexer);

impl Handler for UserChannelsHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        outcome(self.0.apply(item).await)
    }
}

/// An unreadable item can never succeed; any other error may later. An item
/// whose membership changed while it wrote runs again.
fn outcome(result: Result<Applied, DbError>) -> Outcome {
    match result {
        Ok(Applied::Done) => Outcome::Done,
        Ok(Applied::Changed) => Outcome::Retry {
            error: "a membership changed while the index was written".to_owned(),
            after: None,
        },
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
    let mut policy = Policy::new(OUTBOX_KIND);
    policy.batch = BATCH;
    policy.poll_interval = POLL_INTERVAL;
    policy
}

/// Start the worker and return its task at once. The task stops once
/// `shutdown` is cancelled.
pub fn spawn(db: &Db, shutdown: CancellationToken) -> JoinHandle<()> {
    let worker = Worker::new(
        db.outbox_store(),
        UserChannelsHandler(db.user_channel_indexer()),
        policy(),
    );
    tokio::spawn(async move { worker.run(shutdown).await })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unreadable_item_fails_for_good() {
        assert_eq!(outcome(Ok(Applied::Done)), Outcome::Done);
        assert!(matches!(
            outcome(Ok(Applied::Changed)),
            Outcome::Retry { after: None, .. }
        ));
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
