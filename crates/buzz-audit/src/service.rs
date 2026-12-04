use chrono::{DateTime, Utc};
use tracing::{debug, warn};

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use buzz_db::{AuditAppendError, AuditLog, AuditLogRow};

use crate::{
    action::AuditAction,
    entry::{AuditEntry, NewAuditEntry},
    error::AuditError,
    hash::{compute_hash, to_storage_precision, CURRENT_HASH_VERSION},
};

/// The `created_at` stamped on a new entry.
///
/// Reduced to the precision Postgres round-trips before it is hashed — see
/// [`to_storage_precision`]. Split out from [`AuditService::log`] so the
/// invariant is testable without a database.
fn log_timestamp() -> DateTime<Utc> {
    to_storage_precision(Utc::now())
}

/// Append-only, per-community hash-chain audit log.
///
/// Each community has an independent chain keyed `(community_id, seq)`. This
/// type builds and checks the chain hashes; [`AuditLog`] in `buzz-db` stores
/// the rows and serializes appends per community, so the chain stays
/// consistent across relay processes while different communities proceed in
/// parallel.
pub struct AuditService {
    log: AuditLog,
}

impl AuditService {
    /// Creates a new `AuditService` over the given audit log store.
    pub fn new(log: AuditLog) -> Self {
        Self { log }
    }

    /// Append a new entry to the calling community's chain.
    ///
    /// Community admission precedes the transaction-scoped audit-chain lock.
    /// Both locks are released on commit or rollback, including a dropped future.
    #[datastore_span(
        name = "audit_log",
        system = "postgresql",
        pool = "audit",
        fields(action = %entry.action)
    )]
    pub async fn log(&self, entry: NewAuditEntry) -> Result<AuditEntry, AuditError> {
        let community = entry.community_id;
        let row = self
            .log
            .append(community, |head| {
                let (prev_seq, prev_hash) = match head {
                    Some(head) => (head.seq, Some(head.hash)),
                    None => (0, None), // community's first entry
                };
                let seq = prev_seq + 1;
                let mut audit_entry = AuditEntry {
                    // The stored row keys on the raw UUID; the typed
                    // `CommunityId` on the input is the provenance fence.
                    community_id: *community.as_uuid(),
                    seq,
                    hash_version: CURRENT_HASH_VERSION,
                    hash: Vec::new(),
                    prev_hash,
                    action: entry.action,
                    actor_pubkey: entry.actor_pubkey,
                    object_id: entry.object_id,
                    detail: entry.detail,
                    created_at: log_timestamp(),
                };
                audit_entry.hash = compute_hash(&audit_entry)?.to_vec();
                debug!(seq, "writing audit entry");
                Ok::<_, AuditError>(AuditLogRow::from(audit_entry))
            })
            .await
            .map_err(|error| match error {
                AuditAppendError::Admission(e) => AuditError::Admission(e),
                AuditAppendError::Db(e) => AuditError::Database(e),
                AuditAppendError::Build(e) => e,
            })?;
        audit_entry_from_row(row)
    }

    /// Append several entries to the calling community's chain in one write.
    ///
    /// All `entries` must belong to the same community — the caller (the
    /// relay's audit worker) groups by `community_id` before calling. The
    /// per-community `pg_advisory_lock`, head read, transaction, and commit
    /// are amortized across the whole batch, so N entries cost the same
    /// round-trips as one: the hash chain is computed in-process in arrival
    /// order, producing byte-identical results to N sequential [`AuditService::log`]
    /// calls. This is the ingest hot path — every accepted event enqueues an
    /// audit entry, and the previous one-entry-at-a-time write serialized all
    /// of them behind six round-trips each.
    #[instrument(skip(self, entries), fields(n = entries.len()))]
    pub async fn log_batch(
        &self,
        entries: Vec<NewAuditEntry>,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let community_id = *entries[0].community_id.as_uuid();
        debug_assert!(
            entries
                .iter()
                .all(|e| *e.community_id.as_uuid() == community_id),
            "log_batch requires a single community per call"
        );

        let mut conn = self.pool.acquire().await?;

        let lock_key = format!("{AUDIT_LOCK_NAMESPACE}{community_id}");
        sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *conn)
            .await?;

        let result = std::panic::AssertUnwindSafe(
            self.log_batch_inner(&mut conn, community_id, entries),
        )
        .catch_unwind()
        .await;

        let _ = sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *conn)
            .await;

        match result {
            Ok(inner_result) => inner_result,
            Err(panic_payload) => std::panic::resume_unwind(panic_payload),
        }
    }

    async fn log_batch_inner(
        &self,
        conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
        community_id: Uuid,
        entries: Vec<NewAuditEntry>,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        let mut tx = conn.begin().await?;

        let head = sqlx::query(
            "SELECT seq, hash FROM audit_log
             WHERE community_id = $1
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(community_id)
        .fetch_optional(&mut *tx)
        .await?;

        let (mut seq, mut prev_hash): (i64, Option<Vec<u8>>) = match head {
            Some(row) => (
                row.get::<i64, _>("seq"),
                Some(row.get::<Vec<u8>, _>("hash")),
            ),
            None => (0, None),
        };

        // Stamp one `created_at` for the batch (same precision handling as
        // `log_inner`), then build the chain in arrival order.
        let created_at: DateTime<Utc> = log_timestamp();
        let mut chain = Vec::with_capacity(entries.len());
        for entry in entries {
            seq += 1;
            let mut audit_entry = AuditEntry {
                community_id,
                seq,
                hash: Vec::new(),
                prev_hash: prev_hash.clone(),
                action: entry.action,
                actor_pubkey: entry.actor_pubkey,
                object_id: entry.object_id,
                detail: entry.detail,
                created_at,
            };
            audit_entry.hash = compute_hash(&audit_entry)?.to_vec();
            prev_hash = Some(audit_entry.hash.clone());
            chain.push(audit_entry);
        }

        let mut qb = sqlx::QueryBuilder::new(
            "INSERT INTO audit_log \
             (community_id, seq, hash, prev_hash, action, actor_pubkey, object_id, detail, created_at) ",
        );
        qb.push_values(chain.iter(), |mut b, e| {
            b.push_bind(e.community_id)
                .push_bind(e.seq)
                .push_bind(&e.hash)
                .push_bind(e.prev_hash.as_deref())
                .push_bind(e.action.as_str())
                .push_bind(e.actor_pubkey.as_deref())
                .push_bind(e.object_id.as_deref())
                .push_bind(&e.detail)
                .push_bind(e.created_at);
        });
        qb.build().execute(&mut *tx).await?;

        tx.commit().await?;

        Ok(chain)
    }

    /// Verify the hash chain for one community over `[from_seq, to_seq]`.
    ///
    /// Reads exactly that community's chain — it can never observe another
    /// community's entries or head. Returns `Ok(false)` if the range is empty,
    /// `Ok(true)` if the segment is internally consistent.
    #[datastore_span(
        name = "audit_verify_chain",
        system = "postgresql",
        pool = "audit",
        fields(from_seq = from_seq, to_seq = to_seq)
    )]
    pub async fn verify_chain(
        &self,
        community: CommunityId,
        from_seq: i64,
        to_seq: i64,
    ) -> Result<bool, AuditError> {
        let rows = self.log.range(community, from_seq, to_seq).await?;

        if rows.is_empty() {
            return Ok(false);
        }

        let mut expected_prev: Option<Vec<u8>> = None;

        for row in rows {
            let entry = audit_entry_from_row(row)?;

            if let Some(ref expected) = expected_prev {
                // The previous entry's hash must equal this entry's prev_hash.
                if entry.prev_hash.as_deref() != Some(expected.as_slice()) {
                    return Err(AuditError::ChainViolation { seq: entry.seq });
                }
            }

            let computed = compute_hash(&entry)?;
            if computed.as_slice() != entry.hash.as_slice() {
                return Err(AuditError::HashMismatch { seq: entry.seq });
            }

            expected_prev = Some(entry.hash);
        }

        Ok(true)
    }

    /// Returns up to `limit` entries from one community's chain starting at
    /// `from_seq`, ordered by sequence number. Scoped to `community` — never
    /// returns another community's rows.
    #[datastore_span(
        name = "audit_get_entries",
        system = "postgresql",
        pool = "audit",
        fields(from_seq = from_seq, limit = limit)
    )]
    pub async fn get_entries(
        &self,
        community: CommunityId,
        from_seq: i64,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        self.log
            .page(community, from_seq, limit)
            .await?
            .into_iter()
            .map(audit_entry_from_row)
            .collect()
    }
}

impl From<AuditEntry> for AuditLogRow {
    fn from(entry: AuditEntry) -> Self {
        Self {
            community_id: entry.community_id,
            seq: entry.seq,
            hash_version: entry.hash_version,
            hash: entry.hash,
            prev_hash: entry.prev_hash,
            action: entry.action.as_str().to_owned(),
            actor_pubkey: entry.actor_pubkey,
            object_id: entry.object_id,
            detail: entry.detail,
            created_at: entry.created_at,
        }
    }
}

fn audit_entry_from_row(row: AuditLogRow) -> Result<AuditEntry, AuditError> {
    let action: AuditAction = row.action.parse().map_err(|_| {
        warn!("unknown action in audit log");
        AuditError::UnknownAction
    })?;

    Ok(AuditEntry {
        community_id: row.community_id,
        seq: row.seq,
        hash_version: row.hash_version,
        hash: row.hash,
        prev_hash: row.prev_hash,
        action,
        actor_pubkey: row.actor_pubkey,
        object_id: row.object_id,
        detail: row.detail,
        created_at: row.created_at,
    })
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::action::AuditAction;
    use crate::entry::NewAuditEntry;
    use buzz_db::AuditLog;
    use chrono::SubsecRound;
    use sqlx::{Connection, PgPool};
    use std::sync::OnceLock;
    use tokio::sync::Mutex;
    use uuid::Uuid;

    // The per-community advisory lock means different communities don't contend,
    // but tests share one table; serialize them so seq assertions are stable.
    static DB_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    fn db_lock() -> &'static Mutex<()> {
        DB_LOCK.get_or_init(|| Mutex::new(()))
    }

    async fn test_pool() -> Option<PgPool> {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".into()); // sadscan:disable np.postgres.1 -- local test fixture
        PgPool::connect(&url).await.ok()
    }

    /// Runs without Postgres, so a regression here is caught by `just
    /// test-unit` rather than only by the `#[ignore]` chain tests below.
    #[test]
    fn log_timestamp_carries_no_sub_microsecond_digits() {
        let ts = log_timestamp();
        assert_eq!(
            ts,
            ts.trunc_subsecs(6),
            "created_at is hashed and then stored in a TIMESTAMPTZ column; \
             sub-microsecond digits make every entry fail verify_chain"
        );
    }

    /// A `community_id` known to exist in `communities` (FK target). Inserts a
    /// throwaway community row with a unique host and returns its id.
    async fn make_community(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        let host = format!("test-{id}.example");
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert test community");
        id
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn audit_append_requires_application_admission_with_triggers_bypassed() {
        let _g = db_lock().lock().await;
        let url = std::env::var("DATABASE_URL").expect("Postgres lane must provide DATABASE_URL");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect test database");
        let active = make_community(&pool).await;
        for state in ["quiescing", "fenced"] {
            let id = make_community(&pool).await;
            let mut tx = pool.begin().await.expect("begin lifecycle transition");
            sqlx::query(
                "SELECT set_config('buzz.deletion_executor_community', $1, true), \
                        set_config('buzz.deletion_fence_generation', \
                            (SELECT deletion_fence_generation::text FROM communities WHERE id = $2), true)",
            )
            .bind(id.to_string())
            .bind(id)
            .execute(&mut *tx)
            .await
            .expect("authorize lifecycle transition");
            sqlx::query("UPDATE communities SET deletion_state = $2 WHERE id = $1")
                .bind(id)
                .bind(state)
                .execute(&mut *tx)
                .await
                .expect("set lifecycle state");
            tx.commit().await.expect("commit lifecycle state");

            sqlx::query("SET session_replication_role = replica")
                .execute(&pool)
                .await
                .expect("disable ordinary triggers");
            // Hold the community's chain lock on another session. Admission
            // runs first, so the refusal must arrive without waiting on it.
            let mut chain_holder = sqlx::PgConnection::connect(&url)
                .await
                .expect("connect chain lock holder");
            sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
                .bind(format!("buzz_audit:{id}"))
                .execute(&mut chain_holder)
                .await
                .expect("hold chain lock");
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                AuditService::new(AuditLog::from_pool(pool.clone()))
                    .log(new_entry(id, AuditAction::EventCreated)),
            )
            .await
            .expect("admission must refuse before waiting on the chain lock")
            .expect_err("fenced audit append must reject before chain lock");
            assert!(
                matches!(error, AuditError::Admission(buzz_db::DbError::AccessDenied(message)) if message.contains("write-fenced")),
                "expected application admission failure"
            );
            chain_holder.close().await.expect("release chain lock");
        }
        let entry = AuditService::new(AuditLog::from_pool(pool.clone()))
            .log(new_entry(active, AuditAction::EventCreated))
            .await
            .expect("active audit append succeeds");
        assert_eq!(entry.seq, 1);
    }

    fn new_entry(community_id: Uuid, action: AuditAction) -> NewAuditEntry {
        NewAuditEntry {
            community_id: CommunityId::from_uuid(community_id),
            action,
            actor_pubkey: Some(vec![0xab; 32]),
            object_id: Some(format!("obj_{}", Uuid::new_v4())),
            detail: serde_json::json!({"test": true}),
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn community_chain_starts_at_seq_1_with_null_prev() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let c = make_community(&pool).await;

        let e = svc
            .log(new_entry(c, AuditAction::EventCreated))
            .await
            .unwrap();
        assert_eq!(e.seq, 1, "first entry in a community starts at seq 1");
        assert_eq!(e.hash_version, CURRENT_HASH_VERSION);
        assert!(e.prev_hash.is_none(), "genesis entry has NULL prev_hash");
        assert_eq!(e.hash.len(), 32);
        assert_eq!(e.community_id, c);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn chain_links_within_one_community() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let c = make_community(&pool).await;

        let mut e1 = svc
            .log(new_entry(c, AuditAction::EventCreated))
            .await
            .unwrap();
        // Model a historical row, including the migration's version default.
        e1.hash_version = 1;
        e1.hash = compute_hash(&e1).unwrap().to_vec();
        sqlx::query("UPDATE audit_log SET hash_version = DEFAULT, hash = $1 WHERE community_id = $2 AND seq = $3")
            .bind(&e1.hash)
            .bind(c)
            .bind(e1.seq)
            .execute(&pool)
            .await
            .unwrap();
        let e2 = svc
            .log(new_entry(c, AuditAction::ChannelCreated))
            .await
            .unwrap();
        let e3 = svc
            .log(new_entry(c, AuditAction::MemberAdded))
            .await
            .unwrap();

        assert_eq!(e1.seq, 1);
        assert_eq!(e2.seq, 2);
        assert_eq!(e3.seq, 3);
        assert_eq!(e2.hash_version, CURRENT_HASH_VERSION);
        assert_eq!(e3.hash_version, CURRENT_HASH_VERSION);
        assert!(e1.prev_hash.is_none());
        assert_eq!(e2.prev_hash.as_deref(), Some(e1.hash.as_slice()));
        assert_eq!(e3.prev_hash.as_deref(), Some(e2.hash.as_slice()));
        assert!(svc
            .verify_chain(CommunityId::from_uuid(c), 1, 3)
            .await
            .unwrap());
        let rows = svc
            .get_entries(CommunityId::from_uuid(c), 1, 3)
            .await
            .unwrap();
        assert_eq!(rows[0].hash_version, 1);
        assert_eq!(rows[0].hash, e1.hash);
        assert_eq!(rows[1].hash_version, CURRENT_HASH_VERSION);
    }

    /// The batched write must produce a chain byte-identical to N sequential
    /// `log` calls: seqs contiguous, prev_hash links intact, hashes verifiable.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn log_batch_links_chain_like_sequential_logs() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(pool.clone());
        let c = make_community(&pool).await;

        let entries = vec![
            new_entry(c, AuditAction::EventCreated),
            new_entry(c, AuditAction::ChannelCreated),
            new_entry(c, AuditAction::MemberAdded),
            new_entry(c, AuditAction::MemberRemoved),
        ];
        let written = svc.log_batch(entries).await.unwrap();

        assert_eq!(written.len(), 4);
        assert_eq!(written[0].seq, 1);
        assert!(written[0].prev_hash.is_none(), "genesis entry has NULL prev_hash");
        for (i, e) in written.iter().enumerate() {
            assert_eq!(e.seq, i as i64 + 1);
            assert_eq!(e.community_id, c);
            assert_eq!(e.hash.len(), 32);
            if i > 0 {
                assert_eq!(
                    e.prev_hash.as_deref(),
                    Some(written[i - 1].hash.as_slice()),
                    "batch entries must chain in order"
                );
            }
        }
        assert!(svc
            .verify_chain(CommunityId::from_uuid(c), 1, 4)
            .await
            .unwrap(),
            "batched chain must verify like sequential logs");
    }

    /// A batch appended after a sequential entry must chain onto it, and a
    /// subsequent sequential entry must chain onto the batch tail.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn log_batch_chains_onto_existing_and_continues() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(pool.clone());
        let c = make_community(&pool).await;

        let first = svc
            .log(new_entry(c, AuditAction::EventCreated))
            .await
            .unwrap();
        let batch = svc
            .log_batch(vec![
                new_entry(c, AuditAction::ChannelCreated),
                new_entry(c, AuditAction::MemberAdded),
            ])
            .await
            .unwrap();
        let last = svc
            .log(new_entry(c, AuditAction::MemberRemoved))
            .await
            .unwrap();

        assert_eq!(first.seq, 1);
        assert_eq!(batch[0].seq, 2);
        assert_eq!(batch[0].prev_hash.as_deref(), Some(first.hash.as_slice()));
        assert_eq!(batch[1].seq, 3);
        assert_eq!(batch[1].prev_hash.as_deref(), Some(batch[0].hash.as_slice()));
        assert_eq!(last.seq, 4);
        assert_eq!(last.prev_hash.as_deref(), Some(batch[1].hash.as_slice()));
        assert!(svc
            .verify_chain(CommunityId::from_uuid(c), 1, 4)
            .await
            .unwrap());
    }

    /// THE isolation property: two communities keep independent chains. Each
    /// starts at seq 1; interleaving writes does not link them; verifying one
    /// never traverses the other.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn chains_are_independent_per_community() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let a = make_community(&pool).await;
        let b = make_community(&pool).await;

        // Interleave A and B writes.
        let a1 = svc
            .log(new_entry(a, AuditAction::EventCreated))
            .await
            .unwrap();
        let b1 = svc
            .log(new_entry(b, AuditAction::EventCreated))
            .await
            .unwrap();
        let a2 = svc
            .log(new_entry(a, AuditAction::ChannelCreated))
            .await
            .unwrap();
        let b2 = svc
            .log(new_entry(b, AuditAction::ChannelCreated))
            .await
            .unwrap();

        // Each community's seq is independent and starts at 1.
        assert_eq!((a1.seq, a2.seq), (1, 2));
        assert_eq!((b1.seq, b2.seq), (1, 2));

        // A's chain links only within A; B's only within B. A2 must NOT chain to
        // B1 even though B1 was written between A1 and A2.
        assert_eq!(a2.prev_hash.as_deref(), Some(a1.hash.as_slice()));
        assert_eq!(b2.prev_hash.as_deref(), Some(b1.hash.as_slice()));
        assert_ne!(a2.prev_hash, b1.prev_hash);

        // Verifying A's chain traverses only A; same for B.
        assert!(svc
            .verify_chain(CommunityId::from_uuid(a), 1, 2)
            .await
            .unwrap());
        assert!(svc
            .verify_chain(CommunityId::from_uuid(b), 1, 2)
            .await
            .unwrap());

        // get_entries scoped to A returns only A's rows.
        let a_rows = svc
            .get_entries(CommunityId::from_uuid(a), 1, 100)
            .await
            .unwrap();
        assert!(
            a_rows.iter().all(|e| e.community_id == a),
            "A read leaked another community"
        );
        assert_eq!(a_rows.len(), 2);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn verify_detects_tampering_within_a_community() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let c = make_community(&pool).await;

        svc.log(new_entry(c, AuditAction::EventCreated))
            .await
            .unwrap();
        let mut input = new_entry(c, AuditAction::EventDeleted);
        input.actor_pubkey = Some(vec![1; 32]);
        let e2 = svc.log(input).await.unwrap();
        svc.log(new_entry(c, AuditAction::ChannelDeleted))
            .await
            .unwrap();

        // This shift preserved the old concatenated bytes, but changes TLV.
        sqlx::query("UPDATE audit_log SET actor_pubkey = $1, object_id = $4 WHERE community_id = $2 AND seq = $3")
            .bind(vec![1_u8; 31])
            .bind(c)
            .bind(e2.seq)
            .bind(format!("\u{1}{}", e2.object_id.as_deref().unwrap()))
            .execute(&pool)
            .await
            .unwrap();

        let r = svc.verify_chain(CommunityId::from_uuid(c), 1, 3).await;
        assert!(matches!(r, Err(AuditError::HashMismatch { seq }) if seq == e2.seq));
    }

    /// A row forged with another community's id cannot pass verification against
    /// the chain it was stamped for, because community_id is hashed in. (Models
    /// "a row can't be replayed across chains and still verify".)
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cross_community_row_does_not_verify() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let a = make_community(&pool).await;
        let b = make_community(&pool).await;

        let a1 = svc
            .log(new_entry(a, AuditAction::EventCreated))
            .await
            .unwrap();

        // Forge: copy A's seq-1 row's hash into B's chain at seq 1.
        sqlx::query(
            "INSERT INTO audit_log (community_id, seq, hash, prev_hash, action, actor_pubkey, object_id, detail, created_at, hash_version)
             VALUES ($1, 1, $2, NULL, $3, $4, $5, $6, $7, $8)",
        )
        .bind(b)
        .bind(&a1.hash) // A's hash, which was computed over community_id = A
        .bind(a1.action.as_str())
        .bind(a1.actor_pubkey.as_deref())
        .bind(a1.object_id.as_deref())
        .bind(&a1.detail)
        .bind(a1.created_at)
        .bind(a1.hash_version)
        .execute(&pool)
        .await
        .unwrap();

        // Verifying B's chain recomputes the hash with community_id = B, which
        // won't match A's stored hash → HashMismatch. The forge is rejected.
        let r = svc.verify_chain(CommunityId::from_uuid(b), 1, 1).await;
        assert!(matches!(r, Err(AuditError::HashMismatch { seq: 1 })));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn verify_empty_range_is_false() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let c = make_community(&pool).await;
        // No entries for this fresh community.
        assert!(!svc
            .verify_chain(CommunityId::from_uuid(c), 1, 100)
            .await
            .unwrap());
    }
}
