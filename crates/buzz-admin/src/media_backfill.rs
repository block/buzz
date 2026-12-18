//! Foreground import of retained, per-event upload records. Postgres owns progress.
mod report;

use self::report::Report;
use anyhow::{anyhow, ensure, Context, Result};
use buzz_db::media_backfill::{Claim, CommunityGroup, Request};
use buzz_db::{Db, DbConfig, Scope};
use buzz_deletion::user::media::{configured_storage, validated_upload};
use buzz_media::{
    classify_key, KeyClass, MediaStorage, ObjectVersionEntry, ObjectVersionKind, ObjectVersionsPage,
};
use chrono::NaiveDate;
use clap::Subcommand;
use futures_util::{stream, StreamExt};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use uuid::Uuid;

const PREFIX: &str = "_uploads/";

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Register a historical import and print its request ID.
    Submit {
        /// Include uploads from the N days preceding submission.
        #[arg(long, value_parser = clap::value_parser!(i32).range(1..))]
        last_days: Option<i32>,
        /// First UTC calendar date to include (YYYY-MM-DD).
        #[arg(
            long = "st-date",
            visible_alias = "st_date",
            conflicts_with = "last_days"
        )]
        st_date: Option<NaiveDate>,
        /// Last UTC calendar date to include (YYYY-MM-DD), up to submission.
        #[arg(
            long = "end-date",
            visible_alias = "end_date",
            conflicts_with = "last_days"
        )]
        end_date: Option<NaiveDate>,
    },
    /// Start or resume an import in the foreground.
    Run {
        id: Uuid,
        /// Stop after processing this many S3 listing pages.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_batches: Option<u64>,
        /// Maximum entries per S3 listing page.
        #[arg(long, default_value_t = 250, value_parser = clap::value_parser!(u16).range(1..=250))]
        batch_size: u16,
        /// Maximum simultaneous S3 receipt downloads within a community group.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=250))]
        concurrency: u16,
        /// Continue past individual failed receipts and append them to this private NDJSON file.
        #[arg(long, value_name = "FILE")]
        skip_failed: Option<PathBuf>,
    },
    /// Print the saved progress, last failure and completion state as JSON.
    Inspect { id: Uuid },
}

fn source() -> Result<String> {
    let endpoint = std::env::var("BUZZ_S3_ENDPOINT").context("missing BUZZ_S3_ENDPOINT")?;
    let bucket = std::env::var("BUZZ_S3_BUCKET").context("missing BUZZ_S3_BUCKET")?;
    ensure!(
        !endpoint.is_empty() && !bucket.is_empty(),
        "empty media storage configuration"
    );
    Ok(hex::encode(Sha256::digest(format!("{endpoint}\0{bucket}"))))
}

pub async fn run(command: Command) -> Result<i32> {
    let db = Db::connect_cold_start(
        DbConfig {
            database_url: std::env::var("DATABASE_URL").context("missing DATABASE_URL")?,
            min_connections: 0,
            max_connections: 2,
            ..DbConfig::default()
        }
        .with_session_timeouts_from_env(),
        "media_backfill",
    )
    .await?;
    match command {
        Command::Submit {
            last_days,
            st_date,
            end_date,
        } => println!(
            "{}",
            db.submit_media_backfill(Scope::Fleet, &source()?, last_days, st_date, end_date)
                .await?
        ),
        Command::Inspect { id } => println!(
            "{}",
            serde_json::to_string_pretty(&db.media_backfill_request(Scope::Fleet, id).await?)?
        ),
        Command::Run {
            id,
            max_batches,
            batch_size,
            concurrency,
            skip_failed,
        } => {
            let key = id.as_u64_pair().0 as i64;
            let mut lock = db
                .try_lock_session_leader(key)
                .await?
                .context("another runner owns this request")?;
            let source = source()?;
            let media = configured_storage()?;
            let mut remaining = max_batches.unwrap_or(u64::MAX);
            let mut request = db.media_backfill_request(Scope::Fleet, id).await?;
            ensure!(
                request.source == source,
                "configured endpoint or bucket differs from submission"
            );
            let mut report = skip_failed
                .as_deref()
                .map(|path| {
                    Report::open(path, id)
                        .with_context(|| format!("open failed-receipt report {}", path.display()))
                })
                .transpose()?;
            while remaining > 0 && !request.completed {
                ensure!(lock.is_live().await, "request lock connection lost");
                if let Err(error) = process_page(
                    &db,
                    &media,
                    &mut request,
                    batch_size,
                    concurrency,
                    report.as_mut(),
                )
                .await
                {
                    let message = format!("{error:#}");
                    db.fail_media_backfill(Scope::Fleet, id, request.examined, &message)
                        .await?;
                    anyhow::bail!(message);
                }
                eprintln!("Committed S3 page {}", request.batches);
                remaining -= 1;
            }
            if request.completed && request.skipped_failed_receipts > 0 {
                eprintln!(
                    "Finished with {} failed receipt versions. See the failed-receipt report.",
                    request.skipped_failed_receipts
                );
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&db.media_backfill_request(Scope::Fleet, id).await?)?
            );
        }
    }
    Ok(0)
}

async fn process_page(
    db: &Db,
    media: &MediaStorage,
    request: &mut Request,
    limit: u16,
    concurrency: u16,
    mut report: Option<&mut Report>,
) -> Result<()> {
    let mut page = media
        .list_prefix_versions_page(
            PREFIX,
            request.key_marker.clone(),
            request.version_marker.clone(),
            usize::from(limit),
        )
        .await
        .with_context(|| {
            format!(
                "list upload records after key {:?}, version {:?}",
                request.key_marker, request.version_marker
            )
        })?;
    if request.version_marker.is_some() {
        let last_key = request
            .last_object_key
            .as_deref()
            .context("version cursor missing its object key")?;
        if page.entries.first().map(|entry| entry.key.as_str()) != Some(last_key) {
            // Silo can apply a deleted key's version marker to its successor.
            // Once past the saved key, list again using only its actual name.
            page = media
                .list_prefix_versions_page(
                    PREFIX,
                    Some(last_key.to_owned()),
                    None,
                    usize::from(limit),
                )
                .await
                .with_context(|| format!("list upload records after object key {last_key}"))?;
            ensure!(
                page.entries
                    .first()
                    .is_none_or(|entry| entry.key.as_str() > last_key),
                "key-only listing did not advance past {last_key}"
            );
        }
    }
    ensure!(
        page.entries.len() <= usize::from(limit),
        "S3 exceeded page size"
    );
    ensure!(
        page.entries.windows(2).all(|w| w[0].key <= w[1].key),
        "unordered S3 listing"
    );
    let continuation = if page.is_truncated {
        let key = page
            .next_key_marker
            .as_deref()
            .filter(|v| !v.is_empty())
            .context("truncated S3 page has no key marker")?;
        let version = page
            .next_version_id_marker
            .as_deref()
            .filter(|v| !v.is_empty());
        // S3-compatible services may embed opaque cache tokens in key markers.
        // Only the pair's equality identifies a repeated continuation.
        ensure!(
            !page.entries.is_empty()
                && (Some(key), version)
                    != (
                        request.key_marker.as_deref(),
                        request.version_marker.as_deref()
                    ),
            "S3 cursor did not advance"
        );
        if let Some(anchor) = &request.cursor_anchor {
            ensure!(
                anchor
                    .iter()
                    .map(String::as_str)
                    .ne([key, version.unwrap_or_default()]),
                "S3 continuation cycle at key marker {key}, version marker {version:?}"
            );
        }
        Some((key, version))
    } else {
        None
    };
    // The next community begins at a different key, so an intermediate checkpoint
    // can skip every version of the previous key. At page end use S3's markers.
    let mut entries = page.entries.as_slice();
    loop {
        let group_len = entries.first().map_or(0, |first| {
            let prefix = first.key.split('/').nth(1);
            entries
                .iter()
                .take_while(|entry| entry.key.split('/').nth(1) == prefix)
                .count()
        });
        let (group, rest) = entries.split_at(group_len);
        let next = if rest.is_empty() {
            continuation
        } else {
            Some((
                group.last().context("empty community group")?.key.as_str(),
                None,
            ))
        };
        let first_key = group.first().map_or("", |entry| entry.key.as_str());
        let community = first_key
            .split('/')
            .nth(1)
            .and_then(|part| part.parse().ok());
        let checkpoint = CommunityGroup {
            request,
            community,
            examined: group_len as i64,
            unknown_keys: 0,
            failed_receipts: 0,
            page_end: rest.is_empty(),
            last_object_key: group.last().map(|entry| entry.key.as_str()),
            next,
        };
        let progress = import_group(
            db,
            media,
            &page,
            group,
            checkpoint,
            concurrency,
            report.as_deref_mut(),
        )
        .await?;
        let skipped = progress.skipped_community_entries - request.skipped_community_entries;
        if let Some(id) = community.filter(|_| skipped > 0) {
            eprintln!("Skipped unavailable community {id} (entries: {skipped})");
        }
        *request = progress;
        if rest.is_empty() {
            return Ok(());
        }
        entries = rest;
    }
}

async fn import_group(
    db: &Db,
    media: &MediaStorage,
    page: &ObjectVersionsPage,
    entries: &[ObjectVersionEntry],
    mut checkpoint: CommunityGroup<'_>,
    concurrency: u16,
    report: Option<&mut Report>,
) -> Result<Request> {
    let mut claims = Vec::new();
    let mut failures = Vec::new();
    let request = checkpoint.request;
    let mut reads = stream::iter(entries)
        .map(|entry| async move { (entry, read_claim(media, page, entry, request).await) })
        .buffered(usize::from(concurrency));
    while let Some((entry, result)) = reads.next().await {
        match result {
            Ok(Receipt::Claim(claim)) => claims.push(claim),
            Ok(Receipt::Skipped) => {}
            Ok(Receipt::UnknownKey) => checkpoint.unknown_keys += 1,
            Err(ReceiptError::Invalid(error)) if report.is_some() => {
                failures.push(serde_json::json!({
                    "request_id": checkpoint.request.id,
                    "source": checkpoint.request.source,
                    "community_id": checkpoint.community,
                    "key": entry.key,
                    "version_id": entry.version_id,
                    "etag": if entry.version_id == "null" { page.null_version_etags.get(&entry.key) } else { None },
                    "reason": format!("{error:#}").chars().take(2048).collect::<String>(),
                }));
            }
            Err(ReceiptError::Invalid(error) | ReceiptError::Storage(error)) => {
                return skip_or_fail(db, &checkpoint, error).await;
            }
        }
    }
    if let Some(report) = report.filter(|_| !failures.is_empty()) {
        if let Some(community) = checkpoint.community {
            if let Some(progress) = db
                .skip_unwritable_media_backfill_group(Scope::Fleet, &checkpoint, community)
                .await?
            {
                return Ok(progress);
            }
        }
        report
            .append(&failures)
            .context("save failed receipts before advancing the checkpoint")?;
        checkpoint.failed_receipts = failures.len() as i64;
    }
    match db
        .commit_media_backfill(Scope::Fleet, &checkpoint, &claims)
        .await
        .with_context(|| match entries.first() {
            Some(entry) => format!("commit community group starting at {}", entry.key),
            None => "commit empty listing page".into(),
        }) {
        Ok(progress) => Ok(progress),
        Err(error) => skip_or_fail(db, &checkpoint, error).await,
    }
}

async fn skip_or_fail(
    db: &Db,
    checkpoint: &CommunityGroup<'_>,
    error: anyhow::Error,
) -> Result<Request> {
    let Some(community) = checkpoint.community else {
        return Err(error);
    };
    db.skip_unwritable_media_backfill_group(Scope::Fleet, checkpoint, community)
        .await
        .with_context(|| format!("check deletion for {community} after {error:#}"))?
        .ok_or(error)
}

enum ReceiptError {
    Invalid(anyhow::Error),
    Storage(anyhow::Error),
}

enum Receipt {
    Claim(Claim),
    Skipped,
    UnknownKey,
}

async fn read_claim(
    media: &MediaStorage,
    page: &ObjectVersionsPage,
    entry: &ObjectVersionEntry,
    request: &Request,
) -> Result<Receipt, ReceiptError> {
    let KeyClass::Auxiliary {
        community,
        sha256,
        event_id,
    } = classify_key(&entry.key)
    else {
        if entry.key.ends_with(".json") {
            return Err(ReceiptError::Invalid(anyhow!(
                "invalid upload receipt key {} version {}",
                entry.key,
                entry.version_id
            )));
        }
        return Ok(Receipt::UnknownKey);
    };
    if entry.kind == ObjectVersionKind::DeleteMarker {
        return Ok(Receipt::Skipped);
    }
    if entry.version_id.is_empty() {
        return Err(ReceiptError::Invalid(anyhow!(
            "missing version ID for {}",
            entry.key
        )));
    }
    let etag = if entry.version_id == "null" {
        Some(
            page.null_version_etags
                .get(&entry.key)
                .ok_or_else(|| ReceiptError::Invalid(anyhow!("missing ETag for {}", entry.key)))?
                .as_str(),
        )
    } else {
        None
    };
    let body = media
        .get_small_version_matching(&entry.key, &entry.version_id, 65_536, etag)
        .await
        .map_err(|error| {
            let invalid = matches!(error, buzz_media::MediaError::InvalidObjectVersion(_));
            let error = anyhow!(error).context(format!(
                "read upload record {} version {}",
                entry.key, entry.version_id
            ));
            if invalid {
                ReceiptError::Invalid(error)
            } else {
                ReceiptError::Storage(error)
            }
        })?;
    let (record, actor) = validated_upload(&body, community, &sha256, &event_id)
        .with_context(|| {
            format!(
                "validate upload record {} version {}",
                entry.key, entry.version_id
            )
        })
        .map_err(ReceiptError::Invalid)?;
    if !request.includes_upload(record.uploaded_at) {
        return Ok(Receipt::Skipped);
    }
    Ok(Receipt::Claim(Claim {
        uploader: nostr::PublicKey::from_hex(&actor)
            .context("invalid uploader public key")
            .map_err(ReceiptError::Invalid)?,
        sha256,
    }))
}
