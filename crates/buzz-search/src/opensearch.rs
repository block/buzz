//! The OpenSearch message index: layout, writes and searches.
//!
//! The index is a numbered generation recorded in Postgres (see
//! [`buzz_db::search_index`]): physical index
//! `{prefix}messages-v{version}-g{generation}`, written through its own
//! alias `{index}-write`, searched by name. Neither name ever means another
//! index, so a cluster resolving names from a stale view after an index is
//! replaced cannot send a write or a search to the wrong one, and every bulk
//! item is checked against the index it landed in. The first generation may
//! be the index from before generations, such as
//! `{prefix}messages-v{PRE_GENERATIONS_MAPPING_VERSION}`, behind the alias
//! `{prefix}messages`, adopted as it is. Every index the
//! relay creates also carries `{prefix}messages`, which the relay never
//! reads, so a relay from before generations refuses it instead of creating
//! an index of its own.
//!
//! Each generation keeps the mapping version it was built at, and
//! [`mapping`] holds the document shape of every version this build
//! supports, so a relay writes and searches each generation in its own
//! shape.
//!
//! Text analysis and ranking are in [`relevance`]. A document is one message, with
//! id `community:event_id`. Documents are routed by id, so messages spread
//! evenly over shards, and every search filters on the community first: that
//! filter, not routing, is the multi-tenant fence.
//!
//! From mapping version 5, a document's stored source (`_source`) keeps the
//! message text, so an index can be copied or updated from its own documents;
//! earlier versions index the text without storing it. Searches ask only for
//! the fields a hit needs, never the text, and the relay re-reads every hit
//! from Postgres.

mod config;
mod errors;
mod index;
mod mapping;
mod relevance;

pub use config::{AwsSigV4, IndexSettings, OpenSearchConfig};
pub use index::WriteAlias;
pub(crate) use mapping::supported_versions_text;
#[cfg(feature = "test-support")]
pub use mapping::TEST_MAPPING_VERSION;
pub use mapping::{supports_mapping_version, SUPPORTED_MAPPING_VERSIONS};
use mapping::{Mapping, CHECK_FILTERS, CHECK_MATCHED, CHECK_NAMED};

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::time::{Duration, Instant};

use aws_config::Region;
use aws_credential_types::provider::SharedCredentialsProvider;
use buzz_core::CommunityId;
use buzz_db::search_index::{GenerationNames, IndexGeneration};
use buzz_db::search_outbox::SearchDocument;
use opensearch::auth::Credentials;
use opensearch::http::transport::{SingleNodeConnectionPool, TransportBuilder};
use opensearch::http::Url;
use opensearch::params::VersionType;
use opensearch::{BulkOperation, BulkParts, OpenSearch, SearchParts};
use serde_json::{json, Value};

use errors::{checked, classify_opensearch_error_type, rejects, transport_error};
use index::stable_alias;

use crate::aws_credentials::{default_chain, CachedCredentials};
use crate::{ScoreParts, ScoredHit, ScoredResult, SearchError, SearchQuery, SearchResult};
use buzz_db::search::{normalized_search_text, page_bounds, PageBounds};

/// The newest mapping version, the one new generations are built at. Bump
/// it, adding the new shape to [`mapping`], whenever the mapping or analysis
/// changes, and keep the previous version supported for one release so a
/// blue/green rebuild can move to the new one while the old one serves (see
/// [`SUPPORTED_MAPPING_VERSIONS`] and `docs/opensearch-search-deployment.md`).
/// A relay refuses to search or write documents to a recorded generation of
/// any other version.
///
/// 2: word parts, accent folding, stems, prefixes and recency.
/// 3: the agent owner of each message's author (`author_owner`).
/// 4: drop the `content.prefix` edge n-gram subfield.
/// 5: keep the message text (`content`) in `_source`.
/// 6: content and attachment facets (`has`).
pub const MAPPING_VERSION: u32 = 6;

/// The mapping version of the index from before generations, which
/// [`SearchIndex::new`] names `{prefix}messages-v4`: the last relays from
/// before generations built at version 4 (an older one's index has a
/// version no release supports any more either way). Unlike
/// [`MAPPING_VERSION`] it never changes, so across a mapping change a relay
/// keeps searching that index until the indexer records it as generation 1,
/// and community deletion keeps purging it.
pub const PRE_GENERATIONS_MAPPING_VERSION: u32 = 4;

/// Index names used when the configuration sets no prefix.
pub const DEFAULT_INDEX_PREFIX: &str = "buzz-";

/// Bound on every request, so a stalled cluster cannot hold an indexer batch
/// (and its admitted transaction) or a search open.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on a search that serves results, sent to OpenSearch too so it
/// stops a search the relay gave up on. Below the Postgres search's 20
/// second statement timeout and the desktop's 30 second request timeout, so
/// the relay answers before its clients give up.
pub(crate) const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Bound on a bulk write, which is slower than a search: the first writes
/// into a new Serverless index took 20 seconds. A write that times out is
/// sent again while the first may still be applied late.
pub(crate) const BULK_TIMEOUT: Duration = Duration::from_secs(60);

/// The status OpenSearch throttles with, notably Serverless while it scales.
const THROTTLED: u16 = 429;
/// The status OpenSearch (or a proxy in front of it) returns when a bulk
/// request exceeds its HTTP body size limit.
const PAYLOAD_TOO_LARGE: u16 = 413;
/// Item status when the index holds the document at a newer version.
const VERSION_CONFLICT: u64 = 409;

/// Most bytes of documents sent in one bulk request. A batch over it goes
/// out as several requests: OpenSearch refuses a request above its
/// `http.max_content_length` (10 MiB on the smallest AWS domains) with HTTP
/// 413, and a refused request would keep its community's queue from moving.
const MAX_BULK_BYTES: usize = 8 * 1024 * 1024;
/// Bytes allowed for one item's action line, and for a whole delete.
const BULK_ITEM_OVERHEAD: usize = 256;

/// Outcome of one bulk HTTP request before any 413 splitting.
enum RequestResult {
    Outcome(BulkOutcome),
    PayloadTooLarge,
}

/// What a bulk write did, item by item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BulkOutcome {
    /// Events whose item failed transiently (5xx, 409 conflict, 429
    /// throttled, a later request that failed or was refused as a whole, or
    /// unsent after an earlier failure): their outbox rows stay queued as
    /// they are.
    pub failed: Vec<[u8; 32]>,
    /// Events OpenSearch refused for good (per-item HTTP 400 or 413, or a
    /// single-item request refused with HTTP 413): their outbox rows should
    /// be parked. A later request refused as a whole (HTTP 400) is reported
    /// in `failed` instead so its rows are retried.
    pub rejected: Vec<[u8; 32]>,
    /// How many of `failed` the cluster acknowledged in an index other than
    /// the one written: their rows stay queued.
    pub misrouted: usize,
    /// How many of `failed` the index already held at this version or a newer
    /// one (HTTP 409). A request applied after its batch ended has no one
    /// reading its response, and a live batch holds its events' partitions,
    /// so it is their newest writer: its conflict means the version source
    /// went back or repeated, and its newer state must stay queued.
    pub conflicts: usize,
    /// Whether OpenSearch throttled the request or any item (HTTP 429).
    pub throttled: bool,
    /// The first failure's error type: a fixed description, never content.
    pub reason: Option<String>,
    /// The first rejected item's error type (matching `rejected[0]`): a fixed
    /// description, never content.
    pub rejected_reason: Option<String>,
}

/// OpenSearch's default `index.max_result_window`: `from + size` beyond it is
/// rejected, so pages past it are empty.
const MAX_RESULT_WINDOW: i64 = 10_000;

/// One physical message index on an OpenSearch cluster, and the alias it is
/// written through.
#[derive(Clone)]
pub struct SearchIndex {
    client: OpenSearch,
    prefix: String,
    write_alias: String,
    index: String,
    is_serverless: bool,
    /// Found on the cluster rather than recorded: see
    /// [`SearchIndex::at_index`].
    unrecorded: bool,
    /// The mapping version of the index, when known: creating it, writing
    /// documents to it and searching it need a version this build supports.
    /// Every other request works on an index of any version (see
    /// [`mapping`]).
    mapping_version: Option<i32>,
    /// Settings of the index when this client creates it.
    index_settings: IndexSettings,
    /// How long preparing a check of missed hits takes at least.
    #[cfg(test)]
    pub(crate) check_preparation: Duration,
}

/// Why a search of an index did not return a document the index holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissedHit {
    /// It fails the search's filters.
    FailsFilters,
    /// It passes the filters and does not match the text.
    FailsText,
    /// It matches the whole search.
    Matches,
}

/// The names of an indexed document's fields that differ from the document it
/// should hold; `None` when there is none to compare with. An error when the
/// cluster returned the document without its fields.
pub(crate) type Comparison = Result<Option<Vec<&'static str>>, SearchError>;

impl std::fmt::Debug for SearchIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchIndex")
            .field("write_alias", &self.write_alias)
            .field("index", &self.index)
            .field("is_serverless", &self.is_serverless)
            .field("mapping_version", &self.mapping_version)
            .finish_non_exhaustive()
    }
}

impl SearchIndex {
    /// A client for the index from before generations described by
    /// `config`: `{prefix}messages-v{PRE_GENERATIONS_MAPPING_VERSION}`,
    /// written through `{prefix}messages`. The indexer and the relay's searches move to the
    /// recorded generation with [`SearchIndex::at`]. Makes no request.
    pub fn new(config: &OpenSearchConfig) -> Result<Self, SearchError> {
        let url = Url::parse(&config.url)
            .map_err(|_| SearchError::Engine("invalid OpenSearch URL".into()))?;
        let mut transport =
            TransportBuilder::new(SingleNodeConnectionPool::new(url)).timeout(REQUEST_TIMEOUT);
        if let Some((user, password)) = &config.basic_auth {
            transport = transport.auth(Credentials::Basic(user.clone(), password.clone()));
        }
        let is_serverless = config
            .aws_sigv4
            .as_ref()
            .is_some_and(|sigv4| sigv4.service == "aoss");
        if let Some(sigv4) = &config.aws_sigv4 {
            if config.basic_auth.is_some() {
                return Err(SearchError::Engine(
                    "basic auth and AWS SigV4 cannot be combined".into(),
                ));
            }
            let region = Region::new(sigv4.region.clone());
            let credentials = CachedCredentials::new(default_chain(region.clone()));
            transport = transport
                .auth(Credentials::AwsSigV4(
                    SharedCredentialsProvider::new(credentials),
                    region,
                ))
                .service_name(&sigv4.service);
        }
        let transport = transport
            .build()
            .map_err(|_| SearchError::Engine("OpenSearch client setup failed".into()))?;
        Ok(Self {
            client: OpenSearch::new(transport),
            prefix: config.index_prefix.clone(),
            write_alias: stable_alias(&config.index_prefix),
            index: format!(
                "{}messages-v{PRE_GENERATIONS_MAPPING_VERSION}",
                config.index_prefix
            ),
            is_serverless,
            unrecorded: false,
            mapping_version: Some(PRE_GENERATIONS_MAPPING_VERSION as i32),
            index_settings: config.index_settings.clone(),
            #[cfg(test)]
            check_preparation: Duration::ZERO,
        })
    }

    /// This client, aimed at `generation`'s index and write alias, in the
    /// shape of its mapping version. Never fails: a version this build does
    /// not support fails only the requests that need the shape (creating the
    /// index, writing documents and searching), so community purge, deleting
    /// by id, `count_documents`, `retire` and `abort` still work on it.
    pub fn at(&self, generation: &IndexGeneration) -> Self {
        Self {
            write_alias: generation.write_alias.clone(),
            index: generation.index_name.clone(),
            unrecorded: false,
            mapping_version: Some(generation.mapping_version),
            ..self.clone()
        }
    }

    /// This client, aimed at the index and write alias `names`, of mapping
    /// `version`.
    pub(crate) fn at_names(&self, names: &GenerationNames, version: i32) -> Self {
        Self {
            write_alias: names.write_alias.clone(),
            index: names.index_name.clone(),
            unrecorded: false,
            mapping_version: Some(version),
            ..self.clone()
        }
    }

    /// The shape of this client's index, if this build supports its version.
    fn mapping(&self) -> Result<Mapping, SearchError> {
        let version = self.mapping_version.ok_or_else(|| {
            SearchError::Engine(format!(
                "search index {} has no recorded mapping version",
                self.index
            ))
        })?;
        Mapping::of(version).ok_or_else(|| {
            SearchError::Engine(format!(
                "search index {} has mapping version {version}, this build supports {}",
                self.index,
                supported_versions_text()
            ))
        })
    }

    /// The physical index this client writes and searches.
    pub fn index_name(&self) -> &str {
        &self.index
    }

    /// This client, aimed at `index_name`, an index found on the cluster
    /// rather than recorded, as by [`SearchIndex::message_indexes`], for
    /// community deletion to purge. It writes through `{index_name}-purge`,
    /// an alias nothing else uses, which [`SearchIndex::prepare_purge`]
    /// attaches: never a generation's write alias, so the indexer never
    /// takes the index for a recorded one.
    pub fn at_index(&self, index_name: &str) -> Self {
        Self {
            write_alias: format!("{index_name}-purge"),
            index: index_name.to_string(),
            unrecorded: true,
            mapping_version: None,
            ..self.clone()
        }
    }

    /// Whether this client targets an Amazon OpenSearch Serverless (`aoss`)
    /// collection, which does not expose `_refresh` or `_forcemerge`.
    pub fn is_serverless(&self) -> bool {
        self.is_serverless
    }

    /// Upsert `documents` and delete `removed` for one community through the
    /// write alias, and report each item's result. An item counts as done
    /// only when the cluster names this index as the one it landed in:
    /// anything else, success or not, counts as failed (`misrouted`). A batch of more than
    /// [`MAX_BULK_BYTES`] goes out as several bulk requests, one after the
    /// other; a multi-item request that still gets HTTP 413 is split in half
    /// and retried, so only a document too large on its own is reported as
    /// rejected. Once one request is throttled or fails, the rest are not
    /// sent and count as failed. After the first completed request, any later
    /// failed or whole-request refused (HTTP 400) request's items count as
    /// failed and are retried, so the items of the requests already applied
    /// still count as written.
    /// Deleting a document that is not there succeeds. The request requires
    /// the alias, so a missing index fails the write instead of being created
    /// with a dynamic mapping.
    ///
    /// Documents go out in the shape of the index's mapping version, so a
    /// batch with documents fails for a version this build does not support;
    /// deletes alone work on an index of any version.
    ///
    /// Every item carries `version` as an external version, so the cluster
    /// keeps the newest state of each document: a request it applies after
    /// its writer gave up cannot undo a later write. An item the index
    /// already holds at this version or a newer one fails as a conflict.
    ///
    /// A throttled request (HTTP 429) comes back as an outcome in which every
    /// item failed; any other failed first request is an error.
    pub async fn write(
        &self,
        community: CommunityId,
        documents: &[SearchDocument],
        removed: &[[u8; 32]],
        version: i64,
    ) -> Result<BulkOutcome, SearchError> {
        self.write_within(community, documents, removed, version, BULK_TIMEOUT)
            .await
    }

    /// [`SearchIndex::write`] that ends within `budget`, however many
    /// requests the batch takes: each request may use what is left of it, and
    /// one that runs out fails like any other.
    pub async fn write_within(
        &self,
        community: CommunityId,
        documents: &[SearchDocument],
        removed: &[[u8; 32]],
        version: i64,
        budget: Duration,
    ) -> Result<BulkOutcome, SearchError> {
        let deadline = Instant::now() + budget;
        // Deletes need no document shape, so only documents need a supported
        // mapping. Each source is built to measure it, then dropped: requests
        // build their own, so the batch is never held as JSON.
        let mapping = if documents.is_empty() {
            None
        } else {
            Some(self.mapping()?)
        };
        let sizes = mapping
            .into_iter()
            .flat_map(|mapping| {
                documents.iter().map(move |document| {
                    source_bytes(&mapping.document_source(community, document))
                })
            })
            .chain(removed.iter().map(|_| BULK_ITEM_OVERHEAD));
        let mut pending: VecDeque<Range<usize>> =
            request_ranges(sizes, MAX_BULK_BYTES).into_iter().collect();
        let mut outcome = BulkOutcome::default();
        let mut stopped = false;
        let mut any_processed = false;
        while let Some(range) = pending.pop_front() {
            let (documents, removed) = split_items(documents, removed, &range);
            let left = deadline.saturating_duration_since(Instant::now());
            if range.start > 0 && left.is_zero() && !stopped {
                stopped = true;
                outcome
                    .reason
                    .get_or_insert_with(|| "bulk write ran out of time".into());
            }
            if outcome.throttled || stopped {
                // Not sent: the cluster asked for less, is failing, or the
                // batch is out of time.
                outcome
                    .failed
                    .extend(documents.iter().map(|document| document.event_id));
                outcome.failed.extend(removed);
                continue;
            }
            let part = match self
                .write_request(community, mapping, documents, removed, version, left)
                .await
            {
                Ok(RequestResult::Outcome(part)) => {
                    any_processed = true;
                    part
                }
                Ok(RequestResult::PayloadTooLarge) if range.len() > 1 => {
                    let mid = range.start + range.len() / 2;
                    pending.push_front(mid..range.end);
                    pending.push_front(range.start..mid);
                    continue;
                }
                Ok(RequestResult::PayloadTooLarge) => {
                    any_processed = true;
                    let rejected: Vec<[u8; 32]> = documents
                        .iter()
                        .map(|document| document.event_id)
                        .chain(removed.iter().copied())
                        .collect();
                    BulkOutcome {
                        rejected,
                        reason: Some(format!("HTTP {PAYLOAD_TOO_LARGE}")),
                        rejected_reason: Some(format!("HTTP {PAYLOAD_TOO_LARGE}")),
                        ..BulkOutcome::default()
                    }
                }
                // Earlier requests were applied: report this one's items as
                // failed so the rows of the applied ones are completed and
                // these stay queued.
                Err(error) if any_processed => {
                    stopped = true;
                    let failed: Vec<[u8; 32]> = documents
                        .iter()
                        .map(|document| document.event_id)
                        .chain(removed.iter().copied())
                        .collect();
                    BulkOutcome {
                        failed,
                        reason: Some(error.kind()),
                        ..BulkOutcome::default()
                    }
                }
                Err(error) => return Err(error),
            };
            outcome.failed.extend(part.failed);
            outcome.rejected.extend(part.rejected);
            outcome.misrouted += part.misrouted;
            outcome.conflicts += part.conflicts;
            outcome.throttled |= part.throttled;
            if outcome.reason.is_none() {
                outcome.reason = part.reason;
            }
            if outcome.rejected_reason.is_none() {
                outcome.rejected_reason = part.rejected_reason;
            }
        }
        Ok(outcome)
    }

    /// One bulk request of [`SearchIndex::write`]: `sources[i]` is the source
    /// of `documents[i]`.
    async fn write_request(
        &self,
        community: CommunityId,
        mapping: Option<Mapping>,
        documents: &[SearchDocument],
        removed: &[[u8; 32]],
        version: i64,
        timeout: Duration,
    ) -> Result<RequestResult, SearchError> {
        if documents.is_empty() && removed.is_empty() {
            return Ok(RequestResult::Outcome(BulkOutcome::default()));
        }
        let index = &self.write_alias;
        let mut operations: Vec<BulkOperation<Value>> =
            Vec::with_capacity(documents.len() + removed.len());
        if !documents.is_empty() {
            let mapping = mapping.map_or_else(|| self.mapping(), Ok)?;
            for document in documents {
                operations.push(
                    BulkOperation::index(mapping.document_source(community, document))
                        .id(document_id(community, &document.event_id))
                        .index(index)
                        .version(version)
                        .version_type(VersionType::External)
                        .into(),
                );
            }
        }
        for event_id in removed {
            operations.push(
                BulkOperation::delete(document_id(community, event_id))
                    .index(index)
                    .version(version)
                    .version_type(VersionType::External)
                    .into(),
            );
        }
        // Items come back in request order.
        let events: Vec<[u8; 32]> = documents
            .iter()
            .map(|document| document.event_id)
            .chain(removed.iter().copied())
            .collect();
        enum BulkResponse {
            Throttled,
            PayloadTooLarge,
            Body(Value),
        }
        let timeout = timeout.min(BULK_TIMEOUT);
        let exchange = async {
            let response = self
                .client
                .bulk(BulkParts::None)
                .require_alias(true)
                .request_timeout(timeout)
                .body(operations)
                .send()
                .await
                .map_err(transport_error)?;
            let status = response.status_code().as_u16();
            if status == THROTTLED {
                return Ok(BulkResponse::Throttled);
            }
            if status == PAYLOAD_TOO_LARGE {
                return Ok(BulkResponse::PayloadTooLarge);
            }
            checked("bulk", response).await.map(BulkResponse::Body)
        };
        // The request timeout starts only once the request is signed, and
        // SigV4 signing can first wait on a credential refresh: bound the
        // whole exchange too.
        let body = match tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| SearchError::Timeout("request timed out"))??
        {
            BulkResponse::Throttled => {
                return Ok(RequestResult::Outcome(BulkOutcome {
                    failed: events,
                    throttled: true,
                    reason: Some(format!("HTTP {THROTTLED}")),
                    ..BulkOutcome::default()
                }));
            }
            BulkResponse::PayloadTooLarge => return Ok(RequestResult::PayloadTooLarge),
            BulkResponse::Body(body) => body,
        };
        // Every item is read, not only when `errors` is set: a success
        // counts only in this index.
        let items = body["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if items.len() != events.len() {
            return Err(SearchError::Engine(
                "bulk response items do not match the request".into(),
            ));
        }
        let mut outcome = BulkOutcome::default();
        for (event, item) in events.into_iter().zip(items) {
            let Some(result) = item.as_object().and_then(|item| item.values().next()) else {
                return Err(SearchError::Engine("malformed bulk response item".into()));
            };
            let errored = result.get("error").is_some();
            // A success counts only when it names this index. An error
            // another index answered, such as a mapping rejection from one
            // deleted under a name the cluster still resolves from a stale
            // view, says nothing about this one; an error naming no index is
            // this one's.
            let elsewhere = result["_index"]
                .as_str()
                .map_or(!errored, |index| index != self.index);
            if elsewhere {
                // Keep the row: the retry carries a later version.
                outcome.misrouted += 1;
                outcome
                    .reason
                    .get_or_insert_with(|| "acknowledged by another index".into());
                outcome.failed.push(event);
                continue;
            }
            if !errored {
                continue;
            }
            let status = result["status"].as_u64().unwrap_or(0);
            if status == VERSION_CONFLICT {
                outcome.conflicts += 1;
            }
            outcome.throttled |= status == u64::from(THROTTLED);
            let item_reason = result["error"]["type"]
                .as_str()
                .map(classify_opensearch_error_type)
                .unwrap_or("unknown");
            if outcome.reason.is_none() {
                outcome.reason = Some(item_reason.to_string());
            }
            if rejects(status) {
                if outcome.rejected_reason.is_none() {
                    outcome.rejected_reason = Some(item_reason.to_string());
                }
                outcome.rejected.push(event);
            } else {
                outcome.failed.push(event);
            }
        }
        Ok(RequestResult::Outcome(outcome))
    }

    /// Search the index, bounded by `timeout` on both the client and the
    /// cluster.
    pub(crate) async fn search(
        &self,
        query: &SearchQuery,
        timeout: Duration,
    ) -> Result<SearchResult, SearchError> {
        self.search_scored(query, timeout).await.map(Into::into)
    }

    /// Whether this index's mapping supports `search_has` queries.
    pub(crate) fn supports_has(&self) -> bool {
        self.mapping().is_ok_and(Mapping::supports_has)
    }

    /// [`Self::search`], keeping each hit's score parts.
    pub(crate) async fn search_scored(
        &self,
        query: &SearchQuery,
        timeout: Duration,
    ) -> Result<ScoredResult, SearchError> {
        let PageBounds {
            page,
            per_page,
            offset,
        } = page_bounds(query);
        let empty = || {
            Ok(ScoredResult {
                hits: Vec::new(),
                page,
            })
        };
        let mapping = self.mapping()?;
        if !query.has.is_empty() && !mapping.supports_has() {
            return Err(SearchError::Unsupported(
                "search_has requires mapping version 6 or newer",
            ));
        }
        let text = normalized_search_text(&query.q);
        if text.is_none() && query.has.is_empty() {
            return empty();
        }
        if offset + i64::from(per_page) > MAX_RESULT_WINDOW {
            return empty();
        }
        let now = chrono::Utc::now().timestamp();
        let Some(request) =
            mapping.search_request(query, text.as_deref(), offset, per_page, now, timeout)
        else {
            return empty();
        };
        let age_at = request.age_at;
        let response = self
            .client
            // This version's index, not the alias: if the alias still points
            // at an older index, whose fields differ, the search fails
            // instead of quietly matching less.
            .search(SearchParts::Index(&[&self.index]))
            .request_timeout(timeout)
            .body(request.body)
            .send()
            .await
            .map_err(transport_error)?;
        let body = checked("search", response).await?;
        // A partly failed search is an error, not fewer hits. Serverless
        // reports `_shards` as all zeros, so there only `timed_out` can
        // catch it.
        if body["timed_out"] == true {
            return Err(SearchError::Timeout("search timed out"));
        }
        if body["_shards"]["failed"].as_u64().unwrap_or(0) > 0 {
            return Err(SearchError::Engine("search shards failed".into()));
        }
        let hits = body["hits"]["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|hit| {
                let hit = mapping.parse_hit(hit)?;
                // Only undated relevance hits carry the age factor; date-filtered
                // queries and newest sort omit the age rescore.
                let parts = if let Some(now) = age_at {
                    let age = relevance::age_factor(hit.created_at, now);
                    ScoreParts {
                        query_match: (f64::from(hit.rank) / age) as f32,
                        age: age as f32,
                    }
                } else {
                    ScoreParts {
                        query_match: hit.rank,
                        age: 1.0,
                    }
                };
                Ok(ScoredHit { hit, parts })
            })
            .collect::<Result<_, SearchError>>()?;
        Ok(ScoredResult { hits, page })
    }

    /// Return up to `page_size` event IDs indexed for `community`, ordered
    /// ascending by hex `event_id` and paginated via `search_after`.
    ///
    /// Uses `_search` + `search_after` instead of `_delete_by_query` so the
    /// same purge path works on both self-hosted OpenSearch and Amazon
    /// OpenSearch Serverless (`aoss`).
    pub async fn list_community_event_ids(
        &self,
        community: CommunityId,
        after: Option<[u8; 32]>,
        page_size: usize,
    ) -> Result<Vec<[u8; 32]>, SearchError> {
        let mut body = json!({
            "size": page_size.max(1),
            "track_total_hits": false,
            "_source": ["event_id"],
            "query": { "term": { "community": community.as_uuid().to_string() } },
            "sort": [{ "event_id": "asc" }]
        });
        if let Some(cursor) = after {
            body["search_after"] = json!([hex::encode(cursor)]);
        }
        let response = self
            .client
            .search(SearchParts::Index(&[&self.index]))
            .body(body)
            .send()
            .await
            .map_err(transport_error)?;
        let body = checked("purge_scan", response).await?;
        if body["timed_out"] == true {
            return Err(SearchError::Engine("community purge scan timed out".into()));
        }
        if body["_shards"]["failed"].as_u64().unwrap_or(0) > 0 {
            return Err(SearchError::Engine(
                "community purge scan shards failed".into(),
            ));
        }
        let invalid = || SearchError::Engine("unexpected community purge hit shape".into());
        body["hits"]["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|hit| {
                let raw = hit["_source"]["event_id"].as_str().ok_or_else(invalid)?;
                let bytes = hex::decode(raw).map_err(|_| invalid())?;
                bytes.try_into().map_err(|_| invalid())
            })
            .collect()
    }

    /// Count all indexed documents in this index. Used by the blue/green
    /// `promote` document-count parity guard. Uses `_search` with `size: 0`
    /// and `track_total_hits: true` so it works identically on Managed
    /// OpenSearch and OpenSearch Serverless.
    pub async fn count_documents(&self) -> Result<u64, SearchError> {
        let response = self
            .client
            .search(SearchParts::Index(&[&self.index]))
            .body(json!({
                "size": 0,
                "track_total_hits": true,
                "query": { "match_all": {} }
            }))
            .send()
            .await
            .map_err(transport_error)?;
        let body = checked("count", response).await?;
        if body["timed_out"] == true {
            return Err(SearchError::Engine("index document count timed out".into()));
        }
        if body["_shards"]["failed"].as_u64().unwrap_or(0) > 0 {
            return Err(SearchError::Engine(
                "index document count shards failed".into(),
            ));
        }
        body["hits"]["total"]["value"]
            .as_u64()
            .ok_or_else(|| SearchError::Engine("missing hit total in document count".into()))
    }

    /// Count indexed documents remaining for `community`. Returns `0` when
    /// neither the write alias nor the index exists.
    pub async fn count_community_documents(
        &self,
        community: CommunityId,
    ) -> Result<u64, SearchError> {
        if self.missing().await? {
            return Ok(0);
        }
        let response = self
            .client
            .search(SearchParts::Index(&[&self.index]))
            .body(json!({
                "size": 0,
                "track_total_hits": true,
                "query": { "term": { "community": community.as_uuid().to_string() } }
            }))
            .send()
            .await
            .map_err(transport_error)?;
        let body = checked("purge_count", response).await?;
        if body["timed_out"] == true {
            return Err(SearchError::Engine(
                "community purge count timed out".into(),
            ));
        }
        if body["_shards"]["failed"].as_u64().unwrap_or(0) > 0 {
            return Err(SearchError::Engine(
                "community purge count shards failed".into(),
            ));
        }
        body["hits"]["total"]["value"]
            .as_u64()
            .ok_or_else(|| SearchError::Engine("missing hit total in purge count".into()))
    }

    /// Whether a search of this index returns `community`'s `event`: one
    /// `_count`-sized `_search` (`size: 0`) filtering on the community and
    /// the document id, bounded by `timeout`. It is not real time, so it
    /// sees the document only once the index has refreshed since the write,
    /// as a user's search would. `None` when the index does not exist (HTTP
    /// 404). A search that timed out or failed on any shard is an error, not
    /// an answer.
    ///
    /// Documents are routed by their id (bulk writes set no routing), so
    /// outside Serverless, which has no shards to pick, the search is routed
    /// by the id too and reaches only the one shard that can hold it.
    pub(crate) async fn searchable(
        &self,
        community: CommunityId,
        event: &[u8; 32],
        timeout: Duration,
    ) -> Result<Option<bool>, SearchError> {
        let id = document_id(community, event);
        let body = json!({
            "size": 0,
            "track_total_hits": true,
            "query": { "bool": { "filter": [
                { "term": { "community": community.as_uuid().to_string() } },
                { "ids": { "values": [&id] } },
            ] } }
        });
        let indexes = [self.index.as_str()];
        let routing = [id.as_str()];
        let exchange = async {
            let mut search = self
                .client
                .search(SearchParts::Index(&indexes))
                .request_timeout(timeout);
            if !self.is_serverless {
                search = search.routing(&routing);
            }
            let response = search.body(body).send().await.map_err(transport_error)?;
            if response.status_code().as_u16() == 404 {
                return Ok(None);
            }
            checked("visibility_search", response).await.map(Some)
        };
        let Some(body) = tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| SearchError::Timeout("visibility search timed out"))??
        else {
            return Ok(None);
        };
        // Serverless reports `_shards` as all zeros, so there only
        // `timed_out` can catch a partial answer.
        if body["timed_out"] == true {
            return Err(SearchError::Timeout("visibility search timed out"));
        }
        if body["_shards"]["failed"].as_u64().unwrap_or(0) > 0 {
            return Err(SearchError::Engine(
                "visibility search shards failed".into(),
            ));
        }
        body["hits"]["total"]["value"]
            .as_u64()
            .map(|hits| Some(hits > 0))
            .ok_or_else(|| SearchError::Engine("missing hit total in visibility search".into()))
    }

    /// How each of `events` that a search of this index can see fares against
    /// `query`; an event the index does not hold is left out. One `_search`,
    /// not real time, so it sees what a user's search would: a document
    /// written but not refreshed is left out too. Anything but a complete
    /// answer is an error, a missing index included.
    ///
    /// All of it, preparing the request included, ends at `expires`. `None`,
    /// with nothing sent, when less than `least` is left once the request is
    /// ready.
    pub(crate) async fn why_missed(
        &self,
        query: &SearchQuery,
        events: &[[u8; 32]],
        expires: Instant,
        least: Duration,
    ) -> Result<Option<HashMap<[u8; 32], MissedHit>>, SearchError> {
        let by_id: HashMap<String, [u8; 32]> = events
            .iter()
            .map(|event| (document_id(query.community, event), *event))
            .collect();
        let ids: Vec<&str> = by_id.keys().map(String::as_str).collect();
        let body = self.mapping()?.check_request(query, &ids);
        #[cfg(test)]
        std::thread::sleep(self.check_preparation);
        if expires.saturating_duration_since(Instant::now()) < least {
            return Ok(None);
        }
        let hits = self
            .complete_hits("missed_hits_search", body, expires)
            .await?;
        let invalid = || SearchError::Engine("unexpected missed hits search shape".into());
        hits.iter()
            .map(|hit| {
                let event = hit["_id"]
                    .as_str()
                    .and_then(|id| by_id.get(id))
                    .ok_or_else(invalid)?;
                let names = hit["matched_queries"].as_array().ok_or_else(invalid)?;
                let has = |name: &str| names.iter().any(|matched| matched == name);
                // Every hit matches this clause, so without its name the
                // cluster is not reporting named queries.
                if !has(CHECK_NAMED) {
                    return Err(invalid());
                }
                let fate = match (has(CHECK_FILTERS), has(CHECK_MATCHED)) {
                    (_, true) => MissedHit::Matches,
                    (true, false) => MissedHit::FailsText,
                    (false, false) => MissedHit::FailsFilters,
                };
                Ok((*event, fate))
            })
            .collect::<Result<_, _>>()
            .map(Some)
    }

    /// The documents of `community` with the given ids that a search of this
    /// index can see, each compared with the document it should hold, if one
    /// is given; an id left out of the answer is one the index does not hold.
    /// One `_search` that ends at `expires`, not real time, like
    /// [`Self::searchable`]. Anything but a complete answer is an error, a
    /// missing index included.
    pub(crate) async fn stored_documents(
        &self,
        community: CommunityId,
        documents: &[([u8; 32], Option<&SearchDocument>)],
        expires: Instant,
    ) -> Result<HashMap<[u8; 32], Comparison>, SearchError> {
        let mapping = self.mapping()?;
        let by_id: HashMap<String, _> = documents
            .iter()
            .map(|(event, document)| (document_id(community, event), (*event, *document)))
            .collect();
        let ids: Vec<&str> = by_id.keys().map(String::as_str).collect();
        let body = mapping.documents_request(community, &ids);
        let invalid = || SearchError::Engine("unexpected document lookup shape".into());
        self.complete_hits("document_lookup", body, expires)
            .await?
            .iter()
            .map(|hit| {
                let (event, document) = hit["_id"]
                    .as_str()
                    .and_then(|id| by_id.get(id))
                    .ok_or_else(invalid)?;
                let stored = &hit["_source"];
                let stale = if stored.is_object() {
                    Ok(document.map(|document| mapping.stale_fields(community, document, stored)))
                } else {
                    Err(invalid())
                };
                Ok((*event, stale))
            })
            .collect()
    }

    /// The hits of one `_search` of this index, which ends at `expires`. A
    /// missing index, a search that timed out or failed on any shard, or an
    /// answer that does not say whether it did, is an error: a caller reads a
    /// document left out as one the index does not hold.
    async fn complete_hits(
        &self,
        operation: &'static str,
        mut body: Value,
        expires: Instant,
    ) -> Result<Vec<Value>, SearchError> {
        let timeout = expires.saturating_duration_since(Instant::now());
        body["timeout"] = format!("{}ms", timeout.as_millis()).into();
        let exchange = async {
            let response = self
                .client
                .search(SearchParts::Index(&[&self.index]))
                .request_timeout(timeout)
                .body(body)
                .send()
                .await
                .map_err(transport_error)?;
            checked(operation, response).await
        };
        let mut body = tokio::time::timeout_at(expires.into(), exchange)
            .await
            .map_err(|_| SearchError::Timeout("document search timed out"))??;
        let invalid = || SearchError::Engine("unexpected document search shape".into());
        // Serverless reports `_shards` as all zeros, so there only
        // `timed_out` can catch a partial answer.
        if body["timed_out"].as_bool().ok_or_else(invalid)? {
            return Err(SearchError::Timeout("document search timed out"));
        }
        if body["_shards"]["failed"].as_u64().ok_or_else(invalid)? > 0 {
            return Err(SearchError::Engine("document search shards failed".into()));
        }
        match body["hits"]["hits"].take() {
            Value::Array(hits) => Ok(hits),
            _ => Err(invalid()),
        }
    }
}

fn document_id(community: CommunityId, event_id: &[u8; 32]) -> String {
    format!("{}:{}", community.as_uuid(), hex::encode(event_id))
}

/// The bytes a document of stored `source` takes in a bulk request.
fn source_bytes(source: &Value) -> usize {
    BULK_ITEM_OVERHEAD + serde_json::to_vec(source).map_or(0, |source| source.len())
}

/// Split items of the given sizes, in order, into runs of at most `limit`
/// bytes each. An item over the limit gets a run of its own.
fn request_ranges(sizes: impl Iterator<Item = usize>, limit: usize) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let (mut start, mut end, mut bytes) = (0, 0, 0usize);
    for size in sizes {
        if end > start && bytes + size > limit {
            ranges.push(start..end);
            (start, bytes) = (end, 0);
        }
        bytes += size;
        end += 1;
    }
    if end > start {
        ranges.push(start..end);
    }
    ranges
}

/// The part of a batch, counted documents first, that `range` covers.
fn split_items<'a>(
    documents: &'a [SearchDocument],
    removed: &'a [[u8; 32]],
    range: &Range<usize>,
) -> (&'a [SearchDocument], &'a [[u8; 32]]) {
    let count = documents.len();
    (
        &documents[range.start.min(count)..range.end.min(count)],
        &removed[range.start.saturating_sub(count)..range.end.saturating_sub(count)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn large_document(byte: u8) -> SearchDocument {
        SearchDocument {
            event_id: [byte; 32],
            kind: 9,
            pubkey: [0; 32],
            channel_id: None,
            created_at: chrono::DateTime::from_timestamp(0, 0).expect("epoch"),
            content: "x".repeat(MAX_BULK_BYTES * 5 / 8),
            channel_type: None,
            author_owner: None,
            thread_root: None,
            mentions: Vec::new(),
            has: Vec::new(),
        }
    }

    /// When a batch goes out as several requests and a later one fails, the
    /// items the cluster already applied are reported as written, so their
    /// rows are completed instead of being sent again forever.
    #[tokio::test]
    async fn a_failed_later_request_keeps_the_items_already_applied() {
        let requests = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .fallback({
                let requests = Arc::clone(&requests);
                move |_body: axum::body::Bytes| async move {
                    match requests.fetch_add(1, Ordering::SeqCst) {
                        0 => (
                            axum::http::StatusCode::OK,
                            json!({ "errors": false, "items": [
                                { "index": {
                                    "_index": format!("buzz-messages-v{PRE_GENERATIONS_MAPPING_VERSION}"),
                                    "status": 201
                                } }
                            ] })
                            .to_string(),
                        ),
                        _ => (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "{}".to_string(),
                        ),
                    }
                }
            })
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let index = SearchIndex::new(&OpenSearchConfig {
            url,
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: DEFAULT_INDEX_PREFIX.into(),
            index_settings: Default::default(),
        })
        .expect("client");
        let documents = [large_document(1), large_document(2), large_document(3)];

        let outcome = index
            .write(
                CommunityId::from_uuid(uuid::Uuid::nil()),
                &documents,
                &[],
                1,
            )
            .await
            .expect("the first request was applied");

        // Mutation: propagate a later request's error → RED.
        assert_eq!(outcome.failed, [[2; 32], [3; 32]]);
        assert!(outcome.rejected.is_empty());
        assert_eq!(requests.load(Ordering::SeqCst), 2, "the rest is not sent");

        // A batch with no time left fails without sending anything.
        let timed_out = index
            .write_within(
                CommunityId::from_uuid(uuid::Uuid::nil()),
                &documents,
                &[],
                1,
                Duration::ZERO,
            )
            .await;
        server.abort();
        // Mutation: send without bounding the request by what is left → RED.
        assert!(
            matches!(&timed_out, Err(SearchError::Timeout("request timed out"))),
            "{timed_out:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2, "nothing is sent");
    }

    /// Writes `documents` and `removed` to a cluster that refuses every bulk
    /// request of more than one item with HTTP 413 and applies single-item
    /// ones, so the batch is halved down to one item per request. Returns the
    /// outcome and each applied item's operation and document id, in order.
    async fn write_split_by_413(
        documents: &[SearchDocument],
        removed: &[[u8; 32]],
    ) -> (BulkOutcome, Vec<(String, String)>) {
        let applied = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = axum::Router::new().fallback({
            let applied = Arc::clone(&applied);
            move |body: String| async move {
                let actions: Vec<(String, String)> = body
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter_map(|line| {
                        ["index", "delete"].into_iter().find_map(|op| {
                            let id = line.get(op)?.get("_id")?.as_str()?;
                            Some((op.to_string(), id.to_string()))
                        })
                    })
                    .collect();
                if actions.len() > 1 {
                    return (axum::http::StatusCode::PAYLOAD_TOO_LARGE, String::new());
                }
                let items: Vec<Value> = actions
                    .iter()
                    .map(|(op, _)| {
                        json!({ op.as_str(): {
                            "_index": format!("buzz-messages-v{PRE_GENERATIONS_MAPPING_VERSION}"),
                            "status": 200
                        } })
                    })
                    .collect();
                applied.lock().expect("applied").extend(actions);
                (
                    axum::http::StatusCode::OK,
                    json!({ "errors": false, "items": items }).to_string(),
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let index = SearchIndex::new(&OpenSearchConfig {
            url,
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: DEFAULT_INDEX_PREFIX.into(),
            index_settings: Default::default(),
        })
        .expect("client");
        let outcome = index
            .write(
                CommunityId::from_uuid(uuid::Uuid::nil()),
                documents,
                removed,
                1,
            )
            .await
            .expect("bulk");
        server.abort();
        let applied = applied.lock().expect("applied").clone();
        (outcome, applied)
    }

    fn split_test_id(byte: u8) -> String {
        document_id(CommunityId::from_uuid(uuid::Uuid::nil()), &[byte; 32])
    }

    /// A delete-only batch halved after a 413 sends each delete once, in
    /// order.
    #[tokio::test]
    async fn a_413_split_of_a_delete_only_batch_sends_every_delete() {
        let id = split_test_id;
        // Ranges 0..2 → 0..1, 1..2. Mutation: slice a request's deletes
        // twice → panics on `1..2`.
        let (outcome, applied) = write_split_by_413(&[], &[[1; 32], [2; 32]]).await;
        assert_eq!(outcome, BulkOutcome::default());
        assert_eq!(
            applied,
            [("delete".into(), id(1)), ("delete".into(), id(2))]
        );
    }

    /// A mixed batch halved after a 413, with a request starting after the
    /// first delete, sends each item once, in order.
    #[tokio::test]
    async fn a_413_split_after_the_first_delete_sends_every_item() {
        let id = split_test_id;
        let mut document = large_document(3);
        document.content = "small".into();
        // Ranges 0..3 → 0..1, 1..3 → 1..2, 2..3: the last starts after the
        // first delete. Mutation: slice the deletes twice → panics on `2..3`.
        let (outcome, applied) = write_split_by_413(&[document], &[[4; 32], [5; 32]]).await;
        assert_eq!(outcome, BulkOutcome::default());
        assert_eq!(
            applied,
            [
                ("index".into(), id(3)),
                ("delete".into(), id(4)),
                ("delete".into(), id(5)),
            ]
        );
    }

    /// A bulk item counts as written only in the index the client targets:
    /// a success acknowledged by another index, as Serverless does for a
    /// while after an index is replaced, or one naming no index, leaves its
    /// row queued, even when the response reports no errors. So does an
    /// error from another index, rather than parking the row; an error
    /// naming no index is classified as usual.
    #[tokio::test]
    async fn an_item_acknowledged_by_another_index_stays_queued() {
        let outcome = write_answered_with(json!({ "errors": true, "items": [
            { "index": { "_index": "buzz-messages-v3-g2", "status": 201 } },
            { "index": { "_index": "buzz-messages-v3-g1", "status": 200 } },
            { "index": { "status": 201 } },
            { "index": { "_index": "buzz-messages-v3-g1", "status": 400,
                         "error": { "type": "mapper_parsing_exception" } } },
            { "index": { "status": 400, "error": { "type": "mapper_parsing_exception" } } },
            { "delete": { "_index": "buzz-messages-v3-g2", "status": 404, "result": "not_found" } },
            { "delete": { "_index": "buzz-messages-v3-g1", "status": 200 } }
        ] }))
        .await;
        // Mutation: skip the `_index` check, on successes or errors → RED.
        assert_eq!(outcome.failed, [[2; 32], [3; 32], [6; 32], [5; 32]]);
        assert_eq!(outcome.misrouted, 4);
        assert_eq!(outcome.rejected, [[7; 32]]);
        assert_eq!(outcome.conflicts, 0);

        // The Serverless case: every item succeeded, so `errors` is false,
        // yet one landed in another index.
        let outcome = write_answered_with(json!({ "errors": false, "items": [
            { "index": { "_index": "buzz-messages-v3-g2", "status": 201 } },
            { "index": { "_index": "buzz-messages-v3-g1", "status": 201 } },
            { "index": { "_index": "buzz-messages-v3-g2", "status": 201 } },
            { "index": { "_index": "buzz-messages-v3-g2", "status": 201 } },
            { "index": { "_index": "buzz-messages-v3-g2", "status": 201 } },
            { "delete": { "_index": "buzz-messages-v3-g2", "status": 200 } },
            { "delete": { "_index": "buzz-messages-v3-g2", "status": 200 } }
        ] }))
        .await;
        // Mutation: read items only when `errors` is set → RED.
        assert_eq!(outcome.failed, [[2; 32]]);
        assert_eq!(outcome.misrouted, 1);
        assert!(outcome.rejected.is_empty());
    }

    /// Write five documents and two deletes into generation 2 against a
    /// cluster that answers every bulk with `response`.
    async fn write_answered_with(response: serde_json::Value) -> BulkOutcome {
        let body = response.to_string();
        let app = axum::Router::new().fallback(move || {
            let body = body.clone();
            async move { body }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = SearchIndex::new(&OpenSearchConfig {
            url,
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: DEFAULT_INDEX_PREFIX.into(),
            index_settings: Default::default(),
        })
        .expect("client");
        // The name the canned response acknowledges.
        let names = SearchIndex::adopted_names("buzz-messages-v3-g2");
        let index = client.at(&IndexGeneration {
            generation: 2,
            index_name: names.index_name,
            write_alias: names.write_alias,
            mapping_version: MAPPING_VERSION as i32,
            state: buzz_db::search_index::IndexState::Active,
            created_age: None,
            promoted_age: None,
        });
        let mut documents = [
            large_document(1),
            large_document(2),
            large_document(3),
            large_document(6),
            large_document(7),
        ];
        for document in &mut documents {
            document.content = "small".into();
        }
        let outcome = index
            .write(
                CommunityId::from_uuid(uuid::Uuid::nil()),
                &documents,
                &[[4; 32], [5; 32]],
                1,
            )
            .await
            .expect("bulk");
        server.abort();
        outcome
    }

    #[test]
    fn a_batch_over_the_request_limit_is_split_in_order() {
        // Mutation: never start a new run → RED.
        assert_eq!(
            request_ranges([4, 4, 4, 9, 1].into_iter(), 8),
            [0..2, 2..3, 3..4, 4..5]
        );
    }

    #[tokio::test]
    async fn unknown_upstream_error_type_sentinel_never_reaches_error_or_bulk_reason() {
        let sentinel = "upstream_sentinel_xyz";
        // The bulk handler reads the whole request body, as OpenSearch does:
        // a server that answers without reading it closes the connection
        // while the client is still sending, and the reset fails the write.
        let app = axum::Router::new()
            .route(
                "/_bulk",
                axum::routing::post(move |_body: axum::body::Bytes| async move {
                    axum::Json(json!({
                        "errors": true,
                        "items": [{
                            "index": {
                                "status": 400,
                                "error": { "type": sentinel, "reason": "secret doc text" }
                            }
                        }]
                    }))
                }),
            )
            .fallback(move || async move {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({
                        "error": { "type": sentinel, "reason": "secret query text" }
                    })),
                )
            })
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let config = OpenSearchConfig::parse_parts(Some(format!("http://{addr}")), None, None)
            .expect("config")
            .expect("configured");
        let index = SearchIndex::new(&config).expect("index");

        // HTTP error path: sentinel is replaced with fixed "unknown".
        let err = index.preflight().await.expect_err("400");
        assert_eq!(
            err.kind(),
            "opensearch rejected: alias_get: HTTP 400: unknown"
        );
        assert!(!err.kind().contains(sentinel));

        // Bulk item error path: sentinel is replaced with fixed "unknown".
        let outcome = index
            .write(
                CommunityId::from_uuid(uuid::Uuid::nil()),
                &[large_document(1)],
                &[],
                1,
            )
            .await
            .expect("bulk response");
        server.abort();
        assert_eq!(outcome.reason.as_deref(), Some("unknown"));
        assert!(!outcome.reason.unwrap_or_default().contains(sentinel));
    }

    #[tokio::test]
    async fn bulk_rejected_reason_matches_first_rejected_item_not_earlier_conflict() {
        let app = axum::Router::new().route(
            "/_bulk",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "errors": true,
                    "items": [
                        {"index": {"status": 409, "error": {"type": "version_conflict_engine_exception"}}},
                        {"index": {"status": 400, "error": {"type": "mapper_parsing_exception"}}}
                    ]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let config = OpenSearchConfig::parse_parts(Some(format!("http://{addr}")), None, None)
            .expect("config")
            .expect("configured");
        let index = SearchIndex::new(&config).expect("index");

        let mut first = large_document(1);
        first.content = "first".into();
        let mut second = large_document(2);
        second.content = "second".into();
        let outcome = index
            .write(
                CommunityId::from_uuid(uuid::Uuid::nil()),
                &[first.clone(), second.clone()],
                &[],
                1,
            )
            .await
            .expect("bulk response");
        server.abort();

        assert_eq!(outcome.failed, vec![first.event_id]);
        assert_eq!(outcome.rejected, vec![second.event_id]);
        assert_eq!(
            outcome.reason.as_deref(),
            Some("version_conflict_engine_exception")
        );
        assert_eq!(
            outcome.rejected_reason.as_deref(),
            Some("mapper_parsing_exception")
        );
    }
}
