//! Discover media versions across communities, including historical receipts.
use super::*;

pub(super) async fn collect(
    db: &impl Database,
    media: &impl Storage,
    keys: &UserDeletionTargets,
    inventory: &mut Inventory,
    full_scan: bool,
) -> Result<()> {
    let keys_set: HashSet<_> = keys.agents.iter().cloned().collect();
    // Finish discovery before classifying storage-only candidates. Historical
    // upload claims may precede the target's claim in the listing.
    if full_scan {
        scan_storage(
            media,
            &keys.human,
            &keys_set,
            &Mutex::new(&mut *inventory),
            "_uploads/",
            true,
        )
        .await?;
        let mut after = String::new();
        loop {
            let hashes = inventory.unchecked_candidates(&after).await?;
            let Some(last) = hashes.last() else {
                break;
            };
            after = last.clone();
            inventory
                .mark_shared(&db.shared(keys, &hashes).await?)
                .await?;
        }
    }
    if !inventory.candidates("").await?.is_empty() {
        for namespace in ["_uploads/", "_meta/"] {
            if !full_scan {
                scan_candidate_prefixes(media, &keys.human, &keys_set, inventory, namespace)
                    .await?;
                continue;
            }
            scan_storage(
                media,
                &keys.human,
                &keys_set,
                &Mutex::new(&mut *inventory),
                namespace,
                false,
            )
            .await?;
        }
    }
    let mut after = String::new();
    loop {
        let page = inventory.candidates(&after).await?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = last.clone();
        for (hash, _) in page {
            // The dot excludes other hash families while covering all blob
            // extensions, thumbnails, historical versions and delete markers.
            scan_storage(
                media,
                &keys.human,
                &keys_set,
                &Mutex::new(&mut *inventory),
                &format!("{hash}."),
                false,
            )
            .await?;
        }
    }
    inventory.validate_versions(false)?;
    Ok(())
}

// One version key identifies the next community, even when its current
// objects have been deleted. Seek past that directory after looking up the
// selected hashes. S3 orders keys bytewise and '0' immediately follows '/'.
async fn scan_candidate_prefixes(
    media: &impl Storage,
    human: &str,
    keys: &HashSet<(uuid::Uuid, String)>,
    inventory: &mut Inventory,
    namespace: &str,
) -> Result<()> {
    let mut marker = None;
    for _ in 0..MAX_STORAGE_PAGES {
        let Some(key) = media.first_version_key(namespace, marker.clone()).await? else {
            return Ok(());
        };
        let relative = key
            .strip_prefix(namespace)
            .context("unexpected community prefix")?;
        if marker.as_ref().is_some_and(|previous| &key <= previous) {
            bail!("community prefix listing did not advance");
        }
        let Some((community, _)) = relative.split_once('/') else {
            marker = Some(key);
            continue;
        };
        marker = Some(format!("{namespace}{community}0"));
        if uuid::Uuid::parse_str(community).is_err() {
            continue;
        }
        let mut after = String::new();
        loop {
            let page = inventory.candidates(&after).await?;
            let Some((last, _)) = page.last() else { break };
            after.clone_from(last);
            for (hash, _) in page {
                let suffix = if namespace == "_uploads/" {
                    "/"
                } else {
                    ".json"
                };
                let prefix = format!("{namespace}{community}/{hash}{suffix}");
                scan_storage(
                    media,
                    human,
                    keys,
                    &Mutex::new(&mut *inventory),
                    &prefix,
                    false,
                )
                .await?;
            }
        }
    }
    bail!("media community listing exceeded page limit")
}
