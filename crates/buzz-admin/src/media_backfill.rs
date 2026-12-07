//! Foreground import of retained, per-event upload records. Postgres owns progress.
use anyhow::{ensure, Context, Result};
use buzz_db::media_backfill::{Batch, Claim, Request};
use buzz_db::{Db, DbConfig, Scope};
use buzz_deletion::user::media::{configured_storage, validated_upload};
use buzz_media::{
    classify_key, KeyClass, MediaStorage, ObjectVersionEntry, ObjectVersionKind, ObjectVersionsPage,
};
use clap::Subcommand;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const PREFIX: &str = "_uploads/";

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Register a historical import and print its request ID.
    Submit {
        /// Include uploads from the preceding N days. Omit to include all retained history.
        #[arg(long, value_parser = clap::value_parser!(i32).range(1..))]
        last_days: Option<i32>,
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
        Command::Submit { last_days } => println!(
            "{}",
            db.submit_media_backfill(Scope::Fleet, &source()?, last_days)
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
        } => {
            let key = i64::from_be_bytes(id.as_u64_pair().0.to_be_bytes());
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
            while remaining > 0 && !request.completed {
                ensure!(lock.is_live().await, "request lock connection lost");
                if let Err(error) = process_page(&db, &media, &mut request, batch_size).await {
                    db.fail_media_backfill(Scope::Fleet, id, request.examined, &error.to_string())
                        .await?;
                    return Err(error);
                }
                eprintln!("Committed S3 page {}", request.batches);
                remaining -= 1;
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
) -> Result<()> {
    let page = media
        .list_prefix_versions_page(
            PREFIX,
            request.key_marker.clone(),
            request.version_marker.clone(),
            usize::from(limit),
        )
        .await
        .context("list upload records")?;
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
        let mut claims = Vec::new();
        let mut community = None;
        for entry in group {
            let KeyClass::Auxiliary {
                community: id,
                sha256,
                event_id,
            } = classify_key(&entry.key)
            else {
                anyhow::bail!("invalid upload key {}", entry.key);
            };
            community = Some(id);
            if entry.kind == ObjectVersionKind::Object {
                if let Some(claim) =
                    read_claim(media, &page, entry, id, sha256, &event_id, request).await?
                {
                    claims.push(claim);
                }
            }
        }
        *request = db
            .commit_media_backfill(
                Scope::Fleet,
                Batch {
                    request,
                    community,
                    claims: &claims,
                    examined: group_len as i64,
                    page_end: rest.is_empty(),
                    next,
                },
            )
            .await?;
        if rest.is_empty() {
            return Ok(());
        }
        entries = rest;
    }
}

async fn read_claim(
    media: &MediaStorage,
    page: &ObjectVersionsPage,
    entry: &ObjectVersionEntry,
    community: Uuid,
    sha256: String,
    event_id: &str,
    request: &Request,
) -> Result<Option<Claim>> {
    ensure!(
        !entry.version_id.is_empty(),
        "missing version ID for {}",
        entry.key
    );
    let etag = if entry.version_id == "null" {
        Some(
            page.null_version_etags
                .get(&entry.key)
                .with_context(|| format!("missing ETag for {}", entry.key))?
                .as_str(),
        )
    } else {
        None
    };
    let body = media
        .get_small_version_matching(&entry.key, &entry.version_id, 65_536, etag)
        .await
        .with_context(|| format!("read upload record {}", entry.key))?;
    let (record, actor) = validated_upload(&body, community, &sha256, event_id)
        .with_context(|| format!("validate upload record {}", entry.key))?;
    let cutoff = request.cutoff.timestamp();
    let start = request
        .last_days
        .map(|days| cutoff - i64::from(days) * 86_400);
    if record.uploaded_at >= cutoff || start.is_some_and(|start| record.uploaded_at < start) {
        return Ok(None);
    }
    Ok(Some(Claim {
        uploader: nostr::PublicKey::from_hex(&actor)?,
        sha256,
        ext: record.ext,
    }))
}
