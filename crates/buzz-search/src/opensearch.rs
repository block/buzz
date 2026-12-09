//! The OpenSearch message index: layout, writes and searches.
//!
//! The index is a numbered generation recorded in Postgres (see
//! [`buzz_db::search_index`]): physical index
//! `{prefix}messages-v{version}-g{generation}`, written through its own
//! alias `{index}-write`, searched by name. Neither name ever means another
//! index, so a cluster resolving names from a stale view after an index is
//! replaced cannot send a write or a search to the wrong one, and every bulk
//! item is checked against the index it landed in. The first generation may
//! be the index from before generations, `{prefix}messages-v{MAPPING_VERSION}`
//! behind the alias `{prefix}messages`, adopted as it is. Every index the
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
//! Message text is indexed but not kept in the stored document source. The
//! relay re-reads every hit from Postgres, so the index holds only what search
//! needs.

mod mapping;
mod relevance;

pub(crate) use mapping::supported_versions_text;
use mapping::Mapping;
#[cfg(feature = "test-support")]
pub use mapping::TEST_MAPPING_VERSION;
pub use mapping::{supports_mapping_version, SUPPORTED_MAPPING_VERSIONS};

use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use aws_config::Region;
use aws_credential_types::provider::SharedCredentialsProvider;
use buzz_core::CommunityId;
use buzz_db::search_index::{GenerationNames, IndexGeneration};
use buzz_db::search_outbox::SearchDocument;
use opensearch::auth::Credentials;
use opensearch::cat::CatIndicesParts;
use opensearch::http::response::Response;
use opensearch::http::transport::{SingleNodeConnectionPool, TransportBuilder};
use opensearch::http::Url;
use opensearch::indices::{
    IndicesCreateParts, IndicesDeleteParts, IndicesExistsParts, IndicesGetAliasParts,
    IndicesRefreshParts,
};
use opensearch::params::VersionType;
use opensearch::{BulkOperation, BulkParts, OpenSearch, SearchParts};
use serde_json::{json, Value};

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
pub const MAPPING_VERSION: u32 = 4;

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

/// How to reach an OpenSearch cluster.
#[derive(Clone)]
pub struct OpenSearchConfig {
    /// Cluster address, for example `http://localhost:9200`.
    pub url: String,
    /// HTTP basic credentials, if the cluster needs them.
    pub basic_auth: Option<(String, String)>,
    /// Sign requests with AWS SigV4, if the cluster needs it. Not combined
    /// with basic credentials.
    pub aws_sigv4: Option<AwsSigV4>,
    /// Prefix of the alias and index names. The relay always uses
    /// [`DEFAULT_INDEX_PREFIX`]; tests set their own to share a cluster.
    pub index_prefix: String,
}

impl std::fmt::Debug for OpenSearchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenSearchConfig")
            .field("url", &self.url)
            .field(
                "basic_auth",
                &self.basic_auth.as_ref().map(|(user, _)| user),
            )
            .field("aws_sigv4", &self.aws_sigv4)
            .field("index_prefix", &self.index_prefix)
            .finish()
    }
}

/// AWS SigV4 request signing, for Amazon OpenSearch Service. Credentials come
/// from the AWS default chain (environment, shared profile, web identity
/// token, container role, instance role) and are reloaded before they expire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwsSigV4 {
    /// Signing service name: `es` for a managed domain, `aoss` for a
    /// Serverless collection.
    pub service: String,
    /// AWS region of the cluster, for example `us-east-1`.
    pub region: String,
}

impl OpenSearchConfig {
    /// Parse the OpenSearch URL and optional basic credentials: an HTTP(S) URL
    /// without credentials, query, or fragment, and basic credentials given
    /// both or neither. Empty values count as unset.
    pub fn parse_parts(
        url: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Option<Self>, String> {
        let set = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
        let (username, password) = (set(username), set(password));
        let Some(raw) = set(url) else {
            if username.is_some() || password.is_some() {
                return Err(
                    "BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD need BUZZ_OPENSEARCH_URL"
                        .into(),
                );
            }
            return Ok(None);
        };
        let parsed = Url::parse(raw.trim())
            .map_err(|e| format!("BUZZ_OPENSEARCH_URL is not a valid URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("BUZZ_OPENSEARCH_URL must be an HTTP(S) URL without credentials, query, or fragment; set BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD for basic auth".into());
        }
        let basic_auth = match (username, password) {
            (Some(username), Some(password)) => Some((username, password)),
            (None, None) => None,
            _ => {
                return Err(
                    "set both BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD, or neither"
                        .into(),
                );
            }
        };
        Ok(Some(Self {
            url: parsed.to_string(),
            basic_auth,
            aws_sigv4: None,
            index_prefix: DEFAULT_INDEX_PREFIX.to_string(),
        }))
    }

    /// Add AWS SigV4 request signing to the OpenSearch settings.
    /// `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE` turns it on and names the signing
    /// service: `es` for a managed domain, `aoss` for a Serverless collection.
    /// The region is `BUZZ_OPENSEARCH_AWS_REGION`, or else the AWS
    /// environment's own (`aws_region`). Empty values count as unset.
    ///
    /// Signing replaces basic auth, so the two together are refused, as is
    /// signing without a region.
    pub fn with_aws_sigv4(
        opensearch: Option<Self>,
        service: Option<String>,
        region: Option<String>,
        aws_region: Option<String>,
    ) -> Result<Option<Self>, String> {
        let set = |value: Option<String>| {
            value
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let (service, region) = (set(service), set(region));
        let Some(service) = service else {
            if region.is_some() {
                return Err(
                    "BUZZ_OPENSEARCH_AWS_REGION needs BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE".into(),
                );
            }
            return Ok(opensearch);
        };
        let Some(mut opensearch) = opensearch else {
            return Err("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE needs BUZZ_OPENSEARCH_URL".into());
        };
        if !matches!(service.as_str(), "es" | "aoss") {
            return Err("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE must be es (a managed domain) or aoss (a Serverless collection)".into());
        }
        if opensearch.basic_auth.is_some() {
            return Err("set BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE or BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD, not both".into());
        }
        let Some(region) = region.or(set(aws_region)) else {
            return Err("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE needs a region: set BUZZ_OPENSEARCH_AWS_REGION or AWS_REGION".into());
        };
        opensearch.aws_sigv4 = Some(AwsSigV4 { service, region });
        Ok(Some(opensearch))
    }

    /// Parse OpenSearch connection settings from process environment variables.
    ///
    /// Reads `BUZZ_OPENSEARCH_URL`, `BUZZ_OPENSEARCH_USERNAME`,
    /// `BUZZ_OPENSEARCH_PASSWORD`, `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE`, and
    /// `BUZZ_OPENSEARCH_AWS_REGION` (falling back to `AWS_REGION`, then
    /// `AWS_DEFAULT_REGION`). Returns `Ok(None)` when `BUZZ_OPENSEARCH_URL` is
    /// unset or empty.
    pub fn from_env() -> Result<Option<Self>, String> {
        let env = |name: &str| std::env::var(name).ok();
        let opensearch = Self::parse_parts(
            env("BUZZ_OPENSEARCH_URL"),
            env("BUZZ_OPENSEARCH_USERNAME"),
            env("BUZZ_OPENSEARCH_PASSWORD"),
        )?;
        let aws_region = match env("AWS_REGION") {
            Some(region) if !region.trim().is_empty() => Some(region),
            _ => env("AWS_DEFAULT_REGION"),
        };
        Self::with_aws_sigv4(
            opensearch,
            env("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE"),
            env("BUZZ_OPENSEARCH_AWS_REGION"),
            aws_region,
        )
    }
}

/// Where an index's write alias stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAlias {
    /// The alias points at the index, and only at it.
    Attached,
    /// The index exists without the alias.
    Detached,
    /// Neither the index nor the alias exists.
    Missing,
}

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
}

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
    /// `config`: `{prefix}messages-v{MAPPING_VERSION}`, written through
    /// `{prefix}messages`. The indexer and the relay's searches move to the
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
            index: format!("{}messages-v{MAPPING_VERSION}", config.index_prefix),
            is_serverless,
            unrecorded: false,
            mapping_version: Some(MAPPING_VERSION as i32),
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

    /// Fail unless `index_name` is a message index under this client's
    /// prefix: a relay configured with another prefix never takes over an
    /// index recorded under the old one.
    pub fn check_prefix(&self, index_name: &str) -> Result<(), SearchError> {
        let expected = format!("{}messages-v", self.prefix);
        if index_name.starts_with(&expected) {
            return Ok(());
        }
        Err(SearchError::Engine(format!(
            "recorded search index {index_name} does not match the configured prefix {:?}; \
             restore the prefix, or delete the index and its search_index_generations rows",
            self.prefix
        )))
    }

    /// New names for generation `generation` of this mapping version. A
    /// random suffix keeps them new even when the number is handed out
    /// again, as after Postgres is restored from before a replacement while
    /// the cluster kept that replacement's index: neither name ever meant
    /// another index.
    pub fn generation_names(&self, generation: i64) -> GenerationNames {
        let mut suffix = uuid::Uuid::new_v4().simple().to_string();
        suffix.truncate(12);
        let index_name = format!(
            "{}messages-v{MAPPING_VERSION}-g{generation}-{suffix}",
            self.prefix
        );
        GenerationNames {
            write_alias: format!("{index_name}-write"),
            index_name,
        }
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

    /// Before purging an index found by [`SearchIndex::at_index`], attach
    /// its purge alias if it is not attached yet. Does nothing for a
    /// recorded generation, which is written only through its own alias.
    pub async fn prepare_purge(&self) -> Result<(), SearchError> {
        if self.unrecorded && self.write_alias().await? == WriteAlias::Detached {
            self.attach_write_alias().await?;
        }
        Ok(())
    }

    /// Every index on the cluster named like a message index under this
    /// prefix (`{prefix}messages-v*`), whether or not it is recorded: what
    /// a relay from before generations, or anything else, may have created.
    /// Lists every index and filters here: OpenSearch Serverless refuses a
    /// wildcard in an index path with 403.
    pub async fn message_indexes(&self) -> Result<Vec<String>, SearchError> {
        let start = format!("{}messages-v", self.prefix);
        let response = self
            .client
            .cat()
            .indices(CatIndicesParts::None)
            .format("json")
            .h(&["index"])
            .send()
            .await
            .map_err(transport_error)?;
        let body = checked(response).await?;
        let rows = body
            .as_array()
            .ok_or_else(|| SearchError::Engine("index listing is not a list".into()))?;
        let mut names = Vec::new();
        for row in rows {
            let name = row["index"]
                .as_str()
                .ok_or_else(|| SearchError::Engine("index listing row has no name".into()))?;
            if name.starts_with(&start) {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    /// The index the alias `{prefix}messages` points at, from before
    /// generations were recorded, if it exists; an error if it points at
    /// several.
    pub async fn legacy_target(&self) -> Result<Option<String>, SearchError> {
        let mut targets = self.alias_targets(&stable_alias(&self.prefix)).await?;
        match targets.len() {
            0 => Ok(None),
            1 => Ok(targets.pop()),
            _ => Err(SearchError::Engine(format!(
                "alias {} points at several indexes: {targets:?}",
                stable_alias(&self.prefix)
            ))),
        }
    }

    /// The names of an index from before generations, adopted as `index_name`:
    /// written through a new alias of its own.
    pub fn adopted_names(index_name: &str) -> GenerationNames {
        GenerationNames {
            write_alias: format!("{index_name}-write"),
            index_name: index_name.to_string(),
        }
    }

    /// Whether the write alias points at this index. An alias that points
    /// anywhere else is an error: nothing but this index ever carries it.
    pub async fn write_alias(&self) -> Result<WriteAlias, SearchError> {
        self.write_alias_state().await?.map_err(|targets| {
            SearchError::Engine(format!(
                "alias {} points at {targets:?}, not {}",
                self.write_alias, self.index
            ))
        })
    }

    /// Like [`SearchIndex::write_alias`], but an alias that points anywhere
    /// else is the inner `Err`, carrying the indexes it points at, so the
    /// indexer can tell it from a failed lookup.
    pub(crate) async fn write_alias_state(
        &self,
    ) -> Result<Result<WriteAlias, Vec<String>>, SearchError> {
        let targets = self.alias_targets(&self.write_alias).await?;
        if targets.is_empty() {
            return Ok(Ok(if self.exists(&self.index).await? {
                WriteAlias::Detached
            } else {
                WriteAlias::Missing
            }));
        }
        if targets != [self.index.as_str()] {
            return Ok(Err(targets));
        }
        Ok(Ok(WriteAlias::Attached))
    }

    /// Point the write alias at this index, which exists without it, as when
    /// adopting an index from before generations.
    pub async fn attach_write_alias(&self) -> Result<(), SearchError> {
        let response = self
            .client
            .indices()
            .update_aliases()
            .body(json!({
                "actions": [{ "add": { "index": self.index, "alias": self.write_alias } }]
            }))
            .send()
            .await
            .map_err(transport_error)?;
        checked(response).await.map(drop)
    }

    /// Whether this client targets an Amazon OpenSearch Serverless (`aoss`)
    /// collection, which does not expose `_refresh` or `_forcemerge`.
    pub fn is_serverless(&self) -> bool {
        self.is_serverless
    }

    /// Verify the cluster is reachable and accepts our credentials before a
    /// destructive community deletion fences the tenant. Both an existing and
    /// a missing index pass; auth and transport errors fail.
    pub async fn preflight(&self) -> Result<(), SearchError> {
        let _ = self.missing().await?;
        Ok(())
    }

    /// Create the index with its aliases unless it exists. Returns whether
    /// this call created it. For tests and tools. A write alias pointing
    /// anywhere but this index is an error, so nothing ever writes documents
    /// of one mapping into an index of another.
    pub async fn ensure(&self) -> Result<bool, SearchError> {
        if !self.missing().await? {
            return Ok(false);
        }
        self.create().await
    }

    /// Whether the cluster answers that neither the write alias nor the
    /// index exists. Any other answer is an error, so a cluster that fails
    /// or throttles a lookup is never taken for one that lost the index.
    pub async fn missing(&self) -> Result<bool, SearchError> {
        Ok(self.write_alias().await? == WriteAlias::Missing)
    }

    /// Create the index with its write alias and `{prefix}messages`. Returns
    /// whether this call created it: false when it existed with its write
    /// alias, as when an earlier attempt's response was lost.
    pub(crate) async fn create(&self) -> Result<bool, SearchError> {
        let mapping = self.mapping()?;
        let response = self
            .client
            .indices()
            .create(IndicesCreateParts::Index(&self.index))
            .body(mapping.index_definition(&[&self.write_alias, &stable_alias(&self.prefix)]))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status_code().as_u16() == 400 {
            let body: Value = response.json().await.map_err(transport_error)?;
            if body["error"]["type"] == "resource_already_exists_exception" {
                if self.write_alias().await? == WriteAlias::Attached {
                    return Ok(false);
                }
                return Err(SearchError::Engine(
                    "index exists without its write alias".into(),
                ));
            }
            return Err(SearchError::Engine("index creation rejected".into()));
        }
        checked(response).await.map(|_| true)
    }

    /// Whether this physical index exists, wherever its write alias points.
    pub(crate) async fn index_exists(&self) -> Result<bool, SearchError> {
        self.exists(&self.index).await
    }

    /// Whether `name`, an index or alias, exists: true on 200, false on 404,
    /// an error on any other status.
    async fn exists(&self, name: &str) -> Result<bool, SearchError> {
        let response = self
            .client
            .indices()
            .exists(IndicesExistsParts::Index(&[name]))
            .send()
            .await
            .map_err(transport_error)?;
        match response.status_code().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            status => Err(SearchError::Engine(format!("HTTP {status}"))),
        }
    }

    /// The indexes `alias` points at: none when it does not exist.
    async fn alias_targets(&self, alias: &str) -> Result<Vec<String>, SearchError> {
        let response = self
            .client
            .indices()
            .get_alias(IndicesGetAliasParts::Name(&[alias]))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status_code().as_u16() == 404 {
            return Ok(Vec::new());
        }
        let body = checked(response).await?;
        Ok(body
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys().cloned())
            .collect())
    }

    /// Delete the index. For tests and tools.
    pub async fn delete(&self) -> Result<(), SearchError> {
        let response = self
            .client
            .indices()
            .delete(IndicesDeleteParts::Index(&[&self.index]))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status_code().as_u16() == 404 {
            return Ok(());
        }
        checked(response).await.map(drop)
    }

    /// Make every write so far visible to search, instead of waiting for the
    /// refresh interval. For tests and tools.
    pub async fn refresh(&self) -> Result<(), SearchError> {
        let response = self
            .client
            .indices()
            .refresh(IndicesRefreshParts::Index(&[&self.index]))
            .send()
            .await
            .map_err(transport_error)?;
        checked(response).await.map(drop)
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
        let deadline = std::time::Instant::now() + budget;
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
            let left = deadline.saturating_duration_since(std::time::Instant::now());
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
            checked(response).await.map(BulkResponse::Body)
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
        let Some(text) = normalized_search_text(&query.q) else {
            return empty();
        };
        if offset + i64::from(per_page) > MAX_RESULT_WINDOW {
            return empty();
        }
        let now = chrono::Utc::now().timestamp();
        let Some(request) = mapping.search_request(query, &text, offset, per_page, now, timeout)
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
        let body = checked(response).await?;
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
        let body = checked(response).await?;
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
        let body = checked(response).await?;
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
        let body = checked(response).await?;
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
}

/// The alias of the index from before generations, which every index the
/// relay creates also carries; see the module docs.
fn stable_alias(prefix: &str) -> String {
    format!("{prefix}messages")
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

/// Whether an HTTP status means OpenSearch refused the request itself: a
/// malformed or too large request. Auth failures, a missing index (404),
/// throttling (429) and server errors are the cluster's state, not the
/// request's.
fn rejects(status: u64) -> bool {
    matches!(status, 400 | 413)
}

/// Map recognized OpenSearch `error.type` values to fixed static strings so
/// arbitrary upstream text — even short identifier-shaped strings — can never
/// pass through into `SearchError` or logs.
fn classify_opensearch_error_type(raw: &str) -> &'static str {
    match raw {
        "index_not_found_exception" => "index_not_found_exception",
        "resource_already_exists_exception" => "resource_already_exists_exception",
        "search_phase_execution_exception" => "search_phase_execution_exception",
        "query_shard_exception" => "query_shard_exception",
        "parsing_exception" => "parsing_exception",
        "illegal_argument_exception" => "illegal_argument_exception",
        "mapper_parsing_exception" => "mapper_parsing_exception",
        "strict_dynamic_mapping_exception" => "strict_dynamic_mapping_exception",
        "document_parsing_exception" => "document_parsing_exception",
        "version_conflict_engine_exception" => "version_conflict_engine_exception",
        "too_many_clauses" => "too_many_clauses",
        "es_rejected_execution_exception" => "es_rejected_execution_exception",
        "circuit_breaking_exception" => "circuit_breaking_exception",
        "cluster_block_exception" => "cluster_block_exception",
        "unavailable_shards_exception" => "unavailable_shards_exception",
        "no_shard_available_action_exception" => "no_shard_available_action_exception",
        "timeout_exception" => "timeout_exception",
        "security_exception" => "security_exception",
        "authorization_exception" => "authorization_exception",
        "authentication_exception" => "authentication_exception",
        "status_exception" => "status_exception",
        "content_too_long_exception" => "content_too_long_exception",
        _ => "unknown",
    }
}

/// Extract a recognized OpenSearch `error.type` (or first `root_cause` type)
/// as a fixed static string. Unrecognized values map to `"unknown"` so no
/// upstream-supplied text can pass through into `SearchError` or logs.
fn extract_error_type(body: &Value) -> Option<&'static str> {
    let top = body["error"]["type"].as_str();
    let root = body["error"]["root_cause"][0]["type"].as_str();
    if let Some(raw) = top {
        let classified = classify_opensearch_error_type(raw);
        if classified != "unknown" {
            return Some(classified);
        }
    }
    if let Some(raw) = root {
        let classified = classify_opensearch_error_type(raw);
        if classified != "unknown" {
            return Some(classified);
        }
    }
    if top.is_some() || root.is_some() {
        Some("unknown")
    } else {
        None
    }
}

const ERROR_BODY_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_ERROR_BODY_BYTES: u64 = 16 * 1024;

/// Extract an optional safe OpenSearch error type from a non-2xx response
/// without letting a stalled or oversized error body block the caller.
async fn read_error_type(response: Response) -> Option<&'static str> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_ERROR_BODY_BYTES)
    {
        return None;
    }
    if let Some(content_type) = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
    {
        if !content_type.to_ascii_lowercase().contains("json") {
            return None;
        }
    }
    let bytes = tokio::time::timeout(ERROR_BODY_TIMEOUT, response.bytes())
        .await
        .ok()?
        .ok()?;
    if bytes.len() as u64 > MAX_ERROR_BODY_BYTES {
        return None;
    }
    let body: Value = serde_json::from_slice(&bytes).ok()?;
    extract_error_type(&body)
}

/// The response body, or an error naming the status and safe OpenSearch error type.
async fn checked(response: Response) -> Result<Value, SearchError> {
    let status = response.status_code();
    if !status.is_success() {
        let code = status.as_u16();
        let error_type = read_error_type(response).await;
        let description = match error_type {
            Some(kind) => format!("HTTP {code}: {kind}"),
            None => format!("HTTP {code}"),
        };
        return Err(if rejects(u64::from(code)) {
            SearchError::Rejected(description)
        } else {
            SearchError::Engine(description)
        });
    }
    response.json().await.map_err(transport_error)
}

fn transport_error(error: opensearch::Error) -> SearchError {
    if error.is_timeout() {
        return SearchError::Timeout("request timed out");
    }
    if error.is_json() {
        return SearchError::Engine("invalid JSON response".into());
    }
    if let Some(status) = error.status_code() {
        return SearchError::Engine(format!("HTTP {}", status.as_u16()));
    }
    match classify_transport_error(&error) {
        TransportCategory::Timeout => SearchError::Timeout("request timed out"),
        TransportCategory::Engine(category) => SearchError::Engine(category.into()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TransportCategory {
    Timeout,
    Engine(&'static str),
}

/// Classify a transport error by walking its `std::error::Error::source()`
/// chain and inspecting typed `std::io::Error` causes rather than matching
/// against the outer `reqwest::Error` display text (which includes the URL
/// and hostname).
fn classify_transport_error(error: &opensearch::Error) -> TransportCategory {
    use std::error::Error as _;

    // `opensearch::Error::Kind::Lib` has no `source()` and carries fixed
    // library messages such as AWS SigV4 signing errors.
    let Some(first_source) = error.source() else {
        let msg = error.to_string();
        if msg.starts_with("AWSV4 Signing Failed")
            || msg.contains("credentials_provider")
            || msg.starts_with("SdkConfig ")
        {
            return TransportCategory::Engine("signing failed");
        }
        return TransportCategory::Engine("request failed");
    };

    // Walk the source chain. Skip text inspection on `first_source` itself
    // (which is typically `reqwest::Error` and embeds the request URL/host)
    // unless it downcasts directly to `std::io::Error`.
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(first_source);
    let mut depth = 0usize;
    let mut fallback_category: Option<&'static str> = None;
    while let Some(cause) = current {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            match io_err.kind() {
                std::io::ErrorKind::TimedOut => return TransportCategory::Timeout,
                std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::AddrNotAvailable
                | std::io::ErrorKind::NetworkUnreachable
                | std::io::ErrorKind::HostUnreachable
                | std::io::ErrorKind::BrokenPipe => {
                    return TransportCategory::Engine("connect failed");
                }
                _ => {
                    if let Some(cat) = classify_cause_message(&io_err.to_string()) {
                        return TransportCategory::Engine(cat);
                    }
                }
            }
        } else if depth > 0 {
            if let Some(cat) = classify_cause_message(&cause.to_string()) {
                // Keep walking in case a deeper typed `std::io::Error` is
                // more specific (e.g., DNS vs connect).
                fallback_category.get_or_insert(cat);
            }
        }
        current = cause.source();
        depth += 1;
    }

    TransportCategory::Engine(fallback_category.unwrap_or("request failed"))
}

/// Map an inner (non-URL-bearing) cause display string to a fixed static
/// category.
fn classify_cause_message(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("dns")
        || lower.contains("failed to lookup")
        || lower.contains("nodename")
        || lower.contains("name or service not known")
    {
        Some("dns lookup failed")
    } else if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("certificate")
        || lower.contains("handshake")
        || lower.contains("rustls")
    {
        Some("tls error")
    } else if lower.contains("tcp connect")
        || lower.contains("connect error")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("channel closed")
    {
        Some("connect failed")
    } else if lower.contains("error reading a body")
        || lower.contains("error decoding")
        || lower.contains("unexpected eof")
        || lower.contains("incomplete message")
    {
        Some("response decode failed")
    } else {
        None
    }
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
                                    "_index": format!("buzz-messages-v{MAPPING_VERSION}"),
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
                            "_index": format!("buzz-messages-v{MAPPING_VERSION}"),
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

    #[test]
    fn extract_error_type_maps_only_recognized_types_to_static_strings() {
        assert_eq!(
            extract_error_type(&json!({ "error": { "type": "too_many_clauses" } })),
            Some("too_many_clauses")
        );
        assert_eq!(
            extract_error_type(&json!({
                "error": { "root_cause": [{ "type": "index_not_found_exception" }] }
            })),
            Some("index_not_found_exception")
        );
        // Short, identifier-shaped upstream sentinels must never pass through.
        assert_eq!(
            extract_error_type(&json!({ "error": { "type": "tenant_secret_token_42" } })),
            Some("unknown")
        );
        assert_eq!(
            extract_error_type(&json!({ "error": { "type": "bad query: secret text" } })),
            Some("unknown")
        );
        assert_eq!(extract_error_type(&json!({})), None);
    }

    #[tokio::test]
    async fn closed_loopback_port_classifies_as_connect_failed() {
        // Bind an ephemeral loopback port and immediately drop the listener so
        // TCP connect is refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let config = OpenSearchConfig::parse_parts(Some(format!("http://{addr}")), None, None)
            .expect("config")
            .expect("configured");
        let index = SearchIndex::new(&config).expect("index");
        let err = index.preflight().await.expect_err("connection refused");
        assert_eq!(err.kind(), "opensearch: connect failed", "{err:?}");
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
        assert_eq!(err.kind(), "opensearch rejected: HTTP 400: unknown");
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
    async fn stalled_error_body_falls_back_to_status_without_timing_out_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n",
                )
                .await;
            // Hold the connection open so the body stalls.
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let config = OpenSearchConfig::parse_parts(Some(format!("http://{addr}")), None, None)
            .expect("config")
            .expect("configured");
        let index = SearchIndex::new(&config).expect("index");

        let started = std::time::Instant::now();
        let err = index.preflight().await.expect_err("503");
        server.abort();
        assert_eq!(err.kind(), "opensearch: HTTP 503");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stalled error body should not block until request timeout (took {:?})",
            started.elapsed()
        );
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

    #[test]
    fn opensearch_config_is_optional_and_validated() {
        let some = |value: &str| Some(value.to_string());
        assert!(OpenSearchConfig::parse_parts(None, None, None)
            .unwrap()
            .is_none());
        assert!(OpenSearchConfig::parse_parts(some(" "), None, None)
            .unwrap()
            .is_none());
        assert!(OpenSearchConfig::parse_parts(None, some(""), some(""))
            .unwrap()
            .is_none());
        let config =
            OpenSearchConfig::parse_parts(some("http://localhost:9200"), some(""), some(" "))
                .unwrap()
                .unwrap();
        assert!(config.basic_auth.is_none());

        let config = OpenSearchConfig::parse_parts(some("http://localhost:9200"), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(config.url, "http://localhost:9200/");
        assert!(config.basic_auth.is_none());
        assert_eq!(config.index_prefix, "buzz-");

        let config = OpenSearchConfig::parse_parts(
            some("https://search.example.org"),
            some("relay"),
            some("secret"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(config.basic_auth, Some(("relay".into(), "secret".into())));
        assert!(!format!("{config:?}").contains("secret"));

        for (url, username, password) in [
            (some("ftp://search.example.org"), None, None),
            (some("https://user:pw@search.example.org"), None, None),
            (some("https://search.example.org?x=1"), None, None),
            (some("not a url"), None, None),
            (some("https://search.example.org"), some("relay"), None),
            (None, some("relay"), some("secret")),
        ] {
            assert!(
                OpenSearchConfig::parse_parts(url.clone(), username, password).is_err(),
                "{url:?}"
            );
        }
    }

    #[test]
    fn opensearch_aws_sigv4_is_off_by_default_and_validated() {
        let some = |value: &str| Some(value.to_string());
        let cluster = |username: Option<String>, password: Option<String>| {
            OpenSearchConfig::parse_parts(some("https://search.example.org"), username, password)
                .unwrap()
        };
        let signing = |config: Option<OpenSearchConfig>| config.and_then(|config| config.aws_sigv4);

        let unsigned = OpenSearchConfig::with_aws_sigv4(
            cluster(None, None),
            None,
            some(" "),
            some("us-east-1"),
        );
        assert_eq!(signing(unsigned.unwrap()), None);
        let basic = OpenSearchConfig::with_aws_sigv4(
            cluster(some("relay"), some("secret")),
            None,
            None,
            some("us-east-1"),
        );
        assert!(basic.unwrap().unwrap().basic_auth.is_some());

        for (service, region, aws_region, expected) in [
            ("aoss", some("eu-west-1"), some("us-east-1"), "eu-west-1"),
            ("es", None, some("us-east-1"), "us-east-1"),
        ] {
            let signed = OpenSearchConfig::with_aws_sigv4(
                cluster(None, None),
                some(service),
                region,
                aws_region,
            );
            let signed = signing(signed.unwrap()).unwrap();
            assert_eq!(
                (signed.service.as_str(), signed.region.as_str()),
                (service, expected)
            );
        }

        for (opensearch, service, region, aws_region, why) in [
            (cluster(None, None), some("aoss"), None, None, "no region"),
            (
                cluster(None, None),
                some("s3"),
                some("us-east-1"),
                None,
                "unknown service",
            ),
            (
                cluster(some("relay"), some("secret")),
                some("aoss"),
                some("us-east-1"),
                None,
                "with basic auth",
            ),
            (None, some("aoss"), some("us-east-1"), None, "no URL"),
            (
                cluster(None, None),
                None,
                some("us-east-1"),
                None,
                "region without service",
            ),
        ] {
            assert!(
                OpenSearchConfig::with_aws_sigv4(opensearch, service, region, aws_region).is_err(),
                "{why}"
            );
        }
    }
}
