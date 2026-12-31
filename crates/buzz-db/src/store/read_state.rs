//! Atomic, bounded, writer-only snapshots of an author's kind-30078 state.

use std::io;

use buzz_core::{kind::KIND_READ_STATE, CommunityId};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use sqlx::Row;

use crate::{observability, Db, DbError, GatePermit, Result, Scope};

/// Maximum number of events in a complete snapshot; overflow is an error.
pub const MAX_SNAPSHOT_EVENTS: usize = 4096;
/// Maximum stored payload or encoded event-array bytes; overflow is an error.
pub const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

/// A complete view at one writer statement's MVCC cut, not a live-delivery fence.
#[derive(Debug)]
pub struct ReadStateSnapshot {
    /// Content identifier bound to community, author, and ordered event ids.
    /// Not a monotone revision, CAS token, or live-stream cursor.
    pub snapshot_id: String,
    /// Every current own kind-30078 event, including unrelated application data,
    /// pre-serialized as compact JSON so the HTTP bridge writes the array
    /// directly without building an intermediate `serde_json::Value` DOM or
    /// serializing each event twice.
    pub events: Vec<Box<RawValue>>,
}

struct Sha256Writer(Sha256);

impl io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn verify_event_id(event: &nostr::Event) -> bool {
    let mut writer = Sha256Writer(Sha256::new());
    let payload = (
        0u8,
        &event.pubkey,
        &event.created_at,
        &event.kind,
        &event.tags,
        &event.content,
    );
    if serde_json::to_writer(&mut writer, &payload).is_err() {
        return false;
    }
    writer.0.finalize().as_slice() == event.id.as_bytes()
}

fn empty_snapshot_id(community: CommunityId, author: &nostr::PublicKey) -> String {
    let mut hash = Sha256::new();
    hash.update(b"buzz-read-state-snapshot-v1\0");
    hash.update(community.as_uuid().as_bytes());
    hash.update(author.to_bytes());
    hex::encode(hash.finalize())
}

fn build_read_state_snapshot_from_events<I>(
    community: CommunityId,
    author: nostr::PublicKey,
    expected_count: usize,
    decoded_events: I,
) -> Result<ReadStateSnapshot>
where
    I: IntoIterator<Item = Result<Option<nostr::Event>>>,
{
    let mut events = Vec::with_capacity(expected_count);
    let mut encoded_bytes = 2usize; // JSON array brackets
    let mut hash = Sha256::new();
    hash.update(b"buzz-read-state-snapshot-v1\0");
    hash.update(community.as_uuid().as_bytes());
    hash.update(author.to_bytes());
    for maybe_event in decoded_events {
        let event = maybe_event?
            .ok_or_else(|| DbError::InvalidData("unreadable read-state snapshot event".into()))?;
        if event.pubkey != author || event.kind.as_u16() as u32 != KIND_READ_STATE {
            return Err(DbError::InvalidData(
                "read-state snapshot scope mismatch".into(),
            ));
        }
        if !verify_event_id(&event) || !event.verify_signature() {
            return Err(DbError::InvalidData(
                "invalid signed read-state snapshot event".into(),
            ));
        }
        let raw = serde_json::value::to_raw_value(&event)?;
        encoded_bytes += raw.get().len() + usize::from(!events.is_empty());
        if encoded_bytes > MAX_SNAPSHOT_BYTES {
            return Err(DbError::ReadStateSnapshotTooLarge);
        }
        hash.update(event.id.as_bytes());
        events.push(raw);
    }
    if events.len() != expected_count {
        return Err(DbError::InvalidData(
            "read-state snapshot row count mismatch".into(),
        ));
    }
    Ok(ReadStateSnapshot {
        snapshot_id: hex::encode(hash.finalize()),
        events,
    })
}

async fn build_read_state_snapshot_offloaded<I>(
    permit: GatePermit,
    community: CommunityId,
    author: nostr::PublicKey,
    expected_count: usize,
    decoded_events: I,
) -> Result<ReadStateSnapshot>
where
    I: IntoIterator<Item = Result<Option<nostr::Event>>> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        // Dropping the awaiting request detaches the job, including any buffered rows.
        let _permit = permit;
        build_read_state_snapshot_from_events(community, author, expected_count, decoded_events)
    })
    .await
    .map_err(|err| DbError::TaskFailed(format!("read-state snapshot worker failed: {err}")))?
}

impl Db {
    /// Load all current kind-30078 events for exactly one author and community.
    ///
    /// A single writer statement binds selection, resource preflight, and row
    /// retrieval to the same MVCC snapshot. No tag, horizon, replica, or ordinary
    /// query-page cap is involved. Any corrupt row or budget overflow fails the
    /// whole operation before a caller can assert completeness.
    ///
    /// Row decoding, NIP-01 content-id verification, Schnorr signature
    /// verification, and compact JSON serialization run on Tokio's blocking
    /// pool after the writer connection is released, keeping async worker
    /// threads responsive under concurrent reconnects.
    ///
    /// Scope: [`Scope::User`] naming the author. A cross-scope read: it reads
    /// the author's kind:30078 events in every channel and in Home.
    pub async fn read_state_snapshot(&self, scope: Scope) -> Result<ReadStateSnapshot> {
        let (community, author) = scope.user_key()?;
        // Bound buffered rows before checkout. Admission spends the same budget as checkout.
        let wait = self.acquire_timeout();
        let deadline = tokio::time::Instant::now() + wait;
        let permit = self
            .read_state_snapshots
            .admit(wait)
            .await
            .ok_or(sqlx::Error::PoolTimedOut)?;
        let mut conn = observability::acquire_writer_until(
            &self.pool,
            observability::WriterOperation::SubscriptionHistory,
            deadline,
        )
        .await?;
        // Select only bounded metadata first. A left join retains the budget
        // sentinel even for empty/oversized sets; oversized payloads never leave
        // Postgres. Both CTEs and the payload join share ONE statement snapshot,
        // including when a coordinate is hard-deleted/replaced concurrently.
        let rows = sqlx::query(
            "WITH candidates AS MATERIALIZED (
                SELECT id, created_at,
                       octet_length(content)::bigint + octet_length(tags::text)::bigint AS bytes
                FROM events
                WHERE community_id = $1 AND pubkey = $2 AND kind = $3
                  AND deleted_at IS NULL
                ORDER BY created_at DESC, id ASC LIMIT $4
             ), budget AS MATERIALIZED (
                SELECT count(*) AS n, COALESCE(sum(bytes), 0)::bigint AS bytes FROM candidates
             )
             SELECT budget.n AS snapshot_count, budget.bytes AS snapshot_bytes,
                    e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content, e.sig,
                    e.received_at, e.channel_id
             FROM budget
             LEFT JOIN candidates c ON budget.n <= $5 AND budget.bytes <= $6
             LEFT JOIN events e ON e.community_id = $1 AND e.id = c.id
                 AND e.created_at = c.created_at
             ORDER BY e.created_at DESC, e.id ASC",
        )
        .bind(community.as_uuid())
        .bind(author.to_bytes().to_vec())
        .bind(KIND_READ_STATE as i32)
        .bind((MAX_SNAPSHOT_EVENTS + 1) as i64)
        .bind(MAX_SNAPSHOT_EVENTS as i64)
        .bind(MAX_SNAPSHOT_BYTES as i64)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);

        let first = rows.first().ok_or_else(|| {
            DbError::InvalidData("read-state snapshot missing budget sentinel".into())
        })?;
        let count: i64 = first.try_get("snapshot_count")?;
        let stored_bytes: i64 = first.try_get("snapshot_bytes")?;
        if count < 0
            || count > MAX_SNAPSHOT_EVENTS as i64
            || stored_bytes > MAX_SNAPSHOT_BYTES as i64
        {
            return Err(DbError::ReadStateSnapshotTooLarge);
        }
        if count == 0 {
            return Ok(ReadStateSnapshot {
                snapshot_id: empty_snapshot_id(community, &author),
                events: Vec::new(),
            });
        }
        let expected_count = count as usize;
        build_read_state_snapshot_offloaded(
            permit,
            community,
            author,
            expected_count,
            rows.into_iter()
                .map(|row| super::event::row_to_stored_event(row).map(|opt| opt.map(|s| s.event))),
        )
        .await
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::Scope;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
    use sqlx::{postgres::PgPoolOptions, PgPool};
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_read_state_snapshot_replacement_during_preflight_keeps_one_mvcc_cut() {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let db = Db::from_pool(pool.clone());
        let community = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("mvcc-{}.local", uuid::Uuid::new_v4().simple()),
            )
            .await
            .unwrap()
            .id;
        let key = Keys::generate();
        let slot = format!("read-state:{}", uuid::Uuid::new_v4().simple());
        let make = |ts, content| {
            EventBuilder::new(Kind::Custom(30078), content)
                .tags([Tag::identifier(&slot), Tag::hashtag("read-state")])
                .custom_created_at(Timestamp::from(ts))
                .sign_with_keys(&key)
                .unwrap()
        };
        let before = make(1789090000, "before");
        let after = make(1789090001, "after");
        db.replace_parameterized_event(Scope::Home(community), &before, &slot)
            .await
            .unwrap();

        // Gate the real production SQL at octet_length(content), after it has
        // taken its statement snapshot. Only this connection's private schema
        // shadows the builtin; the normal writer path is completely unchanged.
        let schema = format!("snapshot_gate_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION {schema}.octet_length(text) RETURNS integer
            LANGUAGE plpgsql VOLATILE AS $$ BEGIN
                PERFORM pg_catalog.pg_advisory_xact_lock(81193042);
                RETURN pg_catalog.octet_length($1); END $$"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let application = schema.clone();
        let gate_schema = schema.clone();
        let snapshot_pool = PgPoolOptions::new().max_connections(1).after_connect(move |conn, _| {
            let setup = format!("SET search_path TO {gate_schema},pg_catalog,public; SET application_name='{gate_schema}'");
            Box::pin(async move { sqlx::raw_sql(sqlx::AssertSqlSafe(setup)).execute(conn).await?; Ok(()) })
        }).connect(&crate::test_support::database_url()).await.unwrap();
        let snapshot_db = Db::from_pool(snapshot_pool);
        let mut blocker = pool.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock(81193042)")
            .execute(&mut *blocker)
            .await
            .unwrap();
        let reader = snapshot_db.clone();
        let pubkey = key.public_key();
        let pending = tokio::spawn(async move {
            reader
                .read_state_snapshot(Scope::User(community, pubkey))
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                    WHERE application_name=$1 AND wait_event='advisory')",
                )
                .bind(&application)
                .fetch_one(&pool)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("snapshot must reach the real metadata read");
        assert!(
            db.replace_parameterized_event(Scope::Home(community), &after, &slot)
                .await
                .unwrap()
                .1
        );
        sqlx::query("SELECT pg_advisory_unlock(81193042)")
            .execute(&mut *blocker)
            .await
            .unwrap();
        let cut = pending.await.unwrap().unwrap();
        let cut_values: Vec<serde_json::Value> = cut
            .events
            .iter()
            .map(|raw| serde_json::from_str(raw.get()).unwrap())
            .collect();
        assert_eq!(cut_values, vec![serde_json::to_value(&before).unwrap()]);
        let next = snapshot_db
            .read_state_snapshot(Scope::User(community, key.public_key()))
            .await
            .unwrap();
        let next_values: Vec<serde_json::Value> = next
            .events
            .iter()
            .map(|raw| serde_json::from_str(raw.get()).unwrap())
            .collect();
        assert_eq!(next_values, vec![serde_json::to_value(&after).unwrap()]);
        assert_ne!(cut.snapshot_id, next.snapshot_id);
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_state_snapshot_encoded_bytes_bound_and_writer_not_replica() {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let db = Db::from_pool(pool.clone());
        let community = db
            .ensure_configured_community(
                Scope::Fleet,
                &format!("bytes-{}.local", uuid::Uuid::new_v4().simple()),
            )
            .await
            .unwrap()
            .id;
        let key = Keys::generate();
        // Stored bytes fit but escaped JSON event bytes do not.
        let event = EventBuilder::new(Kind::Custom(30078), "\u{0001}".repeat(2 * 1024 * 1024))
            .tags([Tag::identifier("escape-fixture")])
            .sign_with_keys(&key)
            .unwrap();
        db.insert_event(Scope::Home(community), &event)
            .await
            .unwrap();
        let dead_replica = PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/absent")
            .unwrap();
        dead_replica.close().await;
        let routed = Db::from_pools(pool.clone(), dead_replica);
        assert!(matches!(
            routed
                .read_state_snapshot(Scope::User(community, key.public_key()))
                .await,
            Err(DbError::ReadStateSnapshotTooLarge)
        ));
        sqlx::query("DELETE FROM events WHERE community_id=$1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        let empty = routed
            .read_state_snapshot(Scope::User(community, key.public_key()))
            .await
            .unwrap();
        assert!(empty.events.is_empty());
        assert_eq!(empty.snapshot_id.len(), 64);
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
    use std::time::{Duration, Instant};

    fn legacy_build_snapshot(
        community: CommunityId,
        author: nostr::PublicKey,
        events: Vec<Event>,
    ) -> Result<(String, Vec<serde_json::Value>)> {
        let mut out = Vec::with_capacity(events.len());
        let mut encoded_bytes = 2usize;
        let mut hash = Sha256::new();
        hash.update(b"buzz-read-state-snapshot-v1\0");
        hash.update(community.as_uuid().as_bytes());
        hash.update(author.to_bytes());
        for event in events {
            if event.pubkey != author || event.kind.as_u16() as u32 != KIND_READ_STATE {
                return Err(DbError::InvalidData(
                    "read-state snapshot scope mismatch".into(),
                ));
            }
            event.verify().map_err(|_| {
                DbError::InvalidData("invalid signed read-state snapshot event".into())
            })?;
            let value = serde_json::to_value(&event)?;
            encoded_bytes += serde_json::to_vec(&value)?.len() + usize::from(!out.is_empty());
            if encoded_bytes > MAX_SNAPSHOT_BYTES {
                return Err(DbError::ReadStateSnapshotTooLarge);
            }
            hash.update(event.id.as_bytes());
            out.push(value);
        }
        Ok((hex::encode(hash.finalize()), out))
    }

    #[test]
    fn verify_event_id_matches_nostr_and_catches_tampering() {
        let keys = Keys::generate();
        let other = Keys::generate();
        let event = EventBuilder::new(
            Kind::Custom(30078),
            "{\"k\":\"v\\n\\t\\\"quote\\\" 🚀 \u{0001}\"}",
        )
        .tags([
            Tag::identifier("slot-unicode-✓"),
            Tag::hashtag("read-state"),
            Tag::public_key(other.public_key()),
        ])
        .custom_created_at(Timestamp::from(1_789_090_000))
        .sign_with_keys(&keys)
        .unwrap();

        assert!(event.verify_id());
        assert!(verify_event_id(&event));

        let mut bad_content = event.clone();
        bad_content.content = "corrupt".to_string();
        assert!(!bad_content.verify_id());
        assert!(!verify_event_id(&bad_content));

        let mut bad_tags = event.clone();
        bad_tags.tags = nostr::Tags::from_list(vec![Tag::identifier("tampered")]);
        assert!(!bad_tags.verify_id());
        assert!(!verify_event_id(&bad_tags));

        let mut bad_kind = event.clone();
        bad_kind.kind = Kind::Custom(1);
        assert!(!bad_kind.verify_id());
        assert!(!verify_event_id(&bad_kind));

        let mut bad_id = event.clone();
        bad_id.id = nostr::EventId::from_byte_array([0xab; 32]);
        assert!(!bad_id.verify_id());
        assert!(!verify_event_id(&bad_id));
    }

    #[test]
    fn build_snapshot_produces_identical_snapshot_id_and_byte_count() {
        let keys = Keys::generate();
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let events: Vec<Event> = (0..16)
            .map(|i| {
                EventBuilder::new(Kind::Custom(30078), format!(r#"{{"slot":{i}}}"#))
                    .tags([Tag::identifier(format!("slot-{i}"))])
                    .custom_created_at(Timestamp::from(1_789_090_000 + i))
                    .sign_with_keys(&keys)
                    .unwrap()
            })
            .collect();

        let (legacy_id, legacy_vals) =
            legacy_build_snapshot(community, keys.public_key(), events.clone()).unwrap();
        let new_snap = build_read_state_snapshot_from_events(
            community,
            keys.public_key(),
            events.len(),
            events.into_iter().map(|e| Ok(Some(e))),
        )
        .unwrap();

        assert_eq!(new_snap.snapshot_id, legacy_id);
        let legacy_bytes = serde_json::to_vec(&legacy_vals).unwrap();
        let new_bytes = serde_json::to_vec(&new_snap.events).unwrap();
        assert_eq!(new_bytes.len(), legacy_bytes.len());
        let reparsed: Vec<serde_json::Value> = serde_json::from_slice(&new_bytes).unwrap();
        assert_eq!(reparsed, legacy_vals);
    }

    #[test]
    fn build_snapshot_rejects_mutated_signature_with_valid_id() {
        let keys = Keys::generate();
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let event = EventBuilder::new(Kind::Custom(30078), r#"{"slot":1}"#)
            .tags([Tag::identifier("slot-1")])
            .custom_created_at(Timestamp::from(1_789_090_000))
            .sign_with_keys(&keys)
            .unwrap();

        let mut mutated_sig = *event.sig.as_ref();
        mutated_sig[0] ^= 0xff;
        let reconstructed = super::super::event::reconstruct_event(
            event.id.as_bytes(),
            &event.pubkey.to_bytes(),
            event.created_at.as_secs() as i64,
            event.kind.as_u16(),
            event.tags.clone().to_vec(),
            event.content.clone(),
            &mutated_sig,
        )
        .expect("mutated 64-byte signature reconstructs into Event");

        assert!(verify_event_id(&reconstructed));
        assert!(!reconstructed.verify_signature());

        let result = build_read_state_snapshot_from_events(
            community,
            keys.public_key(),
            1,
            std::iter::once(Ok(Some(reconstructed))),
        );
        assert!(
            matches!(result, Err(DbError::InvalidData(_))),
            "expected InvalidData for mutated signature, got {result:?}"
        );
    }

    #[tokio::test]
    async fn snapshot_offload_join_error_is_not_classified_as_invalid_data() {
        let keys = Keys::generate();
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let panicking = std::iter::from_fn(|| -> Option<Result<Option<Event>>> {
            panic!("simulated blocking worker panic")
        });

        let gate = crate::ConcurrencyGate::new(1);
        let permit = gate.admit(Duration::ZERO).await.unwrap();
        let err =
            build_read_state_snapshot_offloaded(permit, community, keys.public_key(), 1, panicking)
                .await
                .expect_err("panicking blocking task must return an error");

        assert_eq!(gate.available(), 1);
        assert!(
            matches!(err, DbError::TaskFailed(_)),
            "JoinError must map to DbError::TaskFailed, not DbError::InvalidData: {err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_admission_precedes_checkout_across_clones() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://localhost/test")
            .unwrap();
        pool.close().await;
        let db = Db::from_pool(pool);
        let scope = Scope::User(
            CommunityId::from_uuid(uuid::Uuid::new_v4()),
            Keys::generate().public_key(),
        );
        let permit = db.read_state_snapshots.admit(Duration::ZERO).await.unwrap();
        let err = db
            .clone()
            .read_state_snapshot(scope.clone())
            .await
            .unwrap_err();
        assert!(matches!(err.driver(), Some(sqlx::Error::PoolTimedOut)));

        drop(permit);
        let err = db.read_state_snapshot(scope).await.unwrap_err();
        assert!(matches!(err.driver(), Some(sqlx::Error::PoolClosed)));
        assert_eq!(db.read_state_snapshots.available(), 1);
    }

    #[test]
    fn cancelled_snapshot_keeps_permit_until_queued_job_finishes() {
        use futures_util::FutureExt;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let gate = crate::ConcurrencyGate::new(1);
        runtime.block_on(async {
            let permit = gate.admit(Duration::ZERO).await.unwrap();
            let worker_gate = gate.clone();
            // Occupy the only blocking thread while submitting and dropping the request.
            tokio::task::spawn_blocking(move || {
                let request = build_read_state_snapshot_offloaded(
                    permit,
                    CommunityId::from_uuid(uuid::Uuid::new_v4()),
                    Keys::generate().public_key(),
                    0,
                    std::iter::empty(),
                );
                assert!(request.now_or_never().is_none());
                assert_eq!(worker_gate.available(), 0);
            })
            .await
            .unwrap();
        });
        drop(runtime); // Wait for detached blocking work to finish.
        assert_eq!(gate.available(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_build_runs_off_worker_with_permit() {
        let keys = Keys::generate();
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let event = EventBuilder::new(Kind::Custom(30078), "snapshot")
            .tags([Tag::identifier("read-state:test")])
            .sign_with_keys(&keys)
            .unwrap();
        let expected = event.clone();
        let caller = std::thread::current().id();
        let gate = crate::ConcurrencyGate::new(1);
        let permit = gate.admit(Duration::ZERO).await.unwrap();
        let worker_gate = gate.clone();
        let events = std::iter::once_with(move || {
            assert_ne!(std::thread::current().id(), caller);
            assert_eq!(worker_gate.available(), 0);
            Ok(Some(event))
        });
        let snapshot =
            build_read_state_snapshot_offloaded(permit, community, keys.public_key(), 1, events)
                .await
                .unwrap();
        assert_eq!(gate.available(), 1);
        assert_eq!(snapshot.events.len(), 1);
        assert_eq!(
            serde_json::from_str::<Event>(snapshot.events[0].get()).unwrap(),
            expected
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[ignore = "benchmark: run in --release with -- --ignored --nocapture"]
    async fn bench_read_state_snapshot_4096_events_before_vs_after() {
        let keys = Keys::generate();
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let author = keys.public_key();
        let events: Vec<Event> = (0..MAX_SNAPSHOT_EVENTS)
            .map(|i| {
                EventBuilder::new(
                    Kind::Custom(30078),
                    format!(
                        r#"{{"channel":"chan-{i:04}","last_read_ts":{},"unread":0,"muted":false}}"#,
                        1_789_090_000 + i
                    ),
                )
                .tags([
                    Tag::identifier(format!("read-state:chan-{i:04}")),
                    Tag::hashtag("read-state"),
                ])
                .custom_created_at(Timestamp::from(1_789_090_000 + i as u64))
                .sign_with_keys(&keys)
                .unwrap()
            })
            .collect();

        let done_before = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = done_before.clone();
        let probe_before = tokio::spawn(async move {
            let mut max_stall = Duration::ZERO;
            let mut last = Instant::now();
            while !done_flag.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                let now = Instant::now();
                let gap = now.duration_since(last);
                if gap > max_stall {
                    max_stall = gap;
                }
                last = now;
            }
            max_stall
        });
        tokio::time::sleep(Duration::from_millis(5)).await;

        let events_before = events.clone();
        let ((before_id, before_vals), before_wall) = tokio::spawn(async move {
            let start = Instant::now();
            let res = legacy_build_snapshot(community, author, events_before).unwrap();
            (res, start.elapsed())
        })
        .await
        .unwrap();
        done_before.store(true, std::sync::atomic::Ordering::Relaxed);
        let before_stall = probe_before.await.unwrap();

        let done_after = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = done_after.clone();
        let probe_after = tokio::spawn(async move {
            let mut max_stall = Duration::ZERO;
            let mut last = Instant::now();
            while !done_flag.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                let now = Instant::now();
                let gap = now.duration_since(last);
                if gap > max_stall {
                    max_stall = gap;
                }
                last = now;
            }
            max_stall
        });
        tokio::time::sleep(Duration::from_millis(5)).await;

        let permit = crate::ConcurrencyGate::new(1)
            .admit(Duration::ZERO)
            .await
            .unwrap();
        let (after_snap, after_wall) = tokio::spawn(async move {
            let start = Instant::now();
            let snap = build_read_state_snapshot_offloaded(
                permit,
                community,
                author,
                events.len(),
                events.into_iter().map(|e| Ok(Some(e))),
            )
            .await
            .unwrap();
            (snap, start.elapsed())
        })
        .await
        .unwrap();
        done_after.store(true, std::sync::atomic::Ordering::Relaxed);
        let after_stall = probe_after.await.unwrap();

        assert_eq!(after_snap.snapshot_id, before_id);
        assert_eq!(after_snap.events.len(), before_vals.len());
        println!(
            "read_state_snapshot {} events: BEFORE wall={:.2} ms, tokio_worker_stall={:.2} ms | AFTER wall={:.2} ms, tokio_worker_stall={:.2} ms | wall_speedup={:.2}x",
            MAX_SNAPSHOT_EVENTS,
            before_wall.as_secs_f64() * 1000.0,
            before_stall.as_secs_f64() * 1000.0,
            after_wall.as_secs_f64() * 1000.0,
            after_stall.as_secs_f64() * 1000.0,
            before_wall.as_secs_f64() / after_wall.as_secs_f64(),
        );
    }
}
