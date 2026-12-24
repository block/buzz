//! Why Postgres' top hits are missing from the page OpenSearch returned.
//!
//! The shadow line logs every missed id, and later triage explains it. Some
//! causes are gone by then: an edit, an owner link or a rebuild writes the
//! document again, and "ranked below the page" cannot be told from "did not
//! match" without the query. So the shadow asks the index it searched about
//! the missed ids right away, and logs each id under what it found.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use crate::opensearch::{MissedHit, SearchIndex};
use crate::{SearchQuery, SearchSort};

/// Least time worth starting a check with. One with less would most likely be
/// cut off and count as failed, at the cost of a request.
const MIN_BUDGET: Duration = Duration::from_millis(100);

/// A hit's event id and creation time, in Unix seconds.
pub(super) type HitKey = ([u8; 32], i64);

/// The page OpenSearch returned, before the cut to the top hits the overlap
/// compares.
pub(super) struct Page<'a> {
    pub(super) hits: &'a [HitKey],
    /// How many hits OpenSearch was asked for.
    pub(super) per_page: u32,
    pub(super) sort: SearchSort,
}

impl Page<'_> {
    /// Whether a match that is not on the page belongs on it, so it became
    /// searchable only after the search. A page that is not full held every
    /// match. On a full newest-first page the last hit's place tells; on a
    /// full relevance page nothing does, because only OpenSearch knows how it
    /// would have scored the hit.
    fn should_hold(&self, &(id, created_at): &HitKey) -> bool {
        if self.hits.len() < self.per_page as usize {
            return true;
        }
        let Some(&(last_id, last_created_at)) = self.hits.last() else {
            return true;
        };
        // Newest first, then the smaller id, as both engines sort.
        self.sort == SearchSort::Newest
            && (Reverse(created_at), id) < (Reverse(last_created_at), last_id)
    }
}

/// The missed ids as the shadow line logs them, each in exactly one list:
/// comma-joined hex in Postgres' rank order, `None` when the list is empty.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct MissedIds {
    /// Whether the check ran (`ok`, `skipped` or `failed`); `None` when
    /// nothing was missed.
    pub(super) check: Option<&'static str>,
    /// Why a `failed` check failed, as a [`crate::SearchError::kind`].
    pub(super) error: Option<String>,
    /// The index does not hold them, as far as a search can see.
    pub(super) unindexed: Option<String>,
    /// Indexed, but failing the query's filters: a stale filter field.
    pub(super) filter_mismatch: Option<String>,
    /// Passing the filters, but not matching the text.
    pub(super) unmatched: Option<String>,
    /// Matching, and belonging on the page OpenSearch returned.
    pub(super) late: Option<String>,
    /// Matching, and possibly ranked below the page. Every missed id when the
    /// check did not run or failed.
    pub(super) other: Option<String>,
}

impl MissedIds {
    /// Every id of `missed`, with no cause.
    fn unchecked(check: &'static str, missed: &[HitKey]) -> Self {
        Self {
            check: Some(check),
            other: joined(missed.iter().map(|(id, _)| id)),
            ..Self::default()
        }
    }

    fn classified(
        missed: &[HitKey],
        page: &Page<'_>,
        found: &HashMap<[u8; 32], MissedHit>,
    ) -> Self {
        let [mut unindexed, mut filter_mismatch, mut unmatched, mut late, mut other] =
            [const { Vec::new() }; 5];
        for hit in missed {
            let list = match found.get(&hit.0) {
                None => &mut unindexed,
                Some(MissedHit::FailsFilters) => &mut filter_mismatch,
                Some(MissedHit::FailsText) => &mut unmatched,
                Some(MissedHit::Matches) if page.should_hold(hit) => &mut late,
                Some(MissedHit::Matches) => &mut other,
            };
            list.push(&hit.0);
        }
        Self {
            check: Some("ok"),
            error: None,
            unindexed: joined(unindexed.into_iter()),
            filter_mismatch: joined(filter_mismatch.into_iter()),
            unmatched: joined(unmatched.into_iter()),
            late: joined(late.into_iter()),
            other: joined(other.into_iter()),
        }
    }
}

fn joined<'a>(ids: impl Iterator<Item = &'a [u8; 32]>) -> Option<String> {
    let ids: Vec<String> = ids.map(hex::encode).collect();
    (!ids.is_empty()).then(|| ids.join(","))
}

/// The hits of `postgres_top` that OpenSearch's page does not hold, in
/// Postgres' order.
pub(super) fn missed_hits(postgres_top: &[HitKey], opensearch_page: &[HitKey]) -> Vec<HitKey> {
    let held: HashSet<_> = opensearch_page.iter().map(|(id, _)| id).collect();
    postgres_top
        .iter()
        .filter(|(id, _)| !held.contains(id))
        .copied()
        .collect()
}

/// Age in seconds at `now` of the newest missed hit, to separate refresh lag from
/// documents that are really missing.
pub(super) fn newest_missed_age(missed: &[HitKey], now: i64) -> Option<i64> {
    let newest = missed.iter().map(|&(_, created_at)| created_at).max()?;
    Some(now.saturating_sub(newest).max(0))
}

/// Ask `index`, the one the shadow searched, why its page does not hold
/// `missed`. The check takes a shadow slot of its own, only if one is free,
/// and ends at `expires`, when OpenSearch's time is up; without a slot, or
/// with less than [`MIN_BUDGET`] left once its request is ready, it is
/// skipped. A failed check says nothing about any id.
pub(super) async fn check_missed(
    index: &SearchIndex,
    query: &SearchQuery,
    missed: &[HitKey],
    page: &Page<'_>,
    expires: Instant,
    slots: &Arc<Semaphore>,
) -> MissedIds {
    if missed.is_empty() {
        return MissedIds::default();
    }
    let Ok(_permit) = Arc::clone(slots).try_acquire_owned() else {
        return MissedIds::unchecked("skipped", missed);
    };
    let ids: Vec<[u8; 32]> = missed.iter().map(|(id, _)| *id).collect();
    match index.why_missed(query, &ids, expires, MIN_BUDGET).await {
        Ok(Some(found)) => MissedIds::classified(missed, page, &found),
        Ok(None) => MissedIds::unchecked("skipped", missed),
        Err(error) => MissedIds {
            error: Some(error.kind()),
            ..MissedIds::unchecked("failed", missed)
        },
    }
}
