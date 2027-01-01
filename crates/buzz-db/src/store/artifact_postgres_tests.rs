//! PostgreSQL regression tests for the production artifact transaction/query seams.
use super::artifact::ArtifactOutcome;
use super::event::{recent_pass_split, EventQuery};
use super::recent_pass::Range;
use crate::{Db, Scope};
use buzz_core::{artifact, CommunityId};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use sqlx::{PgPool, Row as _};
use uuid::Uuid;

struct Fixture {
    db: Db,
    community: CommunityId,
    a: Uuid,
    b: Uuid,
    owner: Keys,
    peer: Keys,
    relay: Keys,
}
impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            crate::migration::run_migrations(&pool).await.unwrap();
        }
        Self::on(Db::from_pool(pool)).await
    }
    /// The fixture on `db`, which is already migrated.
    async fn on(db: Db) -> Self {
        db.maintain_partitions(
            1,
            crate::partition::PartitionMaintenancePolicy {
                create_enabled: true,
                advance_enabled: false,
            },
        )
        .await
        .unwrap();
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
            .bind(community.as_uuid())
            .bind(format!("artifact-{}.test", community.as_uuid()))
            .execute(&db.pool)
            .await
            .unwrap();
        let owner = Keys::generate();
        let peer = Keys::generate();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        for (id, visibility) in [(a, "open"), (b, "private")] {
            sqlx::query("INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by) VALUES($1,$2,$3,$4::channel_visibility,'stream',$5)")
                .bind(community.as_uuid()).bind(id).bind(id.to_string()).bind(visibility).bind(owner.public_key().to_bytes().as_slice()).execute(&db.pool).await.unwrap();
            sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role) VALUES($1,$2,$3,'owner')")
                .bind(community.as_uuid()).bind(id).bind(owner.public_key().to_bytes().as_slice()).execute(&db.pool).await.unwrap();
        }
        Self {
            db,
            community,
            a,
            b,
            owner,
            peer,
            relay: Keys::generate(),
        }
    }
    /// A signed revision of type `buzz.task`, unless `extra` has a `type` tag.
    fn revision(
        &self,
        d: Uuid,
        op: &str,
        home: Uuid,
        prev: Option<&Event>,
        key: &Keys,
        mut extra: Vec<Vec<String>>,
    ) -> Event {
        let artifact_type = match extra.iter().position(|tag| tag[0] == "type") {
            Some(index) => extra.remove(index).swap_remove(1),
            None => "buzz.task".into(),
        };
        let mut tags = vec![
            vec!["ar".into(), "1".into()],
            vec!["d".into(), d.to_string()],
            vec!["h".into(), home.to_string()],
            vec!["type".into(), artifact_type],
            vec!["op".into(), op.into()],
        ];
        if op != "delete" {
            tags.push(vec!["title".into(), "Test".into()]);
        }
        if let Some(e) = prev {
            tags.push(vec!["prev".into(), e.id.to_hex()]);
        }
        tags.extend(extra);
        EventBuilder::new(
            Kind::Custom(45010),
            if op == "delete" { "" } else { "secret" },
        )
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .sign_with_keys(key)
        .unwrap()
    }
    async fn accept(&self, e: &Event, source: Option<Uuid>) -> ArtifactOutcome {
        let env = artifact::validate(e).unwrap();
        self.db
            .accept_artifact(
                Scope::Channel(self.community, env.home),
                e,
                &env,
                source,
                &self.relay,
            )
            .await
            .unwrap()
    }
    /// A generic read of current revisions by the owner with these `#d` values.
    fn d_read(&self, values: &[&str]) -> EventQuery {
        let mut q = EventQuery::for_community(self.community);
        q.kinds = Some(vec![45010]);
        q.pubkey = Some(self.owner.public_key().to_bytes().to_vec());
        q.d_tag_values = Some(values.iter().map(ToString::to_string).collect());
        q
    }
    /// The sorted ids a generic read returns. Its count must agree.
    async fn generic_ids(&self, q: &EventQuery) -> Vec<nostr::EventId> {
        let rows = crate::event::query_events(&self.db.pool, q).await.unwrap();
        let count = crate::event::count_events(&self.db.pool, q).await.unwrap();
        assert_eq!(count, rows.len() as i64);
        let mut ids: Vec<_> = rows.into_iter().map(|e| e.event.id).collect();
        ids.sort();
        ids
    }
    async fn count(&self, key: &Keys, value: serde_json::Value) -> i64 {
        self.query(key, value, true).await.1
    }
    async fn query(
        &self,
        key: &Keys,
        value: serde_json::Value,
        count: bool,
    ) -> (Vec<buzz_core::StoredEvent>, i64) {
        self.db
            .query_artifacts(
                Scope::Community(self.community),
                key.public_key().as_bytes(),
                &artifact::parse_query(&value).unwrap(),
                count,
            )
            .await
            .unwrap()
    }
}
#[tokio::test]
#[ignore = "requires Postgres"]
async fn lifecycle_cas_queries_move_redaction_and_retention() {
    let f = Fixture::new().await;
    let d = Uuid::new_v4();
    let project = |v: &str| vec![vec!["project".to_string(), v.to_string()]];
    let create = f.revision(d, "create", f.a, None, &f.owner, project("A"));
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let x = f.revision(d, "update", f.a, Some(&create), &f.owner, project("B"));
    let y = f.revision(d, "update", f.a, Some(&create), &f.peer, project("B"));
    let (rx, ry) = tokio::join!(f.accept(&x, None), f.accept(&y, None));
    let head = match (rx, ry) {
        (ArtifactOutcome::Accepted(_), ArtifactOutcome::Conflict(..)) => &x,
        (ArtifactOutcome::Conflict(..), ArtifactOutcome::Accepted(_)) => &y,
        other => panic!("exactly one CAS winner: {other:?}"),
    };
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Duplicate
    ));
    let current = |p: &str| serde_json::json!({"artifact":"current","#d":[d],"#project":[p]});
    assert_eq!(f.count(&f.owner, current("A")).await, 0);
    assert_eq!(f.count(&f.owner, current("B")).await, 1);
    // First value in the same tag, never an annotation or reverse-name match.
    let wrong = f.revision(
        d,
        "update",
        f.a,
        Some(head),
        &f.owner,
        vec![
            vec!["project".into(), "C".into(), "B".into()],
            vec!["B".into(), "project".into()],
        ],
    );
    assert!(matches!(
        f.accept(&wrong, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    assert_eq!(f.count(&f.owner, current("B")).await, 0);

    // A move commits only against the source the relay authorized.
    let moved = f.revision(d, "move", f.b, Some(&wrong), &f.owner, vec![]);
    assert!(matches!(
        f.accept(&moved, Some(f.b)).await,
        ArtifactOutcome::Conflict(..)
    ));
    let ArtifactOutcome::Accepted(stored) = f.accept(&moved, Some(f.a)).await else {
        panic!("move accepted");
    };
    let removal = &stored[1];
    assert_eq!(removal.event.kind.as_u16(), 45011);
    assert_eq!(removal.channel_id, Some(f.a));
    assert!(!serde_json::to_string(&removal.event)
        .unwrap()
        .contains(&f.b.to_string()));
    let all = serde_json::json!({"artifact":"current","#d":[d]});
    let history = serde_json::json!({"artifact":"history","#d":[d]});
    assert_eq!(f.count(&f.peer, all.clone()).await, 0);
    assert_eq!(f.count(&f.peer, history.clone()).await, 3);
    assert_eq!(f.count(&f.owner, history.clone()).await, 4);

    // Expiring an earlier payload keeps its identity reserved.
    let retention = |id: nostr::EventId| {
        sqlx::query("DELETE FROM events WHERE community_id=$1 AND id=$2")
            .bind(f.community.as_uuid())
            .bind(id.as_bytes().to_vec())
    };
    assert_eq!(
        retention(create.id)
            .execute(&f.db.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Duplicate
    ));

    // Redaction is the generic soft delete: the head stays, its payload is hidden
    // everywhere and may then be purged.
    assert!(f
        .db
        .soft_delete_event_and_update_thread(
            Scope::Community(f.community),
            moved.id.as_bytes(),
            None,
            None
        )
        .await
        .unwrap());
    assert_eq!(f.count(&f.owner, all.clone()).await, 0);
    assert_eq!(f.count(&f.owner, history.clone()).await, 2);
    assert_eq!(
        retention(moved.id)
            .execute(&f.db.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert!(f
        .db
        .soft_delete_event_and_update_thread(
            Scope::Community(f.community),
            removal.event.id.as_bytes(),
            None,
            None
        )
        .await
        .is_err());

    let deleted = f.revision(d, "delete", f.b, Some(&moved), &f.owner, vec![]);
    assert!(matches!(
        f.accept(&deleted, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    assert_eq!(f.count(&f.owner, all.clone()).await, 0);
    let update = f.revision(d, "update", f.b, Some(&deleted), &f.owner, vec![]);
    assert!(matches!(
        f.accept(&update, None).await,
        ArtifactOutcome::Rejected(_)
    ));
    let restore = f.revision(d, "restore", f.b, Some(&deleted), &f.peer, vec![]);
    assert!(matches!(
        f.accept(&restore, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    assert_eq!(f.count(&f.owner, all.clone()).await, 1);
    // Reads observe removed private membership.
    sqlx::query(
        "UPDATE channel_members SET removed_at=now() WHERE community_id=$1 AND channel_id=$2",
    )
    .bind(f.community.as_uuid())
    .bind(f.b)
    .execute(&f.db.pool)
    .await
    .unwrap();
    assert_eq!(f.count(&f.owner, all).await, 0);
    f.db.validate_deletion_serving_catalog().await.unwrap();
}

/// An artifact in a system channel is read only by a query whose `#h` names
/// that channel (NIP-CL), even when the channel is open.
/// Mutation: drop the `channel_type` condition from `query_artifacts` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn system_channel_artifacts_are_read_only_by_name() {
    let f = Fixture::new().await;
    let system = Uuid::new_v4();
    sqlx::query("INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by) VALUES($1,$2,$3,'open','system',$4)")
        .bind(f.community.as_uuid())
        .bind(system)
        .bind(system.to_string())
        .bind(f.owner.public_key().to_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .unwrap();
    for home in [f.a, system] {
        let create = f.revision(Uuid::new_v4(), "create", home, None, &f.owner, vec![]);
        assert!(matches!(
            f.accept(&create, None).await,
            ArtifactOutcome::Accepted(_)
        ));
    }
    for reader in [&f.owner, &f.peer] {
        let (events, _) = f
            .query(reader, serde_json::json!({"artifact":"current"}), false)
            .await;
        let homes: Vec<_> = events.iter().map(|e| e.channel_id).collect();
        assert_eq!(homes, [Some(f.a)], "no #h");
        assert_eq!(
            f.count(reader, serde_json::json!({"artifact":"current"}))
                .await,
            1
        );
        let named = serde_json::json!({"artifact":"current","#h":[system.to_string()]});
        let (events, _) = f.query(reader, named.clone(), false).await;
        let homes: Vec<_> = events.iter().map(|e| e.channel_id).collect();
        assert_eq!(homes, [Some(system)], "#h names the system channel");
        assert_eq!(f.count(reader, named).await, 1);
    }
}

/// An artifact in an unlisted open channel is read by a non-member only
/// through a query whose `#h` names that channel; a member reads it as usual.
/// Mutation: drop the unlisted condition from `query_artifacts` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn unlisted_channel_artifacts_are_read_by_name_for_non_members() {
    let f = Fixture::new().await;
    let unlisted = Uuid::new_v4();
    sqlx::query("INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by,unlisted) VALUES($1,$2,$3,'open','stream',$4,TRUE)")
        .bind(f.community.as_uuid())
        .bind(unlisted)
        .bind(unlisted.to_string())
        .bind(f.owner.public_key().to_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO channel_members(community_id,channel_id,pubkey,role) VALUES($1,$2,$3,'owner')",
    )
    .bind(f.community.as_uuid())
    .bind(unlisted)
    .bind(f.owner.public_key().to_bytes().as_slice())
    .execute(&f.db.pool)
    .await
    .unwrap();
    for home in [f.a, unlisted] {
        let create = f.revision(Uuid::new_v4(), "create", home, None, &f.owner, vec![]);
        assert!(matches!(
            f.accept(&create, None).await,
            ArtifactOutcome::Accepted(_)
        ));
    }
    let unnamed = serde_json::json!({"artifact":"current"});
    let named = serde_json::json!({"artifact":"current","#h":[unlisted.to_string()]});
    let homes = |events: Vec<buzz_core::StoredEvent>| {
        let mut homes: Vec<_> = events.iter().map(|e| e.channel_id).collect();
        homes.sort();
        homes
    };

    // The member reads both without naming either.
    let (events, _) = f.query(&f.owner, unnamed.clone(), false).await;
    let mut both = vec![Some(f.a), Some(unlisted)];
    both.sort();
    assert_eq!(homes(events), both, "member without #h");

    // A non-member reads the unlisted one only by naming it.
    let (events, _) = f.query(&f.peer, unnamed.clone(), false).await;
    assert_eq!(homes(events), [Some(f.a)], "non-member without #h");
    assert_eq!(f.count(&f.peer, unnamed).await, 1);
    let (events, _) = f.query(&f.peer, named.clone(), false).await;
    assert_eq!(homes(events), [Some(unlisted)], "non-member #h names it");
    assert_eq!(f.count(&f.peer, named).await, 1);
}

/// An artifact in a channel of a type added later is read only by a query
/// whose `#h` names that channel, like a system channel (NIP-CL).
/// Mutation: put back `c.channel_type <> 'system'` in `query_artifacts` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifacts_of_a_later_channel_type_are_read_only_by_name() {
    use super::legacy_channel_types_postgres_tests::{scratch_db_with_future_type, FUTURE_TYPE};
    let (db, _scratch) = scratch_db_with_future_type().await;
    let f = Fixture::on(db).await;
    let later = Uuid::new_v4();
    sqlx::query("INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by) VALUES($1,$2,$3,'open',$4::channel_type,$5)")
        .bind(f.community.as_uuid())
        .bind(later)
        .bind(later.to_string())
        .bind(FUTURE_TYPE)
        .bind(f.owner.public_key().to_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .unwrap();
    let mut ds = Vec::new();
    for home in [f.a, later] {
        let d = Uuid::new_v4();
        let create = f.revision(d, "create", home, None, &f.owner, vec![]);
        assert!(matches!(
            f.accept(&create, None).await,
            ArtifactOutcome::Accepted(_)
        ));
        let update = f.revision(d, "update", home, Some(&create), &f.owner, vec![]);
        assert!(matches!(
            f.accept(&update, None).await,
            ArtifactOutcome::Accepted(_)
        ));
        ds.push(d.to_string());
    }
    // History needs `#d`; both queries name both artifacts.
    for (view, per_channel) in [("current", 1), ("history", 2)] {
        let unnamed = serde_json::json!({ "artifact": view, "#d": ds });
        let (events, _) = f.query(&f.owner, unnamed.clone(), false).await;
        let homes: Vec<_> = events.iter().map(|e| e.channel_id).collect();
        assert_eq!(homes, vec![Some(f.a); per_channel], "{view} without #h");
        assert_eq!(f.count(&f.owner, unnamed).await, per_channel as i64);

        let named = serde_json::json!({ "artifact": view, "#d": ds, "#h": [later.to_string()] });
        let (events, _) = f.query(&f.owner, named.clone(), false).await;
        let homes: Vec<_> = events.iter().map(|e| e.channel_id).collect();
        assert_eq!(
            homes,
            vec![Some(later); per_channel],
            "{view} #h names the channel"
        );
        assert_eq!(f.count(&f.owner, named).await, per_channel as i64);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn repeated_moves_get_distinct_source_safe_markers() {
    let f = Fixture::new().await;
    let d = Uuid::new_v4();
    let create = f.revision(d, "create", f.a, None, &f.owner, vec![]);
    let there = f.revision(d, "move", f.b, Some(&create), &f.owner, vec![]);
    let back = f.revision(d, "move", f.a, Some(&there), &f.owner, vec![]);
    let again = f.revision(d, "move", f.b, Some(&back), &f.owner, vec![]);
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let mut markers = Vec::new();
    for (event, source, replaced) in [
        (&there, f.a, &create),
        (&back, f.b, &there),
        (&again, f.a, &back),
    ] {
        let ArtifactOutcome::Accepted(stored) = f.accept(event, Some(source)).await else {
            panic!("move accepted");
        };
        let marker = stored[1].event.clone();
        // Only `prev` distinguishes same-second markers for one source.
        let tags: Vec<_> = marker.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert_eq!(
            tags,
            [
                vec!["ar".to_string(), "1".into()],
                vec!["d".into(), d.to_string()],
                vec!["h".into(), source.to_string()],
                vec!["reason".into(), "moved".into()],
                vec!["prev".into(), replaced.id.to_hex()],
            ]
        );
        markers.push(marker.id);
    }
    assert_ne!(markers[0], markers[2]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn root_anchor_and_tenant_boundaries() {
    let f = Fixture::new().await;
    let d = Uuid::new_v4();
    let invalid = f.revision(
        d,
        "create",
        f.a,
        None,
        &f.owner,
        vec![vec!["root".into(), "a".repeat(64)]],
    );
    assert!(matches!(
        f.accept(&invalid, None).await,
        ArtifactOutcome::Rejected(_)
    ));
    let anchor = EventBuilder::new(Kind::Custom(9), "anchor")
        .tags([Tag::parse(["h", &f.a.to_string()]).unwrap()])
        .sign_with_keys(&f.owner)
        .unwrap();
    f.db.insert_event(Scope::Channel(f.community, f.a), &anchor)
        .await
        .unwrap();
    let root = || vec![vec!["root".to_string(), anchor.id.to_hex()]];
    let create = f.revision(d, "create", f.a, None, &f.owner, root());
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    // Later loss of the anchor does not block edits that keep it.
    sqlx::query("UPDATE events SET deleted_at=now() WHERE community_id=$1 AND id=$2")
        .bind(f.community.as_uuid())
        .bind(anchor.id.as_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .unwrap();
    let update = f.revision(d, "update", f.a, Some(&create), &f.peer, root());
    assert!(matches!(
        f.accept(&update, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let bad_delete = f.revision(d, "delete", f.a, Some(&update), &f.owner, vec![]);
    assert!(matches!(
        f.accept(&bad_delete, None).await,
        ArtifactOutcome::Rejected(_)
    ));
    let other = Fixture::new().await;
    assert!(!other
        .db
        .artifact_accepted(Scope::Community(other.community), create.id.as_bytes())
        .await
        .unwrap());
    let same_id = other.revision(d, "create", other.a, None, &other.owner, vec![]);
    assert!(matches!(
        other.accept(&same_id, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    assert_eq!(
        other
            .count(
                &other.owner,
                serde_json::json!({"artifact":"history","#d":[d]})
            )
            .await,
        1
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_artifacts_on_ttl_channel_commit() {
    let f = Fixture::new().await;
    sqlx::query("UPDATE channels SET ttl_seconds=60 WHERE community_id=$1 AND id=$2")
        .bind(f.community.as_uuid())
        .bind(f.a)
        .execute(&f.db.pool)
        .await
        .unwrap();
    let a = f.revision(Uuid::new_v4(), "create", f.a, None, &f.owner, vec![]);
    let b = f.revision(Uuid::new_v4(), "create", f.a, None, &f.peer, vec![]);
    let (a, b) = tokio::join!(f.accept(&a, None), f.accept(&b, None));
    assert!(matches!(a, ArtifactOutcome::Accepted(_)));
    assert!(matches!(b, ArtifactOutcome::Accepted(_)));
    let live: bool = sqlx::query_scalar(
        "SELECT ttl_deadline>now() FROM channels WHERE community_id=$1 AND id=$2",
    )
    .bind(f.community.as_uuid())
    .bind(f.a)
    .fetch_one(&f.db.pool)
    .await
    .unwrap();
    assert!(live);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn quiescing_community_rejects_artifact_at_admission_before_coordinate_lock() {
    let f = Fixture::new().await;
    let d = Uuid::new_v4();
    let create = f.revision(d, "create", f.a, None, &f.owner, vec![]);
    let env = artifact::validate(&create).unwrap();
    crate::test_support::quiesce_community_for_tests(&f.db.pool, f.community).await;

    // Hold the artifact coordinate lock. Admission must reject before
    // `accept_artifact` reaches it, so the write cannot queue behind it.
    let mut holder = f.db.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("artifact:{}:{}", f.community.as_uuid(), env.id))
        .execute(&mut *holder)
        .await
        .unwrap();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.db.accept_artifact(
            Scope::Channel(f.community, env.home),
            &create,
            &env,
            None,
            &f.relay,
        ),
    )
    .await
    .expect("admission must reject before waiting on the coordinate lock")
    .expect_err("a quiescing community must reject artifact writes");
    holder.rollback().await.unwrap();
    assert!(
        crate::test_support::is_admission_rejection(&error),
        "expected entry admission rejection, got: {error:#}"
    );

    let persisted: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM events WHERE community_id=$1 AND id=$2), \
                (SELECT count(*) FROM artifact_heads WHERE community_id=$1 AND artifact_id=$3)",
    )
    .bind(f.community.as_uuid())
    .bind(create.id.as_bytes().as_slice())
    .bind(env.id)
    .fetch_one(&f.db.pool)
    .await
    .unwrap();
    assert_eq!(
        persisted,
        (0, 0),
        "a rejected artifact must persist nothing"
    );
}

/// A non-create revision whose head lives outside the channel the caller
/// authorized answers exactly like a missing artifact, before the revision,
/// type, deleted and root checks could describe the head.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn head_outside_authorized_channel_matches_missing_head() {
    let f = Fixture::new().await;
    let d = Uuid::new_v4();
    let create = f.revision(d, "create", f.a, None, &f.owner, vec![]);
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let gone = Uuid::new_v4();
    let deleted_d = Uuid::new_v4();
    let deleted_create = f.revision(deleted_d, "create", f.a, None, &f.owner, vec![]);
    assert!(matches!(
        f.accept(&deleted_create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let deleted = f.revision(
        deleted_d,
        "delete",
        f.a,
        Some(&deleted_create),
        &f.owner,
        vec![],
    );
    assert!(matches!(
        f.accept(&deleted, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let retyped = {
        let mut tags: Vec<Vec<String>> = vec![
            vec!["ar".into(), "1".into()],
            vec!["d".into(), d.to_string()],
            vec!["h".into(), f.b.to_string()],
            vec!["type".into(), "buzz.note".into()],
            vec!["op".into(), "update".into()],
            vec!["title".into(), "Test".into()],
        ];
        tags.push(vec!["prev".into(), create.id.to_hex()]);
        EventBuilder::new(Kind::Custom(45010), "secret")
            .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
            .sign_with_keys(&f.peer)
            .unwrap()
    };
    let cases = [
        (
            "missing",
            f.revision(gone, "update", f.b, Some(&create), &f.peer, vec![]),
            None,
        ),
        (
            "current prev",
            f.revision(d, "update", f.b, Some(&create), &f.peer, vec![]),
            None,
        ),
        (
            "stale prev",
            f.revision(d, "update", f.b, Some(&deleted), &f.peer, vec![]),
            None,
        ),
        ("other type", retyped, None),
        (
            "delete",
            f.revision(d, "delete", f.b, Some(&create), &f.peer, vec![]),
            None,
        ),
        (
            "restore deleted",
            f.revision(deleted_d, "restore", f.b, Some(&deleted), &f.peer, vec![]),
            None,
        ),
        (
            "update deleted",
            f.revision(deleted_d, "update", f.b, Some(&deleted), &f.peer, vec![]),
            None,
        ),
        (
            "move from unauthorized source",
            f.revision(d, "move", f.b, Some(&create), &f.peer, vec![]),
            Some(f.b),
        ),
    ];
    for (case, event, source) in cases {
        match f.accept(&event, source).await {
            ArtifactOutcome::Conflict(reason) => {
                assert_eq!(reason, super::artifact::HEAD_UNAVAILABLE, "{case}")
            }
            other => panic!("{case}: {other:?}"),
        }
    }
    // Positive control: the same revision homed where the head lives.
    let update = f.revision(d, "update", f.a, Some(&create), &f.peer, vec![]);
    assert!(matches!(
        f.accept(&update, None).await,
        ArtifactOutcome::Accepted(_)
    ));
}

/// Sync's complete-set read: keyset pages by `d` share one snapshot, so a
/// change committed after it opens is in no page. Mutation: drop the
/// `REPEATABLE READ` statement → the late create appears in a later page →
/// RED. Mutation: drop the `a.artifact_id>` keyset bound → pages repeat → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn sync_snapshot_pages_are_one_cut_and_head_includes_deletions() {
    let f = Fixture::new().await;
    let mut ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
    ids.sort();
    let mut heads = vec![];
    for d in &ids {
        let create = f.revision(*d, "create", f.a, None, &f.owner, vec![]);
        assert!(matches!(
            f.accept(&create, None).await,
            ArtifactOutcome::Accepted(_)
        ));
        heads.push(create);
    }
    // A deleted artifact leaves the set but stays visible to the head view.
    let deleted = f.revision(ids[4], "delete", f.a, Some(&heads[4]), &f.owner, vec![]);
    assert!(matches!(
        f.accept(&deleted, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let reader = f.owner.public_key();
    let mut snapshot =
        f.db.open_artifact_snapshot(Scope::Channels(f.community, vec![f.a]), reader.as_bytes())
            .await
            .unwrap()
            .unwrap();
    let first = snapshot.next_page(&[], 2).await.unwrap();
    // Committed after the snapshot opened, and its `d` sorts after the first
    // page, so only a fresh snapshot per page would return it.
    let late = loop {
        let d = Uuid::new_v4();
        if d > ids[1] {
            break d;
        }
    };
    let late_create = f.revision(late, "create", f.a, None, &f.owner, vec![]);
    assert!(matches!(
        f.accept(&late_create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let mut seen: Vec<_> = first.iter().map(|e| e.event.id).collect();
    loop {
        let page = snapshot.next_page(&[], 2).await.unwrap();
        if page.is_empty() {
            break;
        }
        seen.extend(page.iter().map(|e| e.event.id));
    }
    snapshot.finish().await.unwrap();
    assert_eq!(seen, heads[..4].iter().map(|e| e.id).collect::<Vec<_>>());

    // Predicates apply inside the snapshot.
    let mut filtered =
        f.db.open_artifact_snapshot(Scope::Channels(f.community, vec![f.a]), reader.as_bytes())
            .await
            .unwrap()
            .unwrap();
    let none = filtered
        .next_page(&[("type".into(), vec!["other".into()])], 10)
        .await
        .unwrap();
    assert!(none.is_empty());

    // A private channel the reader cannot read refuses the whole sync.
    assert!(matches!(
        f.db.open_artifact_snapshot(
            Scope::Channels(f.community, vec![f.a, f.b]),
            f.peer.public_key().as_bytes()
        )
        .await
        .unwrap(),
        Err(super::artifact_query::SnapshotDenied::Restricted)
    ));
    // So does a channel that does not exist.
    assert!(matches!(
        f.db.open_artifact_snapshot(
            Scope::Channels(f.community, vec![Uuid::new_v4()]),
            reader.as_bytes()
        )
        .await
        .unwrap(),
        Err(super::artifact_query::SnapshotDenied::Restricted)
    ));

    let (head, is_deletion) =
        f.db.artifact_head(
            Scope::Community(f.community),
            reader.as_bytes(),
            ids[4],
            &[],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.event.id, deleted.id);
    assert!(is_deletion);
    let (head, is_deletion) =
        f.db.artifact_head(
            Scope::Community(f.community),
            reader.as_bytes(),
            ids[0],
            &[],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.event.id, heads[0].id);
    assert!(!is_deletion);
    let (view, _) = f
        .query(
            &f.owner,
            serde_json::json!({"artifact":"head","#d":[ids[4], ids[0]]}),
            false,
        )
        .await;
    let mut view: Vec<_> = view.iter().map(|e| e.event.id).collect();
    view.sort();
    let mut expected = vec![deleted.id, heads[0].id];
    expected.sort();
    assert_eq!(view, expected);
    assert_eq!(
        f.count(
            &f.owner,
            serde_json::json!({"artifact":"current","#d":[ids[4]]})
        )
        .await,
        0
    );
    // A reader who cannot read the head's channel learns nothing.
    let private = Uuid::new_v4();
    let create = f.revision(private, "create", f.b, None, &f.owner, vec![]);
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    assert!(f
        .db
        .artifact_head(
            Scope::Community(f.community),
            f.peer.public_key().as_bytes(),
            private,
            &[]
        )
        .await
        .unwrap()
        .is_none());
}

/// A member demoted to writer, or promoted back, is told through artifact
/// sync: the demotion is a removed-channel tombstone (the writer can no longer
/// read the channel), and the promotion re-delivers the channel's artifacts.
/// Mutation: drop the `role = 'writer'` arm of the tombstone query, or the
/// writer clause of the upsert's `sync_modified_at` bump → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn demotion_to_writer_is_a_removed_channel_tombstone_and_promotion_redelivers() {
    use buzz_core::channel::MemberRole;
    let f = Fixture::new().await;
    let peer = f.peer.public_key().to_bytes();
    let owner = f.owner.public_key().to_bytes();
    let scope = || Scope::Channel(f.community, f.b);
    let create = f.revision(Uuid::new_v4(), "create", f.b, None, &f.owner, vec![]);
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    f.db.add_member(scope(), &peer, MemberRole::Member, Some(&owner))
        .await
        .unwrap();
    let query = artifact::parse_query(&serde_json::json!({"artifact":"current"})).unwrap();
    let candidates = |since| {
        let (db, community, peer, query) = (&f.db, f.community, peer, &query);
        async move {
            let until = db
                .artifact_sync_boundary(Scope::Home(community))
                .await
                .unwrap()
                .0;
            db.artifact_sync_candidates(
                Scope::Community(community),
                &peer,
                Some(since),
                until,
                None,
                query,
            )
            .await
            .unwrap()
        }
    };
    let since =
        f.db.artifact_sync_boundary(Scope::Home(f.community))
            .await
            .unwrap()
            .0;

    // Demotion: the channel is gone for this reader.
    f.db.add_member(scope(), &peer, MemberRole::Writer, Some(&owner))
        .await
        .unwrap();
    let after_demotion = candidates(since).await;
    assert!(
        after_demotion
            .iter()
            .any(|c| c.removed_channel == Some(f.b) && c.artifact_id.is_none()),
        "demotion tombstones the channel: {} candidates",
        after_demotion.len()
    );

    // Promotion: the artifacts are delivered again, with no tombstone.
    let since =
        f.db.artifact_sync_boundary(Scope::Home(f.community))
            .await
            .unwrap()
            .0;
    f.db.add_member(scope(), &peer, MemberRole::Member, Some(&owner))
        .await
        .unwrap();
    let after_promotion = candidates(since).await;
    assert!(
        after_promotion.iter().any(|c| c.artifact_id.is_some()),
        "promotion re-delivers the channel's artifacts: {} candidates",
        after_promotion.len()
    );
    assert!(after_promotion.iter().all(|c| c.removed_channel.is_none()));
}

/// A sync pass finds the channels deleted or opened in its window by index,
/// so its cost does not grow with the community's channels.
/// Mutation: drop `idx_channels_deleted`, `idx_channels_artifact_access_gain`,
/// or the query's `> 'epoch'` test → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn sync_candidates_read_only_the_channels_that_changed() {
    let f = Fixture::new().await;
    let artifact = Uuid::new_v4();
    let create = f.revision(artifact, "create", f.a, None, &f.owner, vec![]);
    assert!(matches!(
        f.accept(&create, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    // Enough channels and artifacts that starting from either one costs more
    // than an index. Some channels were deleted or opened before the window.
    sqlx::query(
        "WITH quiet AS (INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by,deleted_at,artifact_access_modified_at) \
         SELECT $1,gen_random_uuid(),'quiet-'||n,'open','stream',$2, \
                CASE WHEN n%10=0 THEN now()-interval '1 day' END, \
                CASE WHEN n%10=1 THEN now()-interval '1 day' ELSE 'epoch' END \
         FROM generate_series(1,3000) n RETURNING id) \
         INSERT INTO artifact_heads(community_id,artifact_id,event_id,channel_id,artifact_type,modified_at) \
         SELECT $1,gen_random_uuid(),sha256(id::text::bytea),id,'doc',now()-interval '1 day' FROM quiet",
    )
    .bind(f.community.as_uuid())
    .bind(f.owner.public_key().to_bytes().as_slice())
    .execute(&f.db.pool)
    .await
    .unwrap();
    let since: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&f.db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE channels SET deleted_at=clock_timestamp() WHERE community_id=$1 AND id=$2")
        .bind(f.community.as_uuid())
        .bind(f.b)
        .execute(&f.db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE channels SET artifact_access_modified_at=clock_timestamp() WHERE community_id=$1 AND id=$2")
        .bind(f.community.as_uuid())
        .bind(f.a)
        .execute(&f.db.pool)
        .await
        .unwrap();

    let mut conn = f.db.pool.acquire().await.unwrap();
    // Only production SQL and values this test made are concatenated. EXECUTE
    // is what makes the plan mode apply: EXPLAIN with binds always plans anew.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ANALYZE channels, artifact_heads; PREPARE sync_candidates(uuid,bytea,timestamptz,timestamptz,timestamptz,int,text,text[],uuid[],bigint,text[],boolean) AS {}",
        super::artifact_sync::CANDIDATES
    )))
    .execute(&mut *conn)
    .await
    .unwrap();
    let execute = format!(
        "EXECUTE sync_candidates('{}','\\x{}','{}',clock_timestamp(),NULL,NULL,NULL,'{{}}','{{}}',101,'{{{}}}',false)",
        f.community.as_uuid(),
        f.owner.public_key().to_hex(),
        since.to_rfc3339(),
        buzz_core::channel::LEGACY_CHANNEL_TYPES.join(",")
    );
    for mode in ["force_custom_plan", "force_generic_plan"] {
        sqlx::query("SELECT set_config('plan_cache_mode',$1,false)")
            .bind(mode)
            .execute(&mut *conn)
            .await
            .unwrap();
        let rows: Vec<(chrono::DateTime<chrono::Utc>, i32, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(execute.clone()))
                .persistent(false)
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        let found: Vec<_> = rows
            .into_iter()
            .map(|(_, source, id)| (source, id))
            .collect();
        assert_eq!(
            found,
            [(4, f.b.to_string()), (5, artifact.to_string())],
            "{mode}"
        );
        let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {execute}"
        )))
        .persistent(false)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        let read = channel_rows_read(&plan[0]["Plan"], "");
        assert!(
            (1.0..=10.0).contains(&read),
            "{mode} read {read} channel rows: {plan}"
        );
    }
}

/// The `channels` rows and index entries that the scans of an analyzed plan
/// read, whether or not a filter or an index intersection then dropped them.
/// `table` is the one the parent node reads: bitmap index scans do not name it.
fn channel_rows_read(node: &serde_json::Value, table: &str) -> f64 {
    let number = |key: &str| node[key].as_f64().unwrap_or(0.0);
    let table = node["Relation Name"].as_str().unwrap_or(table);
    let is_scan = node["Node Type"]
        .as_str()
        .is_some_and(|kind| kind.ends_with("Scan"));
    let own = if is_scan && table == "channels" {
        (number("Actual Rows")
            + number("Rows Removed by Filter")
            + number("Rows Removed by Index Recheck"))
            * number("Actual Loops")
    } else {
        0.0
    };
    let children = node["Plans"].as_array().into_iter().flatten();
    own + children
        .map(|child| channel_rows_read(child, table))
        .sum::<f64>()
}

/// A `#type` page tests the head's type, not the events' tags: a tag test
/// reads every revision of that type, so its cost grows with edits.
/// Mutation: test `#type` on `e.tags` instead of `a.artifact_type` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn type_page_tests_the_head_type_not_revision_tags() {
    let f = Fixture::new().await;
    let mut heads = vec![edited_task(&f, 5).await, edited_task(&f, 5).await];
    let note_type = vec![vec!["type".into(), "buzz.note".into()]];
    let note = f.revision(Uuid::new_v4(), "create", f.a, None, &f.owner, note_type);
    assert!(matches!(
        f.accept(&note, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    let filter = serde_json::json!({"artifact":"current","#type":["buzz.task"],"limit":256});
    let (page, _) = f.query(&f.owner, filter.clone(), false).await;
    let mut page: Vec<_> = page.into_iter().map(|e| e.event.id).collect();
    page.sort();
    heads.sort();
    assert_eq!(page, heads);
    assert_eq!(f.count(&f.owner, filter.clone()).await, 2);

    let mut qb = sqlx::QueryBuilder::new("EXPLAIN (FORMAT JSON) ");
    let query = artifact::parse_query(&filter).unwrap();
    super::artifact_query::push_page_query(
        &mut qb,
        f.community,
        f.owner.public_key().as_bytes(),
        &query,
    );
    let plan: serde_json::Value = qb.build_query_scalar().fetch_one(&f.db.pool).await.unwrap();
    assert_reads_heads_not_revision_tags(&plan);
}

/// An artifact page or count runs with a 2 s deadline and without JIT,
/// whose compile time a short read cannot amortize.
/// Mutation: drop `jit = off` from the query settings → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_query_settings_bound_the_statement_and_turn_off_jit() {
    let f = Fixture::new().await;
    let mut tx = f.db.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL jit = on")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql(super::artifact_query::QUERY_SETTINGS_SQL)
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut settings = vec![];
    for name in ["SHOW jit", "SHOW statement_timeout"] {
        let value: String = sqlx::query_scalar(name).fetch_one(&mut *tx).await.unwrap();
        settings.push(value);
    }
    assert_eq!(settings, ["off", "2s"]);
}

/// A generic `#d` read or count of revisions finds the named heads by key in
/// the read's channels, then reads those events by id alone, even in a cached
/// generic plan for a reader with many channels. A recent read reaches only
/// recent partitions. The tag match alone reads every revision the other
/// predicates select.
/// Mutations: return `None` from `artifact_head_keys`, drop `LIMIT 1`, the
/// range or either `ah.` channel test from `push_events_source`, or drop the
/// lookup from `per_channel_scope`, `recent_pass_split` or
/// `push_artifact_d_tag_predicate` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn generic_d_read_finds_heads_by_key() {
    let f = Fixture::new().await;
    let mut q = f.d_read(&[&Uuid::new_v4().to_string()]);
    // Small enough for a read without global events to go channel by channel.
    q.limit = Some(1);
    let many: Vec<_> = (0..400).map(|_| Uuid::new_v4()).collect();
    let scoped = |set: &dyn Fn(&mut EventQuery)| {
        let mut q = q.clone();
        set(&mut q);
        q
    };
    let reads = [
        scoped(&|q| q.channel_ids = Some(many.clone())),
        scoped(&|q| {
            q.channel_ids = Some(many.clone());
            q.channel_ids_include_global = false;
        }),
        scoped(&|q| q.channel_id = Some(f.a)),
        scoped(&|q| q.global_only = true),
    ];
    let mut conn = f.db.pool.acquire().await.unwrap();
    // The tables are too small for an index to win on cost.
    sqlx::raw_sql("SET enable_seqscan = off")
        .execute(&mut *conn)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    for (mut q, recent) in reads
        .into_iter()
        .flat_map(|q| [(q.clone(), false), (q, true)])
    {
        q.since = recent.then(|| now - chrono::Duration::hours(1));
        let range = recent_pass_split(&q, now).map_or(Range::All, Range::Recent);
        let page = super::event::build_query_events_sql(&q, range, 1, false);
        let count = super::event::count_events_sql(&q, false);
        for qb in [page, count] {
            assert_reads_named_heads(&mut conn, qb.sql().as_str(), recent).await;
        }
    }
}

/// The generic plan of `sql` finds heads by key and channel, then events by id
/// alone, in recent partitions only when `recent`.
async fn assert_reads_named_heads(conn: &mut sqlx::PgConnection, sql: &str, recent: bool) {
    assert!(!sql.contains("unnest"), "once per channel: {sql}");
    assert!(!sql.contains("tags @>"), "matches keys twice: {sql}");
    // Binding the values would plan with them, whatever the cache mode.
    let explain = format!("EXPLAIN (FORMAT JSON, GENERIC_PLAN) {sql}");
    let plan: serde_json::Value = sqlx::raw_sql(sqlx::AssertSqlSafe(explain))
        .fetch_one(conn)
        .await
        .unwrap()
        .get(0);
    let mut scans = vec![];
    plan_scans(&plan[0]["Plan"], &mut scans);
    let head_lookup = |(name, conditions): &(String, String)| {
        name == "artifact_heads"
            && conditions.contains("artifact_id = ANY ($")
            && conditions.contains("channel_id")
    };
    assert!(scans.iter().any(head_lookup), "{plan}");
    let events: Vec<_> = scans
        .iter()
        .filter(|(name, _)| name.starts_with("events"))
        .collect();
    assert!(!events.is_empty(), "{plan}");
    for (name, conditions) in events {
        assert!(
            conditions.contains("id = ah.event_id")
                && !conditions.contains("channel_id")
                && conditions.contains("created_at >= '") == recent,
            "{name}: {conditions}"
        );
    }
}

/// The head lookup keeps the result of a generic `#d` read: the current
/// revision of each named artifact, deletions included, and nothing for a
/// value that names none. A `#p` read, which has no head lookup, returns the
/// same, except deletions, which have no `p` tag. Explicit ids still read an
/// earlier revision.
/// Mutation: drop the `#p` test from `artifact_head_keys` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn generic_d_read_returns_the_named_heads() {
    let f = Fixture::new().await;
    let peer = f.peer.public_key().to_hex();
    let revise = async |d: Uuid, op: &str, prev: Option<&Event>| {
        let mut mention = vec![vec!["p".into(), peer.clone()]];
        mention.retain(|_| op != "delete");
        let event = f.revision(d, op, f.a, prev, &f.owner, mention);
        let outcome = f.accept(&event, None).await;
        assert!(matches!(outcome, ArtifactOutcome::Accepted(_)), "{op}");
        event
    };
    // Letters, so that the uppercase form differs.
    let (edited, deleted) = (Uuid::from_u128(0xabcdef), Uuid::new_v4());
    let create = revise(edited, "create", None).await;
    let update = revise(edited, "update", Some(&create)).await.id;
    let live = revise(deleted, "create", None).await;
    let tombstone = revise(deleted, "delete", Some(&live)).await.id;
    revise(Uuid::new_v4(), "create", None).await;

    let (edited, deleted) = (edited.to_string(), deleted.to_string());
    let uppercase = edited.to_uppercase();
    let unknown = Uuid::new_v4().to_string();
    let cases: [(&[&str], Vec<nostr::EventId>); 6] = [
        (&[&edited], vec![update]),
        (&[&deleted], vec![tombstone]),
        (&[&edited, "x", &deleted], vec![update, tombstone]),
        (&[&unknown], vec![]),
        (&["x"], vec![]),
        (&[&uppercase], vec![]),
    ];
    for (values, mut expected) in cases {
        expected.sort();
        let mut q = f.d_read(values);
        assert_eq!(f.generic_ids(&q).await, expected, "{values:?}");
        q.p_tag_hex = Some(peer.clone());
        expected.retain(|id| *id != tombstone);
        assert_eq!(f.generic_ids(&q).await, expected, "#p, {values:?}");
    }

    // The reader's channels and the time bounds still apply to a named head.
    let mut hidden = f.d_read(&[&edited]);
    for include_global in [true, false] {
        hidden.channel_ids_include_global = include_global;
        hidden.channel_ids = Some(vec![f.b]);
        assert!(f.generic_ids(&hidden).await.is_empty());
        hidden.channel_ids = Some(vec![f.a, f.b]);
        assert_eq!(f.generic_ids(&hidden).await, [update]);
    }
    hidden.channel_ids = None;
    for (channel, expected) in [(f.a, vec![update]), (f.b, vec![])] {
        hidden.channel_id = Some(channel);
        assert_eq!(f.generic_ids(&hidden).await, expected);
    }
    hidden.channel_id = None;
    hidden.global_only = true;
    assert!(f.generic_ids(&hidden).await.is_empty());
    hidden.global_only = false;
    let day_ago = chrono::Utc::now() - chrono::Duration::days(1);
    hidden.since = Some(day_ago);
    assert_eq!(f.generic_ids(&hidden).await, [update]);
    hidden.since = None;
    hidden.until = Some(day_ago);
    assert!(f.generic_ids(&hidden).await.is_empty());

    let mut by_id = f.d_read(&[&edited]);
    by_id.ids = Some(vec![create.id.as_bytes().to_vec()]);
    assert_eq!(f.generic_ids(&by_id).await, [create.id]);
}

/// Accept a `buzz.task` and `edits` updates of it; return its head id.
async fn edited_task(f: &Fixture, edits: usize) -> nostr::EventId {
    let d = Uuid::new_v4();
    let mut head = f.revision(d, "create", f.a, None, &f.owner, vec![]);
    assert!(matches!(
        f.accept(&head, None).await,
        ArtifactOutcome::Accepted(_)
    ));
    for _ in 0..edits {
        let next = f.revision(d, "update", f.a, Some(&head), &f.owner, vec![]);
        assert!(matches!(
            f.accept(&next, None).await,
            ArtifactOutcome::Accepted(_)
        ));
        head = next;
    }
    head.id
}

/// No `events` scan in `plan` tests the tags, and an `artifact_heads` scan
/// tests the type.
fn assert_reads_heads_not_revision_tags(plan: &serde_json::Value) {
    let mut scans = vec![];
    plan_scans(&plan[0]["Plan"], &mut scans);
    for (name, conditions) in scans.iter().filter(|(name, _)| name.starts_with("events")) {
        assert!(
            !name.contains("tags")
                && !conditions.contains("tags")
                && !conditions.contains("SubPlan"),
            "{name}: {conditions}"
        );
    }
    let type_scan = |(name, conditions): &(String, String)| {
        name.starts_with("artifact_heads") && conditions.contains("artifact_type")
    };
    assert!(scans.iter().any(type_scan), "{plan}");
}

/// The relation or index name and the conditions of each plan node that
/// reads one.
fn plan_scans(node: &serde_json::Value, out: &mut Vec<(String, String)>) {
    if let Some(name) = node["Relation Name"]
        .as_str()
        .or(node["Index Name"].as_str())
    {
        let conditions = ["Filter", "Index Cond", "Recheck Cond"]
            .iter()
            .filter_map(|key| node[*key].as_str())
            .collect::<Vec<_>>()
            .join(" AND ");
        out.push((name.to_owned(), conditions));
    }
    for child in node["Plans"].as_array().into_iter().flatten() {
        plan_scans(child, out);
    }
}
