//! `buzz-admin search-index lookup` on a real Postgres and OpenSearch: the
//! production indexer writes the documents, and the lookup reads them back.
//! Run locally with `just test-search`.

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

mod opensearch_support;
#[allow(unused_macros, unused_imports)]
mod search_suite;

use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::search_index::GenerationNames;
use buzz_db::{search_outbox, Db, Scope};
use buzz_search::generations::GenerationError;
use buzz_search::indexer::Indexer;
use buzz_search::lookup::{lookup, IndexedMessage, LookedUpIndex, Lookup, RowStatus};
use buzz_search::opensearch::{
    OpenSearchConfig, SearchIndex, MAPPING_VERSION, SUPPORTED_MAPPING_VERSIONS,
    TEST_MAPPING_VERSION,
};
use nostr::{Event, Keys};
use uuid::Uuid;

use opensearch_support::{
    channel, channel_message, delete, new_prefix, opensearch_client, sync_db,
};

/// `{prefix}messages-v{version}-…`, as the indexer names them.
fn names(prefix: &str, version: i32, generation: i64) -> GenerationNames {
    let index_name = format!(
        "{prefix}messages-v{version}-g{generation}-{}",
        Uuid::new_v4().simple()
    );
    GenerationNames {
        write_alias: format!("{index_name}-write"),
        index_name,
    }
}

/// Record a first generation of mapping `version` and create its index.
async fn first_generation(db: &Db, prefix: &str, version: i32) -> SearchIndex {
    sqlx::query("DELETE FROM search_index_generations")
        .execute(db.pool())
        .await
        .expect("clear generations");
    let generation = db
        .search_index_store()
        .register_first(names(prefix, version, 1), version)
        .await
        .expect("record the index");
    let index = opensearch_client(prefix).at(&generation);
    index.ensure().await.expect("create index");
    db.search_index_store()
        .mark_created(generation.generation)
        .await
        .expect("mark created");
    index
}

/// Run the production indexer until the queue is empty, then stop it.
async fn drain(db: &Db, base: &SearchIndex, index: &SearchIndex) {
    let indexer = tokio::spawn(Indexer::new(db.clone(), base.clone()).run());
    tokio::time::timeout(Duration::from_secs(30), async {
        while search_outbox::depth(db.pool()).await.expect("depth") > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the indexer drains the queue");
    indexer.abort();
    let _ = indexer.await;
    index.refresh().await.expect("refresh");
}

async fn store(db: &Db, community: CommunityId, channel: Uuid, event: &Event) {
    db.insert_event(Scope::Channel(community, channel), event)
        .await
        .expect("insert");
}

async fn queue(db: &Db, community: CommunityId, event: &Event, sql: &'static str) {
    let changed = sqlx::query(sql)
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .expect("change the queue");
    assert_eq!(changed.rows_affected(), 1);
}

fn ids(events: &[&Event]) -> Vec<[u8; 32]> {
    events.iter().map(|event| event.id.to_bytes()).collect()
}

fn present(stale: &[&'static str]) -> IndexedMessage {
    IndexedMessage::Present {
        stale_fields: Some(stale.to_vec()),
    }
}

/// Row status, pending, parked and document of each message, in order.
fn states(found: &Lookup) -> Vec<(RowStatus, bool, bool, IndexedMessage)> {
    found
        .messages
        .iter()
        .map(|message| {
            (
                message.postgres.status,
                message.outbox.pending,
                message.outbox.parked,
                message.index.clone(),
            )
        })
        .collect()
}

/// Every state a missed message can be in, in every mapping version.
/// Mutations: read a stored field the wrong way, or compare none → RED;
/// report the first edit rather than the latest → RED; leave deleted edits
/// out of the edit activity, or ones that name their target in uppercase →
/// RED; find live edits by their tag alone → RED; count another generation's
/// queue row → RED; report a parked row as pending → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_lookup_tells_what_postgres_the_queue_and_the_index_hold() {
    let db = sync_db().await;
    let prefix = new_prefix();
    let base = opensearch_client(&prefix);
    for (n, version) in SUPPORTED_MAPPING_VERSIONS.iter().enumerate() {
        let community = search_suite::mk_community(db.pool(), &format!("lookup{n}.example")).await;
        let index = first_generation(&db, &prefix, *version).await;
        let (keys, agent, linked) = (Keys::generate(), Keys::generate(), Keys::generate());
        let channel = channel(&db, community, &keys).await;
        for keys in [&agent, &linked] {
            db.ensure_user(Scope::Home(community), keys.public_key().as_bytes())
                .await
                .expect("ensure user");
        }
        let own = |keys: &Keys| {
            sqlx::query(
                "UPDATE users SET agent_owner_pubkey = $3 WHERE community_id = $1 AND pubkey = $2",
            )
            .bind(*community.as_uuid())
            .bind(keys.public_key().to_bytes().to_vec())
            .bind(Keys::generate().public_key().to_bytes().to_vec())
        };
        own(&agent).execute(db.pool()).await.expect("own the agent");

        let mention = keys.public_key().to_hex();
        let message = |keys: &Keys, text: &str| {
            let tags: &[&[&str]] = &[&["p", &mention]];
            channel_message(keys, channel, 9, text, tags, -60)
        };
        let current = message(&agent, "secretword https://example.org/page");
        let edited = message(&keys, "secretword before");
        let removed = message(&keys, "secretword removed");
        let stale = message(&linked, "secretword linked");
        let stuck = message(&keys, "secretword stuck");
        let restored = message(&keys, "secretword restored");
        let shouted = message(&keys, "secretword shouted");
        let mixed = message(&keys, "secretword mixed");
        for event in [
            &current, &edited, &removed, &stale, &stuck, &restored, &shouted, &mixed,
        ] {
            store(&db, community, channel, event).await;
        }
        let edit = |event: &Event, text: &str, at: i64| {
            let target = event.id.to_hex();
            channel_message(&keys, channel, 40003, text, &[&["e", &target]], at)
        };
        let latest = edit(&edited, "secretword https://example.org/after", -10);
        let undone = edit(&restored, "secretword undone", -10);
        // The relay takes an edit whose target is in uppercase, or partly.
        let spelled = |target: String, text: &str| {
            channel_message(&keys, channel, 40003, text, &[&["e", &target]], -10)
        };
        let shouted_undone = spelled(shouted.id.to_hex().to_uppercase(), "secretword undone");
        let (head, tail) = (mixed.id.to_hex(), mixed.id.to_hex().to_uppercase());
        let mixed_edit = spelled(
            format!("{}{}", &head[..32], &tail[32..]),
            "secretword again",
        );
        for edit in [
            &latest,
            &edit(&edited, "secretword midway", -20),
            &undone,
            &shouted_undone,
            &mixed_edit,
        ] {
            store(&db, community, channel, edit).await;
        }
        let before_undo = chrono::Utc::now();
        tokio::time::sleep(Duration::from_millis(5)).await;
        delete(&db, community, &keys, channel, &undone).await;
        delete(&db, community, &keys, channel, &shouted_undone).await;
        delete(&db, community, &keys, channel, &removed).await;
        drain(&db, &base, &index).await;

        // Nothing writes to the index from here on.
        own(&linked)
            .execute(db.pool())
            .await
            .expect("link an owner");
        delete(&db, community, &keys, channel, &stuck).await;
        let waiting = message(&keys, "secretword waiting");
        let parked = message(&keys, "secretword parked");
        let never = message(&keys, "secretword never");
        let elsewhere = message(&keys, "secretword elsewhere");
        for event in [&waiting, &parked, &never, &elsewhere] {
            store(&db, community, channel, event).await;
        }
        queue(
            &db,
            community,
            &parked,
            "UPDATE search_outbox SET parked_at = now() WHERE community_id = $1 AND event_id = $2",
        )
        .await;
        queue(
            &db,
            community,
            &never,
            "DELETE FROM search_outbox WHERE community_id = $1 AND event_id = $2",
        )
        .await;
        queue(
            &db,
            community,
            &elsewhere,
            "UPDATE search_outbox SET generation = 99 WHERE community_id = $1 AND event_id = $2",
        )
        .await;
        let unknown = message(&keys, "secretword unknown");

        let asked = [
            &current, &edited, &removed, &stale, &stuck, &waiting, &parked, &never, &elsewhere,
            &unknown, &restored, &shouted, &mixed,
        ];
        let found = lookup(&db, &base, community, &ids(&asked), None)
            .await
            .expect("lookup");
        assert_eq!(found.index, index.index_name());
        assert_eq!(found.generation, 1);
        assert_eq!(found.index_state, LookedUpIndex::Active);
        let asked_ids: Vec<String> = asked.iter().map(|event| event.id.to_hex()).collect();
        let found_ids: Vec<&String> = found.messages.iter().map(|m| &m.event_id).collect();
        assert_eq!(found_ids, asked_ids.iter().collect::<Vec<_>>());
        let owner_fields: &[&str] = if *version == TEST_MAPPING_VERSION {
            &["from_agent"]
        } else {
            &["author_is_agent", "author_owner"]
        };
        use IndexedMessage::Missing;
        use RowStatus::{Absent, Deleted, Live};
        assert_eq!(
            states(&found),
            [
                (Live, false, false, present(&[])),
                (Live, false, false, present(&[])),
                (Deleted, false, false, Missing),
                (Live, false, false, present(owner_fields)),
                (
                    Deleted,
                    true,
                    false,
                    IndexedMessage::Present { stale_fields: None }
                ),
                (Live, true, false, Missing),
                (Live, false, true, Missing),
                (Live, false, false, Missing),
                (Live, false, false, Missing),
                (Absent, false, false, Missing),
                (Live, false, false, present(&[])),
                (Live, false, false, present(&[])),
                (Live, false, false, present(&[])),
            ],
            "mapping {version}"
        );
        for message in &found.messages[..9] {
            let received = message.postgres.received_at.expect("received");
            assert!((found.checked_at - received).num_seconds().abs() < 60);
        }
        let edit = found.messages[1].postgres.latest_edit.as_ref();
        assert_eq!(
            edit.expect("the edit").created_at,
            opensearch_support::signed_at(&latest),
            "the latest edit, not the last one stored"
        );
        let activity = |n: usize| found.messages[n].postgres.last_edit_activity;
        for live in [1, 12] {
            assert!(activity(live).is_some_and(|at| at < before_undo), "{live}");
        }
        assert_eq!(found.messages[0].postgres.latest_edit, None);
        assert_eq!(activity(0), None, "never edited");
        for undone in [10, 11] {
            assert_eq!(found.messages[undone].postgres.latest_edit, None);
            assert!(
                activity(undone).is_some_and(|at| at > before_undo),
                "{undone}: a deleted edit is activity when it was deleted"
            );
        }
        assert!(found.messages[2].postgres.deleted_at.is_some());

        let printed = serde_json::to_string(&found).expect("JSON");
        assert!(!printed.contains("secretword"), "message text: {printed}");
        index.delete().await.expect("delete index");
        sqlx::query("DELETE FROM search_outbox")
            .execute(db.pool())
            .await
            .expect("clear the queue");
    }
}

/// An index that cannot answer is an error on every message, never a missing
/// one, and Postgres' side is still reported: the cluster is unreachable, the
/// index was deleted, or its generation is retired.
/// Mutation: report a failed read as an empty answer → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_index_that_cannot_answer_is_an_error_not_a_missing_message() {
    let db = sync_db().await;
    let prefix = new_prefix();
    let base = opensearch_client(&prefix);
    let community = search_suite::mk_community(db.pool(), "unreachable.example").await;
    let index = first_generation(&db, &prefix, MAPPING_VERSION as i32).await;
    let keys = Keys::generate();
    let channel = channel(&db, community, &keys).await;
    let event = channel_message(&keys, channel, 9, "word", &[], -60);
    store(&db, community, channel, &event).await;
    drain(&db, &base, &index).await;
    let look = async |client: &SearchIndex, name: Option<&str>| {
        lookup(&db, client, community, &ids(&[&event]), name)
            .await
            .expect("lookup")
    };
    assert_eq!(look(&base, None).await.messages[0].index, present(&[]));

    // Nothing listens on port 1.
    let unreachable = SearchIndex::new(&OpenSearchConfig {
        url: "http://127.0.0.1:1".into(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
        index_settings: Default::default(),
    })
    .expect("client");
    let assert_error = |found: &Lookup, what: &str| {
        let message = &found.messages[0];
        assert!(
            matches!(message.index, IndexedMessage::Error { .. }),
            "{what}: {message:?}"
        );
        assert_eq!(message.postgres.status, RowStatus::Live, "{what}");
        let json = serde_json::to_value(message).expect("JSON");
        assert_eq!(json["index"]["status"], "error", "{what}");
    };
    assert_error(&look(&unreachable, None).await, "unreachable");

    // Replaced, the index still answers when named, and the new active one,
    // not created yet, does not.
    let old = index.index_name().to_string();
    let new = names(&prefix, MAPPING_VERSION as i32, 2);
    let replaced = db
        .search_index_store()
        .replace(
            1,
            &|_| GenerationNames {
                index_name: new.index_name.clone(),
                write_alias: new.write_alias.clone(),
            },
            MAPPING_VERSION as i32,
        )
        .await
        .expect("replace");
    assert!(replaced.is_ok());
    let found = look(&base, Some(&old)).await;
    assert_eq!(found.index_state, LookedUpIndex::Retiring);
    assert_eq!(found.index, old);
    assert_eq!(found.messages[0].index, present(&[]));
    let found = look(&base, None).await;
    assert_eq!(found.index, new.index_name);
    assert_error(&found, "no such index");

    let retired = db.search_index_store().mark_retired(1).await;
    assert!(retired.expect("retire").is_ok());
    let found = look(&base, Some(&old)).await;
    assert_eq!(found.index_state, LookedUpIndex::Retired);
    assert_error(&found, "retired");
    index.delete().await.expect("delete index");
}

/// A lookup refuses a name that is no recorded index and more than 100 ids,
/// counts a repeated id once, and before any generation is recorded has no
/// index to look in.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_lookup_refuses_unknown_indexes_and_oversized_requests() {
    let db = sync_db().await;
    let prefix = new_prefix();
    let base = opensearch_client(&prefix);
    let community = search_suite::mk_community(db.pool(), "refused.example").await;
    let look =
        async |ids: &[[u8; 32]], name: Option<&str>| lookup(&db, &base, community, ids, name).await;
    sqlx::query("DELETE FROM search_index_generations")
        .execute(db.pool())
        .await
        .expect("clear generations");
    let unrecorded = names(&prefix, MAPPING_VERSION as i32, 1).index_name;
    for (name, reason) in [
        (None, "no active generation is recorded".to_string()),
        (
            Some(unrecorded.as_str()),
            format!("no generation is recorded for index {unrecorded}"),
        ),
    ] {
        match look(&[[1; 32]], name).await {
            Err(GenerationError::Refused(said)) => assert_eq!(said, reason),
            other => panic!("{name:?}: {other:?}"),
        }
    }

    let index = first_generation(&db, &prefix, MAPPING_VERSION as i32).await;
    let many: Vec<[u8; 32]> = (0..101).map(|n| [n; 32]).collect();
    let refused = |result: Result<Lookup, GenerationError>| {
        assert!(
            matches!(result, Err(GenerationError::Refused(_))),
            "{result:?}"
        );
    };
    refused(look(&many, None).await);
    refused(look(&[], None).await);
    refused(look(&many[..1], Some(&unrecorded)).await);
    let mut repeated = many[..100].to_vec();
    repeated.push([0; 32]);
    let found = look(&repeated, None).await.expect("lookup");
    assert_eq!(found.messages.len(), 100);
    index.delete().await.expect("delete index");
}
