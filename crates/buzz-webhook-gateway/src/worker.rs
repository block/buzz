//! What the fan-out and forwarder workers share: how long a claim is leased,
//! how they poll the store, and when work has used up its retry budget.
use crate::store::StoreError;
use chrono::{DateTime, Duration, Utc};
use std::future::Future;

/// How long a claimed row stays leased. A worker that dies mid-attempt
/// returns its claims after this long.
pub(crate) const CLAIM_LEASE: Duration = Duration::seconds(60);
const IDLE_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether work received at `received_at` may no longer be retried at `now`.
pub(crate) fn budget_spent(
    received_at: DateTime<Utc>,
    retry_max_age: Duration,
    now: DateTime<Utc>,
) -> bool {
    received_at + retry_max_age <= now
}

/// Call `poll` until the task is aborted. A poll that claims nothing rests
/// before the next one, and so does a poll that fails, after `failed` reports it.
pub(crate) async fn poll_forever<Fut>(poll: impl Fn() -> Fut, failed: impl Fn(StoreError))
where
    Fut: Future<Output = Result<usize, StoreError>>,
{
    loop {
        match poll().await {
            Ok(0) => tokio::time::sleep(IDLE_POLL).await,
            Ok(_) => {}
            Err(error) => {
                failed(error);
                tokio::time::sleep(IDLE_POLL).await;
            }
        }
    }
}
