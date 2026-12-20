use super::*;

async fn execute(db: &FakeDb, storage: &FakeStorage) -> Result<Value> {
    run_handler_with_inventory(
        db,
        storage,
        ALICE,
        true,
        &mut Vec::new(),
        Inventory::new().await?,
        DiscoveryOptions {
            mode: DiscoveryMode::Indexed,
            ids: None,
        },
    )
    .await
}

#[tokio::test]
async fn exact_versions_batch_across_files_and_respect_the_s3_limit() {
    let hashes: Vec<_> = (0..334).map(|i| format!("{i:064x}")).collect();
    let db = FakeDb {
        communities: hashes
            .iter()
            .map(|h| (h.clone(), uuid::Uuid::from_u128(1)))
            .collect(),
        candidates: hashes.clone(),
        ..Default::default()
    };
    for extra_communities in [0, 12] {
        let mut storage = FakeStorage::default();
        for hash in &hashes {
            storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
            storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
            storage.object(
                format!("_meta/{}/{hash}.json", uuid::Uuid::from_u128(1)),
                ObjectVersionKind::Object,
            );
            storage.object(format!("{hash}.png"), ObjectVersionKind::DeleteMarker);
        }
        for n in 0..extra_communities {
            storage.upload(&hashes[0], BOB, 100 + n);
        }
        let result = execute(&db, &storage).await.unwrap();
        assert_eq!(result["deleted_versions"], 1336);
        assert_eq!(*storage.batches.borrow(), [1000, 2, 334]);
        assert_eq!(storage.passes.borrow().len(), hashes.len() * 3);
        assert_eq!(storage.entries.borrow().len(), extra_communities as usize);
        assert_eq!(*db.removed.borrow(), hashes);
        db.removed.borrow_mut().clear();
    }
}

#[tokio::test]
async fn partial_failure_retains_only_unfinished_files_and_retries_receipts_last() {
    let hashes: Vec<_> = (1..=2).map(|n| format!("{n:064x}")).collect();
    let db = FakeDb {
        communities: hashes
            .iter()
            .map(|h| (h.clone(), uuid::Uuid::from_u128(1)))
            .collect(),
        candidates: hashes.clone(),
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    for hash in &hashes {
        storage.upload(hash, ALICE, 1);
        storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
        storage.object(format!("{hash}.thumb.webp"), ObjectVersionKind::Object);
    }
    storage.fail_delete.push(format!("{}.png", hashes[1]));
    let mut output = Vec::new();
    let error = run_handler_with_inventory(
        &db,
        &storage,
        ALICE,
        true,
        &mut output,
        Inventory::new().await.unwrap(),
        DiscoveryOptions {
            mode: DiscoveryMode::Indexed,
            ids: None,
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains(&hashes[1]));
    let report: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(report["summary"]["failed_files"], 1);
    assert_eq!(report["files"][1]["deleted_versions"], 1);
    assert_eq!(report["files"][1]["removed_uploader_rows"], 0);
    assert!(report["files"][1]["storage_error"].is_string());
    assert_eq!(*db.removed.borrow(), hashes[..1]);
    assert_eq!(storage.entries.borrow().len(), 2);
    assert!(storage
        .entries
        .borrow()
        .iter()
        .any(|e| e.key.starts_with("_uploads/") && e.key.contains(&hashes[1])));
    storage.fail_delete.clear();
    let result = execute(&db, &storage).await.unwrap();
    assert_eq!(result["deleted_versions"], 2);
    assert!(storage.entries.borrow().is_empty());
    // The first hash still has audit evidence. Empty listings permit cleanup.
    assert_eq!(&db.removed.borrow()[1..], hashes);
}

#[tokio::test]
async fn delete_errors_are_reported_after_all_pages_finish() {
    let page_size = usize::from(PAGE_SIZE);
    let hashes: Vec<_> = (0..page_size + 2).map(|n| format!("{n:064x}")).collect();
    let failed = [&hashes[0], &hashes[page_size]];
    let success = &hashes[page_size + 1];
    let community = uuid::Uuid::from_u128(1);
    let db = FakeDb {
        candidates: hashes.clone(),
        shared: hashes[1..page_size].to_vec(),
        communities: [failed[0], failed[1], success]
            .into_iter()
            .map(|hash| (hash.clone(), community))
            .collect(),
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    for hash in [failed[0], failed[1], success] {
        storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
        storage.upload(hash, ALICE, 1);
    }
    storage.fail_delete = failed.map(|hash| format!("{hash}.png")).into();
    let mut output = Vec::new();
    let error = run_handler_with_inventory(
        &db,
        &storage,
        ALICE,
        true,
        &mut output,
        Inventory::new().await.unwrap(),
        DiscoveryOptions {
            mode: DiscoveryMode::Indexed,
            ids: None,
        },
    )
    .await
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("media deletion failed for 2 files"));
    let report: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(report["summary"]["failed_files"], 2);
    assert_eq!(report["summary"]["selected_files"], hashes.len());
    for index in [0, page_size] {
        let hash = &hashes[index];
        assert_eq!(report["files"][index]["file_hash"], *hash);
        assert!(report["files"][index]["storage_error"].is_string());
        assert!(!db.removed.borrow().contains(hash));
        assert!(storage.entries.borrow().iter().any(|entry| {
            entry
                .key
                .starts_with(&format!("_uploads/{community}/{hash}/"))
        }));
    }
    assert!(db.removed.borrow().contains(success));
    assert_eq!(report["files"][page_size + 1]["deleted_versions"], 2);
    assert!(storage
        .entries
        .borrow()
        .iter()
        .all(|entry| !entry.key.contains(success)));
}

#[tokio::test]
async fn outside_receipt_or_late_db_claim_protects_files_and_vanished_evidence_is_skipped() {
    let hashes: Vec<_> = (1..=3).map(|n| format!("{n:064x}")).collect();
    let db = FakeDb {
        candidates: hashes.clone(),
        targets: vec![(uuid::Uuid::from_u128(1), AGENT.into())],
        communities: hashes[..2]
            .iter()
            .map(|h| (h.clone(), uuid::Uuid::from_u128(2)))
            .collect(),
        late_shared: vec![hashes[1].clone()],
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    storage.upload(&hashes[0], AGENT, 2);
    for hash in &hashes {
        storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
    }
    let result = execute(&db, &storage).await.unwrap();
    assert_eq!(result["kept_files"], 2);
    assert_eq!(result["storage_versions_inspected"], true);
    assert!(storage.batches.borrow().is_empty());
    assert_eq!(storage.passes.borrow().len(), 6);
    assert_eq!(*db.removed.borrow(), hashes[..2]);
}

#[tokio::test]
async fn duplicate_storage_version_aborts_before_any_deletion() {
    let hash = "a".repeat(64);
    let db = FakeDb {
        candidates: vec![hash.clone()],
        communities: vec![(hash.clone(), uuid::Uuid::nil())],
        ..Default::default()
    };
    let mut storage = FakeStorage::default();
    storage.object(format!("{hash}.png"), ObjectVersionKind::Object);
    let duplicate = storage.entries.borrow()[0].clone();
    storage.entries.borrow_mut().push(duplicate);
    assert!(execute(&db, &storage)
        .await
        .unwrap_err()
        .to_string()
        .contains("duplicate version"));
    assert!(storage.batches.borrow().is_empty());
    assert!(db.removed.borrow().is_empty());
}
