use super::*;
use crate::backfill::{
    Backfill, ExecutionLimits, MediaReferences, OperatorRequest, ValidationOutcome,
};
use crate::media::{MediaAccess, MediaReferenceSource};
use crate::{Db, Scope};
use buzz_core::CommunityId;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::{Execute, PgPool};
use uuid::Uuid;

async fn setup() -> (Db, CommunityId, Keys) {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let db = Db::from_pool(pool);
    let community = db
        .ensure_configured_community(Scope::Fleet, "reference-index.example.org")
        .await
        .unwrap()
        .id;
    (db, community, Keys::generate())
}

async fn complete_empty(db: &Db) {
    crate::set_media_reference_writer_enabled(true);
    let definition = MediaReferences::new().unwrap();
    let store = db.backfill_store();
    let limits = ExecutionLimits::default();
    let id = definition.id();
    let request = OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [2; 32],
    };
    store.register(id, definition.description()).await.unwrap();
    store.start(&definition, &limits, &request).await.unwrap();
    let claim = store
        .claim(std::slice::from_ref(id), "test-empty", limits.lease)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits)
            .await
            .unwrap(),
        ValidationOutcome::Completed
    );
}

fn signed(keys: &Keys, kind: u16, time: u64, tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::Custom(kind), "test")
        .custom_created_at(Timestamp::from(time))
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap()
}

fn imeta(url: &str) -> Tag {
    Tag::parse(["imeta", &format!("url {url}")]).unwrap()
}

async fn decision(
    db: &Db,
    community: CommunityId,
    reader: &Keys,
    hash: &str,
    base: &str,
    source: MediaReferenceSource,
) -> MediaAccess {
    db.media_access_with_source(
        source,
        Scope::Community(community),
        hash,
        "jpg",
        base,
        reader.public_key().as_bytes(),
        false,
        |_, _| true,
    )
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn indexed_media_guard_falls_back_without_completion_and_for_noncanonical_base() {
    let (db, community, keys) = setup().await;
    let hash = "a".repeat(64);
    let custom = "https://reference-index.example.org/files";
    let canonical = "https://reference-index.example.org/media";
    let now = Timestamp::now().as_secs();
    let legacy_only = signed(&keys, 9, now, vec![imeta(&format!("{custom}/{hash}.jpg"))]);
    complete_empty(&db).await;
    db.insert_event(Scope::Home(community), &legacy_only)
        .await
        .unwrap();
    assert_eq!(
        decision(
            &db,
            community,
            &keys,
            &hash,
            custom,
            MediaReferenceSource::Index
        )
        .await,
        MediaAccess::Allowed
    );
    assert_eq!(
        decision(
            &db,
            community,
            &keys,
            &hash,
            canonical,
            MediaReferenceSource::Index
        )
        .await,
        MediaAccess::NoReference
    );
    let event = signed(&keys, 9, now, vec![imeta(&format!("/media/{hash}.jpg"))]);
    db.insert_event(Scope::Home(community), &event)
        .await
        .unwrap();
    sqlx::query("DELETE FROM media_references WHERE community_id=$1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(
        decision(
            &db,
            community,
            &keys,
            &hash,
            canonical,
            MediaReferenceSource::Index
        )
        .await,
        MediaAccess::NoReference
    );
    crate::set_media_reference_writer_enabled(false);
    assert_eq!(
        decision(
            &db,
            community,
            &keys,
            &hash,
            canonical,
            MediaReferenceSource::Index
        )
        .await,
        MediaAccess::Allowed
    );
    crate::set_media_reference_writer_enabled(true);
    // Deliberately corrupt only this disposable fixture's control row so a
    // check of mere existence (instead of completed state) would fail.
    sqlx::query("UPDATE backfills SET state='failed' WHERE id=$1")
        .bind(crate::backfill::MEDIA_REFERENCES_BACKFILL_ID)
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(
        decision(
            &db,
            community,
            &keys,
            &hash,
            canonical,
            MediaReferenceSource::Index
        )
        .await,
        MediaAccess::Allowed
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn indexed_reads_keep_visibility_edit_suppression_and_exact_extensions() {
    let (db, community, keys) = setup().await;
    complete_empty(&db).await;
    let outsider = Keys::generate();
    db.ensure_user(Scope::Home(community), keys.public_key().as_bytes())
        .await
        .unwrap();
    let channel = db
        .create_channel(
            Scope::Home(community),
            "private media",
            crate::channel::ChannelType::Stream,
            crate::channel::ChannelVisibility::Private,
            None,
            keys.public_key().as_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let source = Scope::Channel(community, channel);
    let now = Timestamp::now().as_secs();
    let base = "https://reference-index.example.org/media";
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    let c = "c".repeat(64);
    let d = "d".repeat(64);
    let preview = Tag::parse([
        "link-preview",
        "snapshot",
        "1",
        "https://example.org",
        "title",
        "site",
        "description",
        &format!("{base}/{a}.jpg"),
        "",
        "",
        "",
    ])
    .unwrap();
    let original = signed(
        &keys,
        9,
        now,
        vec![
            preview,
            imeta(&format!("/media/{b}.jpg")),
            imeta(&format!("https://foreign.example.org/media/{c}.jpg")),
            imeta(&format!("/media/{d}.jpeg")),
        ],
    );
    db.insert_event(source.clone(), &original).await.unwrap();
    let edit = |offset, suppress| {
        let mut tags = vec![Tag::parse(["e", &original.id.to_hex().to_uppercase()]).unwrap()];
        if suppress {
            tags.push(Tag::parse(["link-preview", "none"]).unwrap());
        }
        signed(&keys, 40003, now + offset, tags)
    };
    let lookup = |reader: &Keys, hash: &str, mode| {
        let reader = reader.clone();
        let hash = hash.to_owned();
        let db = &db;
        async move { decision(db, community, &reader, &hash, base, mode).await }
    };
    for mode in [
        MediaReferenceSource::Legacy,
        MediaReferenceSource::ShadowCompare,
        MediaReferenceSource::Index,
    ] {
        assert_eq!(lookup(&keys, &a, mode).await, MediaAccess::Allowed);
        assert_eq!(lookup(&outsider, &a, mode).await, MediaAccess::Restricted);
        assert_eq!(lookup(&keys, &c, mode).await, MediaAccess::NoReference);
        assert_eq!(lookup(&keys, &d, mode).await, MediaAccess::NoReference);
    }
    db.insert_event(source.clone(), &edit(1, false))
        .await
        .unwrap();
    for mode in [MediaReferenceSource::Legacy, MediaReferenceSource::Index] {
        assert_eq!(lookup(&keys, &a, mode).await, MediaAccess::Allowed);
        assert_eq!(lookup(&keys, &b, mode).await, MediaAccess::Restricted);
    }
    db.insert_event(source.clone(), &edit(2, true))
        .await
        .unwrap();
    db.insert_event(source, &edit(3, false)).await.unwrap();
    for mode in [MediaReferenceSource::Legacy, MediaReferenceSource::Index] {
        assert_eq!(lookup(&keys, &a, mode).await, MediaAccess::Restricted);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn indexed_reads_filter_deleted_decoys_before_limit_and_continue_after_visibility_miss() {
    let (db, community, keys) = setup().await;
    complete_empty(&db).await;
    let hash = "a".repeat(64);
    let base = "https://reference-index.example.org/media";
    let now = Timestamp::now().as_secs();
    let tags = vec![
        imeta(&format!("/media/{hash}.jpg")),
        imeta(&format!("{base}/{hash}.jpg")),
    ];
    let old = EventBuilder::new(Kind::Custom(9), "reject me")
        .tags(tags.clone())
        .custom_created_at(Timestamp::from(now))
        .sign_with_keys(&keys)
        .unwrap();
    let new = EventBuilder::new(Kind::Custom(9), "read me")
        .tags(tags)
        .custom_created_at(Timestamp::from(now + 1))
        .sign_with_keys(&keys)
        .unwrap();
    sqlx::query("WITH decoys AS (
        INSERT INTO events (community_id,id,pubkey,kind,tags,created_at,content,sig,deleted_at)
        SELECT $1,decode(lpad(to_hex(n),64,'0'),'hex'),decode(repeat('00',32),'hex'),9,$2,
            '2026-01-03'::timestamptz,'',decode(repeat('00',64),'hex'),now() FROM generate_series(1,1400) n
        RETURNING community_id,id,created_at)
        INSERT INTO media_references (community_id,sha256,url_base,event_created_at,event_id,source_mask)
        SELECT community_id,$3,'',created_at,id,1 FROM decoys")
        .bind(community.as_uuid()).bind(serde_json::json!([["imeta",format!("url /media/{hash}.jpg")]]))
        .bind(&hash).execute(db.pool()).await.unwrap();
    for event in [&old, &new] {
        db.insert_event(Scope::Home(community), event)
            .await
            .unwrap();
    }
    let result = db
        .media_access_with_source(
            MediaReferenceSource::Index,
            Scope::Community(community),
            &hash,
            "jpg",
            base,
            keys.public_key().as_bytes(),
            false,
            |event, _| event.content == "read me",
        )
        .await
        .unwrap();
    assert_eq!(result, MediaAccess::Allowed);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_reference_explain_uses_point_indexes_in_custom_and_generic_modes() {
    let (db, community, _) = setup().await;
    let mut tx = db.pool().begin().await.unwrap();
    // A compact representative catalog, with three populated event leaves;
    // give both the ordinary and partial reference indexes meaningful stats.
    sqlx::raw_sql("CREATE SCHEMA media_plan;
        SET LOCAL search_path TO media_plan,public;
        CREATE TABLE events (LIKE public.events INCLUDING DEFAULTS INCLUDING CONSTRAINTS,
             PRIMARY KEY (community_id,created_at,id)) PARTITION BY RANGE (created_at);
        CREATE TABLE source_jan PARTITION OF events FOR VALUES FROM ('2026-01-01') TO ('2026-02-01');
        CREATE TABLE source_feb PARTITION OF events FOR VALUES FROM ('2026-02-01') TO ('2026-03-01');
        CREATE TABLE source_mar PARTITION OF events FOR VALUES FROM ('2026-03-01') TO ('2026-04-01');
        CREATE INDEX source_tags_idx ON events USING GIN (tags jsonb_path_ops);")
        .execute(&mut *tx).await.unwrap();
    // Use the actual declaration, including the production index names.
    sqlx::raw_sql(include_str!(
        "../../../../../../schema/tables/public/media_references.sql"
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    let hash = "a".repeat(64);
    let base = "https://reference-index.example.org/media";
    sqlx::query("WITH seeded AS (
       INSERT INTO events (community_id,id,pubkey,kind,tags,created_at,content,sig)
       SELECT $1,decode(lpad(to_hex(n),64,'0'),'hex'),decode(repeat('11',32),'hex'),9,$2,
            '2026-01-01'::timestamptz + (n % 3) * interval '1 month', '',decode(repeat('00',64),'hex')
       FROM generate_series(1,30000) n RETURNING id,created_at)
       INSERT INTO media_references (community_id,sha256,url_base,event_created_at,event_id,source_mask)
       SELECT $1, CASE WHEN get_byte(id,30)<7 THEN $3 ELSE encode(sha256(id),'hex') END,
          '',created_at,id,CASE WHEN get_byte(id,31)=1 THEN 3 ELSE 1 END FROM seeded")
       .bind(community.as_uuid()).bind(serde_json::json!([["imeta",format!("url /media/{hash}.jpg")]]))
       .bind(&hash).execute(&mut *tx).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE INDEX source_edit_idx ON events (community_id,channel_id,({})) WHERE kind=40003 AND deleted_at IS NULL; ANALYZE events; ANALYZE media_references; SET LOCAL jit=off;", super::super::MEDIA_EDIT_TARGET_SQL))).execute(&mut *tx).await.unwrap();
    let reader = [0x11; 32];
    let lookup = MediaLookup {
        community,
        sha256: &hash,
        ext: "jpg",
        base,
        pubkey: &reader,
        for_publication: false,
        visible: |_, _| true,
    };
    let needles = media_reference_needles(&hash, "jpg", base);
    for mode in ["auto", "force_generic_plan"] {
        sqlx::query("SELECT set_config('plan_cache_mode',$1,true)")
            .bind(mode)
            .execute(&mut *tx)
            .await
            .unwrap();
        for (pass, index) in [
            (Pass::Readable, "media_references_pkey"),
            (Pass::RetainedPreview, "idx_media_references_link_preview"),
        ] {
            let mut query = query(
                &lookup,
                "reference-index.example.org",
                &needles,
                pass,
                Page::First,
            );
            let mut statement = query.build();
            let args = statement.take_arguments().unwrap().unwrap();
            let statement_sql = statement.sql();
            let plan: serde_json::Value = if mode == "force_generic_plan" {
                // EXPLAIN with bind values substitutes constants even when
                // plan_cache_mode is forced. Ask PostgreSQL for the actual
                // no-values plan, then execute the prepared production query
                // separately under force_generic_plan.
                let explain = format!(
                    "EXPLAIN (GENERIC_PLAN, FORMAT JSON) {}",
                    statement_sql.as_str()
                );
                let row = sqlx::raw_sql(sqlx::AssertSqlSafe(explain))
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
                let result =
                    sqlx::query_with(sqlx::AssertSqlSafe(statement_sql.as_str().to_owned()), args)
                        .fetch_all(&mut *tx)
                        .await
                        .unwrap();
                if matches!(pass, Pass::Readable) {
                    assert_eq!(result.len(), 1);
                }
                sqlx::Row::get(&row, 0)
            } else {
                let explain = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", statement_sql.as_str());
                sqlx::query_scalar_with(sqlx::AssertSqlSafe(explain), args)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap()
            };
            let text = plan.to_string();
            fn candidate_scan(node: &serde_json::Value) -> Option<&serde_json::Value> {
                if node["Alias"] == "mr" {
                    return Some(node);
                }
                node["Plans"].as_array()?.iter().find_map(candidate_scan)
            }
            let scan = candidate_scan(&plan[0]["Plan"]).expect("media_references candidate scan");
            let mut scan_only = scan.clone();
            if let Some(children) = scan_only["Plans"].as_array_mut() {
                // Ignore correlated dedup subplans: the outer candidate scan,
                // not only the exact root-relative dedup check, must use it.
                children.retain(|node| node["Parent Relationship"] != "SubPlan");
            }
            assert!(
                scan_only.to_string().contains(index),
                "{mode} candidate scan missing {index}: {text}"
            );
            if mode == "force_generic_plan" {
                assert!(
                    text.contains("$2"),
                    "forced plan must retain bound parameters: {text}"
                );
            }
            assert!(
                !text.contains("tags_idx"),
                "{mode} visited tags GIN: {text}"
            );
            fn check_source(node: &serde_json::Value) {
                if matches!(node["Alias"].as_str(), Some(alias) if alias == "mr" || alias.starts_with("source"))
                {
                    assert_ne!(
                        node["Node Type"], "Seq Scan",
                        "candidate discovery used a sequential scan: {node}"
                    );
                }
                if let Some(children) = node["Plans"].as_array() {
                    for child in children {
                        check_source(child);
                    }
                }
            }
            check_source(&plan[0]["Plan"]);
            if mode == "auto" && matches!(pass, Pass::Readable) {
                assert_eq!(
                    plan[0]["Plan"]["Actual Rows"], 1,
                    "viral hash should stop at one row: {text}"
                );
                assert_eq!(
                    scan["Actual Rows"], 1,
                    "the B-tree itself must stop after the first readable row: {text}"
                );
            }
        }
    }
}
#[tokio::test]
#[ignore = "requires Postgres"]
async fn shadow_comparison_observes_a_mismatch_without_changing_legacy_authority() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let recorder = DebuggingRecorder::new();
    let measurements = recorder.snapshotter();
    recorder.install().unwrap();
    let (db, community, keys) = setup().await;
    complete_empty(&db).await;
    let hash = "a".repeat(64);
    let base = "https://reference-index.example.org/media";
    let ev = signed(
        &keys,
        9,
        Timestamp::now().as_secs(),
        vec![imeta(&format!("/media/{hash}.jpg"))],
    );
    db.insert_event(Scope::Home(community), &ev).await.unwrap();
    sqlx::query("DELETE FROM media_references WHERE community_id=$1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .unwrap();
    // Leave an idle connection available for the strictly best-effort attempt.
    let (_one, _two, _three) = tokio::try_join!(
        db.pool().acquire(),
        db.pool().acquire(),
        db.pool().acquire()
    )
    .unwrap();
    drop((_one, _two, _three));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while db.pool().num_idle() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        decision(
            &db,
            community,
            &keys,
            &hash,
            base,
            MediaReferenceSource::ShadowCompare
        )
        .await,
        MediaAccess::Allowed
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let snapshot = measurements.snapshot().into_vec();
            if snapshot.iter().any(|(key, _, _, value)| {
                key.key().name() == "buzz_media_reference_shadow_mismatches_total"
                    && matches!(value, DebugValue::Counter(1))
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "legacy" && label.value() == "allowed")
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "index" && label.value() == "no_reference")
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("compare must record a mismatch without changing the result");
}
