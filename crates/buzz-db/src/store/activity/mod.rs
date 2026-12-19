//! Stored state behind `GET /buzz/v1/me/activity`: what each conversation and
//! thread last did, and what each person has read of it.
//!
//! Two shared tables hold one row per conversation ([`channel_heads`]) and one
//! per thread with a reply (`thread_heads`). Comparing a row's arrival time
//! with the person's read position (`personal_read_frontiers`) gives unread,
//! so a list read is a join and never a per-channel scan.
//!
//! The event log is the truth and a shared row is a cache of it that proves
//! its own freshness: `seen_at` is the newest stored event the row accounts
//! for, and a read asks the log, with one index probe per row, whether
//! anything newer exists. A row that is behind is rebuilt before it is
//! returned. So no writer has to be reliable for a read to be right:
//!
//! - **Ingest.** [`stage`] and [`seen`] record a stored event on its
//!   [`crate::CommunityTx`]. Once that commits, [`submit`] hands the result to
//!   a background writer that coalesces per channel and writes a moment
//!   later. No message transaction holds or waits for a shared row.
//! - **Fill.** A read that meets a row that is missing, behind, or whose
//!   newest message is deleted merges the stored history into it.
//!
//! The same background write records what a message does to people's own
//! rows: it moves the author's read position (not for a scheduled message the
//! relay sent for them, or one an agent wrote and sent through their account),
//! and it marks the thread as one the parent's author, the people tagged, and
//! (in a DM) every current member are part of.
//!
//! Rows are display state. They never grant access: readers join current
//! membership, and callers recheck it before release.
//!
//! [`channel_heads`]: self

mod attention;
mod fill;
pub(crate) mod groups;
mod model;
mod read;
mod writer;

pub use fill::{Warmed, LATE_ARRIVAL_SECS};
pub use model::*;
#[cfg(test)]
pub(crate) use writer::flush;
pub use writer::{flush_pending, set_writer_enabled};
pub(crate) use writer::{released, seen, stage, submit, Staged};

/// Make the next activity `since` read of each of `actors` return `reset`
/// once, when its marker was taken before `tx` commits. For a write that
/// changes what kind of row a conversation is, which a `since` read cannot
/// report as a change: call it on that write's own transaction, so the reset
/// is ordered with the commit and a later marker never repeats it.
///
/// It moves each account's counter and records it as the reset point, locking
/// the accounts in key order, as a personal write locks its own. An actor
/// without an account gets one that has not started: a first read that races
/// this write then waits for it on that row, so it either sees the change or
/// takes a marker below the reset point.
pub async fn force_reset(tx: &mut crate::CommunityTx, actors: &[Vec<u8>]) -> crate::Result<()> {
    if actors.is_empty() {
        return Ok(());
    }
    let community = tx.community();
    sqlx::query(
        "INSERT INTO personal_read_accounts (community_id, actor)
         SELECT $1, actor FROM (SELECT DISTINCT unnest($2::bytea[]) AS actor) wanted
         ORDER BY actor
         ON CONFLICT (community_id, actor) DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(actors)
    .execute(tx.conn())
    .await?;
    sqlx::query(
        "UPDATE personal_read_accounts a SET seq = a.seq + 1, reset_seq = a.seq + 1
         FROM (SELECT actor FROM personal_read_accounts
               WHERE community_id = $1 AND actor = ANY($2)
               ORDER BY actor FOR UPDATE) locked
         WHERE a.community_id = $1 AND a.actor = locked.actor",
    )
    .bind(community.as_uuid())
    .bind(actors)
    .execute(tx.conn())
    .await?;
    Ok(())
}

#[cfg(test)]
mod postgres_tests;
#[cfg(test)]
mod test_hooks;
