//! Makes a community's freshness check go wrong at one of its queries, so a
//! test can read what a read serves without it.

use std::{collections::HashMap, sync::Mutex};

use buzz_core::CommunityId;
use sqlx::PgConnection;

use crate::{DbError, Result};

/// The check's queries, in the order they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Query {
    Channels,
    Threads,
}

/// How the check goes wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Freshness {
    /// This query passes its statement timeout, as on a loaded database.
    Stalls(Query),
    /// This query fails as a bug would, with an error that is not
    /// transient.
    Breaks(Query),
}

static HOOKS: Mutex<Option<HashMap<CommunityId, Freshness>>> = Mutex::new(None);

/// Sets, or with `None` clears, how a community's check goes wrong.
pub(super) fn set_freshness(community: CommunityId, freshness: Option<Freshness>) {
    let mut hooks = HOOKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let hooks = hooks.get_or_insert_with(HashMap::new);
    match freshness {
        Some(freshness) => hooks.insert(community, freshness),
        None => hooks.remove(&community),
    };
}

/// Runs before each of the check's queries, in its transaction.
pub(super) async fn before(
    query: Query,
    community: CommunityId,
    conn: &mut PgConnection,
) -> Result<()> {
    let hook = HOOKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(|hooks| hooks.get(&community).copied());
    match hook {
        Some(Freshness::Stalls(stalled)) if stalled == query => {
            sqlx::raw_sql("SET LOCAL statement_timeout = '50ms'")
                .execute(&mut *conn)
                .await?;
            sqlx::raw_sql("SELECT pg_sleep(1)")
                .execute(&mut *conn)
                .await?;
        }
        Some(Freshness::Breaks(broken)) if broken == query => {
            return Err(DbError::InvalidData("broken freshness check (test)".into()));
        }
        _ => {}
    }
    Ok(())
}
