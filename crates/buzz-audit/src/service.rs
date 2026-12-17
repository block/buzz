use chrono::{DateTime, Utc};
use tracing::{debug, warn};

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use buzz_db::{AuditAppendError, AuditLog, AuditLogHead, AuditLogRow};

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

/// Build a contiguous hash-chained sequence of [`AuditEntry`] values for
/// `community` extending `head`.
///
/// Pure chain construction shared by [`AuditService::log`] and
/// [`AuditService::log_batch`] so single-row and batched appends produce
/// byte-identical hashes and chain links.
fn build_chain_entries(
    community: CommunityId,
    head: Option<AuditLogHead>,
    entries: &[NewAuditEntry],
    created_at: DateTime<Utc>,
) -> Result<Vec<AuditEntry>, AuditError> {
    if entries.iter().any(|entry| entry.community_id != community) {
        return Err(AuditError::Admission(buzz_db::DbError::AccessDenied(
            "audit community mismatch".into(),
        )));
    }
    let (mut prev_seq, mut prev_hash) = match head {
        Some(head) => (head.seq, Some(head.hash)),
        None => (0, None), // community's first entry
    };
    let mut built = Vec::with_capacity(entries.len());
    for entry in entries {
        let seq = prev_seq.checked_add(1).ok_or_else(|| {
            AuditError::Database(buzz_db::DbError::InvalidData(
                "audit sequence number overflow".into(),
            ))
        })?;
        let mut audit_entry = AuditEntry {
            // The stored row keys on the raw UUID; the typed
            // `CommunityId` on the input is the provenance fence.
            community_id: *community.as_uuid(),
            seq,
            hash_version: CURRENT_HASH_VERSION,
            hash: Vec::new(),
            prev_hash,
            action: entry.action.clone(),
            actor_pubkey: entry.actor_pubkey.clone(),
            object_id: entry.object_id.clone(),
            detail: entry.detail.clone(),
            created_at,
        };
        audit_entry.hash = compute_hash(&audit_entry)?.to_vec();
        prev_seq = seq;
        prev_hash = Some(audit_entry.hash.clone());
        built.push(audit_entry);
    }
    Ok(built)
}

fn map_append_error(error: AuditAppendError<AuditError>) -> AuditError {
    match error {
        AuditAppendError::Admission(e) => AuditError::Admission(e),
        AuditAppendError::Db(e) => AuditError::Database(e),
        AuditAppendError::Build(e) => e,
    }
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
                let mut built = build_chain_entries(
                    community,
                    head,
                    std::slice::from_ref(&entry),
                    log_timestamp(),
                )?;
                let audit_entry = built.pop().ok_or_else(|| {
                    AuditError::Database(buzz_db::DbError::InvalidData(
                        "audit chain build returned no entry".into(),
                    ))
                })?;
                debug!(seq = audit_entry.seq, "writing audit entry");
                Ok::<_, AuditError>(AuditLogRow::from(audit_entry))
            })
            .await
            .map_err(map_append_error)?;
        audit_entry_from_row(row)
    }

    /// Append a batch of entries to `community`'s chain in a single transaction.
    ///
    /// All entries must belong to `community`; any mismatch returns
    /// [`AuditError::Admission`] before opening a transaction. An empty slice
    /// returns `Ok(Vec::new())` without touching the database.
    ///
    /// Community admission precedes the transaction-scoped audit-chain lock.
    /// The full contiguous hash chain is computed in memory against the locked
    /// head and inserted in a single bulk `UNNEST` statement. Both locks are
    /// released on commit or rollback, including a dropped future.
    #[datastore_span(
        name = "audit_log_batch",
        system = "postgresql",
        pool = "audit",
        fields(batch_size = entries.len())
    )]
    pub async fn log_batch(
        &self,
        community: CommunityId,
        entries: &[NewAuditEntry],
    ) -> Result<Vec<AuditEntry>, AuditError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        if entries.iter().any(|entry| entry.community_id != community) {
            return Err(AuditError::Admission(buzz_db::DbError::AccessDenied(
                "audit community mismatch".into(),
            )));
        }
        let rows = self
            .log
            .append_batch(community, |head| {
                let built = build_chain_entries(community, head, entries, log_timestamp())?;
                if let (Some(first), Some(last)) = (built.first(), built.last()) {
                    debug!(
                        first_seq = first.seq,
                        last_seq = last.seq,
                        batch_size = built.len(),
                        "writing audit entry batch"
                    );
                }
                Ok::<_, AuditError>(built.into_iter().map(AuditLogRow::from).collect())
            })
            .await
            .map_err(map_append_error)?;
        rows.into_iter().map(audit_entry_from_row).collect()
    }

    /// Append to an already-admitted transaction, committing with its caller.
    /// The caller takes its domain locks before entering the audit chain.
    pub async fn log_in_transaction(
        tx: &mut buzz_db::CommunityTx,
        entry: NewAuditEntry,
    ) -> Result<AuditEntry, AuditError> {
        Self::log_in_transaction_before(tx, entry, None).await
    }

    /// Append only if the insertion statement precedes the authorization expiry.
    pub async fn log_in_transaction_before(
        tx: &mut buzz_db::CommunityTx,
        entry: NewAuditEntry,
        valid_until: Option<i64>,
    ) -> Result<AuditEntry, AuditError> {
        if entry.community_id != tx.community() {
            return Err(AuditError::Admission(buzz_db::DbError::AccessDenied(
                "audit community mismatch".into(),
            )));
        }
        // The stored row keys on the raw UUID; the typed `CommunityId` on the
        // input is the provenance fence, dereferenced here at the DB boundary.
        let community_id = *entry.community_id.as_uuid();

        // Head of THIS community's chain — scoped by community_id.
        let head = buzz_db::audit::lock_head(tx).await?;
        let (prev_seq, prev_hash) = match head {
            Some((seq, hash)) => (seq, Some(hash)),
            None => (0, None),
        };
        let seq = prev_seq + 1;

        let created_at: DateTime<Utc> = log_timestamp();

        let mut audit_entry = AuditEntry {
            community_id,
            seq,
            hash_version: CURRENT_HASH_VERSION,
            hash: Vec::new(),
            prev_hash,
            action: entry.action,
            actor_pubkey: entry.actor_pubkey,
            object_id: entry.object_id,
            detail: entry.detail,
            created_at,
        };

        audit_entry.hash = compute_hash(&audit_entry)?.to_vec();

        debug!(seq, "writing audit entry");

        buzz_db::audit::append(
            tx,
            buzz_db::audit::Append {
                seq: audit_entry.seq,
                hash_version: audit_entry.hash_version,
                hash: &audit_entry.hash,
                prev_hash: audit_entry.prev_hash.as_deref(),
                action: audit_entry.action.as_str(),
                actor: audit_entry.actor_pubkey.as_deref(),
                object: audit_entry.object_id.as_deref(),
                detail: &audit_entry.detail,
                created_at: audit_entry.created_at,
                valid_until,
            },
        )
        .await
        .map_err(|error| match error {
            // The insert refused: the governance authority expired first.
            buzz_db::DbError::AccessDenied(_) => AuditError::Admission(error),
            error => AuditError::Database(error),
        })?;

        Ok(audit_entry)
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

    /// Verify one community's whole chain from its genesis entry, a page at a
    /// time, and return its head (last seq and hash) for anchoring outside the
    /// database. A missing first entry, a gap or an edited row fails; rows cut
    /// from the newest end show only against an earlier anchored head.
    pub async fn verify_from_genesis(
        &self,
        community: CommunityId,
    ) -> Result<Option<(i64, Vec<u8>)>, AuditError> {
        const PAGE: i64 = 10_000;
        let mut head: Option<(i64, Vec<u8>)> = None;
        loop {
            let from = head.as_ref().map_or(1, |(seq, _)| seq + 1);
            let page = self.get_entries(community, from, PAGE).await?;
            for entry in &page {
                // Genesis has no predecessor; every later row names the last.
                let prev = head.as_ref().map(|(_, hash)| hash.as_slice());
                if entry.prev_hash.as_deref() != prev {
                    return Err(AuditError::ChainViolation { seq: entry.seq });
                }
                if compute_hash(entry)?.as_slice() != entry.hash.as_slice() {
                    return Err(AuditError::HashMismatch { seq: entry.seq });
                }
                head = Some((entry.seq, entry.hash.clone()));
            }
            if (page.len() as i64) < PAGE {
                return Ok(head);
            }
        }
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

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn caller_transaction_rollback_removes_governance_head_and_audit() {
        let url = std::env::var("DATABASE_URL").expect("isolated Postgres lane database");
        let pool = PgPool::connect(&url).await.expect("connect test database");
        let community = CommunityId::from_uuid(make_community(&pool).await);
        let db = buzz_db::Db::from_pool(pool.clone());
        let mut tx = db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
            .await
            .unwrap();
        let mut input = new_entry(*community.as_uuid(), AuditAction::GovernanceChanged);
        input.detail = serde_json::json!({"document": "floor", "state": {"test": true}});
        let row = AuditService::log_in_transaction(&mut tx, input.clone())
            .await
            .unwrap();
        assert_eq!(row.seq, 1);
        tx.rollback().await.unwrap();
        let service = AuditService::new(AuditLog::from_pool(pool));
        assert!(service
            .get_entries(community, 1, 10)
            .await
            .unwrap()
            .is_empty());
        let mut tx = db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
            .await
            .unwrap();
        let row = AuditService::log_in_transaction(&mut tx, input)
            .await
            .unwrap();
        assert_eq!(row.seq, 1);
        tx.commit().await.unwrap();
        assert_eq!(
            service.get_entries(community, 1, 10).await.unwrap().len(),
            1
        );
        assert!(service.verify_chain(community, 1, 1).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn governance_expiry_is_checked_by_the_audit_insert() {
        let url = std::env::var("DATABASE_URL").expect("isolated Postgres lane database");
        let pool = PgPool::connect(&url).await.unwrap();
        let community = CommunityId::from_uuid(make_community(&pool).await);
        let db = buzz_db::Db::from_pool(pool.clone());
        let mut tx = db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
            .await
            .unwrap();
        let error = AuditService::log_in_transaction_before(
            &mut tx,
            new_entry(*community.as_uuid(), AuditAction::GovernanceChanged),
            Some(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            AuditError::Admission(buzz_db::DbError::AccessDenied(_))
        ));
        tx.commit().await.unwrap();
        let service = AuditService::new(AuditLog::from_pool(pool));
        assert!(service
            .get_entries(community, 1, 10)
            .await
            .unwrap()
            .is_empty());
        let mut tx = db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
            .await
            .unwrap();
        AuditService::log_in_transaction_before(
            &mut tx,
            new_entry(*community.as_uuid(), AuditAction::GovernanceChanged),
            Some(Utc::now().timestamp() + 3600),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            service.get_entries(community, 1, 10).await.unwrap().len(),
            1
        );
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

    /// The whole-chain check returns the head, and fails on an edited row, a
    /// row rewritten with its own hash recomputed, a removed middle row and a
    /// removed genesis row.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn verify_from_genesis_returns_the_head_and_finds_each_break() {
        let _g = db_lock().lock().await;
        let Some(pool) = test_pool().await else {
            return;
        };
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let c = make_community(&pool).await;
        let community = CommunityId::from_uuid(c);
        assert_eq!(svc.verify_from_genesis(community).await.unwrap(), None);
        let mut last = None;
        for _ in 0..4 {
            last = Some(svc.log(new_entry(c, AuditAction::GitLanded)).await.unwrap());
        }
        let last = last.unwrap();
        assert_eq!(
            svc.verify_from_genesis(community).await.unwrap(),
            Some((4, last.hash.clone()))
        );
        let edit =
            "UPDATE audit_log SET detail = '{\"test\": false}' WHERE community_id = $1 AND seq = 3";
        let cut = "DELETE FROM audit_log WHERE community_id = $1 AND seq = $2";
        sqlx::query(edit).bind(c).execute(&pool).await.unwrap();
        assert!(matches!(
            svc.verify_from_genesis(community).await,
            Err(AuditError::HashMismatch { seq: 3 })
        ));
        // A forger who recomputes the edited row's hash breaks the next link.
        let mut forged = svc.get_entries(community, 3, 1).await.unwrap().remove(0);
        forged.hash = compute_hash(&forged).unwrap().to_vec();
        sqlx::query("UPDATE audit_log SET hash = $1 WHERE community_id = $2 AND seq = 3")
            .bind(&forged.hash)
            .bind(c)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            svc.verify_from_genesis(community).await,
            Err(AuditError::ChainViolation { seq: 4 })
        ));
        sqlx::query(cut)
            .bind(c)
            .bind(3_i64)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            svc.verify_from_genesis(community).await,
            Err(AuditError::ChainViolation { seq: 4 })
        ));
        sqlx::query(cut)
            .bind(c)
            .bind(1_i64)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            svc.verify_from_genesis(community).await,
            Err(AuditError::ChainViolation { seq: 2 })
        ));
    }

    #[test]
    fn build_chain_entries_matches_sequential_single_builds() {
        let id = Uuid::new_v4();
        let community = CommunityId::from_uuid(id);
        let ts = log_timestamp();
        let inputs = vec![
            NewAuditEntry {
                community_id: community,
                action: AuditAction::EventCreated,
                actor_pubkey: Some(vec![0x01; 32]),
                object_id: Some("evt-1".into()),
                detail: serde_json::json!({"event_kind": 9, "n": 1}),
            },
            NewAuditEntry {
                community_id: community,
                action: AuditAction::EventCreated,
                actor_pubkey: None,
                object_id: None,
                detail: serde_json::json!({}),
            },
            NewAuditEntry {
                community_id: community,
                action: AuditAction::ChannelCreated,
                actor_pubkey: Some(vec![0x03; 32]),
                object_id: Some("chan-3".into()),
                detail: serde_json::json!({"name": "general"}),
            },
        ];

        // Build all 3 in one batch from genesis.
        let batched = build_chain_entries(community, None, &inputs, ts).unwrap();
        assert_eq!(batched.len(), 3);

        // Build the same 3 one at a time, feeding each head into the next.
        let mut sequential = Vec::new();
        let mut head: Option<AuditLogHead> = None;
        for input in &inputs {
            let mut one =
                build_chain_entries(community, head.clone(), std::slice::from_ref(input), ts)
                    .unwrap();
            let entry = one.pop().unwrap();
            head = Some(AuditLogHead {
                seq: entry.seq,
                hash: entry.hash.clone(),
            });
            sequential.push(entry);
        }

        assert_eq!(batched, sequential);

        // Build a follow-up batch continuing from seq 3.
        let next_inputs = vec![
            new_entry(id, AuditAction::MemberAdded),
            new_entry(id, AuditAction::EventDeleted),
        ];
        let continued = build_chain_entries(community, head, &next_inputs, ts).unwrap();
        assert_eq!(continued.len(), 2);
        assert_eq!(continued[0].seq, 4);
        assert_eq!(
            continued[0].prev_hash.as_deref(),
            Some(batched[2].hash.as_slice())
        );
        assert_eq!(continued[1].seq, 5);
        assert_eq!(
            continued[1].prev_hash.as_deref(),
            Some(continued[0].hash.as_slice())
        );
    }

    #[test]
    fn build_chain_entries_handles_empty_singleton_and_rejects_community_mismatch() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let community_a = CommunityId::from_uuid(a);
        let ts = log_timestamp();

        assert!(build_chain_entries(community_a, None, &[], ts)
            .unwrap()
            .is_empty());

        let one = build_chain_entries(
            community_a,
            None,
            &[new_entry(a, AuditAction::EventCreated)],
            ts,
        )
        .unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].seq, 1);
        assert!(one[0].prev_hash.is_none());

        let mixed = vec![
            new_entry(a, AuditAction::EventCreated),
            new_entry(b, AuditAction::EventCreated),
        ];
        let err = build_chain_entries(community_a, None, &mixed, ts).unwrap_err();
        assert!(matches!(
            err,
            AuditError::Admission(buzz_db::DbError::AccessDenied(_))
        ));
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

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn log_batch_produces_valid_hash_chain_across_consecutive_and_mixed_appends() {
        let _g = db_lock().lock().await;
        let url = std::env::var("DATABASE_URL").expect("Postgres lane must provide DATABASE_URL");
        let pool = PgPool::connect(&url).await.expect("connect test database");
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));
        let c = make_community(&pool).await;
        let community = CommunityId::from_uuid(c);

        // Empty batch writes nothing.
        assert!(svc.log_batch(community, &[]).await.unwrap().is_empty());

        // Singleton batch from genesis.
        let b0 = svc
            .log_batch(community, &[new_entry(c, AuditAction::EventCreated)])
            .await
            .unwrap();
        assert_eq!(b0.len(), 1);
        assert_eq!(b0[0].seq, 1);
        assert!(b0[0].prev_hash.is_none());

        // Single-row append after singleton batch.
        let s1 = svc
            .log(new_entry(c, AuditAction::ChannelCreated))
            .await
            .unwrap();
        assert_eq!(s1.seq, 2);
        assert_eq!(s1.prev_hash.as_deref(), Some(b0[0].hash.as_slice()));

        // Multi-row batch with varied nullable fields and actions.
        let batch_1_inputs: Vec<NewAuditEntry> = (0..25)
            .map(|i| NewAuditEntry {
                community_id: community,
                action: if i % 3 == 0 {
                    AuditAction::EventCreated
                } else if i % 3 == 1 {
                    AuditAction::MemberAdded
                } else {
                    AuditAction::MediaUploaded
                },
                actor_pubkey: (i % 2 == 0).then(|| vec![(i as u8).wrapping_add(1); 32]),
                object_id: (i % 4 != 0).then(|| format!("batch1-obj-{i}")),
                detail: serde_json::json!({"batch": 1, "index": i}),
            })
            .collect();
        let b1 = svc.log_batch(community, &batch_1_inputs).await.unwrap();
        assert_eq!(b1.len(), 25);
        assert_eq!(b1[0].seq, 3);
        assert_eq!(b1[0].prev_hash.as_deref(), Some(s1.hash.as_slice()));
        assert_eq!(b1[24].seq, 27);

        // Consecutive multi-row batch.
        let batch_2_inputs: Vec<NewAuditEntry> = (0..15)
            .map(|i| NewAuditEntry {
                community_id: community,
                action: AuditAction::EventCreated,
                actor_pubkey: Some(vec![0xcd; 32]),
                object_id: Some(format!("batch2-obj-{i}")),
                detail: serde_json::json!({"batch": 2, "index": i}),
            })
            .collect();
        let b2 = svc.log_batch(community, &batch_2_inputs).await.unwrap();
        assert_eq!(b2.len(), 15);
        assert_eq!(b2[0].seq, 28);
        assert_eq!(b2[0].prev_hash.as_deref(), Some(b1[24].hash.as_slice()));
        assert_eq!(b2[14].seq, 42);

        // Trailing single-row append.
        let s2 = svc
            .log(new_entry(c, AuditAction::EventDeleted))
            .await
            .unwrap();
        assert_eq!(s2.seq, 43);
        assert_eq!(s2.prev_hash.as_deref(), Some(b2[14].hash.as_slice()));

        assert!(svc.verify_chain(community, 1, 43).await.unwrap());
        let verified_head = svc.verify_from_genesis(community).await.unwrap();
        assert_eq!(verified_head, Some((43, s2.hash)));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn log_batch_respects_community_deletion_guards_and_community_mismatch() {
        let _g = db_lock().lock().await;
        let url = std::env::var("DATABASE_URL").expect("Postgres lane must provide DATABASE_URL");
        let pool = PgPool::connect(&url).await.expect("connect test database");
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));

        let active = make_community(&pool).await;
        let other = make_community(&pool).await;

        // Cross-community entry in slice is rejected without writing any row.
        let mismatch = svc
            .log_batch(
                CommunityId::from_uuid(active),
                &[
                    new_entry(active, AuditAction::EventCreated),
                    new_entry(other, AuditAction::EventCreated),
                ],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            mismatch,
            AuditError::Admission(buzz_db::DbError::AccessDenied(_))
        ));
        assert!(svc
            .get_entries(CommunityId::from_uuid(active), 1, 10)
            .await
            .unwrap()
            .is_empty());

        // Quiescing and fenced communities refuse batched appends.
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

            let batch = vec![
                new_entry(id, AuditAction::EventCreated),
                new_entry(id, AuditAction::EventCreated),
            ];
            let err = svc
                .log_batch(CommunityId::from_uuid(id), &batch)
                .await
                .unwrap_err();
            assert!(
                matches!(err, AuditError::Admission(buzz_db::DbError::AccessDenied(ref msg)) if msg.contains("write-fenced")),
                "expected write-fenced admission error for {state}, got {err:?}"
            );
            assert!(svc
                .get_entries(CommunityId::from_uuid(id), 1, 10)
                .await
                .unwrap()
                .is_empty());
        }
    }

    /// Reproducible before-vs-after benchmark comparing N=500 single-row
    /// `AuditService::log()` calls against batched `AuditService::log_batch()`
    /// across batch sizes 32, 64, and 128, verifying every chain afterwards.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn benchmark_single_vs_batched_audit_append() {
        let _g = db_lock().lock().await;
        let url = std::env::var("DATABASE_URL").expect("Postgres lane must provide DATABASE_URL");
        let pool = PgPool::connect(&url).await.expect("connect test database");
        let svc = AuditService::new(AuditLog::from_pool(pool.clone()));

        const TOTAL_EVENTS: usize = 500;
        const SQL_RTTS_PER_TX: usize = 7;

        let make_entries = |c: Uuid| -> Vec<NewAuditEntry> {
            let community = CommunityId::from_uuid(c);
            (0..TOTAL_EVENTS)
                .map(|i| NewAuditEntry {
                    community_id: community,
                    action: AuditAction::EventCreated,
                    actor_pubkey: Some(vec![0xab; 32]),
                    object_id: Some(format!("bench-event-{i:06}")),
                    detail: serde_json::json!({"event_kind": 9, "seq_hint": i}),
                })
                .collect()
        };

        // Baseline: single-row append (1 tx = 7 SQL RTTs per entry).
        let single_c = make_community(&pool).await;
        let single_entries = make_entries(single_c);
        let single_start = std::time::Instant::now();
        for entry in single_entries {
            svc.log(entry).await.expect("single-row audit append");
        }
        let single_elapsed = single_start.elapsed();
        let single_ms = single_elapsed.as_secs_f64() * 1000.0;
        let single_eps = TOTAL_EVENTS as f64 / single_elapsed.as_secs_f64();
        let single_rtts = TOTAL_EVENTS * SQL_RTTS_PER_TX;

        let head = svc
            .verify_from_genesis(CommunityId::from_uuid(single_c))
            .await
            .expect("verify single-row chain");
        assert_eq!(head.map(|(seq, _)| seq), Some(TOTAL_EVENTS as i64));

        eprintln!(
            "\n=== Audit Append Benchmark (N={TOTAL_EVENTS}) ===\n\
             mode         | wall_ms  | events/s   | speedup | sql_rtts | rtts_saved"
        );
        eprintln!(
            "single (1)   | {single_ms:8.2} | {single_eps:10.1} |   1.00x | {single_rtts:8} | 0.0%"
        );

        for batch_size in [32usize, 64, 128] {
            let batch_c = make_community(&pool).await;
            let community = CommunityId::from_uuid(batch_c);
            let entries = make_entries(batch_c);
            let start = std::time::Instant::now();
            let mut tx_count = 0usize;
            for chunk in entries.chunks(batch_size) {
                svc.log_batch(community, chunk)
                    .await
                    .expect("batched audit append");
                tx_count += 1;
            }
            let elapsed = start.elapsed();
            let ms = elapsed.as_secs_f64() * 1000.0;
            let eps = TOTAL_EVENTS as f64 / elapsed.as_secs_f64();
            let speedup = single_elapsed.as_secs_f64() / elapsed.as_secs_f64();
            let rtts = tx_count * SQL_RTTS_PER_TX;
            let saved_pct = (1.0 - (rtts as f64 / single_rtts as f64)) * 100.0;

            let head = svc
                .verify_from_genesis(community)
                .await
                .expect("verify batched chain");
            assert_eq!(head.map(|(seq, _)| seq), Some(TOTAL_EVENTS as i64));

            eprintln!(
                "batch ({batch_size:3})  | {ms:8.2} | {eps:10.1} | {speedup:6.2}x | {rtts:8} | {saved_pct:5.1}%"
            );
        }
    }
}
