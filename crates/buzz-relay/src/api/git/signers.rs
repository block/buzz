//! Who signed what a push brings: the NIP-GS signature on every commit each
//! ref change gains, read before the land like the scan and attribution.
//!
//! ```text
//!   per-ref commits ─► cache ─► cat-file --batch ─► verify_commit ─► Outcome
//! ```
//!
//! The cache holds object facts only. An object id names its bytes, so who
//! signed a commit never changes. Who that signer is, whether they may act
//! and whether an approval counts are read at the decision, under the land's
//! locks. A commit Git cannot produce is `Unreadable` and is never cached.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use buzz_core::tenant::CommunityId;
use buzz_git_gate as gate;

/// A larger commit object is not verified, and its ref's signatures are unknown.
pub(super) const MAX_COMMIT_BYTES: u64 = 1 << 20;
/// Objects verified per blocking task, by bytes.
const VERIFY_BATCH_BYTES: usize = 4 << 20;
const CACHE_ENTRIES: u64 = 65_536;
const TIMEOUT: Duration = Duration::from_secs(120);

/// What one commit's signature proves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Git could not produce the commit.
    Unreadable,
    /// Git reported a commit object above the verification limit.
    TooLarge,
    /// No signature, another format, or a NIP-GS signature that fails.
    Unverified,
    /// The NIP-GS signature verifies for this key (lowercase hex).
    Verified(String),
}

/// A community's commit id to its verified signer, or `None` when it has
/// none. Keyed by community too, so one tenant's reads never answer for
/// another's repository.
pub(crate) struct Cache(moka::sync::Cache<(CommunityId, String), Option<String>>);

impl Cache {
    pub(crate) fn new() -> Self {
        Self(moka::sync::Cache::new(CACHE_ENTRIES))
    }
}

/// What one ref change's gained commits say about who signed them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RefSignatures {
    /// Each commit the walk listed and its outcome, in walk order; empty
    /// when the walk did not finish.
    pub commits: Vec<(String, Outcome)>,
}

impl RefSignatures {
    /// The gate's reading against the walk (`walked`; `None` when it
    /// stopped): incomplete unless these are exactly the commits it listed,
    /// each read, so no signer can be missing.
    pub(crate) fn status(&self, walked: Option<&[String]>) -> gate::Signatures {
        let listed = walked.is_some_and(|w| self.commits.iter().map(|(oid, _)| oid).eq(w));
        if !listed
            || self
                .commits
                .iter()
                .any(|(_, o)| matches!(o, Outcome::Unreadable | Outcome::TooLarge))
        {
            gate::Signatures::Incomplete
        } else if self
            .commits
            .iter()
            .all(|(_, o)| matches!(o, Outcome::Verified(_)))
        {
            gate::Signatures::AllSigned
        } else {
            gate::Signatures::SomeUnsigned
        }
    }

    /// The keys whose signatures verified.
    pub(crate) fn keys(&self) -> BTreeSet<String> {
        self.commits
            .iter()
            .filter_map(|(_, o)| match o {
                Outcome::Verified(k) => Some(k.clone()),
                _ => None,
            })
            .collect()
    }
}

/// `keys` and every owner recorded above them in `owners` (key to its
/// recorded owner): whose work a commit they signed is. A cycle ends.
pub(crate) fn principals(
    keys: &BTreeSet<String>,
    owners: &BTreeMap<String, Option<String>>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for key in keys {
        let mut at = Some(key);
        while let Some(k) = at.filter(|k| out.insert((*k).clone())) {
            at = owners.get(k).and_then(Option::as_ref);
        }
    }
    out
}

/// Read the signature on every commit `per_ref` lists from `community`'s
/// push repository at `repo`, one entry per ref change. A failure to read
/// leaves those commits `Unreadable`; it never fails the push.
pub(super) async fn read(
    cache: &Cache,
    community: CommunityId,
    repo: &Path,
    per_ref: &[Option<Vec<String>>],
) -> Vec<RefSignatures> {
    let mut known: HashMap<String, Option<String>> = HashMap::new();
    let mut wanted = BTreeSet::new();
    for oid in per_ref.iter().flatten().flatten() {
        if known.contains_key(oid) || wanted.contains(oid.as_str()) {
            continue;
        }
        match cache.0.get(&(community, oid.clone())) {
            Some(signer) => {
                known.insert(oid.clone(), signer);
            }
            None => {
                wanted.insert(oid.as_str());
            }
        }
    }
    let mut oversized = BTreeSet::new();
    if !wanted.is_empty() {
        let mut git = Command::new("git");
        git.current_dir(repo).args(["cat-file", "--batch"]);
        super::transport::harden_git_env(&mut git);
        let mut read = HashMap::new();
        if let Err(e) = batch(git, &wanted, TIMEOUT, signer, &mut read, &mut oversized).await {
            tracing::warn!(error = %e, "git push: some commit signatures unreadable");
        }
        for (oid, signer) in read {
            cache.0.insert((community, oid.clone()), signer.clone());
            known.insert(oid, signer);
        }
    }
    per_ref
        .iter()
        .map(|walked| RefSignatures {
            commits: walked
                .iter()
                .flatten()
                .map(|oid| {
                    let outcome = match known.get(oid) {
                        None if oversized.contains(oid) => Outcome::TooLarge,
                        None => Outcome::Unreadable,
                        Some(None) => Outcome::Unverified,
                        Some(Some(key)) => Outcome::Verified(key.clone()),
                    };
                    (oid.clone(), outcome)
                })
                .collect(),
        })
        .collect()
}

/// Record in `found` the verified signer of each commit `git` (a
/// `cat-file --batch`) produced; a commit it reports missing, or one too
/// large to read, is left out. Every commit read in full is recorded even
/// when the batch then fails, so one bad object costs only the commits not
/// yet read, never another ref's. `signer` reads one commit's signature.
async fn batch(
    mut git: Command,
    oids: &BTreeSet<&str>,
    timeout: Duration,
    signer: fn(&[u8]) -> Option<String>,
    found: &mut HashMap<String, Option<String>>,
    oversized: &mut BTreeSet<String>,
) -> io::Result<()> {
    git.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = git.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("cat-file stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("cat-file stdout"))?;
    let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
    let feed = async move {
        stdin.write_all(input.as_bytes()).await
        // Dropping stdin ends the batch.
    };
    // Objects read but not yet handed off, and the one batch being verified.
    // Both outlive the reader, so a timeout cannot drop either.
    let mut pending = Vec::new();
    let mut verifying: Option<tokio::task::JoinHandle<_>> = None;
    let parse = async {
        let mut out = BufReader::new(stdout);
        let mut bytes = 0usize;
        let mut header = String::new();
        for _ in 0..oids.len() {
            header.clear();
            if out.read_line(&mut header).await? == 0 {
                break;
            }
            // `<oid> <type> <size>`, or `<oid> missing`.
            let fields: Vec<&str> = header.trim_end().split(' ').collect();
            let [oid, kind, size] = fields[..] else {
                continue;
            };
            let size: u64 = size.parse().map_err(io::Error::other)?;
            if kind == "commit" && size > MAX_COMMIT_BYTES {
                oversized.insert(oid.to_owned());
            }
            if kind != "commit" || size > MAX_COMMIT_BYTES {
                tokio::io::copy(&mut (&mut out).take(size + 1), &mut tokio::io::sink()).await?;
                continue;
            }
            let mut object = vec![0; usize::try_from(size).map_err(io::Error::other)? + 1];
            out.read_exact(&mut object).await?;
            object.pop();
            bytes += object.len();
            pending.push((oid.to_owned(), object));
            if bytes >= VERIFY_BATCH_BYTES {
                if let Some(task) = verifying.as_mut() {
                    // Awaited by reference: a timeout here leaves the task
                    // in `verifying`, collected below. Once done, it is
                    // taken, so nothing collects it twice.
                    let done = task.await;
                    verifying = None;
                    found.extend(done.map_err(io::Error::other)?);
                }
                verifying = Some(verify(std::mem::take(&mut pending), signer));
                bytes = 0;
            }
        }
        Ok::<_, io::Error>(())
    };
    // A parse that fails drops the feed at once, closing git's stdin, so a
    // feed blocked on a full pipe cannot hold the batch until the timeout.
    // A failed feed only means git stopped reading: what it already wrote
    // is still parsed.
    let run = async {
        tokio::pin!(feed, parse);
        let mut fed = None;
        let parsed = loop {
            tokio::select! {
                r = &mut feed, if fed.is_none() => fed = Some(r),
                r = &mut parse => break r,
            }
        };
        parsed?;
        if let Some(fed) = fed {
            fed?;
        }
        if !child.wait().await?.success() {
            return Err(io::Error::other("git cat-file failed"));
        }
        Ok(())
    };
    let ran = tokio::time::timeout(timeout, run)
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "cat-file timed out",
            ))
        });
    if ran.is_err() {
        // Kill and reap now, not whenever the handle drops.
        let _ = child.kill().await;
    }
    if let Some(task) = verifying {
        found.extend(task.await.map_err(io::Error::other)?);
    }
    if !pending.is_empty() {
        found.extend(verify(pending, signer).await.map_err(io::Error::other)?);
    }
    ran
}

/// The key whose NIP-GS signature on `object` verifies.
fn signer(object: &[u8]) -> Option<String> {
    git_sign_nostr::verify::verify_commit(object)
        .ok()
        .map(|v| v.signer.to_hex())
}

/// Verify off the async workers: a push may bring thousands of commits.
fn verify(
    objects: Vec<(String, Vec<u8>)>,
    signer: fn(&[u8]) -> Option<String>,
) -> tokio::task::JoinHandle<Vec<(String, Option<String>)>> {
    tokio::task::spawn_blocking(move || {
        objects
            .into_iter()
            .map(|(oid, object)| {
                let key = signer(&object);
                (oid, key)
            })
            .collect()
    })
}

#[cfg(test)]
#[path = "signers_tests.rs"]
mod tests;
