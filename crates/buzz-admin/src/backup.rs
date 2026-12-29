//! `buzz-admin backup`: create, verify and restore a whole-relay backup.
//!
//! Backups live in `BUZZ_BACKUP_DIR`, one folder per backup named by its id
//! (`buzz_backup` has the layout). Create runs while every relay and job is
//! stopped. Restore writes only into an empty database and an empty bucket,
//! and starts nothing, so a failure never starts a relay on partial data.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{anyhow, bail, Context as _, Result};
use buzz_backup::{Manifest, Repository, DUMP, MANIFEST, OBJECTS, REPOSITORIES};
use buzz_db::backup::{BackupLock, BackupLockMode};
use buzz_db::{Db, DbConfig};
use buzz_media::MediaStorage;
use clap::Subcommand;
use futures_util::{StreamExt as _, TryStreamExt as _};
use tokio::io::AsyncWriteExt as _;

const COPY_CONCURRENCY: usize = 8;
const LIST_PAGE: usize = 1000;
/// Values a restored relay needs that a backup deliberately leaves out.
const KEEP_SEPARATELY: [&str; 5] = [
    "BUZZ_RELAY_PRIVATE_KEY (without it the restored relay has a new identity)",
    "BUZZ_GIT_HOOK_HMAC_SECRET",
    "database, Redis and object storage credentials",
    "the owner private key, if bootstrap generated RELAY_OWNER_PUBKEY",
    "TLS and reverse-proxy state, such as Caddy's data volume",
];

/// Back up, check or restore the whole relay. Backups live in `BUZZ_BACKUP_DIR`.
#[derive(Debug, Subcommand)]
pub enum BackupCommand {
    /// Back up the database and every stored object into a new folder named
    /// by the current UTC time. Stop every relay and job that uses the
    /// database first.
    Create {
        #[command(flatten)]
        wait: Wait,
    },
    /// Check a backup's checksums, its whole database dump and every git
    /// repository it lists. Changes nothing.
    Verify {
        /// Backup id, such as 20261229T224500Z.
        id: String,
    },
    /// Verify a backup, then restore it into an empty database and an empty
    /// bucket. Starts nothing: start the relay once this succeeds.
    Restore {
        /// Backup id, such as 20261229T224500Z.
        id: String,
        /// Only run the checks that need no database or bucket (integrity,
        /// format, schema version against this build); write nothing.
        /// Exits 0 when the backup can be restored, 2 when refused.
        #[arg(long)]
        check: bool,
        #[command(flatten)]
        wait: Wait,
    },
}

#[derive(Debug, clap::Args)]
pub struct Wait {
    /// Wait up to this many seconds for other database sessions to
    /// disconnect before refusing.
    #[arg(long = "wait", value_name = "SECONDS", default_value_t = 0)]
    seconds: u64,
}

/// A precondition the operator can fix; exits 2 rather than 5.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Refused(String);

fn refuse<T>(message: impl Into<String>) -> Result<T> {
    Err(Refused(message.into()).into())
}

pub async fn run(command: BackupCommand) -> Result<i32> {
    let result = async {
        let root = PathBuf::from(crate::required_env("BUZZ_BACKUP_DIR")?);
        match command {
            BackupCommand::Create { wait } => create(&root, &wait).await,
            BackupCommand::Verify { id } => verify(&backup_dir(&root, &id)?).await,
            BackupCommand::Restore {
                id, check: true, ..
            } => restore_check(&backup_dir(&root, &id)?).await.map(drop),
            BackupCommand::Restore { id, wait, .. } => {
                restore(&backup_dir(&root, &id)?, &wait).await
            }
        }
    }
    .await;
    match result {
        Ok(()) => Ok(0),
        Err(error) => match error.downcast_ref::<Refused>() {
            Some(refused) => {
                eprintln!("refused: {refused}");
                Ok(2)
            }
            None => Err(error),
        },
    }
}

fn backup_dir(root: &Path, id: &str) -> Result<PathBuf> {
    let dir = buzz_backup::backup_dir(root, id).or_else(|e| refuse(e.to_string()))?;
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return refuse(format!("there is no backup {id}"));
    }
    Ok(dir)
}

// ── create ──────────────────────────────────────────────────────────────────

async fn create(root: &Path, wait: &Wait) -> Result<()> {
    let started = chrono::Utc::now();
    let id = buzz_backup::backup_id(started);
    let dir = root.join(&id);
    // A hidden name that is not an id, so listings skip it until the rename.
    let partial = root.join(format!(".{id}.partial"));
    if dir.exists() || partial.exists() {
        return refuse(format!("backup {id} already exists; try again in a second"));
    }
    let database_url = crate::required_env("DATABASE_URL")?;
    let storage = MediaStorage::new(&crate::storage_config_from_env()?)?;
    let mut lock = lock(&database_url, true).await?;
    ensure_writers_stopped(&mut lock, wait).await?;
    let unfinished = lock.unfinished_purges().await?;
    if !unfinished.is_empty() {
        return refuse(format!(
            "finish these deletions before backing up: {}",
            unfinished.join("; ")
        ));
    }
    let schema_version = lock
        .schema_version()
        .await?
        .ok_or_else(|| anyhow!("the database has no migrations"))?;
    let build_schema = buzz_db::migration::latest_migration_version();
    if schema_version != build_schema {
        return refuse(format!(
            "the database is at migration {schema_version}, this buzz-admin at {build_schema}; \
             run the buzz-admin from the relay's image"
        ));
    }
    let server_version = lock.server_version_num().await?;
    let pg_dump_version = pg_tool_version("pg_dump", server_version).await?;

    std::fs::create_dir_all(partial.join(OBJECTS))?;
    let result = async {
        pg_tool(
            "pg_dump",
            &database_url,
            &["--format=custom", "--file"],
            &partial.join(DUMP),
        )
        .await?;
        let repositories: Vec<Repository> = lock
            .git_repositories()
            .await?
            .into_iter()
            .map(|r| Repository {
                community: r.community_id,
                owner: r.owner_pubkey,
                repo: r.repo_id,
                manifest: r.manifest,
            })
            .collect();
        std::fs::write(
            partial.join(REPOSITORIES),
            serde_json::to_vec_pretty(&repositories)?,
        )?;
        let object_count = copy_objects(&storage, &partial.join(OBJECTS)).await?;
        if !lock.is_live().await {
            bail!(
                "lost the backup lock's database session; a deletion may have run during the copy"
            );
        }
        let size_bytes = buzz_backup::list_files(&partial)?
            .iter()
            .map(|p| p.metadata().map(|m| m.len()))
            .sum::<std::io::Result<u64>>()?;
        let manifest = Manifest {
            id: id.clone(),
            format: buzz_backup::FORMAT,
            created_at: started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            buzz_version: option_env!("BUZZ_SOURCE_SHA")
                .unwrap_or("unknown")
                .to_string(),
            schema_version,
            postgres_version: format!("{}.{}", server_version / 10000, server_version % 10000),
            pg_dump_version,
            object_count,
            size_bytes,
            keep_separately: KEEP_SEPARATELY.iter().map(ToString::to_string).collect(),
        };
        std::fs::write(
            partial.join(MANIFEST),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        buzz_backup::write_sums(&partial)?;
        // Heard about now, while the original relay still exists.
        let broken = buzz_backup::repository_findings(&partial)?;
        warn_repositories(&broken);
        std::fs::rename(&partial, &dir)?;
        Ok((manifest, broken))
    }
    .await;
    drop(lock);
    let (manifest, broken) = result.inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&partial);
    })?;
    println!(
        "{}",
        serde_json::json!({
            "backup": id,
            "objects": manifest.object_count,
            "sizeBytes": manifest.size_bytes,
            "keepSeparately": manifest.keep_separately,
            "brokenRepositories": broken.findings.iter().map(|f| &f.detail).collect::<Vec<_>>(),
        })
    );
    Ok(())
}

/// Refuse unless nothing else can write: the operator stops every relay and
/// job, and any other session on the database refuses the command.
async fn ensure_writers_stopped(lock: &mut BackupLock, wait: &Wait) -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait.seconds);
    let mut others = lock.other_sessions().await?;
    while others > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        others = lock.other_sessions().await?;
    }
    if others > 0 {
        return refuse(format!(
            "{others} other session(s) are connected to the database; \
             stop every relay and job that uses it first"
        ));
    }
    Ok(())
}

async fn copy_objects(storage: &MediaStorage, root: &Path) -> Result<u64> {
    let mut keys = Vec::new();
    let mut token = None;
    loop {
        let page = storage.list_page(token, LIST_PAGE).await?;
        keys.extend(page.objects.into_iter().map(|(key, _)| key).filter(|key| {
            !buzz_backup::SKIPPED_PREFIXES
                .iter()
                .any(|p| key.starts_with(p))
        }));
        if !page.is_truncated {
            break;
        }
        token = page.next_continuation_token;
    }
    let paths = keys
        .iter()
        .map(|key| buzz_backup::object_path(root, key))
        .collect::<Result<Vec<_>>>()?;
    futures_util::stream::iter(keys.iter().zip(&paths))
        .map(|(key, path)| copy_object(storage, key, path))
        .buffer_unordered(COPY_CONCURRENCY)
        .try_collect::<()>()
        .await?;
    Ok(keys.len() as u64)
}

async fn copy_object(storage: &MediaStorage, key: &str, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut stream = storage
        .get_stream(key)
        .await
        .with_context(|| format!("read {key}"))?;
    let mut file = tokio::fs::File::create(path).await?;
    while let Some(chunk) = stream.next().await {
        file.write_all(&chunk.with_context(|| format!("read {key}"))?)
            .await?;
    }
    file.sync_all().await?;
    Ok(())
}

// ── verify ──────────────────────────────────────────────────────────────────

async fn verify(dir: &Path) -> Result<()> {
    let findings = buzz_backup::verify(dir).await?;
    println!("{}", serde_json::to_string(&findings)?);
    if !findings.passed() {
        return refuse("the backup failed verification");
    }
    Ok(())
}

/// Print each broken git repository to stderr as a warning.
fn warn_repositories(findings: &buzz_backup::Findings) {
    for finding in &findings.findings {
        eprintln!("warning: git repository {}", finding.detail);
    }
    if findings.truncated {
        eprintln!("warning: more git repositories are broken than are listed");
    }
}

// ── restore ─────────────────────────────────────────────────────────────────

/// Every restore check that needs no database or bucket, returning the
/// manifest and the object files to upload. Writes nothing.
async fn restore_check(dir: &Path) -> Result<(Manifest, Vec<PathBuf>)> {
    let findings = buzz_backup::verify(dir).await?;
    if !findings.restorable() {
        println!("{}", serde_json::to_string(&findings)?);
        return refuse("the backup failed verification");
    }
    // A repository that was already broken comes back exactly as it was.
    warn_repositories(&findings);
    let manifest = buzz_backup::read_manifest(dir)?;
    let build_schema = buzz_db::migration::latest_migration_version();
    if manifest.schema_version != build_schema {
        return refuse(format!(
            "the backup is at migration {}, this buzz-admin at {build_schema}; \
             restore with the Buzz version that made it ({}), then upgrade",
            manifest.schema_version, manifest.buzz_version
        ));
    }
    // Listed here, before anything is deleted or restored: a copy that
    // dropped the empty objects folder still passes its checksums.
    let Ok(files) = buzz_backup::list_files(&dir.join(OBJECTS)) else {
        return refuse(format!("the backup's {OBJECTS} folder can't be listed"));
    };
    if files.len() as u64 != manifest.object_count {
        return refuse(format!(
            "the backup has {} stored objects, its manifest says {}",
            files.len(),
            manifest.object_count
        ));
    }
    Ok((manifest, files))
}

async fn restore(dir: &Path, wait: &Wait) -> Result<()> {
    let (manifest, files) = restore_check(dir).await?;
    let database_url = crate::required_env("DATABASE_URL")?;
    let storage = MediaStorage::new(&crate::storage_config_from_env()?)?;
    let mut lock = lock(&database_url, false).await?;
    ensure_writers_stopped(&mut lock, wait).await?;
    if !lock.database_is_empty().await? {
        return refuse("the database is not empty; restore into a new, empty database");
    }
    if !storage.list_page(None, 1).await?.objects.is_empty() {
        return refuse("the bucket is not empty; restore into a new, empty bucket");
    }

    pg_tool(
        "pg_restore",
        &database_url,
        &[
            "--exit-on-error",
            "--single-transaction",
            "--no-owner",
            "--no-acl",
        ],
        &dir.join(DUMP),
    )
    .await
    .context("restore the database (nothing was committed; the database is still empty)")?;
    let root = dir.join(OBJECTS);
    futures_util::stream::iter(&files)
        .map(|path| restore_object(&storage, &root, path))
        .buffer_unordered(COPY_CONCURRENCY)
        .try_collect::<()>()
        .await
        .context("restore stored objects (empty the database and bucket before retrying)")?;
    drop(lock);
    println!(
        "{}",
        serde_json::json!({
            "restored": manifest.id,
            "objects": files.len(),
            "next": [
                "set the secrets listed in keepSeparately",
                "start the relay",
                "with OpenSearch, run `buzz-admin search-index replace` to rebuild the index from Postgres",
            ],
        })
    );
    Ok(())
}

async fn restore_object(storage: &MediaStorage, root: &Path, path: &Path) -> Result<()> {
    let key = buzz_backup::relative_name(root, path)?;
    storage
        .put_file(&key, path, "application/octet-stream")
        .await
        .with_context(|| format!("write {key}"))?;
    Ok(())
}

// ── shared ──────────────────────────────────────────────────────────────────

async fn lock(database_url: &str, read_only: bool) -> Result<BackupLock> {
    let db = Db::connect_cold_start(
        DbConfig {
            database_url: database_url.to_string(),
            max_connections: 1,
            min_connections: 0,
            default_transaction_read_only: read_only,
            ..DbConfig::default()
        },
        "backup",
    )
    .await?;
    match db.try_lock_backup(BackupLockMode::Exclusive).await? {
        Some(lock) => Ok(lock),
        None => refuse("a deletion command is running; wait for it to finish"),
    }
}

/// Hold the backup lock shared for a command that deletes stored objects.
pub async fn lock_for_deletion() -> Result<BackupLock> {
    let db = Db::connect_cold_start(
        DbConfig {
            database_url: crate::required_env("DATABASE_URL")?,
            max_connections: 1,
            min_connections: 0,
            ..DbConfig::default()
        },
        "backup_lock",
    )
    .await?;
    db.try_lock_backup(BackupLockMode::Shared)
        .await?
        .ok_or_else(|| anyhow!("a backup or restore is running; run this again once it finishes"))
}

/// `pg_dump --version`, refusing a client older than the server.
async fn pg_tool_version(tool: &str, server_version_num: i32) -> Result<String> {
    let output = tokio::process::Command::new(tool)
        .arg("--version")
        .output()
        .await
        .with_context(|| format!("run {tool}; is the PostgreSQL client installed?"))?;
    let version = String::from_utf8(output.stdout)?.trim().to_string();
    let major: i32 = version
        .split_whitespace()
        .nth(2)
        .and_then(|v| v.split('.').next())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| anyhow!("unrecognized {tool} version {version:?}"))?;
    if major < server_version_num / 10000 {
        return refuse(format!(
            "{tool} {major} can't dump PostgreSQL {}; use a buzz-admin image with a newer client",
            server_version_num / 10000
        ));
    }
    Ok(version)
}

/// Run a PostgreSQL client tool against `database_url`, keeping the password
/// out of its arguments.
async fn pg_tool(tool: &str, database_url: &str, args: &[&str], file: &Path) -> Result<()> {
    let mut url = url::Url::parse(database_url).context("parse DATABASE_URL")?;
    let password = url.password().map(|p| percent_decode(p)).transpose()?;
    url.set_password(None)
        .map_err(|()| anyhow!("DATABASE_URL can't hold a password"))?;
    let mut command = tokio::process::Command::new(tool);
    command.args(args).arg(file).arg(format!("--dbname={url}"));
    if let Some(password) = password {
        command.env("PGPASSWORD", password);
    }
    run_tool(&mut command).await
}

fn percent_decode(s: &str) -> Result<String> {
    Ok(
        url::form_urlencoded::parse(format!("p={}", s.replace('+', "%2B")).as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default(),
    )
}

async fn run_tool(command: &mut tokio::process::Command) -> Result<()> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .await
        .context("start the PostgreSQL client; is it installed?")?;
    if !output.status.success() {
        bail!(
            "{} failed ({}): {}",
            command.as_std().get_program().to_string_lossy(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_restores_reserved_characters() {
        assert_eq!(percent_decode("p%40ss%2Bw+rd").unwrap(), "p@ss+w+rd");
    }
}
