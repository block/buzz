use super::upsert_media_references;
use crate::{test_support, Db, Scope, WriteScope};
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use uuid::Uuid;

async fn fixture() -> (PgPool, Db, CommunityId) {
    let pool = PgPool::connect(&test_support::database_url())
        .await
        .unwrap();
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("{}.example.org", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();
    (pool, db, community)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn admitted_insert_projects_media_and_rolls_back_on_projection_error() {
    crate::set_media_reference_writer_enabled(true);
    let (pool, db, community) = fixture().await;
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    let c = "c".repeat(64);
    let keys = Keys::generate();
    let event = EventBuilder::new(Kind::Custom(9), "attachments")
        .tags([
            Tag::parse([
                "imeta",
                &format!("url /media/{a}.jpg"),
                &format!("image /media/{b}.thumb.webp"),
            ])
            .unwrap(),
            Tag::parse([
                "link-preview",
                "snapshot",
                "1",
                "https://example.org",
                "title",
                "site",
                "description",
                &format!("/media/{a}.png"),
                "",
                &format!("https://proxy.example.org/buzz/media/{c}.jpg"),
                "",
            ])
            .unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();
    let scope = || Scope::Home(community);
    assert!(db.insert_event(scope(), &event).await.unwrap().1);
    assert!(!db.insert_event(scope(), &event).await.unwrap().1);
    let created_at =
        chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).unwrap();
    let read = || async {
        sqlx::query_as::<_, (String, String, i16, chrono::DateTime<chrono::Utc>)>(
            "SELECT sha256, url_base, source_mask, event_created_at FROM media_references
             WHERE community_id=$1 AND event_id=$2 ORDER BY sha256",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let mut expected = vec![
        (a, String::new(), 3, created_at),
        (b.clone(), String::new(), 1, created_at),
        (c, "proxy.example.org/buzz".into(), 2, created_at),
    ];
    assert_eq!(read().await, expected);

    // Simulate an existing preview bit on an entry where extraction contributes
    // only the direct bit. Retrying must union the masks, not replace the row.
    let mut tx = db
        .begin_event_write_transaction(WriteScope::Home(community))
        .await
        .unwrap();
    sqlx::query("UPDATE media_references SET source_mask=2 WHERE community_id=$1 AND event_id=$2 AND sha256=$3")
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(&b)
        .execute(tx.conn()).await.unwrap();
    for _ in 0..2 {
        upsert_media_references(&mut tx, &[(&event, created_at)])
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    expected[1].2 = 3;
    assert_eq!(read().await, expected);

    // A DB-side failure on the derived write must reject the event itself.
    // Existing rows and non-media inserts are unaffected.
    let rejected_hash = "d".repeat(64);
    sqlx::query("ALTER TABLE media_references ADD CHECK (sha256 <> repeat('d', 64))")
        .execute(&pool)
        .await
        .unwrap();
    let rejected = EventBuilder::new(Kind::Custom(9), "must roll back")
        .tags([Tag::parse(["imeta", &format!("url /media/{rejected_hash}.jpg")]).unwrap()])
        .sign_with_keys(&keys)
        .unwrap();
    let err = db.insert_event(scope(), &rejected).await.unwrap_err();
    assert!(
        matches!(err.driver(), Some(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23514"))
    );
    let present: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2)")
            .bind(community.as_uuid())
            .bind(rejected.id.as_bytes().as_slice())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!present);
    assert_eq!(
        test_support::media_reference_count(&pool, community, &rejected).await,
        0
    );
    let non_media = EventBuilder::new(Kind::Custom(9), format!("/media/{rejected_hash}.jpg"))
        .sign_with_keys(&keys)
        .unwrap();
    assert!(db.insert_event(scope(), &non_media).await.unwrap().1);
    assert_eq!(
        test_support::media_reference_count(&pool, community, &non_media).await,
        0
    );
    // Prove the empty projection does not even issue an INSERT with no rows.
    sqlx::query("DROP TABLE media_references")
        .execute(&pool)
        .await
        .unwrap();
    let plain = EventBuilder::new(Kind::Custom(9), "plain event")
        .sign_with_keys(&keys)
        .unwrap();
    assert!(db.insert_event(scope(), &plain).await.unwrap().1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn many_foreign_media_bases_fit_one_batched_projection() {
    crate::set_media_reference_writer_enabled(true);
    let (pool, db, community) = fixture().await;
    let hash = "a".repeat(64);
    let fields = std::iter::once("imeta".to_owned())
        .chain((0..4096).map(|n| format!("url https://{n}.example.org/media/{hash}")));
    let event = EventBuilder::new(Kind::Custom(9), "many bases, one hash")
        .tags([Tag::parse(fields).unwrap()])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    assert!(serde_json::to_vec(&event).unwrap().len() < 512 * 1024);
    assert!(
        db.insert_event(Scope::Home(community), &event)
            .await
            .unwrap()
            .1
    );
    assert_eq!(
        test_support::media_reference_count(&pool, community, &event).await,
        4096
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_reference_writer_defaults_off_and_records_entry_counts_when_enabled() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let recorder = DebuggingRecorder::new();
    let measurements = recorder.snapshotter();
    recorder.install().unwrap();
    let (pool, db, community) = fixture().await;
    let keys = Keys::generate();
    let hash = "a".repeat(64);
    let event = |body| {
        EventBuilder::new(Kind::Custom(9), body)
            .tags([Tag::parse([
                "imeta",
                &format!("url /media/{hash}.jpg"),
                &format!("image https://other.example.org/media/{hash}.png"),
            ])
            .unwrap()])
            .sign_with_keys(&keys)
            .unwrap()
    };
    let off = event("writer off by default");
    assert!(
        db.insert_event(Scope::Home(community), &off)
            .await
            .unwrap()
            .1
    );
    assert_eq!(
        test_support::media_reference_count(&pool, community, &off).await,
        0
    );
    assert!(!measurements
        .snapshot()
        .into_vec()
        .iter()
        .any(|(key, ..)| key.key().name() == "buzz_media_reference_rows_per_event"));

    crate::set_media_reference_writer_enabled(true);
    let on = event("writer on");
    assert!(
        db.insert_event(Scope::Home(community), &on)
            .await
            .unwrap()
            .1
    );
    assert_eq!(
        test_support::media_reference_count(&pool, community, &on).await,
        2
    );
    let plain = EventBuilder::new(Kind::Custom(9), "no references")
        .sign_with_keys(&keys)
        .unwrap();
    assert!(
        db.insert_event(Scope::Home(community), &plain)
            .await
            .unwrap()
            .1
    );
    let values = measurements
        .snapshot()
        .into_vec()
        .into_iter()
        .find_map(|(key, _, _, value)| {
            if key.key().name() == "buzz_media_reference_rows_per_event"
                && key.key().labels().count() == 0
            {
                if let DebugValue::Histogram(samples) = value {
                    return Some(
                        samples
                            .into_iter()
                            .map(|sample| sample.into_inner())
                            .collect::<Vec<_>>(),
                    );
                }
            }
            None
        });
    assert_eq!(values, Some(vec![2.0, 0.0]));
}
