//! Read-only gauges over the `search_outbox` queue: how much is waiting and
//! how long the oldest change has waited. Only the relay that holds the
//! indexer lease samples them, so the fleet reads the queue once per
//! interval, not once per relay, over the indexer's own pool
//! ([`buzz_db::SearchIndexerPool`]). A relay that loses the lease sets them
//! to 0, so it does not keep exporting a stale queue, and drops any sample
//! it was still reading ([`QueueGauges`]).
//!
//! - `buzz_search_outbox_depth`: queued rows, counted up to
//!   [`DEPTH_COUNT_CAP`] so a long outage cannot make the count itself slow;
//! - `buzz_search_index_lag_seconds`: age of the oldest queued row, `0` when
//!   the queue is empty, read through the queue's `created_at` index. The
//!   capped count reads up to [`DEPTH_COUNT_CAP`] rows in any order.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_db::search_outbox::SearchOutboxStore;
use buzz_db::DbError;

pub use buzz_db::search_outbox::OutboxStats;

/// Gauge of queued rows, counted up to [`DEPTH_COUNT_CAP`].
pub const OUTBOX_DEPTH_GAUGE: &str = "buzz_search_outbox_depth";

/// Gauge of the oldest queued row's age, in seconds.
pub const INDEX_LAG_GAUGE: &str = "buzz_search_index_lag_seconds";

/// Rows counted at most; a deeper queue reports this value.
pub const DEPTH_COUNT_CAP: i64 = 100_000;

/// How often the relay samples the queue.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

/// Read the queue's active (unparked) depth and lag.
pub async fn read(outbox: &SearchOutboxStore) -> Result<OutboxStats, DbError> {
    outbox.stats(DEPTH_COUNT_CAP).await
}

/// The queue gauges of one relay, published only while it holds the
/// indexer lease. A sample counts only if the lease term it began in is
/// still current when its read finishes, so a sample read across a lost
/// lease never overwrites the reset.
#[derive(Clone, Debug, Default)]
pub struct QueueGauges {
    term: Arc<Mutex<LeaseTerm>>,
}

#[derive(Debug, Default)]
struct LeaseTerm {
    number: u64,
    leading: bool,
}

impl QueueGauges {
    /// Start a lease term: samples begun from now on publish.
    pub fn lead(&self) {
        let mut term = self.term.lock().unwrap_or_else(|e| e.into_inner());
        term.number += 1;
        term.leading = true;
    }

    /// End the lease term and set both gauges to 0. A sample still being
    /// read publishes nothing.
    pub fn stand_down(&self) {
        let mut term = self.term.lock().unwrap_or_else(|e| e.into_inner());
        term.leading = false;
        metrics::gauge!(OUTBOX_DEPTH_GAUGE).set(0.0);
        metrics::gauge!(INDEX_LAG_GAUGE).set(0.0);
    }

    /// Read the queue and publish its gauges, if this relay holds the lease
    /// from before the read until after it. `None` when it does not.
    pub async fn sample(&self, outbox: &SearchOutboxStore) -> Result<Option<OutboxStats>, DbError> {
        let begun = {
            let term = self.term.lock().unwrap_or_else(|e| e.into_inner());
            if !term.leading {
                return Ok(None);
            }
            term.number
        };
        let stats = read(outbox).await?;
        let term = self.term.lock().unwrap_or_else(|e| e.into_inner());
        if !term.leading || term.number != begun {
            return Ok(None);
        }
        metrics::gauge!(OUTBOX_DEPTH_GAUGE).set(stats.depth as f64);
        metrics::gauge!(INDEX_LAG_GAUGE).set(stats.lag.as_secs_f64());
        Ok(Some(stats))
    }
}
