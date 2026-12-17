//! Community boundaries through the real media handler.
use super::*;

#[tokio::test]
async fn agent_claims_in_other_communities_protect_blobs_and_are_not_selected() {
    let hashes: Vec<_> = (1..=4).map(|n| format!("{n:064x}")).collect();
    let db = FakeDb {
        targets: vec![(uuid::Uuid::from_u128(1), AGENT.into())],
        ..Default::default()
    };
    let mut media = FakeStorage::default();
    media.upload(&hashes[0], AGENT, 1); // Owned here: delete.
    media.upload(&hashes[1], AGENT, 2); // Owned elsewhere or missing evidence: untouched.
    media.upload(&hashes[2], ALICE, 1);
    media.upload(&hashes[2], AGENT, 2); // Same key outside scope protects shared bytes.
    media.upload(&hashes[3], AGENT, 1);
    media.upload(&hashes[3], AGENT, 2); // Sharing across communities protects agent's bytes too.
    for hash in &hashes {
        media.object(format!("{hash}.png"), ObjectVersionKind::Object);
    }
    let before = media.entries.borrow().clone();
    let preview = run_handler(&db, &media, ALICE, false, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(preview["selected_files"], 3);
    assert_eq!(preview["kept_files"], 2);
    assert_eq!(*media.entries.borrow(), before);
    assert!(db.removed.borrow().is_empty());
    let result = run_handler(&db, &media, ALICE, true, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(result["deleted_versions"], 2);
    assert!(media
        .deleted
        .borrow()
        .iter()
        .all(|entry| entry.key.contains(&hashes[0])));
    assert_eq!(
        *db.removed.borrow(),
        vec![hashes[0].clone(), hashes[2].clone(), hashes[3].clone()]
    );
}

#[tokio::test]
async fn empty_relay_candidates_skip_storage_by_default() {
    let db = FakeDb::default();
    let storage = FakeStorage::default();
    let summary = run_handler_with_inventory(
        &db,
        &storage,
        ALICE,
        false,
        &mut Vec::new(),
        Inventory::new().await.unwrap(),
        DiscoveryOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(summary["selected_files"], 0);
    assert!(storage.passes.borrow().is_empty());
}

#[tokio::test]
async fn indexed_preview_classifies_shared_and_exclusive_files_without_storage() {
    let exclusive = "a".repeat(64);
    let shared = "b".repeat(64);
    let db = FakeDb {
        candidates: vec![exclusive.clone(), shared.clone()],
        shared: vec![shared.clone()],
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    storage.upload(&shared, BOB, 2);
    storage.upload(&"c".repeat(64), BOB, 3);
    let mut output = Vec::new();
    let summary = run_handler_with_inventory(
        &db,
        &storage,
        ALICE,
        false,
        &mut output,
        Inventory::new().await.unwrap(),
        DiscoveryOptions::default(),
    )
    .await
    .unwrap();
    let report: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(summary["selected_files"], 2);
    assert_eq!(summary["kept_files"], 1);
    assert_eq!(report["files"][0]["file_hash"], exclusive);
    assert_eq!(summary["storage_versions_inspected"], false);
    assert_eq!(report["files"][0]["decision"], "delete");
    assert_eq!(report["files"][1]["file_hash"], shared);
    assert_eq!(report["files"][1]["decision"], "keep");
    assert!(storage.passes.borrow().is_empty());
    assert!(storage.deleted.borrow().is_empty());
    assert!(db.removed.borrow().is_empty());
}

#[tokio::test]
async fn indexed_delete_removes_only_target_claims_when_every_file_is_shared() {
    let hash = "b".repeat(64);
    let db = FakeDb {
        candidates: vec![hash.clone()],
        shared: vec![hash.clone()],
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    storage.upload(&hash, BOB, 2);
    let summary = run_handler_with_inventory(
        &db,
        &storage,
        ALICE,
        true,
        &mut Vec::new(),
        Inventory::new().await.unwrap(),
        DiscoveryOptions {
            mode: DiscoveryMode::Indexed,
            ids: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(summary["kept_files"], 1);
    assert_eq!(summary["deleted_versions"], 0);
    assert_eq!(*db.removed.borrow(), vec![hash]);
    assert!(storage.passes.borrow().is_empty());
    assert!(storage.deleted.borrow().is_empty());
}

#[tokio::test]
async fn default_delete_keeps_shared_blob_when_outside_community_has_only_a_receipt() {
    let hash = "a".repeat(64);
    let db = FakeDb {
        candidates: vec![hash.clone()],
        communities: vec![(hash.clone(), uuid::Uuid::from_u128(1))],
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    storage.upload(&hash, ALICE, 1);
    storage.upload(&hash, BOB, 2);
    storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
    let before = storage.entries.borrow().clone();
    let summary = run_handler_with_inventory(
        &db,
        &storage,
        ALICE,
        true,
        &mut Vec::new(),
        Inventory::new().await.unwrap(),
        DiscoveryOptions {
            mode: discovery_mode(|_| Ok(false)).unwrap(),
            ids: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(summary["kept_files"], 1);
    assert_eq!(summary["deleted_versions"], 0);
    assert_eq!(*storage.entries.borrow(), before);
    assert_eq!(*db.removed.borrow(), [hash]);
}

#[tokio::test]
async fn full_scan_rechecks_database_sharing_before_deleting() {
    let hash = "a".repeat(64);
    let db = FakeDb {
        candidates: vec![hash.clone()],
        late_shared: vec![hash.clone()],
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    storage.upload(&hash, ALICE, 1);
    storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
    let summary = run_handler(&db, &storage, ALICE, true, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(summary["kept_files"], 1);
    assert!(storage.deleted.borrow().is_empty());
    assert_eq!(*db.removed.borrow(), [hash]);
}

#[test]
fn indexed_deletion_requires_explicit_opt_in_and_full_scan_takes_precedence() {
    for (settings, expected) in [
        (vec![], DiscoveryMode::CrossCommunity),
        (vec!["BUZZ_MEDIA_INDEXED_DELETE"], DiscoveryMode::Indexed),
        (vec!["BUZZ_MEDIA_FULL_S3_SCAN"], DiscoveryMode::Full),
        (
            vec!["BUZZ_MEDIA_FULL_S3_SCAN", "BUZZ_MEDIA_INDEXED_DELETE"],
            DiscoveryMode::Full,
        ),
    ] {
        let actual = discovery_mode(|name| Ok(settings.contains(&name))).unwrap();
        assert_eq!(actual, expected);
    }
}
