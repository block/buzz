//! One stdout line per message search, so search quality can be compared
//! across backends: how often a search returns nothing, and how often the
//! same searcher searches again moments later.
//!
//! Every line goes to the [`TARGET`] tracing target with `event="search"`,
//! a fresh `search_id` and the `request_id` it shares with the other
//! searches of its request ([`SearchRequest`]). It records who searched (`searcher`,
//! `community`), on which `backend`, how (`transport`, `mode`, `sort`,
//! `page`, `limit` and the kind, author, `from`, time and channel filters), what came
//! back (`result_count` and, in order, the first [`HIT_IDS_MAX`] `hit_ids`
//! the searcher received, after access checks; `backend_hits` counts what the
//! backend returned before them) and the query's shape (`word_count`,
//! `quoted`, `has_url`). Never its text.
//!
//! With `BUZZ_SEARCH_LOG_QUERY_TEXT_RETENTION_DAYS` set, each search also
//! writes its text to [`TEXT_TARGET`] as `event="search_text"`, with the same
//! `search_id` and the setting as `retention_days`, so a deployment's log
//! pipeline can keep it apart from other logs and expire it. The relay does
//! not expire what it writes to stdout.
//!
//! `buzz_relay::search=off` in `RUST_LOG` turns off both lines. Lines are
//! built only when the target is on, and written when the request ends, so
//! logging never fails a search. See `docs/search-logging.md`.

use buzz_core::CommunityId;
use buzz_search::{AuthorKind, ChannelScope, SearchMode, SearchQuery, SearchSort};
use uuid::Uuid;

/// The tracing target for search lines.
pub(crate) const TARGET: &str = "buzz_relay::search";

/// The tracing target for search text, under [`TARGET`] so turning that off
/// turns this off too.
pub(crate) const TEXT_TARGET: &str = "buzz_relay::search::text";

/// Most returned event ids a line lists; `result_count` counts them all.
const HIT_IDS_MAX: usize = 100;

/// Most kinds a line lists; `kind_count` counts them all.
const KINDS_MAX: usize = 10;

/// Most characters of search text a text line holds.
const QUERY_TEXT_MAX_CHARS: usize = 1024;

/// How a search ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// Dropped before the searcher got its results: the client went away,
    /// a newer search replaced it (HTTP typeahead superseded, or a WebSocket
    /// subscription replaced or closed), or the request was cancelled.
    Aborted,
    Served,
    Error(&'static str),
}

/// The searches of one request, a WebSocket `REQ` or a `POST /query`, which
/// share a `request_id`. A search that has done its own work waits here for
/// the rest of the request: it logs `served` once the searcher has every
/// result ([`SearchRequest::served`]), `other_filter_failed` if another of
/// the request's searches fails ([`SearchRequest::failed`]), and `aborted`
/// if the request ends any other way.
pub(crate) struct SearchRequest {
    transport: &'static str,
    /// Days to keep logged search text; `None` logs no text.
    text_retention_days: Option<u32>,
    /// Drawn when the first logged search starts.
    request_id: Option<Uuid>,
    finished: Vec<SearchLog>,
}

impl SearchRequest {
    /// The searches of one request over `transport` (`"ws"` or `"http"`),
    /// logging search text kept for `text_retention_days`, if set.
    pub(crate) fn new(transport: &'static str, text_retention_days: Option<u32>) -> Self {
        Self {
            transport,
            text_retention_days,
            request_id: None,
            finished: Vec::new(),
        }
    }

    /// Start the line for `query`, sent by `searcher` (a 32-byte pubkey)
    /// asking for `limit` results.
    pub(crate) fn start(&mut self, searcher: &[u8], query: &SearchQuery, limit: u32) -> SearchLog {
        if !tracing::enabled!(target: TARGET, tracing::Level::INFO) {
            return SearchLog(None);
        }
        let request_id = *self.request_id.get_or_insert_with(Uuid::new_v4);
        SearchLog(Some(Box::new(Line::new(
            request_id,
            self.transport,
            self.text_retention_days,
            searcher,
            query,
            limit,
        ))))
    }

    /// `search` has done its own work: `duration_ms` stops here, and its
    /// outcome waits on the rest of the request.
    pub(crate) fn finish(&mut self, mut search: SearchLog) {
        if let Some(line) = &mut search.0 {
            line.duration.get_or_insert_with(|| line.started.elapsed());
            self.finished.push(search);
        }
    }

    /// The searcher has every result of the request.
    pub(crate) fn served(&mut self) {
        for search in &mut self.finished {
            search.served();
        }
    }

    /// Another of the request's searches failed, so the request failed.
    pub(crate) fn failed(&mut self) {
        for search in &mut self.finished {
            search.error("other_filter_failed");
        }
    }
}

/// What a search asked for and got, logged when it is dropped. One per
/// search filter the relay sends to the backend, however many backend pages
/// that filter reads.
pub(crate) struct SearchLog(Option<Box<Line>>);

struct Line {
    search_id: Uuid,
    request_id: Uuid,
    transport: &'static str,
    community: CommunityId,
    searcher: String,
    /// The engine that answered, once one has.
    backend: Option<&'static str>,
    mode: &'static str,
    sort: &'static str,
    page: u32,
    limit: u32,
    kinds: Option<String>,
    kind_count: usize,
    author_count: usize,
    from: Option<&'static str>,
    since: Option<i64>,
    until: Option<i64>,
    channel_scope: &'static str,
    channel_count: usize,
    /// Why the search runs on Postgres whatever the backend flag says.
    postgres_only: Option<&'static str>,
    shape: QueryShape,
    /// The search text and its retention, when the deployment logs text.
    text: Option<(String, u32)>,
    outcome: Outcome,
    backend_hits: usize,
    result_count: usize,
    hit_ids: Vec<[u8; 32]>,
    started: std::time::Instant,
    /// Set by [`SearchRequest::finish`]; otherwise the line times to its
    /// drop.
    duration: Option<std::time::Duration>,
}

impl Line {
    fn new(
        request_id: Uuid,
        transport: &'static str,
        text_retention_days: Option<u32>,
        searcher: &[u8],
        query: &SearchQuery,
        limit: u32,
    ) -> Self {
        let kinds = query.kinds.as_deref().unwrap_or_default();
        let (channel_scope, channel_count) = match &query.channel_scope {
            ChannelScope::Any => ("any", 0),
            ChannelScope::ChannelLessOnly => ("channel_less", 0),
            ChannelScope::Channels(ids) => ("channels", ids.len()),
            ChannelScope::ChannelsOrChannelLess(ids) => ("channels_or_channel_less", ids.len()),
        };
        let text = text_retention_days
            .filter(|_| tracing::enabled!(target: TEXT_TARGET, tracing::Level::INFO))
            .map(|days| (query.q.chars().take(QUERY_TEXT_MAX_CHARS).collect(), days));
        Self {
            search_id: Uuid::new_v4(),
            request_id,
            transport,
            community: query.community,
            searcher: hex::encode(searcher),
            backend: None,
            mode: match query.mode {
                SearchMode::FullText => "full_text",
                SearchMode::Prefix => "prefix",
            },
            sort: match query.sort {
                SearchSort::Relevance => "relevance",
                SearchSort::Newest => "newest",
            },
            page: query.page,
            limit,
            kinds: (!kinds.is_empty()).then(|| {
                kinds
                    .iter()
                    .take(KINDS_MAX)
                    .map(i32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            }),
            kind_count: kinds.len(),
            author_count: query.authors.as_ref().map_or(0, Vec::len),
            from: query.from.map(|from| match from.kind {
                AuthorKind::Person => "people",
                AuthorKind::Agent => "agents",
            }),
            since: query.since,
            until: query.until,
            channel_scope,
            channel_count,
            postgres_only: buzz_search::postgres_only_reason(query),
            shape: QueryShape::of(&query.q),
            text,
            outcome: Outcome::Aborted,
            backend_hits: 0,
            result_count: 0,
            hit_ids: Vec::new(),
            started: std::time::Instant::now(),
            duration: None,
        }
    }
}

impl SearchLog {
    /// `engine` answered (or failed) the search; the first page's engine
    /// is the one logged.
    pub(crate) fn answered_by(&mut self, engine: &'static str) {
        if let Some(line) = &mut self.0 {
            line.backend.get_or_insert(engine);
        }
    }

    /// The backend answered one page with `hits` hits.
    pub(crate) fn backend_hits(&mut self, hits: usize) {
        if let Some(line) = &mut self.0 {
            line.backend_hits += hits;
        }
    }

    /// The searcher was sent the event `id`, the next result in order.
    pub(crate) fn returned(&mut self, id: [u8; 32]) {
        if let Some(line) = &mut self.0 {
            line.result_count += 1;
            if line.hit_ids.len() < HIT_IDS_MAX {
                line.hit_ids.push(id);
            }
        }
    }

    /// Every result was sent.
    fn served(&mut self) {
        if let Some(line) = &mut self.0 {
            line.outcome = Outcome::Served;
        }
    }

    /// The search ended in a server-side failure, a fixed `reason` code.
    pub(crate) fn error(&mut self, reason: &'static str) {
        if let Some(line) = &mut self.0 {
            line.outcome = Outcome::Error(reason);
        }
    }
}

impl Drop for SearchLog {
    fn drop(&mut self) {
        let Some(line) = self.0.take() else {
            return;
        };
        let (outcome, reason) = match line.outcome {
            Outcome::Aborted => ("aborted", None),
            Outcome::Served => ("served", None),
            Outcome::Error(reason) => ("error", Some(reason)),
        };
        let hit_ids = line
            .hit_ids
            .iter()
            .map(hex::encode)
            .collect::<Vec<_>>()
            .join(",");
        tracing::info!(
            target: TARGET,
            event = "search",
            search_id = %line.search_id,
            request_id = %line.request_id,
            transport = line.transport,
            community = %line.community,
            searcher = line.searcher.as_str(),
            backend = line.backend,
            mode = line.mode,
            sort = line.sort,
            page = line.page,
            limit = line.limit,
            kinds = line.kinds.as_deref(),
            kind_count = line.kind_count,
            author_count = line.author_count,
            from = line.from,
            since = line.since,
            until = line.until,
            channel_scope = line.channel_scope,
            channel_count = line.channel_count,
            postgres_only = line.postgres_only,
            word_count = line.shape.word_count,
            quoted = line.shape.quoted,
            has_url = line.shape.has_url,
            outcome,
            reason,
            backend_hits = line.backend_hits,
            result_count = line.result_count,
            hit_ids = hit_ids.as_str(),
            duration_ms = line
                .duration
                .unwrap_or_else(|| line.started.elapsed())
                .as_millis() as u64,
            "search"
        );
        if let Some((query, retention_days)) = &line.text {
            tracing::info!(
                target: TEXT_TARGET,
                event = "search_text",
                search_id = %line.search_id,
                retention_days,
                query = query.as_str(),
                "search text"
            );
        }
    }
}

/// What a search text looks like, without what it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueryShape {
    /// Whitespace-separated words.
    word_count: usize,
    /// Whether the text has a `"`, which full-text mode reads as a phrase.
    quoted: bool,
    /// Whether a word looks like a URL: it has `://` or starts with `www.`.
    has_url: bool,
}

impl QueryShape {
    fn of(q: &str) -> Self {
        let mut shape = Self {
            word_count: 0,
            quoted: q.contains('"'),
            has_url: false,
        };
        for word in q.split_whitespace() {
            shape.word_count += 1;
            shape.has_url |= word.contains("://")
                || word
                    .get(..4)
                    .is_some_and(|start| start.eq_ignore_ascii_case("www."));
        }
        shape
    }
}

/// Fixtures for the handler tests that check search lines.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    /// The lines on `target` captured so far.
    pub(crate) fn lines(
        out: &crate::access::tests::Captured,
        target: &str,
    ) -> Vec<serde_json::Value> {
        out.raw()
            .lines()
            .map(|l| serde_json::from_str(l).expect("JSON log line"))
            .filter(|v: &serde_json::Value| v["target"] == target)
            .collect()
    }

    /// A Postgres-backed relay with one community and channel holding two
    /// messages that match `needle` and one that does not.
    pub(crate) struct Seeded {
        pub(crate) state: Arc<crate::state::AppState>,
        pub(crate) tenant: buzz_core::tenant::TenantContext,
        pub(crate) channel: uuid::Uuid,
        pub(crate) reader: Keys,
    }

    impl Seeded {
        pub(crate) async fn new() -> Self {
            let state = crate::state::tests::test_state_with_database_url_and_pool_options(
                &crate::test_support::database_url(),
                sqlx::postgres::PgPoolOptions::new(),
            )
            .await;
            let pool = state.db.pool().clone();
            let community = uuid::Uuid::new_v4();
            let host = format!("search-log-{}.example", community.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community)
                .bind(&host)
                .execute(&pool)
                .await
                .expect("insert community");
            let channel = uuid::Uuid::new_v4();
            sqlx::query(
                "INSERT INTO channels (id, community_id, name, created_by) VALUES ($1, $2, $3, $4)",
            )
            .bind(channel)
            .bind(community)
            .bind(format!("search-log-{}", channel.simple()))
            .bind(vec![7_u8; 32])
            .execute(&pool)
            .await
            .expect("insert channel");
            let community = buzz_core::CommunityId::from_uuid(community);
            let author = Keys::generate();
            let h = Tag::parse(["h", &channel.to_string()]).expect("h tag");
            let now = Timestamp::now().as_secs();
            for (content, age) in [("needle one", 30), ("needle two", 20), ("haystack", 10)] {
                let event = EventBuilder::new(Kind::Custom(9), content)
                    .tags([h.clone()])
                    .custom_created_at(Timestamp::from_secs(now - age))
                    .sign_with_keys(&author)
                    .expect("sign");
                state
                    .db
                    .insert_event(buzz_db::Scope::Channel(community, channel), &event)
                    .await
                    .expect("insert event");
            }
            Self {
                state,
                tenant: buzz_core::tenant::TenantContext::resolved(community, host),
                channel,
                reader: Keys::generate(),
            }
        }

        /// The same relay, logging search text kept for `days`.
        pub(crate) fn with_text_retention(&self, days: u32) -> Arc<crate::state::AppState> {
            let mut state = (*self.state).clone();
            Arc::make_mut(&mut state.config).search_log_query_text_retention_days = Some(days);
            Arc::new(state)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line lists at most [`HIT_IDS_MAX`] ids and [`KINDS_MAX`] kinds
    /// while counting all of them, and logs at most
    /// [`QUERY_TEXT_MAX_CHARS`] characters of text. Mutations: drop any cap
    /// → RED.
    #[test]
    fn lines_bound_what_they_list() {
        let query = SearchQuery {
            community: CommunityId::from_uuid(Uuid::new_v4()),
            q: "é".repeat(QUERY_TEXT_MAX_CHARS + 10),
            channel_scope: ChannelScope::Any,
            kinds: Some((1..=12).collect()),
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 100,
            mode: SearchMode::FullText,
            sort: SearchSort::Relevance,
            from: None,
        };
        let (guard, out) = crate::access::tests::capture_scoped();
        let mut searches = SearchRequest::new("http", Some(1));
        let mut search = searches.start(&[7; 32], &query, 500);
        for i in 0..=HIT_IDS_MAX {
            search.returned([i as u8; 32]);
        }
        searches.finish(search);
        searches.served();
        drop(searches);
        drop(guard);

        let lines = test_support::lines(&out, TARGET);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        assert_eq!(line["outcome"], "served", "{line}");
        assert_eq!(line["result_count"], HIT_IDS_MAX + 1, "{line}");
        let hit_ids = line["hit_ids"].as_str().expect("hit_ids");
        assert_eq!(hit_ids.split(',').count(), HIT_IDS_MAX, "{line}");
        assert_eq!(line["kind_count"], 12, "{line}");
        assert_eq!(line["kinds"], "1,2,3,4,5,6,7,8,9,10", "{line}");
        let texts = test_support::lines(&out, TEXT_TARGET);
        assert_eq!(texts.len(), 1, "{texts:?}");
        let text = texts[0]["query"].as_str().expect("query");
        assert_eq!(text.chars().count(), QUERY_TEXT_MAX_CHARS);
    }

    #[test]
    fn query_shape_counts_words_quotes_and_urls() {
        for (q, word_count, quoted, has_url) in [
            ("", 0, false, false),
            ("   ", 0, false, false),
            ("deploy", 1, false, false),
            ("  deploy   failed\tagain ", 3, false, false),
            (r#""release notes" q3"#, 3, true, false),
            ("see https://example.org/a", 2, false, true),
            ("WWW.example.org", 1, false, true),
            ("git+ssh://example.org", 1, false, true),
            ("www", 1, false, false),
            ("example.org", 1, false, false),
            ("señor www.", 2, false, true),
        ] {
            assert_eq!(
                QueryShape::of(q),
                QueryShape {
                    word_count,
                    quoted,
                    has_url
                },
                "{q:?}"
            );
        }
    }
}
