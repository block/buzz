//! One JSON document, streamed from bounded inventory pages even for large files.
use super::{Database, Inventory, Storage, UserDeletionTargets};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::Write;

pub(super) async fn execute(
    db: &impl Database,
    media: &impl Storage,
    pubkeys: &UserDeletionTargets,
    delete: bool,
    inventory: &mut Inventory,
    output: &mut impl Write,
    discovery: super::DiscoveryOptions<'_>,
) -> Result<Value> {
    let ids = discovery.ids;
    let mode = if delete { "delete" } else { "read-only" };
    write!(
        output,
        "{{\n  \"mode\": \"{mode}\",\n  \"target_pubkeys\": "
    )?;
    serde_json::to_writer(&mut *output, &pubkeys.pubkeys())?;
    write!(output, ",\n  \"files\": [")?;
    let (mut selected, mut kept, mut deleted_versions) = (0usize, 0usize, 0usize);
    let mut failure = None;
    let mut failed_files = 0;
    let mut after = String::new();
    loop {
        let mut page = inventory.candidates(&after).await?;
        if page.is_empty() {
            break;
        }
        let batched = delete && !discovery.full_s3_scan;
        let mut outcomes = std::collections::BTreeMap::new();
        if batched {
            let exclusive: Vec<_> = page
                .iter()
                .filter(|(_, shared)| !shared)
                .map(|(h, _)| h.clone())
                .collect();
            if !exclusive.is_empty() {
                let shared = db.shared(pubkeys, &exclusive).await?;
                for (hash, keep) in &mut page {
                    *keep |= shared.contains(hash);
                }
            }
            outcomes = super::indexed::purge_page(media, inventory, &page, ids).await?;
        }
        for (hash, shared) in page {
            let outcome = outcomes.get(&hash);
            let error = outcome.and_then(|v| v.error.as_deref());
            if selected > 0 {
                write!(output, ",")?;
            }
            selected += 1;
            let action = if shared { "keep" } else { "delete" };
            if let Some(ids) = ids.filter(|_| !batched) {
                ids.record(json!({"file_hash":hash,"action":action,"uploader_action":"remove_target_claims"}))?;
            }
            let fields = json!({
                "filename": inventory.filename(&hash).await?,
                "original_filename": null,
                "file_hash": hash,
                "decision": action,
                "reason": if shared { "Uploaded by someone outside the target set" }
                    else { "All known uploaders belong to the target set" },
                "has_other_uploader": shared,
            });
            // Serialize scalar fields normally, then stream potentially large
            // version arrays without collecting them into a Value.
            let fields = serde_json::to_string_pretty(&fields)?;
            write!(output, "\n{}", fields.trim_end_matches('}').trim_end())?;
            write!(output, ",\n  \"versions\": [")?;
            if shared {
                kept += 1;
            }
            let mut handled = outcome.map_or(0, |v| v.confirmed);
            let mut cursor = (-1, 0);
            let mut first_version = true;
            loop {
                let versions = inventory.versions(&hash, cursor).await?;
                if versions.is_empty() {
                    break;
                }
                for (priority, id, version) in versions {
                    if !first_version {
                        write!(output, ",")?;
                    }
                    write!(output, "\n    ")?;
                    serde_json::to_writer(&mut *output, &version)?;
                    first_version = false;
                    if let Some(ids) = ids.filter(|_| !batched || shared) {
                        ids.record(json!({"file_hash":hash,"action":action,"version":version}))?;
                    }
                    if delete && !shared && !batched {
                        media.delete(&version).await?;
                        handled += 1;
                    }
                    cursor = (priority, id);
                }
            }
            let removed = if delete && error.is_none() {
                db.remove(pubkeys, &hash).await?
            } else {
                0
            };
            if let Some(error) = error {
                write!(output, "\n  ],\n  \"storage_error\": ")?;
                serde_json::to_writer(&mut *output, error)?;
                failed_files += 1;
                failure.get_or_insert_with(|| format!("{hash}: {error}"));
            } else {
                write!(output, "\n  ]")?;
            }
            write!(
                output,
                ",\n  \"deleted_versions\": {handled},\n  \"removed_uploader_rows\": {removed}\n}}"
            )?;
            deleted_versions += handled;
            after = hash;
        }
        if failure.is_some() {
            break;
        }
    }
    let mut summary = json!({"mode": mode, "storage_versions_inspected": inventory.storage_versions_inspected, "selected_files": selected,
        "kept_files": kept, "deleted_versions": deleted_versions});
    if failed_files > 0 {
        summary["failed_files"] = json!(failed_files);
    }
    write!(output, "\n  ],\n  \"summary\": ")?;
    serde_json::to_writer_pretty(&mut *output, &summary)?;
    writeln!(output, "\n}}")?;
    output.flush()?;
    if let Some(error) = failure {
        anyhow::bail!("media deletion failed for {failed_files} files, first failure {error}");
    }
    Ok(summary)
}
