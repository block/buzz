//! The document shape of each mapping version this build supports.
//!
//! A [`Mapping`] owns everything that depends on how an index of one version
//! stores a message: its analysis settings and field mapping, a document's source, the
//! query a search sends and how a hit is read back. A [`super::SearchIndex`]
//! aimed at a generation dispatches on that generation's version, so one
//! relay can write a `building` generation of the newest version while it
//! writes and searches an `active` one of the version before it.
//!
//! Every mapping keeps three things the version-agnostic paths rely on, which
//! work on an index of any version, including one this build does not
//! support: a `community` keyword field holding the community UUID, an
//! `event_id` keyword field holding the lowercase hex event id, and the
//! document id `community:event_id` (see `super::document_id`). Community
//! purge scans and counts by `community`, pages by `event_id` and deletes by
//! document id; deleting by id, `count_documents`, `retire` and `abort` need
//! nothing else. A new mapping that changed any of them would leave
//! community deletion unable to clear an index that a release dropped
//! support for.

use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::search::normalized_search_text;
use buzz_db::search_outbox::SearchDocument;
use serde_json::{json, Value};

use super::{relevance, MAPPING_VERSION};
use crate::{AuthorKind, ChannelScope, SearchError, SearchHas, SearchHit, SearchQuery, SearchSort};

/// The version number of the mapping only tests can select. It is far above
/// any real version so it never collides with one; it says nothing about
/// age. New generations are always built at [`MAPPING_VERSION`], so tests
/// record a generation of this version by hand as an older one whose shape
/// differs from the newest in every field a search reads.
#[cfg(feature = "test-support")]
pub const TEST_MAPPING_VERSION: i32 = 1_000;

/// Every mapping version this build reads and writes. [`MAPPING_VERSION`],
/// the newest, is the one new generations are built at.
///
/// Remove a version only in a release after the one that added its
/// successor, and only once every deployment has promoted and retired it
/// (step 5 of "Changing the mapping" in
/// `docs/opensearch-search-deployment.md`): a relay refuses to start while
/// the active generation has a version missing from this list.
pub const SUPPORTED_MAPPING_VERSIONS: &[i32] = &[
    MAPPING_VERSION as i32,
    5,
    4,
    #[cfg(feature = "test-support")]
    TEST_MAPPING_VERSION,
];

/// Whether this build reads and writes indexes of mapping `version`.
pub fn supports_mapping_version(version: i32) -> bool {
    Mapping::of(version).is_some()
}

/// [`SUPPORTED_MAPPING_VERSIONS`] as text, for error messages.
pub(crate) fn supported_versions_text() -> String {
    SUPPORTED_MAPPING_VERSIONS
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// One supported mapping version's document shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mapping {
    /// Version 4: word parts, accent folding, stems and recency (see
    /// [`relevance`]), without the `content.prefix` subfield. The message
    /// text is indexed but left out of `_source`.
    V4,
    /// Version 5: version 4, keeping the message text in `_source` so an
    /// index can be copied (`_reindex`) or updated in place
    /// (`_update_by_query`) from its own documents.
    V5,
    /// Version 6: version 5 plus the multi-valued `has` keyword field for
    /// content and attachment facets (`link`, `image`, `video`, `file`, `code`).
    V6,
    /// A test-only shape: renamed fields, plain standard analysis and a
    /// plain match query, so tests can tell each index got its own shape.
    #[cfg(feature = "test-support")]
    Test,
}

/// A search request a mapping built.
pub(crate) struct SearchRequest {
    /// The request body.
    pub body: Value,
    /// When set, the time hits' age factor was computed from (see
    /// [`relevance::age_factor`]).
    pub age_at: Option<i64>,
}

/// Names of the clauses of [`Mapping::check_request`], which each hit lists
/// in `matched_queries`. [`CHECK_NAMED`] is on a clause every hit matches.
pub(super) const CHECK_NAMED: &str = "checked";
/// The search's filters.
pub(super) const CHECK_FILTERS: &str = "filters";
/// The search's filters and text.
pub(super) const CHECK_MATCHED: &str = "matched";

const _: () = assert!(MAPPING_VERSION == 6, "add the new version to `Mapping`");

impl Mapping {
    /// The mapping of `version`, if this build supports it.
    pub(crate) fn of(version: i32) -> Option<Self> {
        match version {
            6 => Some(Self::V6),
            5 => Some(Self::V5),
            4 => Some(Self::V4),
            #[cfg(feature = "test-support")]
            TEST_MAPPING_VERSION => Some(Self::Test),
            _ => None,
        }
    }

    /// Whether this mapping indexes the `has` content/attachment facet field.
    pub(crate) fn supports_has(self) -> bool {
        matches!(self, Self::V6)
    }

    /// Analysis settings, mapping and aliases of a new index: what is the
    /// same in every environment. The per-environment `settings.index`
    /// (shards, replicas, refresh interval) is added when the index is
    /// created, from [`super::IndexSettings`].
    pub(crate) fn index_definition(self, aliases: &[&str]) -> Value {
        let aliases: serde_json::Map<String, Value> = aliases
            .iter()
            .map(|alias| ((*alias).to_string(), json!({})))
            .collect();
        let (settings, mappings) = match self {
            Self::V4 | Self::V5 | Self::V6 => {
                let mut mappings = json!({
                    "dynamic": "strict",
                    "properties": {
                        "community": { "type": "keyword" },
                        "event_id": { "type": "keyword" },
                        "kind": { "type": "integer" },
                        "author": { "type": "keyword" },
                        "channel": { "type": "keyword" },
                        "channel_type": { "type": "keyword" },
                        "author_is_agent": { "type": "boolean" },
                        "author_owner": { "type": "keyword" },
                        "thread_root": { "type": "keyword" },
                        "mentions": { "type": "keyword" },
                        "created_at": { "type": "date", "format": "epoch_second" },
                        "content": relevance::content_mapping()
                    }
                });
                // Version 4 leaves the message text out of `_source`; versions
                // 5+ keep it so an index can be reindexed from its own docs.
                if self == Self::V4 {
                    mappings["_source"] = json!({ "excludes": ["content"] });
                }
                if self == Self::V6 {
                    mappings["properties"]["has"] = json!({ "type": "keyword" });
                }
                (json!({ "analysis": relevance::analysis() }), mappings)
            }
            #[cfg(feature = "test-support")]
            Self::Test => (
                json!({}),
                json!({
                    "dynamic": "strict",
                    "_source": { "excludes": ["body"] },
                    "properties": {
                        "community": { "type": "keyword" },
                        "event_id": { "type": "keyword" },
                        "kind": { "type": "integer" },
                        "pubkey": { "type": "keyword" },
                        "channel": { "type": "keyword" },
                        "from_agent": { "type": "boolean" },
                        "sent_at": { "type": "date", "format": "epoch_second" },
                        "body": { "type": "text", "analyzer": "standard" }
                    }
                }),
            ),
        };
        json!({ "settings": settings, "mappings": mappings, "aliases": aliases })
    }

    /// The stored source of `document`.
    pub(crate) fn document_source(
        self,
        community: CommunityId,
        document: &SearchDocument,
    ) -> Value {
        match self {
            Self::V4 | Self::V5 => json!({
                "community": community.as_uuid().to_string(),
                "event_id": hex::encode(document.event_id),
                "kind": document.kind,
                "author": hex::encode(document.pubkey),
                "channel": document.channel_id.map(|id| id.to_string()),
                "channel_type": document.channel_type,
                "author_is_agent": document.author_owner.is_some(),
                "author_owner": document.author_owner.map(hex::encode),
                "thread_root": document.thread_root.map(hex::encode),
                "mentions": document.mentions,
                "created_at": document.created_at.timestamp(),
                "content": document.content,
            }),
            Self::V6 => json!({
                "community": community.as_uuid().to_string(),
                "event_id": hex::encode(document.event_id),
                "kind": document.kind,
                "author": hex::encode(document.pubkey),
                "channel": document.channel_id.map(|id| id.to_string()),
                "channel_type": document.channel_type,
                "author_is_agent": document.author_owner.is_some(),
                "author_owner": document.author_owner.map(hex::encode),
                "thread_root": document.thread_root.map(hex::encode),
                "mentions": document.mentions,
                "has": document.has,
                "created_at": document.created_at.timestamp(),
                "content": document.content,
            }),
            #[cfg(feature = "test-support")]
            Self::Test => json!({
                "community": community.as_uuid().to_string(),
                "event_id": hex::encode(document.event_id),
                "kind": document.kind,
                "pubkey": hex::encode(document.pubkey),
                "channel": document.channel_id.map(|id| id.to_string()),
                "from_agent": document.author_owner.is_some(),
                "sent_at": document.created_at.timestamp(),
                "body": document.content,
            }),
        }
    }

    /// The request of a search for optional `text` (normalized), returning hits
    /// `offset..offset + per_page`, or `None` when nothing can match or the
    /// page is past what the mapping serves. `now` dates the age factor.
    /// `timeout` bounds the search on the cluster.
    pub(crate) fn search_request(
        self,
        query: &SearchQuery,
        text: Option<&str>,
        offset: i64,
        per_page: u32,
        now: i64,
        timeout: Duration,
    ) -> Option<SearchRequest> {
        let relevance = query.sort == SearchSort::Relevance;
        match self {
            Self::V4 | Self::V5 | Self::V6 => {
                let Some(text) = text else {
                    // Standalone filter-only query (e.g. `has:link` with no
                    // search words): pure filter context sorted newest-first.
                    if query.has.is_empty() {
                        return None;
                    }
                    return Some(SearchRequest {
                        body: filter_only_search_body(query, offset, per_page, timeout),
                        age_at: None,
                    });
                };
                let text = relevance::text_query(text, query.mode, relevance)?;
                // Every relevance search stops at the rescore window so all
                // relevance queries share the same depth and rescored pages
                // never interleave with unscored hits past the window.
                let size = if relevance {
                    (relevance::RESCORE_WINDOW - offset).min(i64::from(per_page))
                } else {
                    i64::from(per_page)
                };
                let Ok(size @ 1..) = u32::try_from(size) else {
                    return None;
                };
                let age_at =
                    (relevance && query.since.is_none() && query.until.is_none()).then_some(now);
                Some(SearchRequest {
                    body: v4_search_body(query, text, offset, size, age_at, timeout),
                    age_at,
                })
            }
            #[cfg(feature = "test-support")]
            Self::Test => {
                let text = text?;
                let mut body = json!({
                    "from": offset,
                    "size": per_page,
                    "track_total_hits": false,
                    "timeout": format!("{}ms", timeout.as_millis()),
                    "_source": ["event_id", "kind", "pubkey", "channel", "sent_at"],
                    "query": { "bool": {
                        "filter": filters(query, &TEST_FIELDS),
                        "must": [test_text_query(text)]
                    } },
                });
                body["sort"] = if relevance {
                    json!([{ "_score": "desc" }, { "sent_at": "desc" }, { "event_id": "asc" }])
                } else {
                    json!([{ "sent_at": "desc" }, { "event_id": "asc" }])
                };
                Some(SearchRequest { body, age_at: None })
            }
        }
    }

    /// The request that says how the documents `ids` of `query`'s community
    /// fare against `query`: it returns each one the index holds, naming the
    /// clauses the document matches ([`CHECK_FILTERS`] and
    /// [`CHECK_MATCHED`]). The clauses are the ones [`Self::search_request`]
    /// builds, so a document matches here exactly when it matches there. The
    /// caller adds the `timeout`, once it knows what this left of its time.
    pub(crate) fn check_request(self, query: &SearchQuery, ids: &[&str]) -> Value {
        let text = normalized_search_text(&query.q);
        let (fields, text) = match self {
            Self::V4 | Self::V5 | Self::V6 => (
                &V4_FIELDS,
                text.and_then(|text| {
                    let relevance = query.sort == SearchSort::Relevance;
                    relevance::text_query(&text, query.mode, relevance)
                })
                .map(|text| text.matched),
            ),
            #[cfg(feature = "test-support")]
            Self::Test => (&TEST_FIELDS, text.map(|text| test_text_query(&text))),
        };
        let filter = filters(query, fields);
        let mut named = vec![json!({ "bool": { "_name": CHECK_FILTERS, "filter": filter } })];
        // A search with no words matches nothing.
        if let Some(text) = text {
            named.push(json!({
                "bool": { "_name": CHECK_MATCHED, "filter": filter, "must": [text] }
            }));
        }
        json!({
            "size": ids.len(),
            "track_total_hits": false,
            "_source": false,
            "query": { "bool": {
                "filter": [
                    { "term": { "community": query.community.as_uuid().to_string() } },
                    { "ids": { "_name": CHECK_NAMED, "values": ids } },
                ],
                "should": named,
            } }
        })
    }

    /// The fields a document of this mapping stores beside the message text.
    fn stored_fields(self) -> &'static [&'static str] {
        match self {
            Self::V4 | Self::V5 => &V4_STORED,
            Self::V6 => &V6_STORED,
            #[cfg(feature = "test-support")]
            Self::Test => &TEST_STORED,
        }
    }

    /// The request that returns the documents `ids` of `community` that a
    /// search can see, each with its [`Self::stored_fields`] and never its
    /// text, which versions 5+ keep in `_source`. The caller adds the
    /// `timeout`.
    pub(crate) fn documents_request(self, community: CommunityId, ids: &[&str]) -> Value {
        json!({
            "size": ids.len(),
            "track_total_hits": false,
            "_source": self.stored_fields(),
            "query": { "bool": { "filter": [
                { "term": { "community": community.as_uuid().to_string() } },
                { "ids": { "values": ids } },
            ] } }
        })
    }

    /// The fields of `stored`, a hit's `_source`, that differ from what
    /// `document` would store now. Names only, and never the text's: it is
    /// not read back.
    pub(crate) fn stale_fields(
        self,
        community: CommunityId,
        document: &SearchDocument,
        stored: &Value,
    ) -> Vec<&'static str> {
        let current = self.document_source(community, document);
        self.stored_fields()
            .iter()
            .copied()
            .filter(|field| stored[*field] != current[*field])
            .collect()
    }

    /// One hit of a search this mapping built.
    pub(crate) fn parse_hit(self, hit: &Value) -> Result<SearchHit, SearchError> {
        let fields = match self {
            Self::V4 | Self::V5 | Self::V6 => &V4_FIELDS,
            #[cfg(feature = "test-support")]
            Self::Test => &TEST_FIELDS,
        };
        let invalid = || SearchError::Engine("unexpected search hit shape".into());
        let source = &hit["_source"];
        let bytes32 = |value: &Value| -> Result<[u8; 32], SearchError> {
            let bytes = hex::decode(value.as_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
            bytes.try_into().map_err(|_| invalid())
        };
        let channel_id = match source["channel"].as_str() {
            Some(id) => Some(id.parse().map_err(|_| invalid())?),
            None => None,
        };
        Ok(SearchHit {
            event_id: bytes32(&source["event_id"])?,
            kind: source["kind"]
                .as_i64()
                .and_then(|kind| i32::try_from(kind).ok())
                .ok_or_else(invalid)?,
            pubkey: bytes32(&source[fields.author])?,
            channel_id,
            created_at: source[fields.created_at].as_i64().ok_or_else(invalid)?,
            rank: hit["_score"].as_f64().unwrap_or(0.0) as f32,
        })
    }
}

/// Names of the fields a mapping renamed, which filters and hits read.
struct Fields {
    author: &'static str,
    author_is_agent: &'static str,
    created_at: &'static str,
}

const V4_FIELDS: Fields = Fields {
    author: "author",
    author_is_agent: "author_is_agent",
    created_at: "created_at",
};

#[cfg(feature = "test-support")]
const TEST_FIELDS: Fields = Fields {
    author: "pubkey",
    author_is_agent: "from_agent",
    created_at: "sent_at",
};

const V4_STORED: [&str; 11] = [
    "community",
    "event_id",
    "kind",
    "author",
    "channel",
    "channel_type",
    "author_is_agent",
    "author_owner",
    "thread_root",
    "mentions",
    "created_at",
];
const V6_STORED: [&str; 12] = [
    "community",
    "event_id",
    "kind",
    "author",
    "channel",
    "channel_type",
    "author_is_agent",
    "author_owner",
    "thread_root",
    "mentions",
    "created_at",
    "has",
];
#[cfg(feature = "test-support")]
const TEST_STORED: [&str; 7] = [
    "community",
    "event_id",
    "kind",
    "pubkey",
    "channel",
    "from_agent",
    "sent_at",
];

/// The test mapping's text query.
#[cfg(feature = "test-support")]
fn test_text_query(text: &str) -> Value {
    json!({ "match": { "body": { "query": text, "operator": "and" } } })
}

/// A search's filters: the community first, then scope, kinds, authors and
/// time.
fn filters(query: &SearchQuery, fields: &Fields) -> Vec<Value> {
    let mut filter =
        vec![json!({ "term": { "community": query.community.as_uuid().to_string() } })];
    let channels = |ids: &[uuid::Uuid]| json!({ "terms": { "channel": ids.iter().map(|id| id.to_string()).collect::<Vec<_>>() } });
    let channel_less = json!({ "bool": { "must_not": { "exists": { "field": "channel" } } } });
    match &query.channel_scope {
        ChannelScope::Any => {}
        ChannelScope::ChannelLessOnly => filter.push(channel_less),
        ChannelScope::Channels(ids) => filter.push(channels(ids)),
        ChannelScope::ChannelsOrChannelLess(ids) => filter.push(json!({
            "bool": { "should": [channels(ids), channel_less], "minimum_should_match": 1 }
        })),
    }
    if let Some(kinds) = query.kinds.as_ref().filter(|kinds| !kinds.is_empty()) {
        filter.push(json!({ "terms": { "kind": kinds } }));
    }
    if let Some(authors) = query.authors.as_ref().filter(|authors| !authors.is_empty()) {
        let authors: Vec<String> = authors.iter().map(hex::encode).collect();
        filter.push(json!({ "terms": { fields.author: authors } }));
    }
    if let Some(from) = query.from {
        let agent = [
            json!({ "term": { fields.author_is_agent: true } }),
            json!({ "term": { fields.author: hex::encode(from.relay) } }),
        ];
        filter.push(match from.kind {
            AuthorKind::Person => json!({ "bool": { "must_not": agent } }),
            AuthorKind::Agent => json!({ "bool": { "should": agent, "minimum_should_match": 1 } }),
        });
    }
    let mut range = serde_json::Map::new();
    if let Some(since) = query.since {
        range.insert("gte".into(), since.into());
    }
    if let Some(until) = query.until {
        range.insert("lte".into(), until.into());
    }
    if !range.is_empty() {
        filter.push(json!({ "range": { fields.created_at: range } }));
    }
    for facet in &query.has {
        let clause = match facet {
            SearchHas::Link => json!({ "term": { "has": "link" } }),
            SearchHas::Media => json!({ "terms": { "has": ["image", "video"] } }),
            SearchHas::Image => json!({ "term": { "has": "image" } }),
            SearchHas::Video => json!({ "term": { "has": "video" } }),
            SearchHas::File => json!({ "term": { "has": "file" } }),
            SearchHas::Code => json!({ "term": { "has": "code" } }),
        };
        filter.push(clause);
    }
    filter
}

/// The request body of a standalone filter-only search (no search words,
/// e.g. `has:link`): pure filter context ordered newest-first.
fn filter_only_search_body(
    query: &SearchQuery,
    offset: i64,
    per_page: u32,
    timeout: Duration,
) -> Value {
    json!({
        "from": offset,
        "size": per_page,
        "track_total_hits": false,
        "timeout": format!("{}ms", timeout.as_millis()),
        // Only what a hit needs: never `content`, which versions 5+ store.
        "_source": ["event_id", "kind", "author", "channel", "created_at"],
        "query": { "bool": { "filter": filters(query, &V4_FIELDS) } },
        "sort": [{ "created_at": "desc" }, { "event_id": "asc" }]
    })
}

/// The request body of a version 4, 5 or 6 search: `text` decides what matches and
/// its Q. Relevance order multiplies Q by the age factor when `age_at` is
/// `Some` (omitted when `since` or `until` is set); newest order is by time
/// alone.
fn v4_search_body(
    query: &SearchQuery,
    text: relevance::TextQuery,
    offset: i64,
    per_page: u32,
    age_at: Option<i64>,
    timeout: Duration,
) -> Value {
    let mut body = json!({
        "from": offset,
        "size": per_page,
        // No hit count: counting would visit every match.
        "track_total_hits": false,
        "timeout": format!("{}ms", timeout.as_millis()),
        // Only what a hit needs: never `content`, which version 5 stores.
        "_source": ["event_id", "kind", "author", "channel", "created_at"],
        "query": { "bool": { "filter": filters(query, &V4_FIELDS), "must": [text.matched.clone()] } },
    });
    match query.sort {
        SearchSort::Relevance => {
            if let Some(rescore) = relevance::rescore(&text, age_at) {
                // A rescore cannot follow a sort, so ties keep the engine's order;
                // without a date filter the age factor already puts the newer of
                // two equal matches first.
                body["rescore"] = rescore;
            } else {
                body["sort"] = json!([
                    { "_score": "desc" },
                    { "created_at": "desc" },
                    { "event_id": "asc" }
                ]);
            }
        }
        // No scores: computing them made a common word's search six times
        // slower on a million messages, and time alone orders the hits.
        SearchSort::Newest => {
            body["sort"] = json!([{ "created_at": "desc" }, { "event_id": "asc" }]);
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_version_has_a_mapping_and_the_newest_is_supported() {
        assert!(SUPPORTED_MAPPING_VERSIONS.contains(&(MAPPING_VERSION as i32)));
        for version in SUPPORTED_MAPPING_VERSIONS {
            assert!(supports_mapping_version(*version), "{version}");
        }
        // Previous supported versions stay readable so blue/green rebuilds can
        // move off them cleanly.
        assert!(supports_mapping_version(5));
        assert!(supports_mapping_version(4));
        assert!(!supports_mapping_version(3));
        assert!(!supports_mapping_version(MAPPING_VERSION as i32 + 1));
        assert!(Mapping::V6.supports_has());
        assert!(!Mapping::V5.supports_has());
        assert!(!Mapping::V4.supports_has());
    }

    /// A lookup reads back, and compares, every stored field except the
    /// text, whatever fields a mapping version adds.
    #[test]
    fn a_lookup_compares_every_stored_field_but_the_text() {
        let community = CommunityId::from_uuid(uuid::Uuid::from_u128(1));
        let document = SearchDocument {
            event_id: [1; 32],
            kind: 9,
            pubkey: [2; 32],
            channel_id: Some(uuid::Uuid::from_u128(2)),
            created_at: chrono::DateTime::UNIX_EPOCH,
            content: "the text".into(),
            channel_type: Some("stream".into()),
            author_owner: Some([3; 32]),
            thread_root: Some([4; 32]),
            mentions: vec!["mention".into()],
            has: vec!["link".into()],
        };
        for version in SUPPORTED_MAPPING_VERSIONS
            .iter()
            .copied()
            .chain([TEST_MAPPING_VERSION])
        {
            let mapping = Mapping::of(version).expect("supported");
            let Value::Object(stored) = mapping.document_source(community, &document) else {
                panic!("a document is an object");
            };
            let text = if version == TEST_MAPPING_VERSION {
                "body"
            } else {
                "content"
            };
            let mut expected: Vec<&str> = stored.keys().map(String::as_str).collect();
            expected.retain(|field| *field != text);
            expected.sort_unstable();
            let mut read = mapping.stored_fields().to_vec();
            read.sort_unstable();
            assert_eq!(read, expected, "mapping {version}");
            let request = mapping.documents_request(community, &["id"]);
            assert_eq!(request["_source"], json!(mapping.stored_fields()));

            for field in &read {
                let mut stale = stored.clone();
                stale[*field] = json!("stale");
                stale.remove(text);
                assert_eq!(
                    mapping.stale_fields(community, &document, &stale.into()),
                    [*field],
                    "mapping {version}"
                );
            }
        }
    }
}
