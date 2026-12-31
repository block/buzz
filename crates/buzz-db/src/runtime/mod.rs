mod cold_start;
mod community_tx;
mod control_plane;
pub(crate) use community_tx::Arrival;
mod connection_lifetime;
mod connection_observability;
mod history_reads;
pub mod migration;
pub(crate) mod observability;
pub(crate) mod push_enqueue;
pub mod replica_fence;
pub(crate) mod request_deadline;
mod scope;

pub use cold_start::ColdStartError;
pub use community_tx::CommunityTx;
pub use connection_observability::{DbConnectionOutcome, DbConnectionStep};
pub(crate) use connection_observability::{
    CONNECTION_DURATION_STEPS, CONNECTION_RAW_SERIES_PER_POD, CONNECTION_STARTED_STEPS,
    CONNECTION_TERMINALS,
};
pub use control_plane::ControlPlane;
pub use scope::{channel_from_db, Scope, WriteScope, HOME_CHANNEL_ID};
pub(crate) use scope::{channel_less_sql, channel_to_db};

use crate::{deletion, event, DbError, EventQuery, Result};
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, QueryBuilder};
use std::time::{Duration, Instant};
use uuid::Uuid;

use buzz_core::nip_fi::CommunityPolicy;
use buzz_core::{CommunityId, StoredEvent};

/// Extract p-tag mentions from an event and insert into the `event_mentions` table.
///
/// This pool-owning wrapper indexes mentions in its own admitted transaction,
/// after the event has already committed. Writes that need event storage and
/// mention indexing to commit or roll back together should open
/// `begin_community_event_write_transaction` and call
/// `insert_mentions_in_transaction` instead.
///
/// Duplicate inserts are silently skipped with `INSERT ... ON CONFLICT DO
/// NOTHING`.
///
/// Scope: [`Scope::Channel`] for an event in a channel, or [`Scope::Home`]
/// for an event with no channel. A cross-scope write: it writes one mention
/// row per p-tagged user ([`Scope::User`]).
pub(crate) async fn insert_mentions(
    pool: &PgPool,
    scope: Scope,
    event: &nostr::Event,
) -> Result<()> {
    let (community_id, channel_id) = scope.channel_or_home_key()?;
    let mut tx = begin_community_event_write_transaction(
        pool,
        WriteScope::channel_or_home(community_id, channel_id),
        observability::WriterOperation::EventWrite,
    )
    .await?;
    insert_mentions_in_transaction(&mut tx, event, channel_id).await?;
    tx.commit().await
}

/// Insert mention rows on the caller's admitted transaction. Replacement
/// writes use this so the authoritative event and its discovery index commit
/// or roll back as one unit.
pub(crate) async fn insert_mentions_in_transaction(
    tx: &mut CommunityTx,
    event: &nostr::Event,
    channel_id: Option<Uuid>,
) -> Result<()> {
    // scope-lint: manual: INSERT writes community_id (bound from tx) on every event_mentions row
    let community_id = tx.community();
    // Valid, lowercased p-tag pubkeys; malformed ones are logged and skipped.
    let valid_pubkeys = crate::user_mentions::mentioned_pubkeys(event);
    if valid_pubkeys.is_empty() {
        return Ok(());
    }

    let event_id_bytes = event.id.as_bytes();
    let created_at_secs = event.created_at.as_secs() as i64;
    let created_at = DateTime::from_timestamp(created_at_secs, 0)
        .ok_or(crate::error::DbError::InvalidTimestamp(created_at_secs))?;
    let kind = event.kind.as_u16() as u32;

    // Multi-row INSERT ... ON CONFLICT DO NOTHING, chunked to stay under
    // Postgres's 65,535 bind-parameter statement cap (8 binds per row caps a
    // single statement at ~8.1k rows). Relay-signed kind 39002 rosters carry
    // one p-tag per channel member and can exceed that. The caller owns the
    // transaction so all chunks share its commit boundary.
    const MENTION_INSERT_CHUNK_ROWS: usize = 5_000;
    // Arrival and thread root as the event's insert recorded them on this
    // transaction; for an event stored earlier, as stored. Never this
    // moment: an activity read orders and counts mentions by arrival.
    let (received_at, root_id): (Option<DateTime<Utc>>, Option<Vec<u8>>) =
        match tx.arrival(event_id_bytes) {
            Some(arrival) => (
                Some(arrival.received_at),
                arrival.root.map(|root| root.to_vec()),
            ),
            None => sqlx::query_as(
                "SELECT e.received_at, CASE WHEN tm.depth >= 1 THEN tm.root_event_id END \
                 FROM events e LEFT JOIN thread_metadata tm ON tm.community_id = e.community_id \
                    AND tm.event_created_at = e.created_at AND tm.event_id = e.id \
                 WHERE e.community_id = $1 AND e.created_at = $2 AND e.id = $3",
            )
            .bind(community_id.as_uuid())
            .bind(created_at)
            .bind(event_id_bytes.as_slice())
            .fetch_optional(tx.conn())
            .await?
            .map_or((None, None), |(at, root): (DateTime<Utc>, _)| {
                (Some(at), root)
            }),
        };
    for chunk in valid_pubkeys.chunks(MENTION_INSERT_CHUNK_ROWS) {
        let mut qb: QueryBuilder<sqlx::Postgres> = QueryBuilder::new(
            "INSERT INTO event_mentions \
             (community_id, pubkey_hex, event_id, event_created_at, channel_id, event_kind, \
              received_at, root_id) ",
        );

        qb.push_values(chunk, |mut b, pubkey| {
            b.push_bind(community_id.as_uuid())
                .push_bind(pubkey.as_str())
                .push_bind(event_id_bytes.as_slice())
                .push_bind(created_at)
                .push_bind(channel_to_db(channel_id))
                .push_bind(kind as i32)
                .push_bind(received_at)
                .push_bind(root_id.as_deref());
        });

        qb.push(" ON CONFLICT DO NOTHING");

        qb.build().execute(tx.conn()).await?;
    }
    // The per-user index is written later by an outbox worker, never here:
    // this transaction holds the event's key, not the mentioned users'.
    crate::user_mentions::stage_add(tx, event, channel_id).await?;
    Ok(())
}

/// Start a tenant-local write transaction and take the shared community
/// deletion lock before any serving mutation.
async fn begin_community_write_transaction_with_metric_population(
    pool: &PgPool,
    scope: WriteScope,
    operation: observability::WriterOperation,
    metric_population: CommunityEventWriteMetricPopulation,
) -> Result<CommunityTx> {
    let connection = match metric_population {
        CommunityEventWriteMetricPopulation::TypedOnly => {
            observability::acquire_writer(pool, operation).await?
        }
        CommunityEventWriteMetricPopulation::LegacyCompatibility => {
            observability::acquire_writer_with_legacy_metrics(pool, operation).await?
        }
    };
    let mut tx = sqlx::Transaction::begin(connection, None).await?;
    request_deadline::limit(&mut tx).await?;
    // Admission locks the scope's community. Callers that have not moved to a
    // narrower scope yet pass the whole community.
    CommunityTx::admit(tx, &deletion::DeletionStore::new(pool.clone()), scope).await
}

#[derive(Clone, Copy)]
enum CommunityEventWriteMetricPopulation {
    TypedOnly,
    LegacyCompatibility,
}

pub(crate) async fn begin_community_event_write_transaction(
    pool: &PgPool,
    scope: WriteScope,
    operation: observability::WriterOperation,
) -> Result<CommunityTx> {
    begin_community_write_transaction_with_metric_population(
        pool,
        scope,
        operation,
        CommunityEventWriteMetricPopulation::TypedOnly,
    )
    .await
}

pub(crate) async fn begin_community_event_write_transaction_with_legacy_metrics(
    pool: &PgPool,
    scope: WriteScope,
    operation: observability::WriterOperation,
) -> Result<CommunityTx> {
    begin_community_write_transaction_with_metric_population(
        pool,
        scope,
        operation,
        CommunityEventWriteMetricPopulation::LegacyCompatibility,
    )
    .await
}

/// Begin a community write before any tenant mutation or row lock. The
/// admission lock is held by the returned transaction until commit or rollback.
pub(crate) async fn begin_community_write_transaction(
    pool: &PgPool,
    community: CommunityId,
    operation: observability::WriterOperation,
) -> Result<CommunityTx> {
    begin_community_write_transaction_with_metric_population(
        pool,
        WriteScope::Community(community),
        operation,
        CommunityEventWriteMetricPopulation::TypedOnly,
    )
    .await
}

/// Begin a fleet sweep's tenant-local mutation, skipping communities whose
/// deletion lifecycle no longer admits writes. All other failures propagate.
pub(crate) async fn begin_community_sweep_transaction(
    pool: &PgPool,
    community: CommunityId,
    operation: observability::WriterOperation,
) -> Result<Option<CommunityTx>> {
    match begin_community_write_transaction(pool, community, operation).await {
        Ok(tx) => Ok(Some(tx)),
        Err(DbError::AccessDenied(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Run one admitted mutation per community for a periodic fleet sweep and
/// return the committed results in order. Fenced communities are skipped.
/// A tenant-local failure is logged and the sweep moves on; that tenant's
/// rows retry next tick. A connection-level failure stops the sweep instead,
/// because every remaining tenant would wait out the same acquire timeout.
pub(crate) async fn sweep_admitted_communities<T, F, Fut>(
    pool: &PgPool,
    communities: impl IntoIterator<Item = Uuid>,
    operation: observability::WriterOperation,
    sweep: &'static str,
    mut mutate: F,
) -> Vec<T>
where
    F: FnMut(Uuid, CommunityTx) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut committed = Vec::new();
    for id in communities {
        let result =
            match begin_community_sweep_transaction(pool, CommunityId::from_uuid(id), operation)
                .await
            {
                Ok(None) => continue,
                Ok(Some(tx)) => mutate(id, tx).await,
                Err(error) => Err(error),
            };
        match result {
            Ok(value) => committed.push(value),
            Err(error) if error.is_connection_unavailable() => {
                tracing::warn!(sweep, community_id = %id, error_kind = %error.kind(),
                    "Fleet sweep stopped: database unavailable; remaining tenants retry next tick");
                break;
            }
            Err(error) => tracing::warn!(sweep, community_id = %id, error_kind = %error.kind(),
                "Fleet sweep tenant failed; retained rows retry next tick"),
        }
    }
    committed
}

/// Database handle. Clone is cheap (Arc-backed pool).
#[derive(Clone, Debug)]
pub struct Db {
    pub(crate) pool: PgPool,
    /// Shared across clones; media authorization may use at most a quarter of
    /// the writer pool (capped at eight), leaving capacity for ordinary writes.
    pub(crate) media_authorization_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Optional bounded post-commit producer, shared across handle clones.
    pub(crate) push_enqueue: Option<push_enqueue::PushEnqueue>,
    /// Host-policy lease reads, off the serving pool (see
    /// [`crate::community_auth::connect_host_policy_pool`]).
    pub(crate) host_policy_pool: PgPool,
    /// Maximum connections configured for this pool (from [`DbConfig::max_connections`]).
    pub(crate) max_connections: u32,
    /// Active communities one owner may hold (from [`DbConfig::max_communities_per_owner`]).
    pub(crate) max_communities_per_owner: i64,
    pub(crate) nip_fi_community_policy: CommunityPolicy,
    /// Optional read-replica pool (from [`DbConfig::read_database_url`]).
    ///
    /// `None` means no replica is configured and every read routes to the
    /// writer pool — the pre-replica behavior. Only lag-tolerant reads may
    /// route here (see [`Db::read`]); locks, transactions, and anything
    /// consistency-critical stays on `pool`.
    pub(crate) read_pool: Option<PgPool>,
    /// Maximum connections configured for the read-replica pool (from
    /// [`DbConfig::read_max_connections`], defaulting to the writer's
    /// sizing). Kept separately from `max_connections` so
    /// [`Db::read_pool_stats`] reports the reader's own ceiling — a
    /// utilisation gauge derived from the writer's max would understate
    /// reader saturation by exactly the ratio of the two pool sizes.
    pub(crate) read_max_connections: u32,
    /// Freshness fence gating cursor-page routing to the replica.
    ///
    /// Starts closed; a background probe ([`replica_fence::run_probe`])
    /// commits heartbeat tokens and retains proof entries. Routing proves
    /// coverage per request on the serving reader session; when the ring is
    /// empty or stale, every routed read stays on the writer.
    pub(crate) fence: std::sync::Arc<replica_fence::ReplicaFence>,
    /// Bounded-staleness routing budget `B`: a read routed under
    /// [`RoutePredicate::Bounded`] may be served from a proved replica
    /// session only when the proved heartbeat entry is at most this old.
    /// `None` disables the bounded arm entirely (the rollout default) —
    /// bounded-stale read semantics are a product decision, not an
    /// invariant, so the gate ships off.
    pub(crate) replica_read_max_age: Option<Duration>,
    /// Interval at which [`Db::spawn_fence_probe`]'s probe commits
    /// heartbeat tokens ([`DbConfig::replica_fence_probe_interval_ms`]).
    pub(crate) fence_probe_interval: Duration,
    /// Whether the reader endpoint supports the Aurora PostgreSQL identity
    /// function ([`replica_fence::AURORA_IDENTITY_FN`]) — probed
    /// once per process on the first routed read (on a plain autocommit
    /// checkout, outside any request transaction) and cached. Unset means
    /// not yet probed (or the probe hit a transient error and will retry).
    /// Shared across `Db` clones.
    pub(crate) reader_aurora_identity: std::sync::Arc<std::sync::OnceLock<bool>>,
    /// Concurrency cap on replica-served subscription-history reads, sized
    /// from [`Db::read_max_connections`] (see [`history_reads`]). Shared
    /// across `Db` clones.
    pub(crate) history_reads: crate::concurrency_gate::ConcurrencyGate,
    /// Concurrency cap on client reads pinned to the writer (see
    /// [`Db::query_events_strong`]). Shared across `Db` clones.
    pub(crate) strong_reads: crate::concurrency_gate::ConcurrencyGate,
}

/// The session that served (or will serve) a routed read, so follow-up
/// queries in the same request (the channel-window aux closure) run on the
/// **same proved snapshot** — a different pooled reader session may sit at a
/// different replay position, and even the same connection advances its
/// snapshot between autocommit statements.
///
/// `Replica` holds the request's `REPEATABLE READ, READ ONLY` transaction:
/// the heartbeat observation was its first statement, so the snapshot the
/// proof was taken against is exactly the snapshot every follow-up sees.
/// Dropping the session rolls the read-only transaction back and returns
/// the connection to the pool.
///
/// `Writer` carries the writer pool: follow-ups there are authoritative by
/// construction and need no session pinning.
pub struct ReadSession {
    pub(crate) inner: ReadSessionInner,
}

pub(crate) enum ReadSessionInner {
    /// The proved replica request transaction (snapshot-anchored), plus the
    /// writer pool so a mid-request replica failure (e.g. a hot-standby
    /// recovery conflict cancelling the held snapshot) degrades the session
    /// to the writer instead of surfacing an error: degraded capacity,
    /// never holes — and never a 500 the writer could have served.
    Replica {
        tx: history_reads::ReaderTx,
        writer: PgPool,
    },
    /// The writer pool (cheap clone; Arc-backed).
    Writer(PgPool),
}

impl ReadSession {
    /// Query events on this session (see [`Db::query_events`]).
    ///
    /// If the proved replica transaction fails mid-request, the session
    /// permanently degrades to the writer and the query is re-run there.
    /// Exception: a statement cancelled by `statement_timeout` (57014) is
    /// returned as-is, since the writer would run the same slow statement.
    /// The writer is always at or ahead of any replica replay position, so
    /// the degraded follow-up can only observe *more* than the proof-time
    /// snapshot, never less — fresher aux rows, the same failure semantics
    /// as a request that routed to the writer to begin with.
    #[datastore_span(
        name = "read_session_query_events",
        system = "postgresql",
        shape = crate::query_shape::EventQueryShape(q)
    )]
    pub async fn query_events(&mut self, q: &EventQuery) -> Result<Vec<StoredEvent>> {
        let degraded = match &mut self.inner {
            ReadSessionInner::Replica { tx, writer } => {
                crate::datastore_span::set_route(DbPoolRole::Reader, "replica", "session");
                match event::query_events_on(tx, q, event::ReadDeadline::Session).await {
                    Ok(rows) => return Ok(rows),
                    // Surface a cancel instead of re-running it on the writer; see
                    // `DbError::is_statement_cancelled` for the trade-off.
                    Err(e) if e.is_statement_cancelled() => {
                        crate::datastore_span::set_route(
                            DbPoolRole::Reader,
                            "replica",
                            "statement_cancelled",
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        crate::datastore_span::set_route(
                            DbPoolRole::Writer,
                            "writer",
                            "replica_error",
                        );
                        tracing::warn!(
                            error_kind = %e.kind(),
                            "replica session query failed mid-request; degrading to writer"
                        );
                        // Deliberately not a `buzz_db_route_decision` event:
                        // the page's route was already recorded, and the
                        // offload metric must stay one-event-per-request.
                        metrics::counter!("buzz_db_read_session_degraded").increment(1);
                        writer.clone()
                    }
                }
            }
            ReadSessionInner::Writer(pool) => return event::query_events(pool, q).await,
        };
        // Replacing the inner drops the replica transaction (rolling it
        // back and returning the reader connection to its pool).
        self.inner = ReadSessionInner::Writer(degraded.clone());
        event::query_events(&degraded, q).await
    }

    /// Whether this session is a proved replica connection (observability).
    pub fn is_replica(&self) -> bool {
        matches!(self.inner, ReadSessionInner::Replica { .. })
    }
}

/// Where one routed read is served (see [`Db::route_read`]).
pub(crate) enum RouteDecision {
    /// A reader request transaction whose first-statement heartbeat
    /// observation proved this fence entry — the page runs inside it. The
    /// `&'static str` is the metric reason (`covered`/`fresh`); the caller
    /// records the route only once the page is actually served from the
    /// replica, so a post-verification writer re-run or a mid-query replica
    /// failure emits exactly one `buzz_db_route_decision` event per request
    /// (the offload percentage is read straight off `decision="replica"`).
    ///
    /// A history read's transaction carries its [`history_reads`] permit, so
    /// the permit is released when the transaction is dropped.
    Replica(
        history_reads::ReaderTx,
        replica_fence::TokenEntry,
        &'static str,
    ),
    /// Fail closed: serve from the writer pool (already recorded).
    Writer,
}

/// The ONLY place [`route_proof::ChannelScoped`] can be constructed. A
/// crate-root tuple struct would be mintable via `ChannelScoped(())` from
/// every descendant module — tuple-struct field privacy is module-scoped —
/// so the token lives in its own module and E0423 enforces the invariant.
pub(crate) mod route_proof {
    use buzz_core::CommunityId;
    use uuid::Uuid;

    /// Proof that a query/page can only return rows with a real channel —
    /// `channel_id` neither NULL nor [`HOME_CHANNEL_ID`](crate::HOME_CHANNEL_ID)
    /// — the domain of the application floor check (see [`replica_fence`]).
    /// A home row is channel-less and skips that check, so a pin on the home
    /// id is no proof. `channel_ids` (retains channel-NULL rows) and
    /// `global_only = false` are explicitly NOT proofs.
    ///
    /// Each constructor keys off *how* its path proves channel-bearing-ness:
    /// a pinned query filter, a bare `Uuid` argument, or a `NOT NULL` column
    /// reached through an inner join. Do not add a universal constructor
    /// callers reshape their inputs to fit, and never fabricate a throwaway
    /// `EventQuery` purely to mint a token — the proof must be the SQL's
    /// shape, not "someone assembled a struct".
    #[derive(Clone, Copy)]
    pub(crate) struct ChannelScoped {
        community_id: CommunityId,
        channel_id: Option<Uuid>,
    }

    impl ChannelScoped {
        /// Constructor 1: the query pins a single channel
        /// (`EventQuery.channel_id = Some(_)`, compiled to a
        /// `channel_id = $n` predicate). This proof covers BOTH query
        /// builders — the SELECT builder (`event::query_events_on`) and the
        /// COUNT builder (`event::count_events`) pin identically; if the
        /// two ever drift, this comment is a lie and the routed COUNT seam
        /// is unsound.
        /// Sound under conjunction: any additional clause (e.g.
        /// `channel_ids`, which alone retains channel-NULL rows) is ANDed,
        /// and `channel_id = <uuid>` never matches NULL — the pin strictly
        /// narrows and cannot be widened back out to global rows.
        pub(crate) fn from_pinned_channel(q: &crate::event::EventQuery) -> Option<Self> {
            q.channel_id
                .filter(|channel| *channel != crate::HOME_CHANNEL_ID)
                .map(|channel_id| ChannelScoped {
                    community_id: q.community_id,
                    channel_id: Some(channel_id),
                })
        }

        /// Constructor 2 (thread pages): the page is an inner JOIN from
        /// `thread_metadata` to `events`, and `thread_metadata.channel_id`
        /// is `UUID NOT NULL` — every writer that creates a row passes a
        /// concrete channel (`ThreadMetadataParams.channel_id: Uuid`,
        /// non-Option). Channel-bearing by construction of the join, not by
        /// query predicate; when the caller also binds a specific channel,
        /// `channel_id` scopes the channel-import pin check to that channel
        /// rather than the entire community.
        pub(crate) fn from_thread_metadata_join(
            community_id: CommunityId,
            channel_id: Option<Uuid>,
        ) -> Self {
            ChannelScoped {
                community_id,
                channel_id,
            }
        }

        /// Constructor 3 (channel windows): the channel arrives as a bare
        /// `Uuid` argument and the SQL binds it unconditionally
        /// (`e.channel_id = $2` in `get_channel_window_on`); every served
        /// row is channel-bearing. No `EventQuery` exists on this path.
        pub(crate) fn from_channel_id(community_id: CommunityId, channel_id: Uuid) -> Option<Self> {
            (channel_id != crate::HOME_CHANNEL_ID).then_some(ChannelScoped {
                community_id,
                channel_id: Some(channel_id),
            })
        }

        /// The community this covered read belongs to.
        pub(crate) fn community_id(self) -> CommunityId {
            self.community_id
        }

        /// The specific channel pinned by this proof, if known ahead of the query.
        pub(crate) fn channel_id(self) -> Option<Uuid> {
            self.channel_id
        }
    }
}
pub(crate) use route_proof::ChannelScoped;

/// Pauses between proofs of a live-history reader session that has not yet
/// replayed the heartbeat it needs (see [`Db::route_live_history`]); the
/// length is the attempt cap.
const LIVE_HISTORY_RETRY_BACKOFF: [Duration; 4] = [
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(160),
];

/// Slack past two probe intervals for a live-history read: the beat's commit
/// round trip and its replay on the reader.
const LIVE_HISTORY_GRACE: Duration = Duration::from_millis(250);

/// Where [`Db::route_live_history`] sends a read.
pub(crate) enum LiveHistoryRoute {
    /// No replica routing is configured: the writer, as for every read.
    Writer,
    /// A reader transaction proved to have replayed a heartbeat sent after
    /// the live confirm, carrying its history permit.
    Replica(history_reads::ReaderTx),
}

/// The predicate one routed read must satisfy (see [`Db::route_read`]).
///
/// Discipline: no `Default`, no `Deserialize`, stays non-`pub` — any of
/// those re-opens the [`ChannelScoped`] mint.
pub(crate) enum RoutePredicate {
    /// Bounded staleness: the proved entry must be within the configured
    /// read budget `B` (default off). Bounds TIME — the page misses at most
    /// the freshest `B` of writes. Sound for ANY query shape, including
    /// global (channel-NULL) rows: it relies only on heartbeat commit order,
    /// not the floor check.
    Bounded,
    /// Completeness: the proved wall must cover the page's upper bound.
    /// Bounds CONTENT — every row at/below `upper` is present, meaningful
    /// even when the cursor is hours old, where `B`-freshness says nothing.
    /// Sound ONLY on the application floor's domain (channel-bearing rows), hence
    /// the proof token. Per-channel historical imports (`store/channel_import.rs`)
    /// deliberately bypass the `created_at` floor for backdated history; covered
    /// reads stay sound because [`ReplicaFence::is_channel_import_pinned`] pins
    /// importing channels (and recently ended imports until the reader proves a
    /// post-completion writer heartbeat) to the writer in memory with zero extra
    /// per-read queries. `upper` is non-optional: the no-upper-bound
    /// post-verifying case is [`RoutePredicate::CoveredPostVerified`].
    ///
    /// Bounds INSERT-completeness only — "no missing rows", not "no extra
    /// rows". Soft deletes are `UPDATE .. SET deleted_at` commits outside
    /// the floor check and never touch `created_at`, so a covered page can
    /// briefly serve a row the writer already excludes; deletion visibility
    /// is bounded by replication lag under `FENCE_STALENESS` (30s), not by
    /// `upper` or `B`. Do not extend the covered arm to a surface that
    /// cannot absorb extra rows (this is why the routed COUNT seam is
    /// bounded-only).
    Covered {
        upper: DateTime<Utc>,
        /// Never read — the field exists so constructing this variant
        /// requires minting the token through `route_proof`.
        #[allow(dead_code)]
        proof: ChannelScoped,
    },
    /// Forward-walking thread pages: no upper bound is derivable from the
    /// cursor; the caller post-verifies the served rows against the proved
    /// wall (full page + tail at/below the wall, else re-run on the writer).
    /// Only the thread path constructs this — a general routed caller does
    /// no post-verification and must never self-certify.
    CoveredPostVerified {
        #[allow(dead_code)]
        proof: ChannelScoped,
    },
    /// Either arm admits, covered tried first (it has no budget dependence).
    /// For general routed reads that are channel-pinned AND carry an
    /// `until` upper bound.
    BoundedOrCovered {
        upper: DateTime<Utc>,
        /// Never read — see [`RoutePredicate::Covered::proof`].
        #[allow(dead_code)]
        proof: ChannelScoped,
    },
}

impl RoutePredicate {
    /// A channel-window request: cursor pages are covered-only — for deep
    /// keyset pages only coverage answers "have all rows below the cursor
    /// replayed?" — and a head fetch is bounded. The channel id is the
    /// bare-`Uuid` proof that the window SQL pins a channel.
    pub(crate) fn from_channel_cursor(
        community_id: CommunityId,
        channel_id: Uuid,
        cursor: &Option<(DateTime<Utc>, Vec<u8>)>,
    ) -> Self {
        match (
            cursor,
            ChannelScoped::from_channel_id(community_id, channel_id),
        ) {
            (Some((ts, _)), Some(proof)) => RoutePredicate::Covered { upper: *ts, proof },
            _ => RoutePredicate::Bounded,
        }
    }

    /// General entry point for the routed query seams: derives the strongest
    /// sound predicate from the query shape. Never produces a covered arm
    /// without both a channel-scope proof AND a real upper bound.
    ///
    /// `routing_enabled` is whether `BUZZ_REPLICA_READ_MAX_AGE_MS` is set
    /// (non-zero). When it is NOT, this returns `Bounded` — which the zero
    /// budget then fails closed — so the new seams are genuinely dark at
    /// the deploy default even for channel-pinned queries carrying `until`.
    /// Without this gate, `BoundedOrCovered` would take the covered arm
    /// (which has no budget dependence) and route on day one with no env
    /// var set and no kill switch short of removing the replica URL
    /// (Dawn's covered-at-zero-budget catch). The pre-existing cursor
    /// paths (`Covered`/`CoveredPostVerified` from channel windows and
    /// thread pages) intentionally still route at B=0 — status quo,
    /// unchanged.
    pub(crate) fn for_query(q: &event::EventQuery, routing_enabled: bool) -> Self {
        if !routing_enabled {
            return RoutePredicate::Bounded;
        }
        match (ChannelScoped::from_pinned_channel(q), q.until) {
            (Some(proof), Some(upper)) => RoutePredicate::BoundedOrCovered { upper, proof },
            _ => RoutePredicate::Bounded,
        }
    }
}

/// Map the configured read budget (`BUZZ_REPLICA_READ_MAX_AGE_MS`) to the
/// runtime gate: `0` disables bounded-staleness routing; anything above the
/// fence staleness gate is clamped to it (an entry older than the staleness
/// gate never routes anyway, so a larger budget would only misrepresent the
/// config).
fn read_budget_from_ms(ms: u64) -> Option<Duration> {
    match ms {
        0 => None,
        ms => Some(Duration::from_millis(ms).min(replica_fence::FENCE_STALENESS)),
    }
}

/// Outcome of one reader-pool warm pass (see [`Db::warm_read_pool`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReaderWarmReport {
    /// Connections the pass aimed to hold: the pool's ceiling.
    target: u32,
    /// Connections held at the end of the pass, then released back to idle:
    /// the ones it dialed plus any idle floor connections it reused.
    held: u32,
    /// Acquires that errored or timed out.
    failed: u32,
}

/// Which database a session reached and its read-only session settings,
/// from [`Db::session_identity`].
///
/// The read-only flags are session settings. They do not show what the role
/// is allowed to write.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionIdentity {
    /// `current_database()`.
    pub database: String,
    /// `current_user`.
    pub user: String,
    /// `current_schema()`.
    pub schema: String,
    /// Whether new transactions on the session start read-only.
    pub default_transaction_read_only: bool,
    /// Whether the session's current transaction is read-only.
    pub transaction_read_only: bool,
}

impl SessionIdentity {
    /// Whether both read-only settings are on: new transactions start
    /// read-only, and so does the current one.
    pub fn is_read_only(&self) -> bool {
        self.default_transaction_read_only && self.transaction_read_only
    }
}

/// Snapshot of Postgres connection pool utilisation.
#[derive(Debug, Clone, Copy)]
pub struct DbPoolStats {
    /// Total connections currently in the pool (idle + active).
    pub size: u32,
    /// Connections available for immediate reuse.
    pub idle: u32,
    /// Pool ceiling — the `max_connections` value set at construction.
    pub max: u32,
}

impl DbPoolStats {
    /// Read a utilization snapshot from a physical SQLx pool handle.
    pub fn from_pool(pool: &sqlx::PgPool) -> Self {
        Self {
            size: pool.size(),
            idle: pool.num_idle() as u32,
            max: pool.options().get_max_connections(),
        }
    }

    /// Connections currently checked out from the pool.
    pub const fn active(self) -> u32 {
        self.size.saturating_sub(self.idle)
    }
}

/// Physical role of a Postgres connection pool owned by the relay.
///
/// This vocabulary is intentionally closed so metrics labels remain bounded.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DbPoolRole {
    /// Primary pool used for authoritative writes and consistency-sensitive reads.
    Writer,
    /// Optional read-replica pool used for eligible lag-tolerant reads.
    Reader,
    /// Optional independent pool used by the hash-chain audit service.
    Audit,
    /// Independent pool used for Postgres full-text search queries.
    Search,
    /// Optional primary pool for searches requiring current Git authorization.
    SearchPrimary,
    /// Optional writer pool the OpenSearch indexer uses while it holds the
    /// indexer lease (see [`crate::SearchIndexerPool`]).
    SearchIndexer,
}

impl DbPoolRole {
    /// Every physical pool role, in stable metrics-contract order.
    pub const ALL: [Self; 6] = [
        Self::Writer,
        Self::Reader,
        Self::Audit,
        Self::Search,
        Self::SearchPrimary,
        Self::SearchIndexer,
    ];

    /// Stable low-cardinality metrics label for this role.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Writer => "writer",
            Self::Reader => "reader",
            Self::Audit => "audit",
            Self::Search => "search",
            Self::SearchPrimary => "search_primary",
            Self::SearchIndexer => "search_indexer",
        }
    }
}

/// Bounded outcome of the Postgres portion of a relay readiness check.
///
/// The variants deliberately separate waiting for a pooled connection from
/// executing the health query. Callers may safely use the variant names as
/// low-cardinality metric labels; detailed SQLx errors remain in logs rather
/// than becoming labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbReadinessOutcome {
    /// A writer-pool connection was acquired and `SELECT 1` succeeded.
    Success,
    /// No writer-pool connection became available before the readiness deadline.
    PoolTimeout,
    /// The writer pool returned a non-timeout acquisition error.
    PoolError,
    /// A connection was acquired, but `SELECT 1` exceeded the readiness deadline.
    QueryTimeout,
    /// A connection was acquired, but `SELECT 1` returned an error.
    QueryError,
}

/// Configuration for the Postgres connection pool.
#[derive(Debug, Clone)]
pub struct DbConfig {
    /// Active communities one owner may hold. The relay reads
    /// `BUZZ_MAX_COMMUNITIES_PER_OWNER`; defaults to
    /// [`crate::relay_members::MAX_COMMUNITIES_PER_OWNER`].
    pub max_communities_per_owner: i64,
    /// Enable push producers on every writer connection. Defaults to false.
    /// Relay startup copies `BUZZ_PUSH_ENABLED`; auxiliary writers stay off.
    pub push_enabled: bool,
    /// The relay's deployment-wide membership requirement. Defaults to false.
    /// Relay startup copies `BUZZ_REQUIRE_RELAY_MEMBERSHIP`. Every writer
    /// session carries it as `buzz.require_relay_membership`, which agent
    /// placement reads.
    pub require_relay_membership: bool,
    /// Require the owner's allowlist entry when a group places its agent.
    pub pubkey_allowlist_enabled: bool,
    /// Also enforce shadow NIP-FI disconnects for deferred agent placement.
    pub nip_fi_accept_shadow_disconnects: bool,
    /// NIP-FI policy for delegated membership writes. Defaults to Off.
    /// Relay startup copies its mode and rollout percentage here.
    pub nip_fi_community_policy: CommunityPolicy,
    /// Postgres connection URL (usually sourced from `DATABASE_URL`).
    pub database_url: String,
    /// Optional read-replica connection URL (usually sourced from
    /// `READ_DATABASE_URL`, e.g. an Aurora `cluster-ro-` endpoint). `None`
    /// disables replica routing: [`Db::read`] falls back to the writer pool.
    pub read_database_url: Option<String>,
    /// Maximum number of connections in the pool.
    pub max_connections: u32,
    /// Maximum connections in the read-replica pool (env
    /// `BUZZ_DB_READ_POOL_SIZE`). `None` inherits [`Self::max_connections`].
    pub read_max_connections: Option<u32>,
    /// Maximum connections in the dedicated primary search pool when a
    /// replica is configured. The relay reads BUZZ_DB_PRIMARY_SEARCH_POOL_SIZE.
    pub primary_search_max_connections: u32,
    /// Minimum number of idle connections to maintain.
    pub min_connections: u32,
    /// Warm floor of the read-replica pool (env `BUZZ_DB_READ_POOL_MIN`).
    /// `None` keeps one fifth of the reader ceiling (see
    /// [`Db::reader_min_connections`]). Clamped to the reader ceiling.
    pub read_min_connections: Option<u32>,
    /// Seconds to wait when acquiring a connection before timing out.
    pub acquire_timeout_secs: u64,
    /// Maximum connection lifetime in seconds before recycling (env
    /// `BUZZ_DB_MAX_LIFETIME_SECS`). Writer and reader connections older
    /// than this are recycled on release or at the next reaper pass; sqlx
    /// does not check age on idle checkout, so an older connection can still
    /// start a request. See [`Self::max_lifetime_jitter_secs`].
    pub max_lifetime_secs: u64,
    /// Width in seconds of the window before [`Self::max_lifetime_secs`] in
    /// which writer and reader connections retire (env
    /// `BUZZ_DB_MAX_LIFETIME_JITTER_SECS`). Each connection retires the first
    /// time it is released after its own point in the window, so connections
    /// opened together in a burst do not all close in the same moment. It
    /// does not schedule replacements. `0` retires every connection at exactly
    /// `max_lifetime_secs`. Clamped to `max_lifetime_secs`.
    pub max_lifetime_jitter_secs: u64,
    /// Seconds a connection may sit idle before being closed.
    pub idle_timeout_secs: u64,
    /// Replica read budget `B` in milliseconds (bounded arm, env
    /// `BUZZ_REPLICA_READ_MAX_AGE_MS`). `0` disables bounded-staleness
    /// routing — the rollout default. Values above
    /// [`replica_fence::FENCE_STALENESS`] are clamped to it: an entry older
    /// than the staleness gate never routes anyway, so a larger budget
    /// would only misrepresent the config.
    pub replica_read_max_age_ms: u64,
    /// Replica fence heartbeat interval in milliseconds (env
    /// `BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS`). `0` selects
    /// [`replica_fence::DEFAULT_PROBE_INTERVAL`]; other values are clamped
    /// to [`replica_fence::MIN_PROBE_INTERVAL`]..=
    /// [`replica_fence::MAX_PROBE_INTERVAL`]. Only used when a read pool is
    /// configured. The bounded-read budget should be at least
    /// [`replica_fence::min_read_budget`] of this interval.
    pub replica_fence_probe_interval_ms: u64,
    /// Session `lock_timeout` in milliseconds for writer connections (env
    /// `BUZZ_DB_LOCK_TIMEOUT_MS`). `0` disables the timeout.
    pub lock_timeout_ms: u64,
    /// Session `idle_in_transaction_session_timeout` in milliseconds for
    /// writer connections (env `BUZZ_DB_IDLE_TXN_TIMEOUT_MS`). `0` disables.
    pub idle_txn_timeout_ms: u64,
    /// Session `statement_timeout` in milliseconds for writer connections
    /// (env `BUZZ_DB_STATEMENT_TIMEOUT_MS`). Defaults to
    /// [`DEFAULT_STATEMENT_TIMEOUT_MS`]. Every writer session is bounded:
    /// `0` or a value above [`MAX_STATEMENT_TIMEOUT_MS`] installs the maximum
    /// (see [`Self::effective_statement_timeout_ms`]). Migration and
    /// schema-destruction sessions lift it on their own detached connection;
    /// community-deletion inventory and purge lift it per transaction.
    pub statement_timeout_ms: u64,
    /// Whether every new writer-pool connection defaults all transactions to
    /// read-only. Intended for operator audit commands, never the relay pool.
    pub default_transaction_read_only: bool,
    /// `pool_role` label for metrics of the pool `Db::connect_writer_pool`
    /// builds from this config. Defaults to [`DbPoolRole::Writer`]; the
    /// relay's audit and search indexer pools set [`DbPoolRole::Audit`] and
    /// [`DbPoolRole::SearchIndexer`] so their connection retirements do not
    /// count as the serving writer's. Connection setup is counted under
    /// `connection_observability::setup_role` of it.
    pub writer_pool_role: DbPoolRole,
}

impl Default for DbConfig {
    /// Sized for a single relay pod against PG max_connections=100.
    /// Staging measured 51 idle + 1 active out of 50 — most connections sat unused.
    /// At 20 main + 5 audit = 25/pod, four relay pods fit within the PG limit.
    fn default() -> Self {
        Self {
            max_communities_per_owner: crate::relay_members::MAX_COMMUNITIES_PER_OWNER,
            push_enabled: false,
            require_relay_membership: false,
            pubkey_allowlist_enabled: false,
            nip_fi_accept_shadow_disconnects: false,
            nip_fi_community_policy: CommunityPolicy::default(),
            database_url: "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string(), // sadscan:disable np.postgres.1
            read_database_url: None,
            max_connections: 20,
            read_max_connections: None,
            primary_search_max_connections: 2,
            min_connections: 2,
            read_min_connections: None,
            acquire_timeout_secs: 3,
            max_lifetime_secs: 300,
            max_lifetime_jitter_secs: 60,
            idle_timeout_secs: 600,
            replica_read_max_age_ms: 0,
            replica_fence_probe_interval_ms: 0,
            lock_timeout_ms: DEFAULT_LOCK_TIMEOUT_MS,
            idle_txn_timeout_ms: DEFAULT_IDLE_TXN_TIMEOUT_MS,
            statement_timeout_ms: DEFAULT_STATEMENT_TIMEOUT_MS,
            default_transaction_read_only: false,
            writer_pool_role: DbPoolRole::Writer,
        }
    }
}

/// Default writer `lock_timeout` in milliseconds.
pub const DEFAULT_LOCK_TIMEOUT_MS: u64 = 5_000;

/// Default writer `idle_in_transaction_session_timeout` in milliseconds.
pub const DEFAULT_IDLE_TXN_TIMEOUT_MS: u64 = 60_000;

/// Default writer session `statement_timeout` in milliseconds (2 minutes).
/// Generic event reads tighten it further to
/// [`crate::event::READ_STATEMENT_TIMEOUT`] per statement.
pub const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 120_000;

/// Upper bound on any writer session `statement_timeout`, in milliseconds
/// (5 minutes). Configuration cannot disable or exceed it.
pub const MAX_STATEMENT_TIMEOUT_MS: u64 = 300_000;

impl DbConfig {
    /// The writer session `statement_timeout` actually installed: the
    /// configured value, with `0` (disabled) and anything above
    /// [`MAX_STATEMENT_TIMEOUT_MS`] clamped to the maximum.
    pub fn effective_statement_timeout_ms(&self) -> u64 {
        match self.statement_timeout_ms {
            0 => MAX_STATEMENT_TIMEOUT_MS,
            ms => ms.min(MAX_STATEMENT_TIMEOUT_MS),
        }
    }

    /// Writer and reader retirement policy from [`Self::max_lifetime_secs`]
    /// and [`Self::max_lifetime_jitter_secs`].
    fn connection_lifetime(&self) -> connection_lifetime::ConnectionLifetime {
        connection_lifetime::ConnectionLifetime::new(
            self.max_lifetime_secs,
            self.max_lifetime_jitter_secs,
        )
    }

    /// Overlay writer session timeouts from the shared `BUZZ_DB_*_TIMEOUT_MS`
    /// environment variables. Missing or invalid values retain the existing
    /// configuration; explicit zeroes pass through to disable the lock and
    /// idle timeouts, while the statement timeout is still clamped at connect
    /// time (see [`Self::effective_statement_timeout_ms`]).
    ///
    /// This belongs in `buzz-db` so relay, admin, deletion, and audit writers
    /// share one policy. The separately deployed push gateway owns its own
    /// database and session policy.
    pub fn with_session_timeouts_from_env(self) -> Self {
        self.with_session_timeouts(|key| std::env::var(key).ok())
    }

    /// [`Self::with_session_timeouts_from_env`] over `var`, which returns a
    /// variable's value when set.
    pub fn with_session_timeouts(mut self, var: impl Fn(&str) -> Option<String>) -> Self {
        let parse = |key: &str| var(key).and_then(|value| value.parse::<u64>().ok());

        if let Some(value) = parse("BUZZ_DB_LOCK_TIMEOUT_MS") {
            self.lock_timeout_ms = value;
        }
        if let Some(value) = parse("BUZZ_DB_IDLE_TXN_TIMEOUT_MS") {
            self.idle_txn_timeout_ms = value;
        }
        if let Some(value) = parse("BUZZ_DB_STATEMENT_TIMEOUT_MS") {
            self.statement_timeout_ms = value;
        }
        self
    }
}

impl Db {
    /// Creates a new `Db` by connecting a Postgres pool with the given config.
    ///
    /// When `config.read_database_url` is set, a second pool with the same
    /// sizing is connected to it for lag-tolerant reads (see [`Db::read`]).
    ///
    pub async fn new(config: &DbConfig) -> Result<Self> {
        let pool = Self::connect_writer_pool(config).await?;
        let read_max_connections = config
            .read_max_connections
            .unwrap_or(config.max_connections);
        let read_pool = match &config.read_database_url {
            Some(url) => Some(Self::connect_read_pool(config, url, read_max_connections)?),
            None => None,
        };
        let replica_read_max_age = read_budget_from_ms(config.replica_read_max_age_ms);
        let fence_probe_interval =
            replica_fence::probe_interval_from_ms(config.replica_fence_probe_interval_ms);
        let min_read_budget = replica_fence::min_read_budget(fence_probe_interval);
        if let Some(budget) = replica_read_max_age.filter(|b| *b < min_read_budget) {
            tracing::warn!(
                budget_ms = budget.as_millis() as u64,
                probe_interval_ms = fence_probe_interval.as_millis() as u64,
                recommended_min_ms = min_read_budget.as_millis() as u64,
                "BUZZ_REPLICA_READ_MAX_AGE_MS cannot absorb one fence heartbeat that waits out \
                 its lock timeout; bounded replica reads will spill to the writer whenever \
                 a beat is late"
            );
        }
        let push_enqueue = config
            .push_enabled
            .then(|| push_enqueue::PushEnqueue::new(&pool));
        Ok(Self {
            media_authorization_slots: media_authorization_slots(&pool),
            strong_reads: strong_reads_gate(&pool),
            host_policy_pool: crate::community_auth::connect_host_policy_pool(&pool),
            push_enqueue,
            pool,
            max_connections: config.max_connections,
            max_communities_per_owner: config.max_communities_per_owner,
            nip_fi_community_policy: config.nip_fi_community_policy,
            read_pool,
            read_max_connections,
            fence: std::sync::Arc::new(replica_fence::ReplicaFence::new()),
            replica_read_max_age,
            fence_probe_interval,
            reader_aurora_identity: std::sync::Arc::new(std::sync::OnceLock::new()),
            history_reads: history_reads::gate_for_read_pool(read_max_connections),
        })
    }

    /// Connect the writer pool with all session-level safety premises.
    ///
    /// SQLx stores one `after_connect` hook, so session timeouts and the
    /// transaction isolation assertion must remain in this single closure.
    /// Additional writer pools, including the relay audit pool, must use this
    /// constructor (or [`Db::connect_lazy_writer_pool`], as the search
    /// indexer pool does) so they inherit the timeout and isolation
    /// policy installed by [`Db::new`].
    ///
    /// Three small side pools deliberately do not, so serving-pool
    /// saturation cannot delay their work. None inserts into `events`, so
    /// none needs the app-side floor check, and each installs
    /// its own shorter timeouts so it fails fast instead of queueing:
    /// - [`replica_fence::connect_probe_pool`]: the fence probe takes the
    ///   floor lock itself (exclusive) and writes only `replica_heartbeat`.
    /// - the push-enqueue pool (`push_enqueue::PushEnqueue::new`): it writes
    ///   only `push_match_queue`, and is lazy so relay startup never depends
    ///   on push.
    /// - the host-policy pool
    ///   ([`crate::community_auth::connect_host_policy_pool`]): it serves
    ///   only the lease fill every request depends on, and only reads.
    ///
    /// New pools follow the rule above unless they have a reason as specific
    /// as these.
    pub(crate) async fn connect_writer_pool(config: &DbConfig) -> Result<PgPool> {
        use connection_observability::{
            classify_pool_outcome, DbConnectionStep, DbConnectionStepAttempt,
        };

        let options = Self::writer_pool_options(config);
        let pool_attempt =
            DbConnectionStepAttempt::start(DbPoolRole::Writer, DbConnectionStep::WriterPool);
        match options.connect(&config.database_url).await {
            Ok(pool) => {
                pool_attempt.succeed();
                Ok(pool)
            }
            Err(error) => {
                let outcome = classify_pool_outcome(&error);
                if outcome == connection_observability::DbConnectionOutcome::TimedOut {
                    pool_attempt.time_out();
                } else {
                    pool_attempt.fail();
                }
                Err(error.into())
            }
        }
    }

    /// [`Db::connect_writer_pool`] without dialing: the pool opens its first
    /// connection on its first acquire. With `min_connections` 0, a pool
    /// that is never used never connects.
    pub(crate) fn connect_lazy_writer_pool(config: &DbConfig) -> Result<PgPool> {
        Ok(Self::writer_pool_options(config).connect_lazy(&config.database_url)?)
    }

    /// The writer pool options shared by [`Db::connect_writer_pool`] and
    /// [`Db::connect_lazy_writer_pool`], with their single session hook.
    fn writer_pool_options(config: &DbConfig) -> PgPoolOptions {
        use connection_observability::{
            record_milestone, DbConnectionStep, DbConnectionStepAttempt,
        };

        let push_enabled = config.push_enabled;
        let require_relay_membership = config.require_relay_membership;
        let pubkey_allowlist_enabled = config.pubkey_allowlist_enabled;
        let nip_fi_accept_shadow_disconnects = config.nip_fi_accept_shadow_disconnects;
        let lock_timeout_ms = config.lock_timeout_ms;
        let idle_txn_timeout_ms = config.idle_txn_timeout_ms;
        let statement_timeout_ms = config.effective_statement_timeout_ms();
        if statement_timeout_ms != config.statement_timeout_ms {
            tracing::warn!(
                configured_ms = config.statement_timeout_ms,
                installed_ms = statement_timeout_ms,
                "writer statement_timeout cannot be disabled or exceed the maximum; \
                 installing the maximum (BUZZ_DB_STATEMENT_TIMEOUT_MS)"
            );
        }
        let default_transaction_read_only = config.default_transaction_read_only;
        let lifetime = config.connection_lifetime();
        let pool_role = config.writer_pool_role;
        let setup_role = connection_observability::setup_role(pool_role);
        PgPoolOptions::new()
            .max_connections(config.max_connections)
            .min_connections(config.min_connections)
            .acquire_timeout(Duration::from_secs(config.acquire_timeout_secs))
            .max_lifetime(lifetime.max())
            .idle_timeout(Duration::from_secs(config.idle_timeout_secs))
            .after_release(move |_conn, meta| {
                let keep = !lifetime.retire_on_release(meta.age, pool_role);
                Box::pin(async move { Ok::<_, sqlx::Error>(keep) })
            })
            .after_connect(move |conn, _meta| {
                Box::pin(async move {
                    // SQLx 0.9 exposes no callback immediately before each raw
                    // physical dial. Entering `after_connect` is the truthful
                    // point at which DNS/network/TLS/authentication succeeded.
                    record_milestone(setup_role, DbConnectionStep::PhysicalConnect);

                    // `lock_timeout` fails the waiting statement; it does not
                    // cancel the holder. `idle_in_transaction_session_timeout`
                    // reaps only holders idling inside an open transaction,
                    // while actively executing holders are bounded only by
                    // `statement_timeout` (always on; see
                    // `effective_statement_timeout_ms`). Bare values are
                    // milliseconds. Migration/schema-destruction connections
                    // reset lock and statement timeouts before their intentional
                    // long wait (see `with_exclusive_schema_destruction_lock`).
                    let timeouts = DbConnectionStepAttempt::start(
                        setup_role,
                        DbConnectionStep::SessionTimeouts,
                    );
                    if let Err(error) = sqlx::query(
                        "SELECT set_config('lock_timeout', $1, false), \
                                set_config('idle_in_transaction_session_timeout', $2, false), \
                                set_config('statement_timeout', $3, false), \
                                set_config('default_transaction_read_only', $4, false), \
                                set_config('buzz.push_enabled', $5, false), \
                                set_config('buzz.push_async_enqueue', 'on', false), \
                                set_config('buzz.require_relay_membership', $6, false), \
                                set_config('buzz.pubkey_allowlist_enabled', CASE WHEN $7 THEN 'on' ELSE 'off' END, false), \
                                set_config('buzz.nip_fi_accept_shadow_disconnects', CASE WHEN $8 THEN 'on' ELSE 'off' END, false)",
                    )
                    .bind(lock_timeout_ms.to_string())
                    .bind(idle_txn_timeout_ms.to_string())
                    .bind(statement_timeout_ms.to_string())
                    .bind(if default_transaction_read_only {
                        "on"
                    } else {
                        "off"
                    })
                    .bind(if push_enabled { "on" } else { "off" })
                    .bind(if require_relay_membership { "on" } else { "off" })
                    .bind(pubkey_allowlist_enabled)
                    .bind(nip_fi_accept_shadow_disconnects)
                    .execute(&mut *conn)
                    .await
                    {
                        timeouts.fail();
                        return Err(error);
                    }
                    timeouts.succeed();

                    let isolation_step = DbConnectionStepAttempt::start(
                        setup_role,
                        DbConnectionStep::Isolation,
                    );
                    let isolation: String = match sqlx::query_scalar("SHOW transaction_isolation")
                        .fetch_one(&mut *conn)
                        .await
                    {
                        Ok(isolation) => isolation,
                        Err(error) => {
                            isolation_step.fail();
                            return Err(error);
                        }
                    };
                    if isolation != "read committed" {
                        isolation_step.fail();
                        return Err(sqlx::Error::Configuration(
                            format!(
                                "writer pool requires READ COMMITTED transaction isolation, got {isolation}"
                            )
                            .into(),
                        ));
                    }
                    isolation_step.succeed();
                    record_milestone(setup_role, DbConnectionStep::Ready);
                    Ok(())
                })
            })
    }

    /// Reader acquire timeout — deliberately far below the writer's
    /// (seconds-denominated) timeout. A miss must resolve fast: a saturated
    /// reader pool that made routed reads wait the full writer-style timeout
    /// would add dead latency during exactly the load spike the offload
    /// exists for. A miss surfaces as `writer/reader_acquire_timeout`, or as
    /// `rejected/reader_acquire_timeout` for a history read, which is not
    /// moved to the writer (see [`Db::route_read`], and
    /// [`Db::proved_reader`] for why the reason names the mechanism rather
    /// than a diagnosis).
    const READER_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(150);

    /// Client-side bound on a routed read's fence proof (Aurora capability
    /// probe, `BEGIN`, heartbeat observation) once a connection is in hand.
    /// Well above a normal round trip, so a brief reader stall waits on the
    /// reader instead of flooding the writer; finite, so a reader that stops
    /// answering without closing its sockets fails closed to the writer as
    /// `reader_proof_timeout`.
    const READER_PROOF_TIMEOUT: Duration = Duration::from_secs(1);

    /// Warm floor for a reader pool of `max_connections`: one fifth of the
    /// ceiling, at least one.
    ///
    /// The floor exists so routed reads find an established connection
    /// instead of dialing one inside [`Db::READER_ACQUIRE_TIMEOUT`]. A cold
    /// dial (TCP+TLS+SCRAM) that outlasts that budget is dropped mid-handshake
    /// (the reader logs `could not accept SSL connection: EOF detected`), the
    /// read falls back to the writer, and the next read dials again. Under a
    /// fleet-wide burst that loop turns brief reader slowness into writer pool
    /// exhaustion. The floor is per relay process, but every boot also
    /// warms the pool to its ceiling ([`Db::warm_read_pool`]) and keeps the
    /// surplus until `idle_timeout` reaps it: size the reader's
    /// `max_connections` for the ceiling times the number of relay
    /// processes, counting old and new pods that overlap in a rolling deploy.
    ///
    /// `configured` (`BUZZ_DB_READ_POOL_MIN`) replaces the fifth, still
    /// capped at the ceiling.
    fn reader_min_connections(max_connections: u32, configured: Option<u32>) -> u32 {
        configured
            .unwrap_or(max_connections / 5)
            .max(1)
            .min(max_connections)
    }

    /// Connect the read-replica pool **lazily** — no connection is
    /// attempted at construction, so a reader that is down at boot cannot
    /// crash the relay (it starts all-writer with the fence closed and
    /// recovers when the replica returns).
    ///
    /// The pool keeps a warm floor of [`Db::reader_min_connections`]. With
    /// `max_lifetime` and `idle_timeout` both set, sqlx 0.9 does not dial
    /// that floor at construction; it re-dials it in the background, outside
    /// the 150ms request budget, from its reaper and whenever a connection is
    /// closed instead of released. [`Db::spawn_read_pool_boot_ping`] fills it
    /// at boot.
    ///
    /// `test_before_acquire(false)`: the idle-connection ping runs inside the
    /// 150ms acquire budget, and a ping that overruns closes a healthy warm
    /// connection instead of returning it. The routed read's first statement
    /// (`BEGIN ... READ ONLY` in [`Db::proved_reader`]) already proves the
    /// connection and fails closed to the writer as `reader_validation_error`,
    /// and every released connection still passes the bounded release check
    /// in [`Db::read_pool_options_with`].
    ///
    /// No writer-isolation assertion: replica sessions are read-only, so the
    /// write fence that depends on READ COMMITTED is never reached here.
    ///
    /// Every replica session's `statement_timeout` is lowered to the
    /// event-read deadline ([`crate::event::READ_STATEMENT_TIMEOUT`]) unless
    /// the server/role default is already tighter, so no replica read is
    /// unbounded; per-call `SET LOCAL` caps still apply on top.
    fn connect_read_pool(config: &DbConfig, url: &str, max_connections: u32) -> Result<PgPool> {
        let options: sqlx::postgres::PgConnectOptions = url.parse()?;
        let lifetime = config.connection_lifetime();
        Ok(Self::read_pool_options_with(
            max_connections,
            Self::reader_min_connections(max_connections, config.read_min_connections),
            lifetime,
        )
        .max_lifetime(lifetime.max())
        .idle_timeout(Duration::from_secs(config.idle_timeout_secs))
        .connect_lazy_with(Self::reader_connect_options(options)))
    }

    /// Reader session options: pins `default_transaction_isolation` to
    /// `read committed` in the startup packet (no extra round trip), which
    /// overrides any database or role default. The release check in
    /// [`Db::read_pool_options_with`] relies on it: routed reads begin
    /// `REPEATABLE READ`, so a session default of `read committed` is what
    /// makes a transaction left open by a dropped `BEGIN` visible.
    pub(crate) fn reader_connect_options(
        options: sqlx::postgres::PgConnectOptions,
    ) -> sqlx::postgres::PgConnectOptions {
        options.options([("default_transaction_isolation", "read committed")])
    }

    /// Leave headroom inside SQLx's five-second whole-return deadline so this
    /// check records the reason before SQLx cancels the release future.
    const READER_RELEASE_TIMEOUT: Duration = Duration::from_secs(4);

    /// Reader pool options apart from connection lifetimes (see
    /// [`Db::connect_read_pool`]).
    ///
    /// Every checkout that goes back to the pool first passes a release
    /// check bounded by [`Db::READER_RELEASE_TIMEOUT`]. A check that times
    /// out or errors records the reason, closes the socket, and frees the
    /// slot. SQLx bounds the whole return, including its subsequent ping,
    /// so a reader that stops answering without closing cannot strand pool
    /// capacity. Its floor maintenance dials a replacement.
    ///
    /// The check also closes, rather than returns, a connection still inside
    /// a transaction. sqlx rolls back a checkout dropped while its `BEGIN`
    /// was in flight (a timed-out proof, a cancelled caller) since
    /// transact-rs/sqlx#4394, so this is a backstop: a connection that still
    /// came back inside a transaction would otherwise go back to the pool
    /// `idle in transaction`. Closing it ends the session, and the server
    /// rolls the transaction back. Routed reads only begin `REPEATABLE READ`
    /// (see [`Db::proved_reader`]) and reader sessions default to `READ
    /// COMMITTED` (see [`Db::reader_connect_options`]), so an isolation level
    /// other than the session default means a transaction is still open.
    ///
    /// A connection past its retirement point under `lifetime` closes before
    /// the check runs (see [`connection_lifetime`]).
    pub(crate) fn read_pool_options_with(
        max_connections: u32,
        min_connections: u32,
        lifetime: connection_lifetime::ConnectionLifetime,
    ) -> PgPoolOptions {
        PgPoolOptions::new()
            .max_connections(max_connections)
            .min_connections(min_connections)
            .test_before_acquire(false)
            .acquire_timeout(Self::READER_ACQUIRE_TIMEOUT)
            .after_connect(|conn, _meta| {
                Box::pin(crate::event::tighten_session_read_statement_timeout(conn))
            })
            .after_release(move |conn, meta| {
                let retire = lifetime.retire_on_release(meta.age, DbPoolRole::Reader);
                Box::pin(async move {
                    if retire {
                        return Ok(false);
                    }
                    Self::reader_release_check(conn).await
                })
            })
    }

    /// [`Db::read_pool_options_with`] with the production floor and lifetime
    /// defaults, for tests that build a reader pool by hand.
    #[cfg(test)]
    pub(crate) fn read_pool_options(max_connections: u32) -> PgPoolOptions {
        Self::read_pool_options_with(
            max_connections,
            Self::reader_min_connections(max_connections, None),
            DbConfig::default().connection_lifetime(),
        )
    }

    /// The reader pool's release check (see [`Db::read_pool_options_with`]):
    /// `Ok(true)` returns the connection to the pool; anything else closes it
    /// and counts the close in `buzz_db_reader_release_closed_total` by
    /// `reason`. A rise in `timeout` means reader sockets stopped answering.
    async fn reader_release_check(
        conn: &mut sqlx::PgConnection,
    ) -> std::result::Result<bool, sqlx::Error> {
        let outside_transaction = sqlx::query_scalar::<_, bool>(
            "SELECT pg_catalog.current_setting('transaction_isolation') \
             = pg_catalog.current_setting('default_transaction_isolation')",
        )
        .fetch_one(conn);
        let (reason, closed) =
            match tokio::time::timeout(Self::READER_RELEASE_TIMEOUT, outside_transaction).await {
                Ok(Ok(true)) => return Ok(true),
                Ok(Ok(false)) => ("open_transaction", Ok(false)),
                Ok(Err(e)) => ("error", Err(e)),
                Err(_) => (
                    "timeout",
                    Err(sqlx::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "reader release check timed out",
                    ))),
                ),
            };
        metrics::counter!("buzz_db_reader_release_closed_total", "reason" => reason).increment(1);
        closed
    }

    /// Spawn a one-shot reader reachability probe that only WARNs, then
    /// fills the reader's warm floor.
    ///
    /// The lazy pool dials nothing at construction, so without this ping a
    /// misconfigured `READ_DATABASE_URL` would be invisible until traffic
    /// arrives and quietly falls back to the writer. This ping is the only
    /// boot-time reader-down visibility; it must never gate startup or
    /// [`Db::spawn_fence_probe`].
    ///
    /// On success it closes its probe connection, which makes sqlx dial the
    /// pool up to [`Db::reader_min_connections`] in the background, so a
    /// freshly started pod does not meet its first traffic with an empty
    /// reader pool and pay every dial inside the 150ms request budget.
    /// It then warms the pool toward its ceiling ([`Db::warm_read_pool`]),
    /// still in the spawned task: a failed or partial warm only logs and
    /// never affects startup or readiness.
    /// Probe acquires that overrun that budget are retried with
    /// [`Db::READER_BOOT_PROBE_BACKOFF`].
    ///
    /// On success it also primes the Aurora identity capability cache
    /// ([`Db::reader_aurora_identity`]) on the connection it already holds,
    /// so the first routed read doesn't spend a second acquire (up to
    /// another [`Db::READER_ACQUIRE_TIMEOUT`]) inside
    /// [`Db::reader_aurora_capability_on`]. Prime failure is fine: the routed
    /// path re-probes on the connection it already holds, so a failed prime
    /// costs a round trip rather than a second acquire budget.
    pub fn spawn_read_pool_boot_ping(&self) {
        let Some(read_pool) = self.read_pool.clone() else {
            return;
        };
        let aurora_identity = self.reader_aurora_identity.clone();
        tokio::spawn(Self::read_pool_boot_ping_then_warm(
            read_pool,
            aurora_identity,
        ));
    }

    /// Connections each warm wave dials at once. Small enough that a pod
    /// starting alongside its peers does not stampede the reader with
    /// simultaneous TCP+TLS+SCRAM handshakes (a stampede is what pushes a
    /// dial past [`Db::READER_ACQUIRE_TIMEOUT`]), large enough that a full
    /// pool is warm within a handful of dial times. sqlx's floor maintenance,
    /// triggered by the boot ping, dials alongside the first wave, so a
    /// booting pod can have up to the floor plus this many dials in flight.
    const READER_WARM_CONCURRENCY: u32 = 5;

    /// Connections the next warm wave should open: the remaining shortfall,
    /// at most [`Db::READER_WARM_CONCURRENCY`].
    fn reader_warm_wave_size(target: u32, held: u32) -> u32 {
        target
            .saturating_sub(held)
            .min(Self::READER_WARM_CONCURRENCY)
    }

    /// The boot ping, then (only if the reader answered) a warm pass.
    ///
    /// Returns `None` when the ping found the reader unreachable: warming a
    /// pool whose reader is down would only add abandoned dials.
    async fn read_pool_boot_ping_then_warm(
        read_pool: PgPool,
        aurora_identity: std::sync::Arc<std::sync::OnceLock<bool>>,
    ) -> Option<ReaderWarmReport> {
        if !Self::read_pool_boot_ping_once(read_pool.clone(), aurora_identity).await {
            return None;
        }
        let started = std::time::Instant::now();
        let report = Self::warm_read_pool(&read_pool).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if report.held < report.target {
            tracing::warn!(
                ceiling = report.target,
                held = report.held,
                failed = report.failed,
                elapsed_ms,
                "read pool warm-up holds fewer connections than its ceiling; \
                 the rest dial on demand (warm-up is best effort)"
            );
        } else {
            tracing::info!(
                ceiling = report.target,
                held = report.held,
                failed = report.failed,
                elapsed_ms,
                "read pool warmed to its ceiling"
            );
        }
        Some(report)
    }

    /// Open the reader pool toward its ceiling, once, then release every
    /// connection back to the pool idle.
    ///
    /// Why: the boot ping leaves only the warm floor
    /// ([`Db::reader_min_connections`]). A pod that meets a reconnect burst
    /// with that floor dials the rest inside [`Db::READER_ACQUIRE_TIMEOUT`],
    /// overruns it, and serves the read from the writer. Warming moves those
    /// dials off the request path. sqlx's idle reaper closes the surplus
    /// after `idle_timeout`, back down to the floor, so no reaping logic
    /// lives here.
    ///
    /// Connections are held until the pass ends (an acquire from a pool
    /// with an idle connection reuses it instead of dialing) and dropped
    /// rather than `close_on_drop`ped, so they return idle. Bounded: a
    /// single pass of bounded waves of [`Db::READER_WARM_CONCURRENCY`]
    /// dials (see [`Db::warm_toward`]), each acquire bounded by the pool's
    /// own acquire timeout ([`Db::READER_ACQUIRE_TIMEOUT`]). sqlx counts the
    /// dial inside that timeout, so a dial slower than the request budget is
    /// dropped and counts as a failed acquire, exactly as it would on the
    /// request path. A wave that opens nothing (the reader is down,
    /// saturated, or dialing slower than the budget) ends the pass. There is
    /// no backoff and no second pass.
    ///
    /// Uses plain `acquire`, not the instrumented reader acquire: warm
    /// misses must not inflate the `buzz_db_reader_*` acquire-timeout
    /// signal that the fallback alerts watch. The pool gauges
    /// (`buzz_db_read_pool_*`) show the result.
    ///
    /// Holding connections briefly lowers the capacity left for routed
    /// reads: until the pass ends it holds every reader connection,
    /// including the floor. The window is a few dial times, usually before
    /// the pod takes traffic. Nothing orders it before serving, though:
    /// boot-probe retries ([`Db::READER_BOOT_PROBE_BACKOFF`]) can push it
    /// past the listener bind, so it can briefly overlap traffic. A routed
    /// read that misses in it falls back to the writer, as it would on any
    /// exhausted pool.
    async fn warm_read_pool(read_pool: &PgPool) -> ReaderWarmReport {
        let target = read_pool.options().get_max_connections();
        let (held, failed) =
            Self::warm_toward(target, || async { read_pool.acquire().await.ok() }).await;
        let report = ReaderWarmReport {
            target,
            held: held.len() as u32,
            failed,
        };
        // Dropping returns each connection to the pool idle (after the
        // reader release check); it does not close it.
        drop(held);
        report
    }

    /// The warm pass's loop, apart from the pool: runs `acquire` in waves of
    /// at most [`Db::READER_WARM_CONCURRENCY`] until `target` connections are
    /// held, and returns them with the number of failed acquires (`None`).
    ///
    /// Each wave tops up the remaining shortfall, so an acquire that missed
    /// its deadline in one wave is covered by the next. Bounded three ways:
    /// at most twice the waves a failure-free pass needs, so a reader that
    /// admits only some dials cannot keep the pass running; a wave that
    /// holds nothing new ends it; and no wave dials more than the shortfall.
    /// There is no sleep or backoff between waves.
    async fn warm_toward<C, F, Fut>(target: u32, mut acquire: F) -> (Vec<C>, u32)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<C>>,
    {
        let mut held = Vec::new();
        let mut failed = 0_u32;
        let max_waves = target.div_ceil(Self::READER_WARM_CONCURRENCY) * 2;
        for _ in 0..max_waves {
            let wave = Self::reader_warm_wave_size(target, held.len() as u32);
            if wave == 0 {
                break;
            }
            let held_before = held.len();
            for result in futures_util::future::join_all((0..wave).map(|_| acquire())).await {
                match result {
                    Some(conn) => held.push(conn),
                    None => failed += 1,
                }
            }
            if held.len() == held_before {
                break;
            }
        }
        (held, failed)
    }

    /// Backoff before each boot-probe retry after an acquire that overran
    /// [`Db::READER_ACQUIRE_TIMEOUT`]. Bounded and spaced out so a reader
    /// that is slow at boot sees a handful of abandoned dials per pod, not
    /// a tight retry loop; off the request path, so a slow boot dial costs
    /// a retry, not a fallback.
    const READER_BOOT_PROBE_BACKOFF: [Duration; 4] = [
        Duration::from_millis(250),
        Duration::from_millis(500),
        Duration::from_secs(1),
        Duration::from_secs(2),
    ];

    /// Returns whether the reader answered.
    async fn read_pool_boot_ping_once(
        read_pool: PgPool,
        aurora_identity: std::sync::Arc<std::sync::OnceLock<bool>>,
    ) -> bool {
        let mut backoff = Self::READER_BOOT_PROBE_BACKOFF.into_iter();
        let mut conn = loop {
            let error = match observability::acquire_reader_with_legacy_metrics(
                &read_pool,
                observability::ReaderOperation::Bootstrap,
            )
            .await
            {
                Ok(conn) => break conn,
                Err(error) => error,
            };
            match (error, backoff.next()) {
                (sqlx::Error::PoolTimedOut, Some(delay)) => tokio::time::sleep(delay).await,
                (e, _) => {
                    tracing::warn!(
                        "read replica unreachable at boot; serving all-writer until it recovers: {e}"
                    );
                    return false;
                }
            }
        };
        tracing::info!("read replica reachable at boot");
        match replica_fence::reader_supports_aurora_identity(&mut conn).await {
            Ok(supported) => {
                let _ = aurora_identity.set(supported);
            }
            Err(e) => tracing::debug!(
                error = %e,
                "aurora identity boot prime failed; first routed read will probe"
            ),
        }
        // Closing (rather than returning) the probe connection makes sqlx
        // run its `min_connections` maintenance, which dials the warm floor
        // in the background under its own 300s deadline, outside the 150ms
        // request budget, releasing each connection idle as it lands.
        conn.close_on_drop();
        true
    }

    #[cfg(test)]
    pub(crate) async fn read_pool_boot_ping_for_tests(&self) {
        let Some(read_pool) = self.read_pool.clone() else {
            return;
        };
        Self::read_pool_boot_ping_once(read_pool, self.reader_aurora_identity.clone()).await;
    }

    /// Creates a `Db` from an existing `PgPool`. Tests only: needs the
    /// `test-support` feature outside this crate.
    ///
    /// Does not start a push producer or configure sessions. Serving writers
    /// that need push must use [`Db::new`] with `push_enabled` instead.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            media_authorization_slots: media_authorization_slots(&pool),
            host_policy_pool: crate::community_auth::connect_host_policy_pool(&pool),
            push_enqueue: None,
            max_connections: pool.options().get_max_connections(),
            max_communities_per_owner: crate::relay_members::MAX_COMMUNITIES_PER_OWNER,
            nip_fi_community_policy: CommunityPolicy::default(),
            read_max_connections: pool.options().get_max_connections(),
            history_reads: history_reads::gate_for_read_pool(pool.options().get_max_connections()),
            strong_reads: strong_reads_gate(&pool),
            pool,
            read_pool: None,
            fence: std::sync::Arc::new(replica_fence::ReplicaFence::new()),
            replica_read_max_age: None,
            fence_probe_interval: replica_fence::DEFAULT_PROBE_INTERVAL,
            reader_aurora_identity: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Creates a `Db` from distinct writer and read pools. Tests only: a
    /// second database stands in for a lagged replica.
    ///
    /// The fence starts closed; tests that want cursor pages served by the
    /// fake replica must open it via
    /// [`replica_fence::ReplicaFence::force_open_for_tests`] (see
    /// [`Db::fence`]).
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_pools(pool: PgPool, read_pool: PgPool) -> Self {
        Self {
            media_authorization_slots: media_authorization_slots(&pool),
            host_policy_pool: crate::community_auth::connect_host_policy_pool(&pool),
            push_enqueue: None,
            max_connections: pool.options().get_max_connections(),
            max_communities_per_owner: crate::relay_members::MAX_COMMUNITIES_PER_OWNER,
            nip_fi_community_policy: CommunityPolicy::default(),
            read_max_connections: read_pool.options().get_max_connections(),
            strong_reads: strong_reads_gate(&pool),
            pool,
            history_reads: history_reads::gate_for_read_pool(
                read_pool.options().get_max_connections(),
            ),
            read_pool: Some(read_pool),
            fence: std::sync::Arc::new(replica_fence::ReplicaFence::new()),
            replica_read_max_age: None,
            fence_probe_interval: replica_fence::DEFAULT_PROBE_INTERVAL,
            reader_aurora_identity: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Test hook: set the head-fetch routing budget (Predicate A), which
    /// `Db::from_pools` leaves disabled.
    pub fn set_replica_read_max_age_for_tests(&mut self, budget: Option<Duration>) {
        self.replica_read_max_age = budget;
    }

    /// The freshness fence gating replica routing (see [`replica_fence`]).
    pub fn fence(&self) -> &std::sync::Arc<replica_fence::ReplicaFence> {
        &self.fence
    }

    /// Spawn the background fence probe after the migration decision.
    /// Returns `false` when no replica is configured. Probe failures keep
    /// the fence closed and cursor reads on the writer. Application floor
    /// coverage is enforced by the supported-writer contract and fleet gate.
    pub fn spawn_fence_probe(&self) -> bool {
        if self.read_pool.is_none() {
            return false;
        }
        // The probe gets its own connection so serving-pool saturation
        // cannot delay the beat (see `replica_fence::connect_probe_pool`).
        tokio::spawn(replica_fence::run_probe(
            replica_fence::connect_probe_pool(&self.pool),
            std::sync::Arc::clone(&self.fence),
            self.fence_probe_interval,
        ));
        true
    }

    /// The pool for lag-tolerant reads: the read replica when configured,
    /// otherwise the writer pool.
    ///
    /// Removed as a public escape hatch (Dawn, review of 1b0aa0dfa): the
    /// raw replica pool carries **no fence proof**, which is exactly the
    /// bug class the routed-read machinery exists to eliminate. All replica
    /// reads must go through [`Db::route_read`]-backed entry points; this
    /// remains only for the fence's own plumbing tests.
    #[cfg(test)]
    fn read(&self) -> &PgPool {
        self.read_pool.as_ref().unwrap_or(&self.pool)
    }

    /// Whether a distinct read-replica pool is configured.
    pub fn has_read_pool(&self) -> bool {
        self.read_pool.is_some()
    }

    /// The cap on concurrent subscription-history reads (see
    /// [`history_reads`]). Its ceiling is the share of the reader pool that
    /// leaves room for authorization reads; operators may lower it at runtime.
    pub fn history_read_gate(&self) -> &crate::concurrency_gate::ConcurrencyGate {
        &self.history_reads
    }

    /// The cap on concurrent writer-pinned client reads (see
    /// [`Db::query_events_strong`]). Operators may lower it at runtime.
    pub fn strong_read_gate(&self) -> &crate::concurrency_gate::ConcurrencyGate {
        &self.strong_reads
    }

    /// Check one connection out of the reader pool.
    ///
    /// A datastore span of its own, on the reader pool. A routed read that
    /// misses its reader acquire may still be served by the writer, and the
    /// operation's span then names the writer; this child keeps the typed
    /// failure (`error.type=pool_timed_out`, `db.pool.role=reader`) so reader
    /// saturation stays visible in traces.
    #[datastore_span(name = "acquire_reader", system = "postgresql", pool = "reader")]
    async fn checkout_reader(
        read_pool: &PgPool,
        operation: observability::ReaderOperation,
    ) -> sqlx::Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        observability::acquire_reader_with_legacy_metrics(read_pool, operation).await
    }

    /// Open a reader request transaction and complete the connection-local
    /// half of the fence proof: `BEGIN ISOLATION LEVEL REPEATABLE READ, READ
    /// ONLY`, then observe the heartbeat token/epoch as the transaction's
    /// **first statement** — anchoring the snapshot every follow-up
    /// statement (page, participants, aux closure) sees to exactly the
    /// snapshot the proof was taken against — and resolve it against the
    /// retained ring. Returns the open transaction together with the
    /// strongest [`replica_fence::TokenEntry`] its observation supports, or
    /// the fail-closed reason for route metrics.
    ///
    /// `REPEATABLE READ` is the strongest isolation a hot standby supports
    /// (`SERIALIZABLE` is writer-only); `READ ONLY` documents intent and
    /// rejects accidental writes. Everything but `Ok` fails closed — begin
    /// failure, missing heartbeat row (migration not yet replayed there),
    /// observation error, epoch mismatch, or a token below every retained
    /// entry all route the request to the writer.
    async fn proved_reader(
        &self,
        read_pool: &PgPool,
        operation: observability::ReaderOperation,
    ) -> std::result::Result<
        (
            sqlx::Transaction<'static, sqlx::Postgres>,
            replica_fence::TokenEntry,
        ),
        &'static str,
    > {
        // One checkout per routed read. The Aurora capability probe and the
        // read-only transaction share a single `acquire()` so the request path
        // spends exactly one READER_ACQUIRE_TIMEOUT budget. Probing through
        // `read_pool` separately would spend a second budget whenever the
        // capability is uncached — i.e. after a failed boot ping, which is
        // precisely the reader-unavailable case the bound must hold for.
        let mut conn = match Self::checkout_reader(read_pool, operation).await {
            Ok(conn) => conn,
            Err(sqlx::Error::PoolTimedOut) => {
                tracing::warn!("reader pool acquire timed out");
                return Err("reader_acquire_timeout");
            }
            Err(e) => {
                tracing::warn!(error = %e, "reader connection acquire failed");
                return Err("reader_validation_error");
            }
        };
        // The proof is the reader's first wire round trip (no pre-acquire
        // ping, see `connect_read_pool`), so it carries the liveness bound:
        // a half-open socket to a vanished reader would otherwise hang the
        // request until TCP gives up. An expired proof is simply dropped:
        // the reader pool's release check (`read_pool_options_with`) bounds how
        // long its connection holds a slot and closes it if `BEGIN` landed.
        let proof = async move {
            let aurora = self.reader_aurora_capability_on(&mut conn).await;
            let mut tx = match sqlx::Transaction::begin(
                conn,
                Some(sqlx::SqlStr::from_static(
                    "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY",
                )),
            )
            .await
            {
                Ok(tx) => tx,
                // The acquire miss gets its own reason code: the reader pool's
                // short acquire timeout (READER_ACQUIRE_TIMEOUT) makes this the
                // fast fail-closed path under load, and
                // `buzz_db_route_decision{decision="writer",reason="reader_acquire_timeout"}`
                // is the operator's alert signal for a struggling reader pool.
                //
                // The reason deliberately names the mechanism, not a diagnosis:
                // `PoolTimedOut` proves only that no connection was handed out
                // within the 150ms budget. That budget includes cold connect
                // (TCP+TLS+auth), and sqlx's `size` counts in-flight dials, so
                // this fires for slow connection establishment as well as for
                // established-connection contention — and neither `size == 0`
                // nor `size >= max` recovers the missing causal bit (in-flight
                // dials hold a size slot, and a cold burst can push
                // `active = size - idle` toward max with zero busy connections).
                // Runbook: correlate with `buzz_db_read_pool_active` / `_max`
                // and reader connection health/latency; high active suggests
                // contention, but this metric alone does not distinguish
                // contention from slow connects. Note the gauge is a coarse
                // sample (BUZZ_POOL_METRICS_INTERVAL_SECS, default 10s) while
                // the event it explains lasts ~150ms — a short burst may fall
                // between samples entirely, so absence of elevated active is
                // NOT evidence of a cold connect.
                Err(sqlx::Error::PoolTimedOut) => {
                    tracing::warn!("reader pool acquire timed out");
                    return Err("reader_acquire_timeout");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "reader transaction begin failed");
                    return Err("reader_validation_error");
                }
            };
            // Dropping the proof future alone leaves a blocked heartbeat
            // running on the reader. Bound it before the first table read.
            request_deadline::limit(&mut tx)
                .await
                .map_err(|_| "reader_validation_error")?;
            let obs = match replica_fence::observe_heartbeat(&mut tx, aurora).await {
                Ok(Some(observation)) => observation,
                Ok(None) => return Err("reader_validation_error"),
                Err(e) => {
                    tracing::warn!(error = %e, "heartbeat observation failed");
                    return Err("reader_validation_error");
                }
            };
            Ok((tx, obs))
        };
        let (tx, obs) = match tokio::time::timeout(Self::READER_PROOF_TIMEOUT, proof).await {
            Ok(proved) => proved?,
            Err(_) => {
                tracing::warn!("reader fence proof timed out");
                return Err("reader_proof_timeout");
            }
        };
        match self.fence.resolve(obs.token, obs.epoch) {
            replica_fence::ResolveOutcome::Proved(entry) => {
                tracing::debug!(
                    token = obs.token,
                    proved_token = entry.token,
                    backend = %obs.backend,
                    "reader snapshot proved fence coverage"
                );
                Ok((tx, entry))
            }
            replica_fence::ResolveOutcome::EpochMismatch => Err("reader_validation_error"),
            replica_fence::ResolveOutcome::TokenBehind => Err("reader_token_behind"),
        }
    }

    /// Whether the reader endpoint supports the Aurora PostgreSQL identity
    /// function ([`replica_fence::AURORA_IDENTITY_FN`]), probed
    /// once per process and cached (see [`Db::reader_aurora_identity`]).
    /// The probe runs on a plain autocommit checkout — never inside the
    /// request transaction, where an undefined-function error would abort
    /// it. Probe failure (acquire or transient) degrades to the plain
    /// identity tuple for THIS request without caching, so a later request
    /// retries; identity is evidence, never a routing gate.
    /// Aurora capability on a connection the caller already holds, so the
    /// routed path never spends a second acquire budget.
    async fn reader_aurora_capability_on(
        &self,
        conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    ) -> bool {
        if let Some(cached) = self.reader_aurora_identity.get() {
            return *cached;
        }
        match replica_fence::reader_supports_aurora_identity(conn).await {
            Ok(supported) => *self.reader_aurora_identity.get_or_init(|| supported),
            Err(e) => {
                tracing::debug!(error = %e, "aurora identity probe failed; will retry");
                false
            }
        }
    }

    /// Count one routed read the replica could have served that the writer
    /// served instead (`buzz_db_reader_spill_total{path, reason}`).
    ///
    /// A subset of `buzz_db_route_decision{decision="writer"}` that leaves
    /// out configuration (`disabled`) and splits its ambiguous `stale`
    /// reason by cause. Reasons:
    /// - `heartbeat_stale`: the newest heartbeat is older than the
    ///   bounded-read budget (`BUZZ_REPLICA_READ_MAX_AGE_MS`) — the probe
    ///   is late, not the replica;
    /// - `heartbeat_missing`: no live heartbeat proof at all (the probe has
    ///   not committed one, or none in [`replica_fence::FENCE_STALENESS`]);
    /// - `fence_wall_behind`: the read's upper bound is newer than the
    ///   newest fence wall;
    /// - `replica_lag`: the serving session proved only an older entry than
    ///   the read needs;
    /// - `reader_acquire_timeout`, `reader_proof_timeout`,
    ///   `reader_token_behind`, `reader_validation_error`: the reader
    ///   session could not be checked out or could not prove the fence.
    ///
    /// History reads rejected on a saturated reader are not spills; they
    /// stay `buzz_db_route_decision{decision="rejected"}`.
    fn record_spill(path: &'static str, reason: &'static str) {
        metrics::counter!("buzz_db_reader_spill_total", "path" => path, "reason" => reason)
            .increment(1);
    }

    /// Record one route decision (Rev 2 observability): which path, where it
    /// went, and why.
    ///
    /// The enclosing `#[datastore_span]` gets the same decision and reason,
    /// and the pool that served (or, for `rejected`, refused) the read. A
    /// later call within the same span, such as a writer re-run after a
    /// replica failure, replaces an earlier one.
    pub(crate) fn record_route(path: &'static str, decision: &'static str, reason: &'static str) {
        metrics::counter!(
            "buzz_db_route_decision",
            "path" => path,
            "decision" => decision,
            "reason" => reason,
        )
        .increment(1);
        let pool = match decision {
            "writer" => DbPoolRole::Writer,
            _ => DbPoolRole::Reader,
        };
        crate::datastore_span::set_route(pool, decision, reason);
    }

    /// Run pending database migrations.
    #[datastore_span(name = "migrate", system = "postgresql")]
    pub async fn migrate(&self) -> Result<()> {
        migration::run_migrations(&self.pool).await
    }

    /// Returns `true` if the database is reachable.
    pub async fn ping(&self) -> bool {
        let Ok(mut connection) =
            observability::acquire_writer(&self.pool, observability::WriterOperation::Readiness)
                .await
        else {
            return false;
        };
        sqlx::query("SELECT 1")
            .execute(&mut *connection)
            .await
            .is_ok()
    }

    /// Checks writer-pool acquisition and query execution against one deadline.
    ///
    /// Unlike [`Self::ping`], this preserves whether readiness was blocked while
    /// borrowing a connection or failed after a connection had been acquired.
    /// The query runs on the already-acquired connection so the two phases
    /// cannot be collapsed into a second implicit pool acquisition.
    pub async fn readiness_check(&self, deadline: tokio::time::Instant) -> DbReadinessOutcome {
        self.readiness_check_sql(deadline, "SELECT 1").await
    }

    /// Production-bound seam for classifying failures after pool acquisition.
    /// Tests vary only the SQL so timeout/error/cancellation paths execute the
    /// same acquisition and classification code as [`Self::readiness_check`].
    async fn readiness_check_sql(
        &self,
        deadline: tokio::time::Instant,
        query: &'static str,
    ) -> DbReadinessOutcome {
        let mut connection = match observability::acquire_writer_until(
            &self.pool,
            observability::WriterOperation::Readiness,
            deadline,
        )
        .await
        {
            Err(sqlx::Error::PoolTimedOut) => return DbReadinessOutcome::PoolTimeout,
            Err(error) => {
                tracing::debug!(error = %error, "Postgres readiness pool acquisition failed");
                return DbReadinessOutcome::PoolError;
            }
            Ok(connection) => connection,
        };

        // scope-lint: manual: callers pass a readiness probe (SELECT 1) that reads no table
        match tokio::time::timeout_at(deadline, sqlx::query(query).execute(&mut *connection)).await
        {
            Err(_) => DbReadinessOutcome::QueryTimeout,
            Ok(Err(error)) => {
                tracing::debug!(error = %error, "Postgres readiness query failed");
                DbReadinessOutcome::QueryError
            }
            Ok(Ok(_)) => DbReadinessOutcome::Success,
        }
    }

    /// Returns pool utilisation stats for metrics emission.
    ///
    /// `size`  — total connections (idle + active)
    /// `idle`  — connections available for immediate reuse
    /// `max`   — pool ceiling set at construction
    pub fn pool_stats(&self) -> DbPoolStats {
        DbPoolStats {
            size: self.pool.size(),
            idle: self.pool.num_idle() as u32,
            max: self.max_connections,
        }
    }

    /// Return a reference to the writer pool.
    ///
    /// Tests only (the `test-support` feature outside this crate): they use
    /// it to seed and inspect rows directly. Production code goes through a
    /// named `Db` method.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Return a reference to the host-policy lease pool. Tests only (the
    /// `test-support` feature outside this crate).
    #[cfg(any(test, feature = "test-support"))]
    pub fn host_policy_pool(&self) -> &PgPool {
        &self.host_policy_pool
    }

    /// How long a writer-pool acquire waits for a connection before it fails.
    pub fn acquire_timeout(&self) -> Duration {
        self.pool.options().get_acquire_timeout()
    }

    /// Index `event`'s `p`-tag mentions in a new admitted transaction, after
    /// the event itself has committed.
    ///
    /// Writes that must commit the event and its mentions together use
    /// the event write transaction instead.
    ///
    /// Scope: [`Scope::Channel`] for an event in a channel, or [`Scope::Home`]
    /// for an event with no channel. A cross-scope write: it writes one mention
    /// row per p-tagged user ([`Scope::User`]).
    pub async fn insert_mentions(&self, scope: Scope, event: &nostr::Event) -> Result<()> {
        insert_mentions(&self.pool, scope, event).await
    }

    /// Start writing search outbox rows on admission, for the life of the
    /// process. See [`crate::search_outbox`] for when to call it.
    pub async fn enable_search_outbox(&self) -> Result<()> {
        crate::search_outbox::enable(&self.pool).await
    }

    /// Report the database, role, schema, and read-only session settings of
    /// a writer-pool session.
    ///
    /// Operator tools use this to show which database they reached and to
    /// refuse to run unless [`SessionIdentity::is_read_only`] holds.
    pub async fn session_identity(&self) -> Result<SessionIdentity> {
        let (database, user, schema, default_transaction_read_only, transaction_read_only) =
            sqlx::query_as(
                "SELECT current_database()::text, current_user::text, current_schema()::text, \
                        current_setting('default_transaction_read_only') = 'on', \
                        current_setting('transaction_read_only') = 'on'",
            )
            .fetch_one(&self.pool)
            .await?;
        Ok(SessionIdentity {
            database,
            user,
            schema,
            default_transaction_read_only,
            transaction_read_only,
        })
    }

    /// Refresh all expected operation-specific waiter gauges, including zero.
    ///
    /// The relay pool sampler calls this periodically so an exporter idle
    /// timeout cannot make a healthy zero indistinguishable from missing
    /// telemetry.
    pub fn refresh_pool_waiter_metrics(&self) {
        observability::refresh_pool_waiters(self.read_pool.is_some());
    }

    /// Pool utilisation stats for the read-replica pool, when configured.
    ///
    /// `max` is the **reader's** ceiling ([`Db::read_max_connections`]), not
    /// the writer's: `buzz_db_read_pool_active / buzz_db_read_pool_max` is
    /// the operator's utilisation signal for tuning `BUZZ_DB_READ_POOL_SIZE`,
    /// and deriving it from the writer's max would misreport saturation by
    /// exactly the ratio of the two pool sizes — in the direction that hides
    /// the problem.
    pub fn read_pool_stats(&self) -> Option<DbPoolStats> {
        self.read_pool.as_ref().map(|pool| DbPoolStats {
            size: pool.size(),
            idle: pool.num_idle() as u32,
            max: self.read_max_connections,
        })
    }

    /// Begin an event-write transaction admitted for the community of `scope`.
    ///
    /// Scope: any [`WriteScope`]. The transaction records `scope`.
    ///
    /// This is the only `Db` constructor for event-write transactions. It takes
    /// the shared community admission lock before returning, so callers that use
    /// it cannot take domain or row locks ahead of tenant admission, and a
    /// quiescing community rejects the write at entry rather than at its first
    /// fenced statement. The returned [`CommunityTx`] is the only type the
    /// event-write `*_in_transaction` helpers accept, and it carries
    /// the scope's community, so the compiler rejects a raw transaction or one admitted
    /// for another community. Outside this crate, [`CommunityTx::commit`] is
    /// the only commit path; see [`CommunityTx`] for the in-crate limit.
    ///
    /// Its own datastore span, so a writer acquire timeout is recorded with
    /// its typed error even when the caller maps the error into its own type.
    #[datastore_span(name = "begin_event_write_transaction", system = "postgresql")]
    pub async fn begin_event_write_transaction(&self, scope: WriteScope) -> Result<CommunityTx> {
        let mut tx = begin_community_event_write_transaction_with_legacy_metrics(
            &self.pool,
            scope,
            observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        Ok(tx)
    }

    /// Stop accepting best-effort push enqueue work and cancel in-flight work.
    pub fn cancel_push_enqueue(&self) {
        if let Some(producer) = &self.push_enqueue {
            producer.cancel();
        }
    }

    /// Wait for the cancelled producer to release its dedicated connection.
    pub async fn join_push_enqueue(&self) {
        if let Some(producer) = &self.push_enqueue {
            producer.join().await;
        }
    }

    /// Begin a transaction admitted under an existing serving-write lease.
    ///
    /// An external side effect that ends in a database commit (a Git land
    /// after its packs are uploaded) presents the lease it has held since
    /// before the effect, so the commit can finish during quiescing without
    /// admitting new serving work, and fails once deletion has fenced it.
    /// `scope` must name the lease's community.
    pub async fn begin_serving_write_transaction(
        &self,
        scope: WriteScope,
        lease: &deletion::ServingWriteLease,
    ) -> Result<CommunityTx> {
        let connection =
            observability::acquire_writer(&self.pool, observability::WriterOperation::EventWrite)
                .await?;
        let tx = sqlx::Transaction::begin(connection, None).await?;
        let mut tx =
            CommunityTx::admit_with_serving_lease(tx, &self.deletion_store(), lease, scope).await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        Ok(tx)
    }

    /// Insert an event while holding and validating an admitted serving-write
    /// lease under the community ordering lock through commit.
    ///
    /// External side effects use a durable lease rather than one long-lived DB
    /// transaction. Their final database mutation presents that exact lease so
    /// it may finish during quiescing without admitting any new serving work.
    ///
    /// Scope: [`Scope::Channel`] or [`Scope::Home`] for an event with no
    /// channel, in the lease's own community. The transaction records this
    /// scope. A cross-scope write: it also writes one mention row per
    /// p-tagged user ([`Scope::User`]).
    pub async fn insert_event_with_serving_write_guard(
        &self,
        scope: Scope,
        lease: &deletion::ServingWriteLease,
        event: &nostr::Event,
    ) -> Result<(StoredEvent, bool)> {
        let (community, channel_id) = scope.channel_or_home_key()?;
        // Reject a scope for another community before taking a connection,
        // so the mismatch is reported even when the writer pool is busy.
        if community != lease.community_id {
            return Err(DbError::InvalidData(
                "serving write scope is not the lease's community".into(),
            ));
        }
        let kind_u16 = event.kind.as_u16();
        let kind_u32 = u32::from(kind_u16);
        if kind_u32 == buzz_core::kind::KIND_AUTH {
            return Err(DbError::AuthEventRejected);
        }
        if buzz_core::kind::is_ephemeral(kind_u32) {
            return Err(DbError::EphemeralEventRejected(kind_u16));
        }

        let mut tx = self
            .begin_serving_write_transaction(
                WriteScope::channel_or_home(community, channel_id),
                lease,
            )
            .await?;
        let result = event::insert_event_in_serving_transaction(&mut tx, event, channel_id).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Shared route decision for one read: evaluate the predicate against a
    /// proved reader session and record the decision. Fail closed to the
    /// writer, with one exception for subscription-history reads.
    ///
    /// History reads are the heavy, high-volume routed reads. They hold a
    /// [`history_reads`] permit for as long as their reader transaction, so
    /// they never fill the reader pool, and they are never moved to the
    /// writer merely because the reader is busy: a history read that waits
    /// out its permit ([`history_reads::PERMIT_WAIT`]) or
    /// its reader acquire ([`Db::READER_ACQUIRE_TIMEOUT`]) on a saturated
    /// reader pool ([`Db::reader_saturated`]) is rejected with
    /// [`sqlx::Error::PoolTimedOut`], which the relay answers with its
    /// retryable `CLOSED`. Spilling that load onto the writer starved the
    /// authentication, tenant and moderation reads only the writer serves.
    /// A reader that is wrong rather than busy (unreachable, validation
    /// failure, proof timeout, stale token) still falls back to the writer,
    /// as do prechecks that never reach the reader. Recorded as
    /// `decision="rejected"` with `reason="history_read_cap"` or
    /// `"reader_acquire_timeout"`.
    pub(crate) async fn route_read(
        &self,
        path: &'static str,
        predicate: RoutePredicate,
        operation: observability::ReaderOperation,
    ) -> Result<RouteDecision> {
        let Some(read_pool) = &self.read_pool else {
            Self::record_route(path, "writer", "disabled");
            return Ok(RouteDecision::Writer);
        };
        // Cheap prechecks on the shared ring before spending a reader
        // checkout; the connection-local observation still has to prove it.
        let Some(newest) = self.fence.newest() else {
            Self::record_route(path, "writer", "uninitialized");
            Self::record_spill(path, "heartbeat_missing");
            return Ok(RouteDecision::Writer);
        };
        // Precheck helpers against the newest shared entry: if the newest
        // cannot satisfy an arm, no proved (older-or-equal) entry can. Each
        // failure carries its `buzz_db_route_decision` reason and, when the
        // read is a spill rather than a configuration choice, its
        // `buzz_db_reader_spill_total` reason.
        type Precheck = std::result::Result<(), (&'static str, Option<&'static str>)>;
        let bounded_precheck = |budget: &Option<Duration>| -> Precheck {
            match budget {
                Some(budget) if newest.committed_at.elapsed() <= *budget => Ok(()),
                Some(_) => Err(("stale", Some("heartbeat_stale"))),
                None => Err(("disabled", None)),
            }
        };
        let covered_precheck = |upper: &DateTime<Utc>| -> Precheck {
            if *upper <= newest.fence_wall {
                Ok(())
            } else {
                Err(("stale", Some("fence_wall_behind")))
            }
        };
        let precheck = match &predicate {
            RoutePredicate::Bounded => bounded_precheck(&self.replica_read_max_age),
            RoutePredicate::Covered { upper, .. } => covered_precheck(upper),
            // No upper bound: the caller post-verifies served rows.
            RoutePredicate::CoveredPostVerified { .. } => Ok(()),
            // Covered first (no budget dependence), else bounded. With the
            // bounded arm disabled the read still spilled for its wall.
            RoutePredicate::BoundedOrCovered { upper, .. } => {
                covered_precheck(upper).or_else(|(_, covered_spill)| {
                    bounded_precheck(&self.replica_read_max_age)
                        .map_err(|(reason, spill)| (reason, spill.or(covered_spill)))
                })
            }
        };
        if let Err((reason, spill)) = precheck {
            Self::record_route(path, "writer", reason);
            if let Some(spill) = spill {
                Self::record_spill(path, spill);
            }
            return Ok(RouteDecision::Writer);
        }
        // From here the read waits on the reader (admission, checkout,
        // proof). If it is cancelled before deciding, the span still names
        // the reader; every decision below replaces this.
        crate::datastore_span::set_pending_pool(DbPoolRole::Reader);
        let history = operation == observability::ReaderOperation::SubscriptionHistory;
        let permit = if history {
            let Some(permit) = self.history_reads.admit(history_reads::PERMIT_WAIT).await else {
                let rejected = Self::reject_history_read(path, "history_read_cap");
                // The client still gets the retryable `PoolTimedOut`, but no
                // reader was asked for a connection: the span says so.
                crate::datastore_span::mark_admission_expired();
                return Err(rejected);
            };
            Some(permit)
        } else {
            None
        };
        match self.proved_reader(read_pool, operation).await {
            Ok((tx, entry)) => {
                // Re-evaluate against the entry the session actually proved
                // (it may be older than the shared newest).
                let bounded_holds = || {
                    self.replica_read_max_age
                        .is_some_and(|budget| entry.committed_at.elapsed() <= budget)
                };
                let (verdict, covered_proof): (Option<&'static str>, Option<ChannelScoped>) =
                    match &predicate {
                        RoutePredicate::Bounded => (bounded_holds().then_some("fresh"), None),
                        RoutePredicate::Covered { upper, proof } => (
                            (*upper <= entry.fence_wall).then_some("covered"),
                            Some(*proof),
                        ),
                        // No upper bound: the caller post-verifies the served
                        // rows against the proved wall.
                        RoutePredicate::CoveredPostVerified { proof } => {
                            (Some("covered"), Some(*proof))
                        }
                        RoutePredicate::BoundedOrCovered { upper, proof } => {
                            if *upper <= entry.fence_wall {
                                (Some("covered"), Some(*proof))
                            } else {
                                (bounded_holds().then_some("fresh"), None)
                            }
                        }
                    };
                match verdict {
                    Some(reason) => {
                        // Covered reads depend on the channel-event floor; any
                        // channel with a running or recently-ended historical
                        // import stays pinned to the writer via the in-memory
                        // pin table refreshed by the writer probe (zero extra
                        // per-read SQL queries).
                        if let Some(proof) = covered_proof {
                            if self.fence.is_channel_import_pinned(
                                proof.community_id(),
                                proof.channel_id(),
                                &entry,
                            ) {
                                Self::record_route(path, "writer", "channel_import_active");
                                Self::record_spill(path, "channel_import_active");
                                return Ok(RouteDecision::Writer);
                            }
                        }
                        // Span only: the caller records the metric once the
                        // page is served. Until then, an early return from
                        // replica work is still attributed to the reader.
                        crate::datastore_span::set_route(DbPoolRole::Reader, "replica", reason);
                        Ok(RouteDecision::Replica(
                            history_reads::ReaderTx::new(tx, permit),
                            entry,
                            reason,
                        ))
                    }
                    None => {
                        // The session proves an older entry than the
                        // predicate needs (replication lag) — fail closed.
                        Self::record_route(path, "writer", "stale");
                        Self::record_spill(path, "replica_lag");
                        Ok(RouteDecision::Writer)
                    }
                }
            }
            Err(reason @ "reader_acquire_timeout")
                if history && Self::reader_saturated(read_pool) =>
            {
                Err(Self::reject_history_read(path, reason))
            }
            Err(reason) => {
                Self::record_route(path, "writer", reason);
                Self::record_spill(path, reason);
                Ok(RouteDecision::Writer)
            }
        }
    }

    /// Route a subscription history read that overlaps a live interest
    /// confirmed at `since` (see [`Db::query_events_live_history`]).
    ///
    /// The read is served only by a reader session that has replayed a
    /// heartbeat sent at or after `since`. That heartbeat commits after every
    /// write that finished before `since`, so the session holds every event
    /// live delivery cannot carry. Waiting for the beat, admission, and every
    /// proof share one absolute deadline ([`Db::live_history_deadline`]); a
    /// session that has not replayed the beat yet is released with its permit
    /// and retried with backoff.
    ///
    /// With replica routing configured, a read that cannot be proved in time
    /// is rejected with [`DbError::LiveHistoryUnavailable`] rather than sent
    /// to the writer: a reconnect wave against a cold or lagging replica
    /// must not land on the primary, and the client retries with backoff.
    /// Without replica routing (no reader, or no read budget) it is a writer
    /// read like every other history read.
    pub(crate) async fn route_live_history(
        &self,
        path: &'static str,
        since: Instant,
    ) -> Result<LiveHistoryRoute> {
        let (Some(read_pool), Some(_)) = (&self.read_pool, self.replica_read_max_age) else {
            Self::record_route(path, "writer", "disabled");
            return Ok(LiveHistoryRoute::Writer);
        };
        let deadline = self.live_history_deadline(since);
        let reject = |reason: &'static str| {
            Self::record_route(path, "rejected", reason);
            DbError::LiveHistoryUnavailable(reason)
        };
        if !self.fence.wait_for_beat_sent_since(since, deadline).await {
            return Err(reject("heartbeat_behind_live"));
        }
        crate::datastore_span::set_pending_pool(DbPoolRole::Reader);
        let operation = observability::ReaderOperation::SubscriptionHistory;
        for (attempt, backoff) in LIVE_HISTORY_RETRY_BACKOFF.iter().enumerate() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = remaining.min(history_reads::PERMIT_WAIT);
            let Some(permit) = self.history_reads.admit(wait).await else {
                crate::datastore_span::mark_admission_expired();
                return Err(reject("history_read_cap"));
            };
            let proof =
                tokio::time::timeout_at(deadline.into(), self.proved_reader(read_pool, operation))
                    .await;
            match proof {
                Ok(Ok((tx, entry))) if entry.committed_at >= since => {
                    crate::datastore_span::set_route(DbPoolRole::Reader, "replica", "sent_since");
                    return Ok(LiveHistoryRoute::Replica(history_reads::ReaderTx::new(
                        tx,
                        Some(permit),
                    )));
                }
                // The session proves only an older beat, or none it retains:
                // it has not replayed the beat yet.
                Ok(Ok(_)) | Ok(Err("reader_token_behind")) => {}
                Ok(Err(reason)) => return Err(reject(reason)),
                Err(_) => return Err(reject("replica_lag")),
            }
            // Release the reader and the shared permit before waiting, so a
            // lagging replica does not starve ordinary history reads.
            drop(permit);
            let last = attempt + 1 == LIVE_HISTORY_RETRY_BACKOFF.len();
            if last || Instant::now() + *backoff >= deadline {
                break;
            }
            tokio::time::sleep(*backoff).await;
        }
        Err(reject("replica_lag"))
    }

    /// The single deadline for a live-history read confirmed at `since`: two
    /// probe intervals, so one slow or missed beat still routes, plus slack
    /// for the beat's commit and its replay on the reader.
    fn live_history_deadline(&self, since: Instant) -> Instant {
        since + self.fence_probe_interval * 2 + LIVE_HISTORY_GRACE
    }

    /// Whether a reader acquire timeout means the reader is busy rather than
    /// unreachable: every connection the pool may hold exists and none is
    /// idle. `PoolTimedOut` alone cannot tell them apart, because sqlx keeps
    /// retrying a refused or failing dial until the acquire budget runs out.
    /// A reader that refuses or drops dials leaves the pool below its ceiling,
    /// so its history reads still fall back to the writer. A reader that
    /// accepts no TCP at all can fill the ceiling with in-flight dials and
    /// read as busy; those reads are rejected as retryable, the same outcome
    /// as a full gate.
    fn reader_saturated(read_pool: &PgPool) -> bool {
        read_pool.size() >= read_pool.options().get_max_connections() && read_pool.num_idle() == 0
    }

    /// Record a rejected history read (see [`Db::route_read`]) and build its
    /// retryable error.
    fn reject_history_read(path: &'static str, reason: &'static str) -> DbError {
        Self::record_route(path, "rejected", reason);
        DbError::from(sqlx::Error::PoolTimedOut)
    }
}

#[cfg(test)]
mod reader_warm_tests {
    use super::{Db, ReaderWarmReport};
    use std::sync::{Arc, OnceLock};

    /// A lazy reader pool whose server accepts TCP and immediately closes
    /// it, so every dial fails fast without Postgres.
    async fn dead_reader_pool(max_connections: u32) -> sqlx::PgPool {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                drop(socket);
            }
        });
        let url = format!("postgres://u@127.0.0.1:{port}/db?sslmode=disable");
        let options: sqlx::postgres::PgConnectOptions = url.parse().expect("parse url");
        Db::read_pool_options(max_connections).connect_lazy_with(options)
    }

    /// Table test for the wave sizing: the remaining shortfall, capped at the
    /// concurrency bound, never underflowing once the target is met.
    #[test]
    fn warm_wave_size_is_the_shortfall_capped_at_the_concurrency_bound() {
        let c = Db::READER_WARM_CONCURRENCY;
        for (target, held, expected) in [
            (25, 0, c),
            (25, 20, c),
            (25, 22, 3),
            (25, 24, 1),
            (25, 25, 0),
            (25, 30, 0),
            (1, 0, 1),
            (0, 0, 0),
        ] {
            assert_eq!(
                Db::reader_warm_wave_size(target, held),
                expected,
                "target={target} held={held}"
            );
        }
    }

    /// A fake acquire that succeeds when `ok(call_index)` says so, counting
    /// every call.
    fn counting_acquire(
        calls: &std::sync::atomic::AtomicU32,
        ok: impl Fn(u32) -> bool,
    ) -> impl std::future::Future<Output = Option<u32>> {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::ready(ok(n).then_some(n))
    }

    /// With every dial succeeding the pass opens exactly the target, no more.
    #[tokio::test]
    async fn warm_toward_opens_exactly_the_target() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let (held, failed) = Db::warm_toward(25, || counting_acquire(&calls, |_| true)).await;
        assert_eq!((held.len(), failed), (25, 0));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 25);
    }

    /// A reader that admits one dial per wave cannot keep the pass running:
    /// attempts stop at twice the waves a clean pass needs (target 25, wave
    /// 5: 10 waves of 5), well short of the shortfall-driven 25 waves.
    #[tokio::test]
    async fn warm_toward_is_bounded_when_dials_keep_missing() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let w = Db::READER_WARM_CONCURRENCY;
        let (held, failed) = Db::warm_toward(25, || counting_acquire(&calls, |n| n % w == 0)).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 50);
        assert_eq!((held.len(), failed), (10, 40));
    }

    /// A wave that misses some dials is topped up by the next, so a slow
    /// first wave does not leave the pool short.
    #[tokio::test]
    async fn warm_toward_tops_up_a_partially_failed_wave() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let (held, failed) = Db::warm_toward(10, || counting_acquire(&calls, |n| n != 1)).await;
        assert_eq!((held.len(), failed), (10, 1));
    }

    /// A reader that refuses every dial ends the pass after one wave: warming
    /// is a single bounded attempt, not a loop that hammers a dead reader
    /// `target` times.
    #[tokio::test]
    async fn warm_pass_stops_after_one_wave_that_opens_nothing() {
        let pool = dead_reader_pool(25).await;
        let report = Db::warm_read_pool(&pool).await;
        assert_eq!(
            report,
            ReaderWarmReport {
                target: 25,
                held: 0,
                failed: Db::READER_WARM_CONCURRENCY,
            }
        );
    }

    /// An unreachable reader at boot is not warmed: the ping's failure ends
    /// the task before any warm dial, and nothing panics or errors.
    #[tokio::test]
    async fn unreachable_reader_skips_the_warm_pass() {
        let pool = dead_reader_pool(25).await;
        let report =
            Db::read_pool_boot_ping_then_warm(pool.clone(), Arc::new(OnceLock::new())).await;
        assert_eq!(report, None);
    }
}

#[cfg(test)]
mod pool_role_tests {
    use super::{DbPoolRole, DbPoolStats};

    #[test]
    fn database_pool_role_vocabulary_is_exact() {
        assert_eq!(
            DbPoolRole::ALL.map(DbPoolRole::as_str),
            [
                "writer",
                "reader",
                "audit",
                "search",
                "search_primary",
                "search_indexer"
            ]
        );
    }

    #[test]
    fn database_pool_active_connections_use_saturating_arithmetic() {
        assert_eq!(
            DbPoolStats {
                size: 12,
                idle: 5,
                max: 20,
            }
            .active(),
            7
        );
        assert_eq!(
            DbPoolStats {
                size: 2,
                idle: 3,
                max: 20,
            }
            .active(),
            0
        );
    }

    /// `from_pool` must read the live SQLx handle rather than a cached copy.
    /// A lazy pool never opens a connection, so this stays infrastructure-free.
    #[tokio::test]
    async fn database_pool_stats_are_read_from_the_physical_pool_handle() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(7)
            .connect_lazy(&crate::test_support::database_url())
            .expect("construct lazy pool");

        let stats = DbPoolStats::from_pool(&pool);
        assert_eq!(stats.size, 0);
        assert_eq!(stats.idle, 0);
        assert_eq!(stats.active(), 0);
        assert_eq!(stats.max, 7);
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod postgres_tests;

fn media_authorization_slots(pool: &PgPool) -> std::sync::Arc<tokio::sync::Semaphore> {
    std::sync::Arc::new(tokio::sync::Semaphore::new(
        (pool.options().get_max_connections() as usize / 4).clamp(1, 8),
    ))
}

/// How long a writer-pinned client read waits for a [`Db::strong_read_gate`]
/// permit before it is rejected as retryable.
pub(crate) const STRONG_READ_PERMIT_WAIT: Duration = Duration::from_secs(1);

/// Writer-pinned client reads allowed at once: a quarter of the writer pool,
/// at least one and at most four, so a burst of them leaves the rest of the
/// pool to the authentication, membership and moderation reads only the
/// writer serves.
fn strong_reads_gate(pool: &PgPool) -> crate::concurrency_gate::ConcurrencyGate {
    crate::concurrency_gate::ConcurrencyGate::new(
        (pool.options().get_max_connections() as usize / 4).clamp(1, 4),
    )
}

#[cfg(test)]
#[path = "tests/floor_retirement.rs"]
mod floor_retirement_postgres_tests;

#[cfg(test)]
mod span_route_tests {
    use super::{Db, DbPoolRole};
    use buzz_datastore_tracing::datastore_span;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;

    /// Every value a span field was given, in order. An exported OTel span
    /// carries one attribute per record, so a field recorded twice would
    /// export two conflicting values.
    type Records = Arc<Mutex<Vec<(String, String)>>>;

    struct Capture(Records);

    impl Visit for Capture {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.record_str(field, &format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            let mut records = self.0.lock().expect("capture lock");
            records.push((field.name().to_owned(), value.to_owned()));
        }
    }

    struct SpanRecords(Records);

    impl<S: tracing::Subscriber> Layer<S> for SpanRecords {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _: &tracing::span::Id,
            _: Context<'_, S>,
        ) {
            attrs.record(&mut Capture(Arc::clone(&self.0)));
        }

        fn on_record(
            &self,
            _: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _: Context<'_, S>,
        ) {
            values.record(&mut Capture(Arc::clone(&self.0)));
        }
    }

    #[datastore_span(name = "routed_test", system = "postgresql")]
    async fn routed(decisions: &[(&'static str, &'static str)]) -> crate::Result<()> {
        for (decision, reason) in decisions {
            Db::record_route("test", decision, reason);
        }
        Ok(())
    }

    #[datastore_span(name = "session_test", system = "postgresql")]
    async fn degraded_session() -> crate::Result<()> {
        crate::datastore_span::set_route(DbPoolRole::Reader, "replica", "session");
        crate::datastore_span::set_route(DbPoolRole::Writer, "writer", "replica_error");
        Ok(())
    }

    #[datastore_span(name = "outer_test", system = "postgresql")]
    async fn outer_with_routed_child() -> crate::Result<()> {
        routed(&[("replica", "covered")]).await
    }

    #[datastore_span(name = "cancelled_test", system = "postgresql")]
    async fn routed_then_pending() -> crate::Result<()> {
        crate::datastore_span::set_route(DbPoolRole::Reader, "replica", "covered");
        std::future::pending::<()>().await;
        Ok(())
    }

    /// Every value a span field was given, with the name of the span it was
    /// given to.
    type NamedRecords = Arc<Mutex<Vec<(String, String, String)>>>;

    struct NamedCapture(String, NamedRecords);

    impl Visit for NamedCapture {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.record_str(field, &format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            let mut records = self.1.lock().expect("capture lock");
            records.push((self.0.clone(), field.name().to_owned(), value.to_owned()));
        }
    }

    struct NamedSpanRecords(NamedRecords);

    impl<S> Layer<S> for NamedSpanRecords
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _: &tracing::span::Id,
            _: Context<'_, S>,
        ) {
            let name = attrs.metadata().name().to_owned();
            attrs.record(&mut NamedCapture(name, Arc::clone(&self.0)));
        }

        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            context: Context<'_, S>,
        ) {
            let name = context
                .span(id)
                .map(|span| span.name().to_owned())
                .unwrap_or_default();
            values.record(&mut NamedCapture(name, Arc::clone(&self.0)));
        }
    }

    /// Run `operation` and return what each of its spans recorded.
    pub(super) async fn named_records<T>(
        operation: impl std::future::Future<Output = T>,
    ) -> (T, NamedFields) {
        let records = NamedRecords::default();
        let subscriber =
            tracing_subscriber::registry().with(NamedSpanRecords(Arc::clone(&records)));
        let _guard = tracing::subscriber::set_default(subscriber);
        let output = operation.await;
        let records = records.lock().expect("capture lock").clone();
        (output, NamedFields(records))
    }

    pub(super) struct NamedFields(Vec<(String, String, String)>);

    impl NamedFields {
        /// The single value `field` was given on `span`; panics if it was
        /// recorded twice.
        pub(super) fn once(&self, span: &str, field: &str) -> Option<&str> {
            let mut values = self
                .0
                .iter()
                .filter(|(s, f, _)| s == span && f == field)
                .map(|(_, _, value)| value.as_str());
            let value = values.next();
            assert!(
                values.next().is_none(),
                "{span}.{field} recorded twice: {:?}",
                self.0
            );
            value
        }
    }

    /// A routed read dropped before it finishes (its history request failed
    /// on a sibling filter, or the client went away) still exports the pool
    /// and route it was using, each exactly once, and no error. Fails if the
    /// route is recorded only after the operation completes.
    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_operation_records_its_route_once() {
        let ((), fields) = named_records(async {
            let mut read = Box::pin(routed_then_pending());
            assert!(futures_util::poll!(read.as_mut()).is_pending());
            drop(read);
        })
        .await;
        assert_eq!(
            fields.once("cancelled_test", "db.pool.role"),
            Some("reader")
        );
        assert_eq!(
            fields.once("cancelled_test", "db.route.decision"),
            Some("replica")
        );
        assert_eq!(
            fields.once("cancelled_test", "db.route.reason"),
            Some("covered")
        );
        assert_eq!(fields.once("cancelled_test", "error.type"), None);
    }

    /// A lazy reader pool whose server accepts TCP and never answers, so every
    /// acquire runs out `Db::READER_ACQUIRE_TIMEOUT` mid-dial.
    async fn unresponsive_reader_pool() -> sqlx::PgPool {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let url = format!("postgres://u@127.0.0.1:{port}/db?sslmode=disable");
        let options: sqlx::postgres::PgConnectOptions = url.parse().expect("parse url");
        Db::read_pool_options(1).connect_lazy_with(options)
    }

    /// An armed `Db` whose writer and reader pools are never answered, with
    /// the replica fence open for bounded reads.
    async fn unreachable_db(reader: sqlx::PgPool) -> Db {
        let writer = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://u@127.0.0.1:1/db?sslmode=disable")
            .expect("lazy writer pool");
        let mut db = Db::from_pools(writer, reader);
        db.fence().force_open_for_tests(chrono::Utc::now());
        db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
        db
    }

    /// Every production read of an `EventQuery` or a search exports the shape
    /// of its own query. Each call here fails or returns before it needs a
    /// connection.
    #[tokio::test(flavor = "current_thread")]
    async fn reads_export_their_query_shape() {
        let db = unreachable_db(unresponsive_reader_pool().await).await;
        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let mut query = crate::EventQuery::for_community(community);
        query.kinds = Some(vec![1]);
        query.before_id = Some(vec![0; 32]);
        // Not the query's scope, so each read refuses it.
        let wrong = || crate::Scope::Home(community);
        let mut session = super::ReadSession {
            inner: super::ReadSessionInner::Writer(db.pool.clone()),
        };
        let search = crate::search::SearchStore::from_pool(db.pool.clone());
        let search_query = crate::search::SearchQuery {
            community,
            q: String::new(),
            channel_scope: crate::search::ChannelScope::Any,
            kinds: Some(vec![1]),
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 1,
            mode: crate::search::SearchMode::FullText,
            sort: crate::search::SearchSort::Newest,
            from: None,
            has: Vec::new(),
        };
        let ((), fields) = named_records(async {
            let now = std::time::Instant::now();
            let q = &query;
            assert!(db.query_events(wrong(), q).await.is_err());
            assert!(db.query_events_for_event_write(wrong(), q).await.is_err());
            assert!(db.query_events_for_maintenance(wrong(), q).await.is_err());
            assert!(db.query_events_routed(wrong(), "test", q).await.is_err());
            assert!(db
                .query_events_routed_bounded(wrong(), "test", q)
                .await
                .is_err());
            assert!(db
                .query_events_live_history(wrong(), "test", q, now)
                .await
                .is_err());
            assert!(db.count_events(wrong(), q).await.is_err());
            assert!(db.count_events_routed(wrong(), "test", q).await.is_err());
            assert!(session.query_events(q).await.is_err());
            // An invalid timestamp and an empty batch, so neither reads.
            let hits = [([0; 32], -1); 11];
            assert!(db
                .get_events_by_ids_at_routed(wrong(), "test", &hits)
                .await
                .is_err());
            assert!(db.get_events_by_ids(wrong(), &[]).await.is_ok());
            assert!(search.search(&search_query).await.is_ok());
            assert!(search
                .search_profile_names(community, "", None, 1, 1)
                .await
                .is_ok());
        })
        .await;
        for span in [
            "query_events",
            "query_events_for_event_write",
            "query_events_for_maintenance",
            "query_events_routed",
            "query_events_routed_bounded",
            "query_events_live_history",
            "read_session_query_events",
        ] {
            assert_eq!(
                fields.once(span, "db.query.shape"),
                Some("kinds=1 before_id limit=<=100"),
                "{span}"
            );
        }
        for (span, shape) in [
            ("count_events", "kinds=1"),
            ("count_events_routed", "kinds=1"),
            ("get_events_by_ids_at_routed", "ids=<=100"),
            ("get_events_by_ids", "ids=0"),
        ] {
            assert_eq!(fields.once(span, "db.query.shape"), Some(shape), "{span}");
        }
        assert_eq!(
            fields.once("search", "db.query.shape"),
            Some("kinds=1 mode=FullText sort=Newest words=0 page=1 limit=1")
        );
        assert_eq!(
            fields.once("search_profile_names", "db.query.shape"),
            Some("words=0 verified=false page=1 limit=1")
        );

        let reader = crate::git_visibility::Reader {
            pubkey: [7; 32],
            channel_ids: None,
        };
        let (result, fields) =
            named_records(search.search_git_visible(&search_query, reader)).await;
        assert!(result.is_ok());
        assert_eq!(
            fields.once("search", "db.query.shape"),
            Some("kinds=1 mode=FullText sort=Newest words=0 git_reader page=1 limit=1")
        );
    }

    /// A production routed read dropped while it waits on its reader
    /// checkout names the reader it was waiting on, with no route decision,
    /// rather than the macro's `writer` default. Fails if the reader role is
    /// recorded only once the route is decided.
    #[tokio::test(flavor = "current_thread")]
    async fn routed_read_cancelled_in_reader_checkout_names_the_reader() {
        let db = unreachable_db(unresponsive_reader_pool().await).await;
        let mut query = crate::EventQuery::for_community(buzz_core::CommunityId::from_uuid(
            uuid::Uuid::new_v4(),
        ));
        query.kinds = Some(vec![1]);
        let ((), fields) = named_records(async {
            let mut read = Box::pin(db.query_events_routed(query.scope(), "cancel_test", &query));
            assert!(futures_util::poll!(read.as_mut()).is_pending());
            drop(read);
        })
        .await;
        // It was in the reader checkout when dropped.
        assert_eq!(
            fields.once("acquire_reader", "db.pool.role"),
            Some("reader")
        );
        let span = "query_events_routed";
        assert_eq!(fields.once(span, "db.pool.role"), Some("reader"));
        assert_eq!(fields.once(span, "db.route.decision"), None);
        assert_eq!(fields.once(span, "db.route.reason"), None);
        assert_eq!(fields.once(span, "error.type"), None);
    }

    #[datastore_span(name = "history_admission_test", system = "postgresql")]
    async fn routed_history_read(db: &Db) -> crate::Result<()> {
        db.route_read(
            "admission_test",
            super::RoutePredicate::Bounded,
            super::observability::ReaderOperation::SubscriptionHistory,
        )
        .await
        .map(|_| ())
    }

    #[datastore_span(name = "authorization_fallback_test", system = "postgresql")]
    async fn routed_authorization_read(db: &Db) -> crate::Result<()> {
        match db
            .route_read(
                "fallback_test",
                super::RoutePredicate::Bounded,
                super::observability::ReaderOperation::Authorization,
            )
            .await?
        {
            super::RouteDecision::Writer => Ok(()),
            super::RouteDecision::Replica(..) => panic!("an unreachable reader cannot serve"),
        }
    }

    /// A history read that waits out its admission permit is shed with the
    /// retryable `PoolTimedOut`, but it never asked a reader for a connection.
    /// Its span must not export `pool_timed_out`.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn history_admission_expiry_exports_its_own_error_type() {
        let db = unreachable_db(unresponsive_reader_pool().await).await;
        let mut held = Vec::new();
        while let Some(permit) = db.history_reads.admit(std::time::Duration::ZERO).await {
            held.push(permit);
        }
        assert!(!held.is_empty(), "the fixture must fill the gate");

        let (result, fields) = named_records(routed_history_read(&db)).await;

        // The client still gets the retryable pool timeout.
        assert!(
            matches!(
                result.as_ref().err().and_then(crate::DbError::driver),
                Some(sqlx::Error::PoolTimedOut)
            ),
            "{result:?}"
        );
        let span = "history_admission_test";
        assert_eq!(
            fields.once(span, "error.type"),
            Some(crate::datastore_span::ADMISSION_TIMED_OUT)
        );
        assert_eq!(fields.once(span, "db.route.decision"), Some("rejected"));
        assert_eq!(
            fields.once(span, "db.route.reason"),
            Some("history_read_cap")
        );
        // No reader pool was asked for a connection.
        assert!(fields.0.iter().all(|(span, ..)| span != "acquire_reader"));
        assert_eq!(db.history_reads.available(), 0);
    }

    /// A routed read that misses its reader acquire and is served by the
    /// writer keeps the reader timeout on a child span, while the operation's
    /// span names the writer that served it.
    #[tokio::test(flavor = "current_thread")]
    async fn writer_fallback_keeps_the_reader_acquire_timeout_on_a_child_span() {
        let db = unreachable_db(unresponsive_reader_pool().await).await;

        let (result, fields) = named_records(routed_authorization_read(&db)).await;

        result.expect("an authorization read falls back to the writer");
        let parent = "authorization_fallback_test";
        assert_eq!(fields.once(parent, "db.pool.role"), Some("writer"));
        assert_eq!(fields.once(parent, "db.route.decision"), Some("writer"));
        assert_eq!(
            fields.once(parent, "db.route.reason"),
            Some("reader_acquire_timeout")
        );
        assert_eq!(fields.once(parent, "error.type"), None);

        let child = "acquire_reader";
        assert_eq!(fields.once(child, "error.type"), Some("pool_timed_out"));
        assert_eq!(fields.once(child, "db.pool.role"), Some("reader"));
    }

    async fn records<F: std::future::Future<Output = crate::Result<()>>>(
        operation: F,
    ) -> Vec<(String, String)> {
        let records = Records::default();
        let subscriber = tracing_subscriber::registry().with(SpanRecords(Arc::clone(&records)));
        let _guard = tracing::subscriber::set_default(subscriber);
        operation.await.expect("operation");
        let records = records.lock().expect("capture lock").clone();
        records
    }

    /// The single value `field` was given; panics if it was recorded twice.
    fn once<'a>(records: &'a [(String, String)], field: &str) -> Option<&'a str> {
        let mut values = records
            .iter()
            .filter(|(name, _)| name == field)
            .map(|(_, value)| value.as_str());
        let value = values.next();
        assert!(
            values.next().is_none(),
            "{field} recorded twice: {records:?}"
        );
        value
    }

    #[tokio::test(flavor = "current_thread")]
    async fn route_decisions_name_the_pool_once_on_the_datastore_span() {
        let unrouted = records(routed(&[])).await;
        assert_eq!(once(&unrouted, "db.pool.role"), Some("writer"));
        assert_eq!(once(&unrouted, "db.route.decision"), None);

        for (decision, reason, pool) in [
            ("replica", "covered", "reader"),
            ("replica", "statement_cancelled", "reader"),
            ("writer", "reader_acquire_timeout", "writer"),
            ("rejected", "history_read_cap", "reader"),
        ] {
            let fields = records(routed(&[(decision, reason)])).await;
            assert_eq!(
                once(&fields, "db.pool.role"),
                Some(pool),
                "{decision}/{reason}"
            );
            assert_eq!(once(&fields, "db.route.decision"), Some(decision));
            assert_eq!(once(&fields, "db.route.reason"), Some(reason));
        }

        // A writer re-run after a replica failure replaces the replica.
        let rerun = records(routed(&[
            ("replica", "covered"),
            ("writer", "replica_error"),
        ]))
        .await;
        assert_eq!(once(&rerun, "db.pool.role"), Some("writer"));
        assert_eq!(once(&rerun, "db.route.reason"), Some("replica_error"));

        let degraded = records(degraded_session()).await;
        assert_eq!(once(&degraded, "db.pool.role"), Some("writer"));
        assert_eq!(once(&degraded, "db.route.decision"), Some("writer"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_child_span_route_stays_on_the_child() {
        let fields = records(outer_with_routed_child()).await;
        let roles = fields
            .iter()
            .filter(|(name, _)| name == "db.pool.role")
            .map(|(_, value)| value.as_str())
            .collect::<Vec<_>>();
        // The child finishes first.
        assert_eq!(roles, ["reader", "writer"]);
    }
}

#[cfg(test)]
mod serving_write_guard_tests {
    use super::*;

    /// A scope for another community is refused before the writer checkout,
    /// so a closed pool still returns `InvalidData`, not a pool error.
    #[tokio::test]
    async fn a_mismatched_lease_is_rejected_before_checkout() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&crate::test_support::database_url())
            .expect("construct lazy pool");
        pool.close().await;
        let db = Db::from_pool(pool);
        let lease = deletion::ServingWriteLease {
            id: Uuid::new_v4(),
            community_id: CommunityId::from_uuid(Uuid::new_v4()),
            operation: "scope_test".into(),
            owner: "serving-write-guard".into(),
            generation: 1,
            fence_generation: 1,
            lease_until: chrono::Utc::now(),
        };
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "mismatch")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign event");
        let other = CommunityId::from_uuid(Uuid::new_v4());
        for scope in [Scope::Home(other), Scope::Channel(other, Uuid::new_v4())] {
            let Err(DbError::InvalidData(_)) = db
                .insert_event_with_serving_write_guard(scope, &lease, &event)
                .await
            else {
                panic!("a scope for another community must fail before checkout");
            };
        }
    }
}
