//! The whole-relay backup folder: its layout, its manifest and verification.
//!
//! `buzz-admin backup` writes and restores folders; the relay lists them and
//! runs verify. Every backup is one folder in the backup root, named by its id:
//!
//! ```text
//! <id>/manifest.json          id, format, schema version, PostgreSQL versions, sizes
//! <id>/database.dump          pg_dump --format=custom
//! <id>/git-repositories.json  every repository Postgres records, with its committed manifest
//! <id>/objects/<key>          every stored object except connectivity probes
//! <id>/SHA256SUMS             sha256sum-format checksums of every file above
//! ```
//!
//! Everything read here stays inside the folder: names come from a directory
//! walk that refuses symlinks and other non-regular files, and object keys are
//! checked before they become paths.

#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The folder format this build writes and reads.
pub const FORMAT: u32 = 1;
/// The manifest's file name.
pub const MANIFEST: &str = "manifest.json";
/// The database dump's file name.
pub const DUMP: &str = "database.dump";
/// The git repository list's file name.
pub const REPOSITORIES: &str = "git-repositories.json";
/// The folder holding stored objects, one file per key.
pub const OBJECTS: &str = "objects";
/// The checksum list's file name.
pub const SUMS: &str = "SHA256SUMS";
/// Keys written only by connectivity probes; no relay reads them back.
pub const SKIPPED_PREFIXES: [&str; 2] = ["probe/", "pointers/"];
/// How far apart, in parent links, a pointer and its committed manifest may be
/// for the relay to reconcile them.
const MAX_POINTER_DISTANCE: usize = 32;
/// At most this many findings are kept; the rest only set `truncated`.
pub const MAX_FINDINGS: usize = 100;
/// The finding kind for one broken git repository.
pub const GIT: &str = "git";
const ID_FORMAT: &str = "%Y%m%dT%H%M%SZ";
const PG_RESTORE_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

/// SHA-256 of the migration versions, sorted, one per line.
pub fn migration_set(versions: &[i64]) -> String {
    let mut versions = versions.to_vec();
    versions.sort_unstable();
    let mut hash = Sha256::new();
    for version in versions {
        hash.update(format!("{version}\n"));
    }
    hex::encode(hash.finalize())
}

/// A backup's manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    /// The backup's id, equal to its folder's name.
    pub id: String,
    /// The folder format.
    pub format: u32,
    /// When create started, RFC 3339 UTC.
    pub created_at: String,
    /// The source commit of the build that wrote it.
    pub buzz_version: String,
    /// Newest applied migration: a restore needs a build at exactly this one.
    pub schema_version: i64,
    /// [`migration_set`] of every applied migration: a restore needs a build
    /// that carries exactly these.
    pub migration_set: String,
    /// The server's `server_version`.
    pub postgres_version: String,
    /// `pg_dump --version` of the client that wrote the dump.
    pub pg_dump_version: String,
    /// Stored objects copied.
    pub object_count: u64,
    /// Bytes of every file in the folder except the manifest and checksums.
    pub size_bytes: u64,
    /// What a restore needs that the backup deliberately leaves out.
    pub keep_separately: Vec<String>,
}

/// One git repository as the backup records it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repository {
    /// Its community.
    pub community: uuid::Uuid,
    /// The owner's hex public key.
    pub owner: String,
    /// The repository id.
    pub repo: String,
    /// The committed manifest digest, absent before a first land.
    pub manifest: Option<String>,
}

/// One problem verify found, safe to show to an operator: no absolute paths
/// and no tool output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// `checksum`, `missing`, `unlisted`, `manifest`, `dump`, `inventory`
    /// (the repository list can't be read) or `git` (one repository).
    pub kind: String,
    /// What is wrong, naming files relative to the backup folder.
    pub detail: String,
}

/// What verify found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Findings {
    /// The first [`MAX_FINDINGS`] problems.
    pub findings: Vec<Finding>,
    /// Whether more problems were found than are listed.
    pub truncated: bool,
    /// Whether any finding, kept or not, is about the backup itself rather
    /// than one git repository.
    #[serde(skip)]
    damaged: bool,
}

impl Findings {
    fn push(&mut self, kind: &str, detail: impl Into<String>) {
        self.damaged |= kind != GIT;
        if self.findings.len() < MAX_FINDINGS {
            self.findings.push(Finding {
                kind: kind.to_string(),
                detail: detail.into(),
            });
        } else {
            self.truncated = true;
        }
    }

    /// Whether the backup passed.
    pub fn passed(&self) -> bool {
        self.findings.is_empty()
    }

    /// Whether the backup can be restored: every finding is about a git
    /// repository that comes back exactly as it was.
    pub fn restorable(&self) -> bool {
        !self.damaged
    }
}

/// Whether `s` is a backup id: exactly `YYYYMMDDTHHMMSSZ`, a real UTC time.
pub fn is_backup_id(s: &str) -> bool {
    s.len() == 16 && chrono::NaiveDateTime::parse_from_str(s, ID_FORMAT).is_ok()
}

/// The id for a backup started at `now`.
pub fn backup_id(now: chrono::DateTime<chrono::Utc>) -> String {
    now.format(ID_FORMAT).to_string()
}

/// The folder of backup `id` under `root`, refusing anything but an id.
pub fn backup_dir(root: &Path, id: &str) -> Result<PathBuf> {
    if !is_backup_id(id) {
        bail!("{id:?} is not a backup id (YYYYMMDDTHHMMSSZ)");
    }
    Ok(root.join(id))
}

/// Read a backup's manifest, requiring a real folder (not a symlink) whose
/// name is the manifest's id.
pub fn read_manifest(dir: &Path) -> Result<Manifest> {
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        bail!("the backup is not a folder");
    }
    let path = dir.join(MANIFEST);
    if !std::fs::symlink_metadata(&path)?.is_file() {
        bail!("{MANIFEST} is not a regular file");
    }
    let manifest: Manifest =
        serde_json::from_slice(&std::fs::read(&path)?).context("parse manifest.json")?;
    let name = dir.file_name().and_then(|n| n.to_str());
    if name != Some(manifest.id.as_str()) {
        bail!(
            "the manifest's id {:?} is not its folder's name",
            manifest.id
        );
    }
    Ok(manifest)
}

/// Whether `error` from [`read_manifest`] means the manifest exists but
/// couldn't be read (permissions, I/O), rather than a missing or invalid one.
pub fn is_unreadable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() != std::io::ErrorKind::NotFound)
}

/// Every complete backup under `root`, newest first. A folder that isn't a
/// backup id (such as one still being written) is skipped; an unreadable
/// root is an error, never an empty list.
pub fn list(root: &Path) -> Result<Vec<Manifest>> {
    let mut backups = Vec::new();
    for entry in std::fs::read_dir(root).with_context(|| "read the backup folder")? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !is_backup_id(&name) || !entry.file_type()?.is_dir() {
            continue;
        }
        // A folder without a valid manifest is not a finished backup, but
        // one that can't be read is storage trouble, never an empty list.
        match read_manifest(&entry.path()) {
            Ok(manifest) => backups.push(manifest),
            Err(error) if is_unreadable(&error) => return Err(error),
            Err(_) => {}
        }
    }
    backups.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(backups)
}

/// Check a whole backup: checksums, the full dump, and every git repository.
/// `Err` means the folder couldn't be read at all; problems with the backup
/// itself are findings.
pub async fn verify(dir: &Path) -> Result<Findings> {
    // Hashing and repository walks run on a blocking thread so the caller's
    // task stays free (the relay renews its claim there). Dropping this
    // future stops them at the next file or chunk, and kills pg_restore.
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_on_drop = StopOnDrop(stop.clone());
    let findings = blocking(dir, &stop, check_files).await?;
    if !findings.passed() {
        // A damaged file makes everything after it unreliable.
        return Ok(findings);
    }
    let mut findings = Findings::default();
    if let Err(detail) = read_whole_dump(&dir.join(DUMP)).await {
        findings.push("dump", detail);
    }
    let git = blocking(dir, &stop, check_repositories).await?;
    for finding in git.findings {
        findings.push(&finding.kind, finding.detail);
    }
    findings.truncated |= git.truncated;
    findings.damaged |= git.damaged;
    Ok(findings)
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn blocking(
    dir: &Path,
    stop: &Arc<AtomicBool>,
    work: fn(&Path, &AtomicBool) -> Result<Findings>,
) -> Result<Findings> {
    let (dir, stop) = (dir.to_path_buf(), stop.clone());
    tokio::task::spawn_blocking(move || work(&dir, &stop)).await?
}

fn check_files(dir: &Path, stop: &AtomicBool) -> Result<Findings> {
    let mut findings = Findings::default();
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        bail!("the backup is not a folder");
    }
    match read_manifest(dir) {
        Ok(manifest) if manifest.format != FORMAT => findings.push(
            "manifest",
            format!("format {} is not {FORMAT}", manifest.format),
        ),
        Ok(_) => {}
        Err(error) => findings.push("manifest", format!("{error:#}")),
    }
    check_sums(dir, &mut findings, stop)?;
    Ok(findings)
}

/// Check only the git repositories a backup lists, as create does on its
/// finished copy.
pub fn repository_findings(dir: &Path) -> Result<Findings> {
    check_repositories(dir, &AtomicBool::new(false))
}

fn check_repositories(dir: &Path, stop: &AtomicBool) -> Result<Findings> {
    let mut findings = Findings::default();
    match serde_json::from_slice::<Vec<Repository>>(&std::fs::read(dir.join(REPOSITORIES))?) {
        Ok(repositories) => {
            let objects = dir.join(OBJECTS);
            for r in &repositories {
                if stop.load(Ordering::Relaxed) {
                    bail!("verify stopped");
                }
                if let Err(error) = check_repository(&objects, r, stop) {
                    findings.push(
                        GIT,
                        format!("{}/{}/{}: {error:#}", r.community, r.owner, r.repo),
                    );
                }
            }
        }
        Err(error) => findings.push("inventory", format!("{REPOSITORIES}: {error}")),
    }
    Ok(findings)
}

/// Read the whole dump without a database, so one cut short before its
/// checksum was taken still fails. The child gets no environment beyond
/// `PATH`, a time limit, and is killed if verify is dropped.
async fn read_whole_dump(dump: &Path) -> std::result::Result<(), String> {
    let mut command = tokio::process::Command::new("pg_restore");
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .arg("--file=/dev/null")
        .arg(dump)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(PG_RESTORE_TIMEOUT, command.status())
        .await
        .map_err(|_| "pg_restore did not finish reading the dump in time".to_string())?
        .map_err(|_| "pg_restore could not be started".to_string())?;
    if !status.success() {
        return Err(format!(
            "pg_restore could not read the whole dump ({status})"
        ));
    }
    Ok(())
}

/// A restored repository serves and accepts pushes when it has a manifest to
/// start from, the manifest the relay serves has every pack, and a pointer
/// that differs from the committed manifest is close enough in its history
/// for the relay to reconcile.
fn check_repository(objects: &Path, repository: &Repository, stop: &AtomicBool) -> Result<()> {
    let pointer_path = object_path(
        objects,
        &format!(
            "repos/{}/{}/{}/pointer",
            repository.community, repository.owner, repository.repo
        ),
    )?;
    let pointer = match std::fs::read(&pointer_path) {
        Ok(bytes) => Some(String::from_utf8(bytes)?.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let pointer = match pointer {
        Some(digest) => Some((read_git_manifest(objects, &digest)?, digest)),
        None => None,
    };
    let Some(committed) = &repository.manifest else {
        // Without a committed manifest the relay serves the pointer, and a
        // seed pointer alone is a valid empty repository.
        let Some((links, digest)) = pointer else {
            bail!("no pointer and no committed manifest");
        };
        return check_packs(objects, &digest, &links, stop);
    };
    let links = read_git_manifest(objects, committed)?;
    // The relay treats a seed pointer over a committed manifest as missing.
    let (pointer_links, pointer) = match pointer.filter(|(links, _)| !links.seed) {
        None => {
            // The relay rebuilds the pointer from the committed manifest's
            // history, so its recent parents must be readable.
            walk(objects, &links, None)?;
            return check_packs(objects, committed, &links, stop);
        }
        Some((_, pointer)) if pointer == *committed => {
            return check_packs(objects, committed, &links, stop);
        }
        Some(pointer) => pointer,
    };
    // The relay first checks whether the pointer trails the committed
    // manifest, and only on a clean miss whether it is ahead.
    if walk(objects, &links, Some(&pointer))? {
        return check_packs(objects, committed, &links, stop);
    }
    if walk(objects, &pointer_links, Some(committed))? {
        return check_packs(objects, &pointer, &pointer_links, stop);
    }
    bail!(
        "the pointer ({pointer}) and the committed manifest ({committed}) are not within \
         {MAX_POINTER_DISTANCE} links of each other"
    )
}

/// What the checks need from one git manifest.
struct GitManifest {
    packs: Vec<String>,
    parent: Option<String>,
    seed: bool,
}

/// Read the manifest `digest` names and check it matches.
fn read_git_manifest(objects: &Path, digest: &str) -> Result<GitManifest> {
    #[derive(Deserialize)]
    struct Fields {
        version: u32,
        head: String,
        refs: BTreeMap<String, String>,
        packs: Vec<String>,
        parent: Option<String>,
        published_at: Option<u64>,
    }
    if !is_digest(digest) {
        bail!("malformed manifest digest {digest:?}");
    }
    let bytes = std::fs::read(object_path(objects, &format!("manifests/{digest}"))?)
        .map_err(|_| anyhow!("manifest {digest} is missing"))?;
    if hex::encode(Sha256::digest(&bytes)) != digest {
        bail!("manifest {digest} does not match its digest");
    }
    let f: Fields = serde_json::from_slice(&bytes)
        .ok()
        .filter(|f: &Fields| f.version == 1)
        .ok_or_else(|| anyhow!("manifest {digest} is not a git manifest"))?;
    // The relay's announce-time seed: an empty repository.
    let seed = f.head == "refs/heads/main"
        && f.refs.is_empty()
        && f.packs.is_empty()
        && f.parent.is_none()
        && f.published_at.is_none();
    Ok(GitManifest {
        packs: f.packs,
        parent: f.parent,
        seed,
    })
}

/// Follow parents from `from` for up to [`MAX_POINTER_DISTANCE`] links,
/// reading each; true once one is `target`. A history that ends sooner is a
/// clean miss.
fn walk(objects: &Path, from: &GitManifest, target: Option<&str>) -> Result<bool> {
    let mut parent = from.parent.clone();
    for _ in 0..MAX_POINTER_DISTANCE {
        let Some(digest) = parent else {
            return Ok(false);
        };
        if Some(digest.as_str()) == target {
            return Ok(true);
        }
        parent = read_git_manifest(objects, &digest)?.parent;
    }
    Ok(false)
}

/// Check every pack the served manifest `digest` names is present and whole.
fn check_packs(
    objects: &Path,
    digest: &str,
    manifest: &GitManifest,
    stop: &AtomicBool,
) -> Result<()> {
    for pack in &manifest.packs {
        if !pack.strip_prefix("packs/").is_some_and(is_digest) {
            bail!("manifest {digest} names malformed pack {pack:?}");
        }
        let path = object_path(objects, pack)?;
        if !path.is_file() {
            bail!("pack {pack} named by manifest {digest} is missing");
        }
        if sha256_until(&path, stop)? != pack["packs/".len()..] {
            bail!("pack {pack} does not match its digest");
        }
    }
    Ok(())
}

fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The file an object key maps to, refusing keys that would leave `root`.
pub fn object_path(root: &Path, key: &str) -> Result<PathBuf> {
    let safe = !key.is_empty()
        && !key.contains(['\\', '\0'])
        && key
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if !safe {
        bail!("object key {key:?} can't be stored as a file");
    }
    Ok(root.join(key))
}

/// The `/`-separated name of `path` relative to `root`.
pub fn relative_name(root: &Path, path: &Path) -> Result<String> {
    let parts = path
        .strip_prefix(root)?
        .components()
        .map(|c| {
            c.as_os_str()
                .to_str()
                .ok_or_else(|| anyhow!("a file name in the backup is not UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(parts.join("/"))
}

/// Every regular file under `root`, sorted. Symlinks and other non-regular
/// files are refused.
pub fn list_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                files.push(entry.path());
            } else {
                bail!(
                    "{} is not a regular file",
                    relative_name(root, &entry.path())?
                );
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The hex SHA-256 of a file's contents.
pub fn sha256_file(path: &Path) -> Result<String> {
    sha256_until(path, &AtomicBool::new(false))
}

/// [`sha256_file`], giving up between chunks once `stop` is set.
fn sha256_until(path: &Path, stop: &AtomicBool) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if stop.load(Ordering::Relaxed) {
            bail!("verify stopped");
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Write `SHA256SUMS` over every file in `dir`.
pub fn write_sums(dir: &Path) -> Result<()> {
    let mut sums = String::new();
    for path in list_files(dir)? {
        let name = relative_name(dir, &path)?;
        sums.push_str(&format!("{}  {name}\n", sha256_file(&path)?));
    }
    std::fs::write(dir.join(SUMS), sums)?;
    Ok(())
}

/// Check every file against `SHA256SUMS`, and that none is missing or extra.
fn check_sums(dir: &Path, findings: &mut Findings, stop: &AtomicBool) -> Result<()> {
    match std::fs::symlink_metadata(dir.join(SUMS)) {
        Ok(meta) if !meta.is_file() => {
            findings.push("checksum", format!("{SUMS} is not a regular file"));
            return Ok(());
        }
        _ => {}
    }
    let Ok(sums) = std::fs::read_to_string(dir.join(SUMS)) else {
        findings.push("missing", format!("{SUMS}: the backup did not finish"));
        return Ok(());
    };
    let mut expected = BTreeMap::new();
    for line in sums.lines() {
        match line.split_once("  ") {
            Some((sum, name)) if object_path(dir, name).is_ok() => {
                expected.insert(name.to_string(), sum.to_string());
            }
            _ => findings.push("checksum", format!("{SUMS} has a malformed line")),
        }
    }
    let present: BTreeSet<String> = match list_files(dir) {
        Ok(files) => files
            .iter()
            .map(|path| relative_name(dir, path))
            .collect::<Result<_>>()?,
        Err(error) => {
            findings.push("unlisted", format!("{error:#}"));
            return Ok(());
        }
    };
    for name in present.iter().filter(|n| n.as_str() != SUMS) {
        match expected.get(name) {
            None => findings.push("unlisted", format!("{name} is not in {SUMS}")),
            Some(sum) if *sum != sha256_until(&dir.join(name), stop)? => {
                findings.push("checksum", format!("{name} does not match its checksum"))
            }
            Some(_) => {}
        }
    }
    for name in expected.keys().filter(|n| !present.contains(*n)) {
        findings.push("missing", format!("{name} is missing"));
    }
    for required in [MANIFEST, DUMP, REPOSITORIES] {
        if !expected.contains_key(required) {
            findings.push("missing", format!("{required} is not in {SUMS}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
