//! Storage work for the indexed user media purge.
use super::*;
use futures_util::{stream, StreamExt, TryStreamExt};
use std::collections::BTreeMap;

const LOOKUP_CONCURRENCY: usize = 16;
const DELETE_BATCH_SIZE: usize = 1000;

pub(super) async fn discover(
    db: &impl Database,
    media: &impl Storage,
    keys: &UserDeletionTargets,
    inventory: &mut Inventory,
) -> Result<()> {
    let agents = keys.agents.iter().cloned().collect();
    let mut after = String::new();
    loop {
        let page = inventory.candidates(&after).await?;
        let Some((last, _)) = page.last() else { break };
        after.clone_from(last);
        let hashes: Vec<_> = page
            .into_iter()
            .filter_map(|(h, shared)| (!shared).then_some(h))
            .collect();
        if hashes.is_empty() {
            continue;
        }
        let mut seen = HashSet::new();
        let mut cursor = (String::new(), uuid::Uuid::nil());
        loop {
            let pairs = db.communities(&hashes, (&cursor.0, cursor.1)).await?;
            let Some(last) = pairs.last() else { break };
            anyhow::ensure!(
                last > &cursor && pairs.len() <= usize::from(PAGE_SIZE),
                "invalid media community page"
            );
            cursor.clone_from(last);
            let mut prefixes = Vec::new();
            for (hash, community) in pairs {
                if seen.insert(hash.clone()) {
                    prefixes.push(format!("{hash}."));
                }
                prefixes.push(format!("_uploads/{community}/{hash}/"));
                prefixes.push(format!("_meta/{community}/{hash}.json"));
            }
            let state = Mutex::new(&mut *inventory);
            stream::iter(prefixes).map(|prefix| {
                let (state, agents) = (&state, &agents);
                async move { scan_storage(media, &keys.human, agents, state, &prefix, false).await }
            }).buffer_unordered(LOOKUP_CONCURRENCY).try_collect::<Vec<_>>().await?;
        }
        // A candidate can disappear between discovery and the community query.
        // A fresh query over both evidence sources distinguishes absence from a DB error.
        let vanished: Vec<_> = hashes
            .into_iter()
            .filter(|hash| !seen.contains(hash))
            .collect();
        if !vanished.is_empty() {
            anyhow::ensure!(
                db.communities(&vanished, ("", uuid::Uuid::nil()))
                    .await?
                    .is_empty(),
                "media community evidence changed during discovery; retry"
            );
            for hash in vanished {
                tracing::info!(%hash, "skipping media candidate whose upload evidence disappeared");
                inventory.skip_candidate(&hash);
            }
        }
    }
    inventory.validate_versions(true)
}

#[derive(Default)]
pub(super) struct FileOutcome {
    pub confirmed: usize,
    pub error: Option<String>,
}

/// Finish each priority before the next: data, data markers, receipt markers,
/// then receipts. A failed hash keeps its remaining receipts and database rows.
pub(super) async fn purge_page(
    media: &impl Storage,
    inventory: &Inventory,
    page: &[(String, bool)],
    ids: Option<&RowIds<'_>>,
) -> Result<BTreeMap<String, FileOutcome>> {
    let mut outcomes: BTreeMap<String, FileOutcome> = BTreeMap::new();
    if let Some(ids) = ids {
        for (hash, shared) in page {
            let action = if *shared { "keep" } else { "delete" };
            ids.record(serde_json::json!({"file_hash":hash,"action":action,"uploader_action":"remove_target_claims"}))?;
        }
    }
    for priority in 0..=3 {
        let mut batch = Vec::new();
        for (hash, shared) in page {
            if *shared || outcomes.get(hash).is_some_and(|v| v.error.is_some()) {
                continue;
            }
            for version in inventory.versions_at_priority(hash, priority) {
                if let Some(ids) = ids {
                    ids.record(
                        serde_json::json!({"file_hash":hash,"action":"delete","version":version}),
                    )?;
                }
                batch.push((hash.as_str(), version));
                if batch.len() == DELETE_BATCH_SIZE {
                    flush(media, &batch, &mut outcomes).await;
                    batch.clear();
                    if outcomes.get(hash).is_some_and(|v| v.error.is_some()) {
                        break;
                    }
                }
            }
        }
        if !batch.is_empty() {
            flush(media, &batch, &mut outcomes).await;
        }
    }
    Ok(outcomes)
}

async fn flush(
    media: &impl Storage,
    batch: &[(&str, &ObjectVersionEntry)],
    outcomes: &mut BTreeMap<String, FileOutcome>,
) {
    let versions: Vec<_> = batch
        .iter()
        .map(|(_, version)| ObjectVersionRef {
            key: version.key.clone(),
            version_id: version.version_id.clone(),
        })
        .collect();
    let response = media
        .delete_batch(&versions)
        .await
        .and_then(|errors| {
            anyhow::ensure!(
                errors.len() == batch.len(),
                "incomplete version delete response"
            );
            Ok(errors)
        })
        .map_err(|e| e.to_string());
    for (i, (hash, version)) in batch.iter().enumerate() {
        let file = outcomes.entry((*hash).to_owned()).or_default();
        let error = match &response {
            Ok(errors) => errors[i].as_deref(),
            Err(error) => Some(error.as_str()),
        };
        if let Some(error) = error {
            file.error.get_or_insert_with(|| {
                format!("{} version {}: {error}", version.key, version.version_id)
            });
        } else {
            file.confirmed += 1;
        }
    }
}
