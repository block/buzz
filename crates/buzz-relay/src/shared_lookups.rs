//! Lets concurrent identical author lookups on the bridge `/query` path share
//! one database read.
//!
//! A membership notice in a large channel reaches every member's client at
//! once, and each client then asks for the same new member's profile and
//! status: hundreds of identical `{kinds:[0], authors:[x]}` filters on one
//! pod within a second. Each would take its own subscription-history permit
//! and reader connection, and the burst sheds as 503s. Here the first request
//! reads and the rest wait for it and use its rows.
//!
//! Only the SQL rows are shared. Every request still applies its own channel
//! scope, filter match and read authorization to them afterwards, as an
//! unshared read does, so sharing never widens what a viewer sees.

use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use buzz_core::tenant::CommunityId;
use buzz_core::StoredEvent;
use buzz_db::{DbError, EventQuery};
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::sync::watch;

/// Most authors a lookup may name and still be shared. A notice names one or
/// two people; a larger set is a directory page that rarely repeats exactly,
/// and the cap bounds each key's size.
pub(crate) const MAX_SHARED_AUTHORS: usize = 32;

/// The parts of an [`EventQuery`] that decide its SQL rows, for a lookup that
/// may share them (see [`lookup_key`]). Authors and kinds are sorted, so the
/// same set in another order shares too.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LookupKey {
    community_id: CommunityId,
    kinds: Vec<i32>,
    authors: Vec<Vec<u8>>,
    limit: Option<i64>,
    d_tag: Option<String>,
    d_tags: Option<Vec<String>>,
    tag_values: Vec<(String, Vec<String>)>,
    global_only: bool,
    notice_channel_types: Option<Vec<String>>,
    exact_match: bool,
}

/// The sharing key for `query`, or `None` when its rows must not be shared.
///
/// A query shares only when it is a latest-state lookup by author: every kind
/// is replaceable or addressable and always stored without a channel, it names
/// 1..=[`MAX_SHARED_AUTHORS`] authors, and it has no time window, cursor,
/// offset, id list, mention, reference or reader-specific clause.
///
/// The viewer's accessible-channel scope (`channel_ids`) is the one field left
/// out of the key. It only admits channel rows, and these kinds have none, so
/// two viewers' queries read the same rows; each request still drops rows
/// outside its own scope afterwards. Every other field either must be empty or
/// is in the key. The destructuring below has no `..`, so a new
/// [`EventQuery`] field fails to compile until it is classified here.
pub(crate) fn lookup_key(query: &EventQuery) -> Option<LookupKey> {
    let EventQuery {
        community_id,
        channel_id,
        kinds,
        pubkey,
        authority_lists,
        // Read only for kind:39002, a channel row these lookups never read.
        member_list_grants: _,
        // Read only for kind:39000, a channel row these lookups never read.
        group_metadata_channels: _,
        // Read only for the request kinds, channel rows these lookups never read.
        request_reads: _,
        since,
        until,
        limit,
        offset,
        p_tag_hex,
        d_tag,
        d_tags,
        before_id,
        global_only,
        authors,
        ids,
        e_tags,
        a_tags,
        d_tag_values,
        custom_tag,
        tag_values,
        channel_ids: _,
        channel_ids_include_global,
        max_limit,
        // Unread: the reader changes the SQL only for shared-gated kinds,
        // author-only kinds and kind 5. `latest_state_global` admits none of
        // them (kind 5 is not replaceable), so both reader clauses are skipped
        // for every shareable kind set and readers can share one result.
        reader: _,
        git_reader,
        notice_channel_types,
        exact_match,
    } = query;
    let unshareable = channel_id.is_some()
        // A member list is a channel row; these lookups read channel-less ones.
        || *authority_lists
        || since.is_some()
        || until.is_some()
        || offset.is_some()
        || p_tag_hex.is_some()
        || before_id.is_some()
        || ids.is_some()
        || e_tags.is_some()
        || a_tags.is_some()
        || d_tag_values.is_some()
        || custom_tag.is_some()
        || max_limit.is_some()
        || git_reader.is_some()
        // An explicit `#h` filter, which reads channel rows by request.
        || !channel_ids_include_global;
    if unshareable {
        return None;
    }
    let mut kinds = kinds.clone().filter(|kinds| !kinds.is_empty())?;
    let latest_state_global = |kind: &i32| {
        u32::try_from(*kind).is_ok_and(|kind| {
            crate::handlers::ingest::is_global_only_kind(kind)
                && !buzz_core::kind::AUTHOR_ONLY_KINDS.contains(&kind)
                && !buzz_core::kind::SHARED_GATED_KINDS.contains(&kind)
                && (buzz_core::kind::is_replaceable(kind)
                    || buzz_core::kind::is_parameterized_replaceable(kind))
        })
    };
    if !kinds.iter().all(latest_state_global) {
        return None;
    }
    let mut authors = match (pubkey, authors) {
        (Some(pubkey), None) => vec![pubkey.clone()],
        (None, Some(authors)) => authors.clone(),
        _ => return None,
    };
    if authors.is_empty() || authors.len() > MAX_SHARED_AUTHORS {
        return None;
    }
    kinds.sort_unstable();
    kinds.dedup();
    authors.sort_unstable();
    authors.dedup();
    Some(LookupKey {
        community_id: *community_id,
        kinds,
        authors,
        limit: *limit,
        d_tag: d_tag.clone(),
        d_tags: d_tags.clone(),
        tag_values: tag_values.clone(),
        global_only: *global_only,
        notice_channel_types: notice_channel_types.clone(),
        exact_match: *exact_match,
    })
}

pub(crate) type SharedLookups = InFlight<LookupKey, Arc<Vec<StoredEvent>>>;

impl SharedLookups {
    pub(crate) async fn read<F, Fut>(
        &self,
        key: LookupKey,
        read: F,
    ) -> Result<Arc<Vec<StoredEvent>>, DbError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<StoredEvent>, DbError>>,
    {
        self.share(key, "buzz_shared_lookups_total", || async {
            read().await.map(Arc::new)
        })
        .await
    }
}

/// A read in flight: pending, then either a successful value or a failure.
type Outcome<V> = Option<Option<V>>;

struct Flight<V> {
    id: u64,
    done: watch::Receiver<Outcome<V>>,
}

/// Shares only pending reads. Completed values are never cached.
pub(crate) struct InFlight<K, V> {
    flights: DashMap<K, Flight<V>>,
    next_id: AtomicU64,
    wait: Duration,
}

enum Role<'a, K: Eq + Hash, V> {
    Leader(Leader<'a, K, V>, watch::Sender<Outcome<V>>),
    Waiter(watch::Receiver<Outcome<V>>),
}

/// Removes its flight when the leader finishes, fails or is cancelled.
struct Leader<'a, K: Eq + Hash, V> {
    lookups: &'a InFlight<K, V>,
    key: K,
    id: u64,
}

impl<K: Eq + Hash, V> Drop for Leader<'_, K, V> {
    fn drop(&mut self) {
        self.lookups
            .flights
            .remove_if(&self.key, |_, flight| flight.id == self.id);
    }
}

impl<K: Clone + Eq + Hash, V: Clone> InFlight<K, V> {
    /// Waiters wait at most `wait` for a leader: its wait for a connection
    /// (a history permit, a reader, or the writer it falls back to) plus its
    /// statement.
    pub(crate) fn new(wait: Duration) -> Self {
        Self {
            flights: DashMap::new(),
            next_id: AtomicU64::new(0),
            wait,
        }
    }

    /// Shares one pending read among concurrent callers for `key`.
    ///
    /// The first caller runs `read` and hands its result to everyone who
    /// arrived while it ran. A waiter whose leader failed, was cancelled, or
    /// has not finished within this map's wait reads on its own, without
    /// queueing behind another leader, so a hung read stalls each waiter for
    /// at most that long.
    pub(crate) async fn share<F, Fut, E>(
        &self,
        key: K,
        metric: &'static str,
        read: F,
    ) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>>,
    {
        // The map entry is released at the end of this statement, before any
        // await.
        let role = match self.flights.entry(key.clone()) {
            Entry::Occupied(flight) => Role::Waiter(flight.get().done.clone()),
            Entry::Vacant(slot) => {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let (sender, done) = watch::channel(None);
                slot.insert(Flight { id, done });
                Role::Leader(
                    Leader {
                        lookups: self,
                        key,
                        id,
                    },
                    sender,
                )
            }
        };
        let mut done = match role {
            Role::Leader(leader, sender) => {
                metrics::counter!(metric, "outcome" => "leader").increment(1);
                let rows = read().await;
                // Release the key before waking waiters, so a caller that
                // arrives after this read finished starts a fresh one.
                drop(leader);
                sender.send_replace(Some(rows.as_ref().ok().cloned()));
                return rows;
            }
            Role::Waiter(done) => done,
        };
        // Copy the outcome out at once: the watch guard must not be held
        // across the fallback read.
        let shared = tokio::time::timeout(self.wait, done.wait_for(Option::is_some))
            .await
            .map(|seen| seen.map(|outcome| outcome.clone().flatten()));
        let outcome = match shared {
            Ok(Ok(rows)) => match rows {
                Some(rows) => {
                    metrics::counter!(metric, "outcome" => "shared").increment(1);
                    return Ok(rows);
                }
                None => "leader_failed",
            },
            // The leader was cancelled before it finished.
            Ok(Err(_)) => "leader_cancelled",
            Err(_) => "leader_slow",
        };
        metrics::counter!(metric, "outcome" => outcome).increment(1);
        read().await
    }

    /// How many reads are in flight.
    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.flights.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{lookup_key, SharedLookups, MAX_SHARED_AUTHORS};
    use buzz_core::kind::{KIND_PROFILE, KIND_STREAM_MESSAGE, KIND_TEXT_NOTE, KIND_USER_STATUS};
    use buzz_core::tenant::CommunityId;
    use buzz_core::StoredEvent;
    use buzz_db::{DbError, EventQuery};
    use nostr::{EventBuilder, Keys, Kind};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::oneshot;

    fn community() -> CommunityId {
        CommunityId::from_uuid(uuid::Uuid::from_u128(1))
    }

    fn author(n: u8) -> Vec<u8> {
        vec![n; 32]
    }

    /// The profile lookup a client sends for one member, after the bridge
    /// applied a viewer's accessible-channel scope.
    fn profile_lookup() -> EventQuery {
        let mut query = EventQuery::for_community(community());
        query.kinds = Some(vec![KIND_PROFILE as i32]);
        query.pubkey = Some(author(7));
        query.limit = Some(500);
        query.channel_ids = Some(vec![uuid::Uuid::from_u128(9)]);
        query
    }

    #[test]
    fn only_latest_state_author_lookups_share() {
        type Edit = fn(&mut EventQuery);
        let cases: [(&str, Edit, bool); 23] = [
            ("profile of one member", |_| {}, true),
            (
                "profiles of several members",
                |q| {
                    q.pubkey = None;
                    q.authors = Some(vec![author(1), author(2)]);
                },
                true,
            ),
            (
                "status under its d tag",
                |q| {
                    q.kinds = Some(vec![KIND_USER_STATUS as i32]);
                    q.tag_values = vec![("d".into(), vec!["general".into()])];
                },
                true,
            ),
            (
                "profile and status together",
                |q| q.kinds = Some(vec![KIND_PROFILE as i32, KIND_USER_STATUS as i32]),
                true,
            ),
            (
                "the author cap",
                |q| {
                    q.pubkey = None;
                    q.authors = Some((0..MAX_SHARED_AUTHORS as u8).map(author).collect());
                },
                true,
            ),
            (
                "past the author cap",
                |q| {
                    q.pubkey = None;
                    q.authors = Some((0..=MAX_SHARED_AUTHORS as u8).map(author).collect());
                },
                false,
            ),
            ("no author", |q| q.pubkey = None, false),
            (
                "an empty author list",
                |q| {
                    q.pubkey = None;
                    q.authors = Some(vec![]);
                },
                false,
            ),
            ("no kinds", |q| q.kinds = None, false),
            ("an empty kind list", |q| q.kinds = Some(vec![]), false),
            (
                "a global kind that is not replaceable",
                |q| q.kinds = Some(vec![KIND_TEXT_NOTE as i32]),
                false,
            ),
            (
                "a channel kind beside a profile",
                |q| q.kinds = Some(vec![KIND_PROFILE as i32, KIND_STREAM_MESSAGE as i32]),
                false,
            ),
            ("a negative kind", |q| q.kinds = Some(vec![-1]), false),
            (
                "one channel",
                |q| q.channel_id = Some(uuid::Uuid::from_u128(9)),
                false,
            ),
            (
                "an explicit #h scope",
                |q| q.channel_ids_include_global = false,
                false,
            ),
            (
                "a since bound",
                |q| q.since = Some(chrono::Utc::now()),
                false,
            ),
            (
                "an until bound",
                |q| q.until = Some(chrono::Utc::now()),
                false,
            ),
            ("an offset page", |q| q.offset = Some(500), false),
            ("an id list", |q| q.ids = Some(vec![author(3)]), false),
            ("a mention", |q| q.p_tag_hex = Some("ab".into()), false),
            (
                "a shared-gated kind",
                |q| q.kinds = Some(vec![buzz_core::kind::SHARED_GATED_KINDS[0] as i32]),
                false,
            ),
            ("a raised page clamp", |q| q.max_limit = Some(5_001), false),
            (
                "an author-only kind",
                |q| q.kinds = Some(vec![buzz_core::kind::KIND_EVENT_REMINDER as i32]),
                false,
            ),
        ];
        for (name, edit, shares) in cases {
            let mut query = profile_lookup();
            edit(&mut query);
            assert_eq!(lookup_key(&query).is_some(), shares, "{name}");
        }
    }

    #[test]
    fn viewers_share_a_lookup_whatever_their_channel_scope() {
        let first = profile_lookup();
        let mut other_viewer = profile_lookup();
        other_viewer.channel_ids = Some(vec![uuid::Uuid::from_u128(10), uuid::Uuid::from_u128(11)]);
        assert_eq!(lookup_key(&first), lookup_key(&other_viewer));
        let mut other_reader = profile_lookup();
        other_reader.reader = Some(author(5));
        assert_eq!(lookup_key(&first), lookup_key(&other_reader));

        let order = |authors: Vec<Vec<u8>>| {
            let mut query = profile_lookup();
            query.pubkey = None;
            query.authors = Some(authors);
            lookup_key(&query)
        };
        assert_eq!(
            order(vec![author(1), author(2)]),
            order(vec![author(2), author(1)]),
            "the same authors in another order"
        );

        let mut other_limit = profile_lookup();
        other_limit.limit = Some(1);
        let mut other_community = profile_lookup();
        other_community.community_id = CommunityId::from_uuid(uuid::Uuid::from_u128(2));
        let mut other_tag = profile_lookup();
        other_tag.tag_values = vec![("d".into(), vec!["general".into()])];
        for different in [other_limit, other_community, other_tag] {
            assert_ne!(lookup_key(&first), lookup_key(&different), "{different:?}");
        }
    }

    fn rows() -> Vec<StoredEvent> {
        let event = EventBuilder::new(Kind::Metadata, "{}")
            .sign_with_keys(&Keys::generate())
            .expect("sign profile");
        vec![StoredEvent::new(event, None)]
    }

    fn key() -> super::LookupKey {
        lookup_key(&profile_lookup()).expect("a shareable lookup")
    }

    #[tokio::test]
    async fn concurrent_lookups_share_one_read_and_the_next_reads_again() {
        let lookups = Arc::new(SharedLookups::new(Duration::from_secs(4)));
        let reads = Arc::new(AtomicUsize::new(0));
        let (release, released) = oneshot::channel::<()>();
        let leader = {
            let (lookups, reads) = (lookups.clone(), reads.clone());
            tokio::spawn(async move {
                lookups
                    .read(key(), || async move {
                        reads.fetch_add(1, Ordering::SeqCst);
                        released.await.ok();
                        Ok(rows())
                    })
                    .await
            })
        };
        while reads.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let waiters: Vec<_> = (0..8)
            .map(|_| {
                let (lookups, reads) = (lookups.clone(), reads.clone());
                tokio::spawn(async move {
                    lookups
                        .read(key(), || async move {
                            reads.fetch_add(1, Ordering::SeqCst);
                            Ok(rows())
                        })
                        .await
                })
            })
            .collect();
        tokio::task::yield_now().await;
        release.send(()).expect("leader waits");

        let shared = leader.await.expect("join").expect("leader rows");
        for waiter in waiters {
            let rows = waiter.await.expect("join").expect("shared rows");
            assert!(
                Arc::ptr_eq(&rows, &shared),
                "a waiter gets the leader's rows"
            );
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1, "nine lookups, one read");
        assert_eq!(lookups.in_flight(), 0, "a finished read leaves no key");

        let later = lookups
            .read(key(), || async {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok(rows())
            })
            .await
            .expect("fresh rows");
        assert!(
            !Arc::ptr_eq(&later, &shared),
            "a later lookup is not cached"
        );
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    /// A waiter reads on its own when its leader fails, is cancelled, or
    /// outlasts the wait; the leader keeps its own error.
    #[tokio::test(start_paused = true)]
    async fn a_waiter_reads_on_its_own_when_the_leader_does_not_deliver() {
        #[derive(Debug, Clone, Copy)]
        enum Leader {
            Fails,
            Cancelled,
            Hangs,
        }
        for case in [Leader::Fails, Leader::Cancelled, Leader::Hangs] {
            let wait = Duration::from_secs(4);
            let lookups = Arc::new(SharedLookups::new(wait));
            let (fail, failed) = oneshot::channel::<()>();
            let started = Arc::new(AtomicUsize::new(0));
            let leader = {
                let (lookups, started) = (lookups.clone(), started.clone());
                tokio::spawn(async move {
                    lookups
                        .read(key(), || async move {
                            started.fetch_add(1, Ordering::SeqCst);
                            failed.await.ok();
                            Err(DbError::from(sqlx::Error::PoolTimedOut))
                        })
                        .await
                })
            };
            while started.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            let own_reads = Arc::new(AtomicUsize::new(0));
            let waiter = {
                let (lookups, own_reads) = (lookups.clone(), own_reads.clone());
                tokio::spawn(async move {
                    let began = tokio::time::Instant::now();
                    let rows = lookups
                        .read(key(), || async move {
                            own_reads.fetch_add(1, Ordering::SeqCst);
                            Ok(rows())
                        })
                        .await;
                    (rows, began.elapsed())
                })
            };
            tokio::task::yield_now().await;
            match case {
                Leader::Fails => fail.send(()).expect("leader waits"),
                Leader::Cancelled => leader.abort(),
                Leader::Hangs => {}
            }
            let (rows, waited) = waiter.await.expect("join");
            assert_eq!(rows.expect("own rows").len(), 1, "{case:?}");
            assert_eq!(own_reads.load(Ordering::SeqCst), 1, "{case:?}");
            match case {
                Leader::Hangs => {
                    assert_eq!(waited, wait, "a hung leader stalls a waiter for its wait")
                }
                _ => assert!(waited < wait, "{case:?} wakes its waiter at once"),
            }
            if let Leader::Fails = case {
                let own = leader.await.expect("join");
                assert!(
                    matches!(own, Err(DbError::Unavailable(_))),
                    "the leader keeps its error"
                );
                assert_eq!(lookups.in_flight(), 0, "a failed read leaves no key");
            }
            if let Leader::Cancelled = case {
                assert_eq!(lookups.in_flight(), 0, "a cancelled read leaves no key");
            }
        }
    }
}
