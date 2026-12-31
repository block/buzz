//! Mentions of me through my groups (`buzz:mentions-groups`).
//!
//! A mentions filter that carries the second marker beside `buzz:mentions`
//! (see [`crate::addressed`]) reads two sources at once:
//!
//! - the events that `p`-tag the reader, as the plain mentions filter does;
//! - the events that `g`-tag a group the reader is a member of now and was a
//!   member of when the relay received the event, from the channels the reader
//!   can read, whether or not the group is mentionable today, so mentions
//!   already received stay when mentionable is turned off. A reader's start in
//!   a group is when their current membership began: joining never brings in
//!   the group's earlier mentions, and leaving and rejoining moves the start.
//!
//! Nothing is written per member when a message is sent: the relay resolves
//! `g` when somebody reads.
//!
//! **Stored.** The `p` side is the existing `event_mentions` read. The group
//! side reads the `tags` GIN index with `tags @> ANY(...)` over the reader's
//! cached groups, always inside a time window ([`DEFAULT_WINDOW`] when the
//! client sends no `since`), at most [`MAX_GROUPS_PER_STATEMENT`] groups per
//! statement. Each statement also carries the reader's start in each of its
//! groups, so a row counts only if some group it names has a start at or before
//! the row's `received_at`; that test is in the statement's `WHERE`, before the
//! `LIMIT`, so a page is never short of rows it could have held. The branches are merged into one page ordered
//! `created_at DESC, id ASC` and cut at the limit ([`merge`]), so `until` plus
//! `before_id` paging works on the union as on a single read.
//!
//! **Live.** The group side registers one community-wide key per kind (see
//! `subscription::AddressedSelector::AnyGroup`). The ordinary fan-out never
//! looks it up: a `g`-tagged event goes on a queue of its own
//! ([`crate::handlers::group_fanout`]), where one membership read finds which
//! of the connected readers have a start in one of the event's groups at or
//! before the event's `received_at`.

use std::collections::HashMap;
use std::time::Duration;

use buzz_core::StoredEvent;
use chrono::{DateTime, Utc};
use nostr::{Alphabet, Filter, Kind, SingleLetterTag, Timestamp};
use uuid::Uuid;

/// The window a groups read covers when the client sends no `since`: the
/// group side is always bounded in time, because its cost grows with how many
/// events mention the reader's groups in the window rather than with the page
/// size. A client that wants older group mentions sends its own `since`.
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Most groups one statement of the group side names. With hundreds of
/// groups in one statement the planner can leave the `tags` index for a scan
/// of the whole community, so a reader in more groups gets several
/// statements, merged by [`merge`].
pub const MAX_GROUPS_PER_STATEMENT: usize = 32;

/// Most groups a reader may have for one read: [`STATEMENT_CAP`] statements.
/// A reader in more is refused rather than read partially.
pub const MAX_READER_GROUPS: usize = MAX_GROUPS_PER_STATEMENT * STATEMENT_CAP;

/// Most statements one groups read issues.
const STATEMENT_CAP: usize = 32;

/// Statements of one read that run at the same time.
pub const STATEMENT_CONCURRENCY: usize = 4;

/// The reason for a reader in more than [`MAX_READER_GROUPS`] groups.
pub const TOO_MANY_GROUPS: &str =
    "restricted: buzz:mentions-groups covers at most 1024 groups, and you are in more";

/// The reason for a channel-scoped token asking for group mentions: which
/// groups the token's owner is in is not something a channel-scoped
/// credential may learn.
pub const SCOPED_TOKEN: &str =
    "restricted: buzz:mentions-groups is not available to a channel-scoped token";

/// The `p` side of an accepted groups filter: `filter` (markers already
/// removed) restricted to the kinds the plain mentions filter takes.
pub fn p_side(filter: &Filter) -> Filter {
    let mut side = filter.clone();
    side.kinds = side.kinds.map(|kinds| {
        kinds
            .into_iter()
            .filter(|kind| crate::subscription::is_addressed_kind(*kind))
            .collect()
    });
    side
}

/// The group side of an accepted groups filter, for one reader.
#[derive(Debug, Clone)]
pub struct GroupSide {
    /// The client's filter minus what only the `p` side owns: the recipient
    /// selector (`#p`), with the kinds narrowed to the group kinds and the
    /// window always set. Every other predicate stays (`authors`, `#e`, any
    /// other tag including a `#t` beside the markers, `until`, `limit`), so
    /// the group side narrows exactly as the `p` side does.
    base: Filter,
    /// The reader's groups when the read began, sorted.
    groups: Vec<Uuid>,
    /// When the reader's current membership in each began: an event counts
    /// for the group only if the relay received it at or after this.
    member_of: HashMap<Uuid, DateTime<Utc>>,
    /// The reader's pubkey: a message does not mention its own author, so the
    /// reader's own events are never part of the group side.
    reader: Vec<u8>,
}

impl GroupSide {
    /// The group side of `filter` (markers already removed) for a reader in
    /// `groups` (each with when their current membership began), read at
    /// `now`. `None` when the filter names no kind that
    /// mentions groups. A reader in no group still has a group side: it reads
    /// nothing now ([`Self::read_filters`] is empty) but is registered for
    /// live delivery, so a group joined while subscribed delivers from the
    /// next membership refresh.
    pub fn new(
        filter: &Filter,
        groups: &HashMap<Uuid, DateTime<Utc>>,
        reader: &[u8],
        now: Timestamp,
    ) -> Option<Self> {
        let kinds: Vec<Kind> = filter
            .kinds
            .iter()
            .flatten()
            .copied()
            .filter(|kind| crate::handlers::groups::mentions_groups(u32::from(kind.as_u16())))
            .collect();
        if kinds.is_empty() {
            return None;
        }
        let mut base = filter.clone();
        base.kinds = Some(kinds.into_iter().collect());
        // The recipient selector belongs to the `p` side; the groups are the
        // group side's. (`#g` is refused with the marker, so none is carried.)
        for letter in [Alphabet::P, Alphabet::G] {
            base.generic_tags
                .remove(&SingleLetterTag::lowercase(letter));
        }
        base.since = Some(
            filter
                .since
                .unwrap_or_else(|| now - DEFAULT_WINDOW.as_secs()),
        );
        let mut sorted: Vec<Uuid> = groups.keys().copied().collect();
        sorted.sort_unstable();
        Some(Self {
            base,
            groups: sorted,
            member_of: groups.clone(),
            reader: reader.to_vec(),
        })
    }

    /// One filter per chunk of at most [`MAX_GROUPS_PER_STATEMENT`] groups:
    /// the filters whose stored reads make up the group side. Each is the
    /// base filter with the chunk as `#g`, so it carries the window, the
    /// limit and every other predicate of the client's filter, and each
    /// chunk's page is enough for the merge to cut the union at the limit.
    pub fn read_filters(&self) -> Vec<Filter> {
        self.groups
            .chunks(MAX_GROUPS_PER_STATEMENT)
            .map(|chunk| {
                self.base.clone().custom_tags(
                    SingleLetterTag::lowercase(Alphabet::G),
                    chunk.iter().map(Uuid::to_string),
                )
            })
            .collect()
    }

    /// Narrow one of [`Self::read_filters`]' stored queries to the group side:
    /// never a channel-less event (those do not count as group mentions),
    /// never the reader's own events, and never an event the relay received
    /// before the reader's membership in every group it names began. All
    /// apply in SQL, before `LIMIT`, so none can take a page slot (a busy
    /// author's own posts would otherwise empty their own page, and a group's
    /// earlier mentions would crowd out the ones that count).
    ///
    /// The start of each group the query names is sent with it: `query` must
    /// be one of this side's [`Self::read_filters`].
    pub fn narrow(&self, query: &mut buzz_db::EventQuery) {
        query.channel_ids_include_global = false;
        query.exclude_author = Some(self.reader.clone());
        let named: std::collections::HashSet<String> = query
            .tag_values
            .iter()
            .filter(|(name, _)| name == "g")
            .flat_map(|(_, values)| values.iter().cloned())
            .collect();
        query.group_starts = Some(
            self.member_of
                .iter()
                .map(|(group, start)| (group.to_string(), *start))
                .filter(|(group, _)| named.contains(group))
                .collect(),
        );
    }

    /// The filter the live subscription registers for this side: the base
    /// filter, so live delivery applies the same kinds, window, authors and
    /// tags as the stored read. Which group an event names is checked on
    /// delivery.
    pub fn live_filter(&self) -> Filter {
        self.base.clone()
    }

    /// Whether `event` belongs to the group side: a channel event that the
    /// base filter matches (kinds, window, authors, tags), written by someone
    /// else, that names a group the reader was in when the read began and
    /// when the relay received the event.
    pub fn matches(&self, event: &StoredEvent) -> bool {
        self.reader.as_slice() != event.event.pubkey.to_bytes().as_slice()
            && buzz_core::filter::filters_match(std::slice::from_ref(&self.base), event)
            && crate::handlers::groups::mentioned_groups_uncapped(event)
                .iter()
                .any(|group| {
                    self.member_of
                        .get(group)
                        .is_some_and(|start| *start <= event.received_at)
                })
    }
}

/// Reads every query of the group side, [`STATEMENT_CONCURRENCY`] at a time,
/// and returns each statement's rows; the first failure fails the read and
/// starts no further statement.
pub async fn read_branches<F, Fut>(
    queries: Vec<buzz_db::EventQuery>,
    read: F,
) -> Result<Vec<Vec<StoredEvent>>, buzz_db::DbError>
where
    F: Fn(buzz_db::EventQuery) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<StoredEvent>, buzz_db::DbError>>,
{
    read_branches_at(queries, STATEMENT_CONCURRENCY, read).await
}

/// [`read_branches`] with `concurrency` statements at a time.
pub async fn read_branches_at<F, Fut>(
    queries: Vec<buzz_db::EventQuery>,
    concurrency: usize,
    read: F,
) -> Result<Vec<Vec<StoredEvent>>, buzz_db::DbError>
where
    F: Fn(buzz_db::EventQuery) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<StoredEvent>, buzz_db::DbError>>,
{
    use futures_util::{StreamExt as _, TryStreamExt as _};
    // The first failure ends the read: statements still waiting are never
    // started (at concurrency 1 that is every later one, so a strong read shed
    // on its first chunk does not wait out a permit for each of the rest), and
    // those in flight are dropped.
    futures_util::stream::iter(queries.into_iter().map(read))
        .buffer_unordered(concurrency.max(1))
        .try_collect()
        .await
}

/// One page from the branches of a groups read: the events of every branch,
/// each event once, newest first (`created_at DESC, id ASC`, the order of
/// every stored read), cut at `limit`.
///
/// Each branch must already hold its own newest `limit` events, as a SQL
/// `LIMIT` gives. The newest `limit` of the union are then among those, so the
/// cut is the page a single `UNION` statement would return, and the last row
/// is a valid `until` plus `before_id` cursor for the next one.
pub fn merge(
    branches: impl IntoIterator<Item = Vec<StoredEvent>>,
    limit: Option<usize>,
) -> Vec<StoredEvent> {
    let mut all: Vec<StoredEvent> = branches.into_iter().flatten().collect();
    all.sort_by(|a, b| {
        b.event
            .created_at
            .cmp(&a.event.created_at)
            .then_with(|| a.event.id.as_bytes().cmp(b.event.id.as_bytes()))
    });
    all.dedup_by(|a, b| a.event.id == b.event.id);
    if let Some(limit) = limit {
        all.truncate(limit);
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(secs: u64, id_byte: u8) -> StoredEvent {
        // Ids come from content, so craft distinct events and read their ids.
        let keys = nostr::Keys::generate();
        let built = nostr::EventBuilder::new(Kind::Custom(9), format!("{id_byte}"))
            .custom_created_at(Timestamp::from(secs))
            .sign_with_keys(&keys)
            .unwrap();
        StoredEvent::new(built, Some(Uuid::new_v4()))
    }

    fn group_event(group: Uuid, secs: u64) -> StoredEvent {
        let keys = nostr::Keys::generate();
        let built = nostr::EventBuilder::new(Kind::Custom(9), "hi")
            .tag(nostr::Tag::parse(["g", &group.to_string()]).unwrap())
            .custom_created_at(Timestamp::from(secs))
            .sign_with_keys(&keys)
            .unwrap();
        StoredEvent::new(built, Some(Uuid::new_v4()))
    }

    /// The reader every test side is built for.
    const READER: &[u8] = &[7; 32];

    fn filter(json: serde_json::Value) -> Filter {
        serde_json::from_value(json).expect("filter")
    }

    /// Memberships that began long before any test event.
    fn since_forever(groups: impl IntoIterator<Item = Uuid>) -> HashMap<Uuid, DateTime<Utc>> {
        groups
            .into_iter()
            .map(|group| (group, DateTime::<Utc>::UNIX_EPOCH))
            .collect()
    }

    fn groups(n: usize) -> HashMap<Uuid, DateTime<Utc>> {
        since_forever((0..n).map(|_| Uuid::new_v4()))
    }

    /// The `p` side keeps the kinds the plain mentions filter takes, and the
    /// group side the kinds that mention groups; a kind both take is on both
    /// sides.
    /// Mutation: drop the kind filter on either side → RED.
    #[test]
    fn each_side_reads_only_its_own_kinds() {
        let f = filter(serde_json::json!({"kinds": [9, 40002, 40007, 46010, 45001], "#p": ["a"]}));
        let p = p_side(&f);
        let mut p_kinds: Vec<u16> = p.kinds.unwrap().iter().map(|k| k.as_u16()).collect();
        p_kinds.sort_unstable();
        assert_eq!(p_kinds, [9, 40007, 46010]);
        let side = GroupSide::new(&f, &groups(1), READER, Timestamp::from(1_000_000)).unwrap();
        let mut g_kinds: Vec<u16> = side
            .base
            .kinds
            .iter()
            .flatten()
            .map(|k| k.as_u16())
            .collect();
        g_kinds.sort_unstable();
        assert_eq!(g_kinds, [9, 40002, 45001]);
        // A filter naming no group kind has no group side.
        let only_p = filter(serde_json::json!({"kinds": [40007, 46010], "#p": ["a"]}));
        assert!(GroupSide::new(&only_p, &groups(1), READER, Timestamp::from(1)).is_none());
        // A reader in no group has the side (live delivery) but reads nothing.
        let none = GroupSide::new(&f, &HashMap::new(), READER, Timestamp::from(1)).unwrap();
        assert!(none.read_filters().is_empty());
    }

    /// The group side always has a `since`: the client's, or the default
    /// window before now.
    /// Mutation: leave `since` unset when the client sends none → RED.
    #[test]
    fn the_group_side_is_always_windowed() {
        let now = Timestamp::from(10_000_000);
        let none = filter(serde_json::json!({"kinds": [9], "#p": ["a"]}));
        let side = GroupSide::new(&none, &groups(2), READER, now).unwrap();
        for read in side.read_filters() {
            assert_eq!(read.since, Some(now - DEFAULT_WINDOW.as_secs()));
        }
        let sent = filter(
            serde_json::json!({"kinds": [9], "#p": ["a"], "since": 123, "until": 9_000_000, "limit": 7}),
        );
        let side = GroupSide::new(&sent, &groups(2), READER, now).unwrap();
        for read in side.read_filters() {
            assert_eq!(read.since, Some(Timestamp::from(123)));
            assert_eq!(read.until, Some(Timestamp::from(9_000_000)));
            assert_eq!(read.limit, Some(7));
        }
    }

    /// A reader's groups are split into statements of at most 32, every group
    /// once.
    /// Mutation: chunk by 33 or drop a chunk → RED.
    #[test]
    fn groups_are_chunked_by_thirty_two() {
        let f = filter(serde_json::json!({"kinds": [9], "#p": ["a"]}));
        let mine = groups(70);
        let side = GroupSide::new(&f, &mine, READER, Timestamp::from(1_000_000)).unwrap();
        let reads = side.read_filters();
        assert_eq!(
            reads.iter().map(|r| g_values(r).len()).collect::<Vec<_>>(),
            [32, 32, 6]
        );
        let all: std::collections::HashSet<Uuid> = reads
            .iter()
            .flat_map(g_values)
            .map(|v| Uuid::parse_str(&v).unwrap())
            .collect();
        assert_eq!(all, mine.keys().copied().collect());
    }

    fn g_values(filter: &Filter) -> Vec<String> {
        filter
            .generic_tags
            .get(&SingleLetterTag::lowercase(Alphabet::G))
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The merged page is the newest `limit` of every branch together, each
    /// event once, in `created_at DESC, id ASC` order.
    /// Mutations: skip the sort, the dedup or the cut → RED.
    #[test]
    fn merge_orders_dedupes_and_cuts() {
        let (a, b, c, d) = (event(50, 1), event(40, 2), event(30, 3), event(20, 4));
        let page = merge(
            [
                vec![b.clone(), d.clone()],
                vec![a.clone(), b.clone(), c.clone()],
            ],
            Some(3),
        );
        let ids: Vec<_> = page.iter().map(|e| e.event.id).collect();
        assert_eq!(ids, [a.event.id, b.event.id, c.event.id]);
        assert_eq!(merge([vec![d.clone(), a.clone()]], None).len(), 2);
    }

    /// Events of one second order by id, so a cursor of `until` plus
    /// `before_id` neither repeats nor skips.
    /// Mutation: drop the id tiebreak → RED.
    #[test]
    fn merge_breaks_ties_by_id() {
        let mut same: Vec<StoredEvent> = (0..6).map(|n| event(100, n)).collect();
        let mut expected: Vec<_> = same.iter().map(|e| e.event.id).collect();
        expected.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        same.reverse();
        let page = merge([same], None);
        assert_eq!(
            page.iter().map(|e| e.event.id).collect::<Vec<_>>(),
            expected
        );
    }

    /// An event counts for the group side only when it is in a channel, has a
    /// kind of the side, is inside the window, names a group the reader is in
    /// and was written by someone else.
    /// Mutations: drop any of the five checks → RED.
    #[test]
    fn matches_needs_a_channel_a_kind_a_window_and_my_group() {
        let mine = Uuid::new_v4();
        let f = filter(serde_json::json!({"kinds": [9], "#p": ["a"], "since": 100, "until": 200}));
        let side =
            GroupSide::new(&f, &since_forever([mine]), READER, Timestamp::from(1_000)).unwrap();
        assert!(side.matches(&group_event(mine, 150)));
        assert!(
            !side.matches(&group_event(Uuid::new_v4(), 150)),
            "other group"
        );
        assert!(!side.matches(&group_event(mine, 99)), "before since");
        assert!(!side.matches(&group_event(mine, 201)), "after until");
        let mut no_channel = group_event(mine, 150);
        no_channel.channel_id = None;
        assert!(!side.matches(&no_channel), "no channel");
        let other_kind = {
            let keys = nostr::Keys::generate();
            let built = nostr::EventBuilder::new(Kind::Custom(40007), "x")
                .tag(nostr::Tag::parse(["g", &mine.to_string()]).unwrap())
                .custom_created_at(Timestamp::from(150))
                .sign_with_keys(&keys)
                .unwrap();
            StoredEvent::new(built, Some(Uuid::new_v4()))
        };
        assert!(!side.matches(&other_kind), "kind");
        // The reader's own message names the group but does not mention them.
        let me = nostr::Keys::generate();
        let own_side = GroupSide::new(
            &f,
            &since_forever([mine]),
            &me.public_key().to_bytes(),
            Timestamp::from(1_000),
        )
        .unwrap();
        let own = {
            let built = nostr::EventBuilder::new(Kind::Custom(9), "mine")
                .tag(nostr::Tag::parse(["g", &mine.to_string()]).unwrap())
                .custom_created_at(Timestamp::from(150))
                .sign_with_keys(&me)
                .unwrap();
            StoredEvent::new(built, Some(Uuid::new_v4()))
        };
        assert!(!own_side.matches(&own), "own message");
        assert!(side.matches(&own), "someone else's reader still matches it");
    }

    /// The group side's stored queries leave out channel-less events and the
    /// reader's own, in SQL (before `LIMIT`).
    /// Mutation: drop either assignment in `narrow` → RED.
    #[test]
    fn narrow_excludes_the_reader_and_channel_less_events_in_sql() {
        let f = filter(serde_json::json!({"kinds": [9], "#p": ["a"]}));
        let side = GroupSide::new(&f, &groups(1), READER, Timestamp::from(1_000_000)).unwrap();
        let mut query =
            buzz_db::EventQuery::for_community(buzz_core::CommunityId::from_uuid(Uuid::nil()));
        assert!(query.channel_ids_include_global);
        side.narrow(&mut query);
        assert!(!query.channel_ids_include_global);
        assert_eq!(query.exclude_author.as_deref(), Some(READER));
    }

    /// The group side's stored queries carry the reader's start in each group
    /// they name, and only those, so a statement's floor is the one for its
    /// own chunk.
    /// Mutation: send every group's start, none, or the wrong group's → RED.
    #[test]
    fn narrow_sends_the_starts_of_the_groups_the_statement_names() {
        let f = filter(serde_json::json!({"kinds": [9], "#p": ["a"]}));
        let mine = groups(40);
        let side = GroupSide::new(&f, &mine, READER, Timestamp::from(1_000_000)).unwrap();
        let reads = side.read_filters();
        assert_eq!(reads.len(), 2);
        for read in &reads {
            let mut query =
                buzz_db::EventQuery::for_community(buzz_core::CommunityId::from_uuid(Uuid::nil()));
            query.tag_values = vec![("g".to_owned(), g_values(read))];
            side.narrow(&mut query);
            let mut sent: Vec<String> = query
                .group_starts
                .expect("the starts are sent")
                .into_iter()
                .map(|(group, start)| {
                    assert_eq!(start, mine[&Uuid::parse_str(&group).unwrap()]);
                    group
                })
                .collect();
            let mut named = g_values(read);
            sent.sort();
            named.sort();
            assert_eq!(sent, named);
        }
    }

    /// An event counts for a group only if the relay received it at or after
    /// the start of the reader's current membership in that group, however
    /// recent the event's own `created_at`.
    /// Mutations: drop the comparison, compare `created_at` instead of
    /// `received_at`, or reverse it → RED.
    #[test]
    fn matches_only_events_received_since_the_readers_start() {
        let (mine, other) = (Uuid::new_v4(), Uuid::new_v4());
        let start = DateTime::<Utc>::from_timestamp(2_000, 0).unwrap();
        let f = filter(serde_json::json!({"kinds": [9], "#p": ["a"], "since": 100}));
        let side = GroupSide::new(
            &f,
            &HashMap::from([(mine, start), (other, DateTime::<Utc>::UNIX_EPOCH)]),
            READER,
            Timestamp::from(1_000),
        )
        .unwrap();
        let received = |event: StoredEvent, secs: i64| {
            let mut event = event;
            event.received_at = DateTime::<Utc>::from_timestamp(secs, 0).unwrap();
            event
        };
        // `created_at` is far later than the start in every case below.
        assert!(!side.matches(&received(group_event(mine, 9_000), 1_999)));
        assert!(side.matches(&received(group_event(mine, 9_000), 2_000)));
        assert!(side.matches(&received(group_event(mine, 9_000), 2_001)));
        // A group the reader has been in all along does not rescue it.
        assert!(side.matches(&received(group_event(other, 9_000), 1_999)));
        let both = {
            let keys = nostr::Keys::generate();
            let built = nostr::EventBuilder::new(Kind::Custom(9), "both")
                .tag(nostr::Tag::parse(["g", &mine.to_string()]).unwrap())
                .tag(nostr::Tag::parse(["g", &other.to_string()]).unwrap())
                .custom_created_at(Timestamp::from(150))
                .sign_with_keys(&keys)
                .unwrap();
            received(StoredEvent::new(built, Some(Uuid::new_v4())), 1_999)
        };
        assert!(side.matches(&both), "one counting group is enough");
    }

    /// The group side keeps every predicate of the client's filter except
    /// `#p` and the markers: `authors`, `#e` and any other tag, including a
    /// `#t` beside the markers, and `until`. The stored reads, the final
    /// match and the live filter all carry them.
    /// Mutations: rebuild the side from kinds and `#g` only, or keep `#p` →
    /// RED.
    #[test]
    fn the_group_side_keeps_the_filters_other_constraints() {
        let author = nostr::Keys::generate();
        let anchor = format!("{:064x}", 7);
        let f = filter(serde_json::json!({
            "kinds": [9, 40007], "#p": ["a"], "#t": ["x"], "#e": [anchor],
            "authors": [author.public_key().to_hex()], "until": 9_000_000, "limit": 5,
        }));
        let mine = Uuid::new_v4();
        let side = GroupSide::new(
            &f,
            &since_forever([mine]),
            READER,
            Timestamp::from(1_000_000),
        )
        .unwrap();
        let tag = |letter| SingleLetterTag::lowercase(letter);
        let reads = side.read_filters();
        assert_eq!(reads.len(), 1);
        for read in reads.iter().chain([&side.live_filter()]) {
            assert_eq!(read.authors.as_ref().map(|a| a.len()), Some(1));
            assert_eq!(read.until, Some(Timestamp::from(9_000_000)));
            assert_eq!(read.limit, Some(5));
            assert!(read.generic_tags.contains_key(&tag(Alphabet::T)));
            assert!(read.generic_tags.contains_key(&tag(Alphabet::E)));
            assert!(!read.generic_tags.contains_key(&tag(Alphabet::P)));
            let kinds: Vec<u16> = read.kinds.iter().flatten().map(|k| k.as_u16()).collect();
            assert_eq!(kinds, [9]);
        }
        assert!(reads[0].generic_tags.contains_key(&tag(Alphabet::G)));
        assert!(!side
            .live_filter()
            .generic_tags
            .contains_key(&tag(Alphabet::G)));

        // The final match applies them too.
        let post = |keys: &nostr::Keys, extra: Vec<Vec<String>>| {
            let mut tags = vec![nostr::Tag::parse(["g", &mine.to_string()]).unwrap()];
            tags.extend(extra.into_iter().map(|t| nostr::Tag::parse(t).unwrap()));
            let built = nostr::EventBuilder::new(Kind::Custom(9), format!("{}", Uuid::new_v4()))
                .tags(tags)
                .custom_created_at(Timestamp::from(5_000_000))
                .sign_with_keys(keys)
                .unwrap();
            StoredEvent::new(built, Some(Uuid::new_v4()))
        };
        let tags_ok = || {
            vec![
                vec!["t".to_owned(), "x".to_owned()],
                vec!["e".to_owned(), format!("{:064x}", 7)],
            ]
        };
        assert!(side.matches(&post(&author, tags_ok())));
        assert!(
            !side.matches(&post(&nostr::Keys::generate(), tags_ok())),
            "authors"
        );
        assert!(
            !side.matches(&post(&author, vec![tags_ok().remove(0)])),
            "#e"
        );
        assert!(
            !side.matches(&post(&author, vec![tags_ok().remove(1)])),
            "#t"
        );
    }

    /// A stored read keeps a row the SQL `#g` match kept, however late in a
    /// long tag list the reader's group comes: the final match must not drop
    /// after `LIMIT` what the statement returned.
    /// Mutation: read only the first 32 groups in `matches` → RED.
    #[test]
    fn matches_a_group_named_after_thirty_two_others() {
        let mine = Uuid::new_v4();
        let f = filter(serde_json::json!({"kinds": [9], "#p": ["a"], "since": 100}));
        let side =
            GroupSide::new(&f, &since_forever([mine]), READER, Timestamp::from(1_000)).unwrap();
        let mut tags: Vec<nostr::Tag> = (0..40)
            .map(|_| nostr::Tag::parse(["g", &Uuid::new_v4().to_string()]).unwrap())
            .collect();
        tags.push(nostr::Tag::parse(["g", &mine.to_string()]).unwrap());
        let built = nostr::EventBuilder::new(Kind::Custom(9), "long")
            .tags(tags)
            .custom_created_at(Timestamp::from(150))
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        assert!(side.matches(&StoredEvent::new(built, Some(Uuid::new_v4()))));
    }

    /// A strong pair read runs its group statements at concurrency 1, so it
    /// holds at most one strong-read permit at a time; a routed read keeps
    /// [`STATEMENT_CONCURRENCY`]. Every statement's rows still come back.
    /// Mutation: ignore `concurrency` (always 4) → the peak at 1 is 4 → RED.
    #[tokio::test]
    async fn read_branches_at_runs_no_more_statements_at_once_than_asked() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (concurrency, peak_expected) in [(1, 1), (STATEMENT_CONCURRENCY, STATEMENT_CONCURRENCY)]
        {
            let (live, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let queries = vec![
                buzz_db::EventQuery::for_community(
                    buzz_core::CommunityId::from_uuid(Uuid::nil())
                );
                8
            ];
            let rows = read_branches_at(queries, concurrency, |_| async {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                live.fetch_sub(1, Ordering::SeqCst);
                Ok(Vec::new())
            })
            .await
            .unwrap();
            assert_eq!(rows.len(), 8);
            assert_eq!(peak.load(Ordering::SeqCst), peak_expected, "{concurrency}");
        }
    }

    /// The first failed statement ends a read: no statement starts after it at
    /// concurrency 1, so a shed strong read pays for one permit wait, not one
    /// per remaining chunk.
    /// Mutation: collect every statement before returning the error → all 8
    /// statements run → RED.
    #[tokio::test]
    async fn read_branches_at_starts_no_statement_after_the_first_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let started = AtomicUsize::new(0);
        let queries =
            vec![
                buzz_db::EventQuery::for_community(buzz_core::CommunityId::from_uuid(Uuid::nil()));
                8
            ];
        let result = read_branches_at(queries, 1, |_| async {
            // The second statement is the one that fails.
            if started.fetch_add(1, Ordering::SeqCst) == 1 {
                Err(buzz_db::DbError::MediaAuthorizationCapacity)
            } else {
                Ok(Vec::new())
            }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }
}
