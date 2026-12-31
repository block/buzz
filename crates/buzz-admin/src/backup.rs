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
        // The whole chain: its context says what already happened.
        Err(error) if error.is::<Refused>() => {
            eprintln!("refused: {error:#}");
            Ok(2)
        }
        Err(error) => Err(anyhow!("{error:#}")),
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
    let migrations = lock.migrations().await?;
    if let Some((failed, _)) = migrations.iter().find(|(_, success)| !success) {
        return refuse(format!(
            "migration {failed} failed in this database; fix it before backing up"
        ));
    }
    let applied: Vec<i64> = migrations.iter().map(|(version, _)| *version).collect();
    let Some(&schema_version) = applied.iter().max() else {
        return refuse("the database has no migrations");
    };
    let migration_set = buzz_backup::migration_set(&applied);
    if let Some(mismatch) = migration_mismatch(schema_version, &migration_set) {
        return refuse(format!(
            "the database {mismatch}; run the buzz-admin from the relay's image"
        ));
    }
    let server_version = lock.server_version_num().await?;
    let pg_dump_version = pg_tool_version("pg_dump", server_version).await?;

    // Closed before anything is written: the dump holds private messages and
    // webhook secrets, and the rename keeps the mode, so one folder protects
    // a finished backup and whatever a killed run leaves behind.
    std::fs::create_dir_all(root)?;
    private_dir(&partial)?;
    std::fs::create_dir(partial.join(OBJECTS))?;
    let result: Result<_> = async {
        pg_tool(
            "pg_dump",
            server_version,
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
        // Nothing may have connected during the copy, and the lock's own
        // session must still answer.
        ensure_writers_stopped(&mut lock, &Wait { seconds: 0 })
            .await
            .context("recheck the database sessions after the copy")?;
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
            migration_set,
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

/// Create `dir` readable only by its owner, with no window in which it isn't.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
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

/// How migrations at `newest` with fingerprint `set` differ from this
/// build's, or `None` when they match.
fn migration_mismatch(newest: i64, set: &str) -> Option<String> {
    let build = buzz_db::migration::migration_versions();
    if buzz_backup::migration_set(&build) == set {
        return None;
    }
    let build_newest = build.iter().copied().max().unwrap_or(0);
    Some(if newest == build_newest {
        format!(
            "and this buzz-admin are both at migration {newest} but applied different migrations"
        )
    } else {
        format!("is at migration {newest}, this buzz-admin at {build_newest}")
    })
}

async fn copy_objects(storage: &MediaStorage, root: &Path) -> Result<u64> {
    let mut keys = Vec::new();
    let mut token = None;
    loop {
        let page = storage.list_page(token, LIST_PAGE).await?;
        keys.extend(page.objects.into_iter().filter(|(key, _)| {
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
        .map(|(key, _)| buzz_backup::object_path(root, key))
        .collect::<Result<Vec<_>>>()?;
    futures_util::stream::iter(keys.iter().zip(&paths))
        .map(|((key, size), path)| copy_object(storage, key, *size, path))
        .buffer_unordered(COPY_CONCURRENCY)
        .try_collect::<()>()
        .await?;
    Ok(keys.len() as u64)
}

async fn copy_object(storage: &MediaStorage, key: &str, size: u64, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut stream = storage
        .get_stream(key)
        .await
        .with_context(|| format!("read {key}"))?;
    let mut file = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
    {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => bail!(
            "{key}: another object already wrote this path; the folder may ignore letter case, so use a case-sensitive folder"
        ),
        file => file?,
    };
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("read {key}"))?;
        file.write_all(&chunk).await?;
        written += chunk.len() as u64;
    }
    // Tokio's file buffers a write; flush surfaces its error before syncing.
    file.flush().await?;
    file.sync_all().await?;
    if written != size {
        bail!("{key}: copied {written} bytes, the bucket listed {size}");
    }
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
    if let Some(mismatch) = migration_mismatch(manifest.schema_version, &manifest.migration_set) {
        return refuse(format!(
            "the backup {mismatch}; restore with the Buzz version that made it ({}), then upgrade",
            manifest.buzz_version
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
    let server_version = lock.server_version_num().await?;
    let dump_major = major(&manifest.pg_dump_version).ok_or_else(|| {
        anyhow!(
            "unrecognized pg_dump version {:?}",
            manifest.pg_dump_version
        )
    })?;
    if dump_major > server_version / 10000 {
        return refuse(format!(
            "the backup was dumped by pg_dump {dump_major}; restore it into PostgreSQL {dump_major} or newer, not {}",
            server_version / 10000
        ));
    }

    pg_tool(
        "pg_restore",
        server_version,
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
    // Not a refusal: everything is written, so running restore again would
    // only refuse a database that isn't empty.
    ensure_writers_stopped(&mut lock, &Wait { seconds: 0 })
        .await
        .map_err(|error| {
            anyhow!(
                "the database and bucket are fully restored, but the recheck of the database \
                 sessions failed: {error:#}. Find and stop whatever connected during the \
                 restore, then start the relay; don't run restore again"
            )
        })?;
    drop(lock);
    println!(
        "{}",
        serde_json::json!({
            "restored": manifest.id,
            "objects": files.len(),
            "next": [
                "set the secrets listed in keepSeparately",
                "with OpenSearch, set search to Postgres (BUZZ_SEARCH_BACKEND=postgres and any live flag that overrides it) before starting the relay",
                "start the relay if it isn't running",
                "with OpenSearch, rebuild the index by following docs/opensearch-search-deployment.md, then switch search back",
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

/// The client for the server's major: Debian's PGDG packages install each
/// major under `/usr/lib/postgresql/<major>/bin`, and a newer `pg_restore`
/// sends settings an older server rejects. Otherwise whatever is on `PATH`.
fn client(tool: &str, server_version_num: i32) -> PathBuf {
    let matching = PathBuf::from(format!(
        "/usr/lib/postgresql/{}/bin/{tool}",
        server_version_num / 10000
    ));
    if matching.is_file() {
        matching
    } else {
        PathBuf::from(tool)
    }
}

/// The major of a `<tool> (PostgreSQL) 17.4` version line.
fn major(version: &str) -> Option<i32> {
    version
        .split_whitespace()
        .nth(2)
        .and_then(|v| v.split('.').next())
        .and_then(|v| v.parse().ok())
}

/// `pg_dump --version`, refusing a client older than the server.
async fn pg_tool_version(tool: &str, server_version_num: i32) -> Result<String> {
    let output = tokio::process::Command::new(client(tool, server_version_num))
        .arg("--version")
        .output()
        .await
        .with_context(|| format!("run {tool}; is the PostgreSQL client installed?"))?;
    let version = String::from_utf8(output.stdout)?.trim().to_string();
    let major =
        major(&version).ok_or_else(|| anyhow!("unrecognized {tool} version {version:?}"))?;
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
async fn pg_tool(
    tool: &str,
    server_version_num: i32,
    database_url: &str,
    args: &[&str],
    file: &Path,
) -> Result<()> {
    let (url, password) = split_password(database_url)?;
    let mut command = tokio::process::Command::new(client(tool, server_version_num));
    command.args(args).arg(file).arg(format!("--dbname={url}"));
    if let Some(password) = password {
        command.env("PGPASSWORD", password);
    }
    run_tool(&mut command).await
}

/// `database_url` without its password, and the password, from the userinfo
/// or a `password=` query value (which libpq prefers).
fn split_password(database_url: &str) -> Result<(url::Url, Option<String>)> {
    let mut url = url::Url::parse(database_url).context("parse DATABASE_URL")?;
    let mut password = url
        .password()
        .map(|p| {
            percent_encoding::percent_decode_str(p)
                .decode_utf8()
                .map(|p| p.into_owned())
                .context("DATABASE_URL's password is not UTF-8")
        })
        .transpose()?;
    url.set_password(None)
        .map_err(|()| anyhow!("DATABASE_URL can't hold a password"))?;
    let (secret, rest): (Vec<_>, Vec<_>) = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .partition(|(k, _)| k == "password");
    if let Some((_, value)) = secret.into_iter().last() {
        password = Some(value);
        url.set_query(None);
        if !rest.is_empty() {
            url.query_pairs_mut().extend_pairs(rest);
        }
    }
    // SQLx reads `+` in the query as a space, libpq as a literal `+`; spell
    // spaces `%20` so both target the same database. A real plus is `%2B`.
    if let Some(query) = url.query().filter(|q| q.contains('+')) {
        let query = query.replace('+', "%20");
        url.set_query(Some(&query));
    }
    Ok((url, password))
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

    #[cfg(unix)]
    #[test]
    fn backup_folders_are_private_whatever_the_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join(".20261229T224500Z.partial");
        private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn passwords_leave_the_url_decoded() {
        let (url, password) = split_password("postgres://u:p%40s%26s%2Bw+rd@h/db").unwrap();
        assert_eq!(password.as_deref(), Some("p@s&s+w+rd"));
        assert_eq!(url.as_str(), "postgres://u@h/db");

        let (url, password) =
            split_password("postgres://u@h/db?sslmode=require&password=a%26b").unwrap();
        assert_eq!(password.as_deref(), Some("a&b"));
        assert_eq!(url.as_str(), "postgres://u@h/db?sslmode=require");

        let (url, _) = split_password("postgres://u@h/db?dbname=team%20A&password=x").unwrap();
        assert_eq!(url.query(), Some("dbname=team%20A"));
        let (url, password) = split_password("postgres://u@h/db?dbname=team+A").unwrap();
        assert_eq!((url.query(), password), (Some("dbname=team%20A"), None));
        let (url, _) = split_password("postgres://u@h/db?dbname=a%2Bb").unwrap();
        assert_eq!(url.query(), Some("dbname=a%2Bb"));
    }
}
