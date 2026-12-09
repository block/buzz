//! Attribute repository-new commits to the pusher and find historical
//! introducers for commits gained by each updated ref.
use buzz_core::git_perms::RefUpdate;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
#[cfg(test)]
const MAX_BROUGHT: usize = 4;
#[cfg(not(test))]
const MAX_BROUGHT: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("push that creates a ref exceeds MAX_BROUGHT ({MAX_BROUGHT} commit entries per push)")]
    NewRefLimit,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug)]
pub(super) struct Attribution {
    pub brought: Option<Vec<String>>,
    pub per_ref: Option<Vec<Vec<String>>>,
}

pub(super) async fn read(
    repo: &Path,
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    updates: &[RefUpdate],
) -> Result<Attribution, Error> {
    tokio::time::timeout(Duration::from_secs(300), async {
        let revisions = super::scan::revs(before, after);
        let brought = walk(repo, &revisions, MAX_BROUGHT).await?;
        if brought.is_none() && updates.iter().any(|update| update.old_oid == ZERO_OID) {
            return Err(Error::NewRefLimit);
        }

        let mut remaining = MAX_BROUGHT;
        let mut per_ref = Vec::with_capacity(updates.len());
        for update in updates {
            if update.new_oid == ZERO_OID {
                per_ref.push(Vec::new());
                continue;
            }
            let mut revisions = format!("{}\n", update.new_oid);
            if update.old_oid != ZERO_OID {
                revisions.push_str(&format!("^{}\n", update.old_oid));
            }
            let Some(commits) = walk(repo, &revisions, remaining).await? else {
                return Ok(Attribution {
                    brought,
                    per_ref: None,
                });
            };
            remaining -= commits.len();
            per_ref.push(commits);
        }
        Ok(Attribution {
            brought,
            per_ref: Some(per_ref),
        })
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "push attribution timed out"))?
}

async fn walk(repo: &Path, revisions: &str, limit: usize) -> io::Result<Option<Vec<String>>> {
    if revisions.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut git = Command::new("git");
    git.current_dir(repo)
        .args(["rev-list", &format!("--max-count={}", limit + 1), "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    super::transport::harden_git_env(&mut git);
    let mut child = git.spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    let write = async {
        stdin.write_all(revisions.as_bytes()).await?;
        drop(stdin);
        Ok::<_, io::Error>(())
    };
    let (_, out) = tokio::try_join!(write, child.wait_with_output())?;
    if !out.status.success() {
        return Err(io::Error::other("git rev-list failed"));
    }
    let listed = String::from_utf8(out.stdout).map_err(io::Error::other)?;
    let commits: Vec<_> = listed.lines().map(str::to_owned).collect();
    Ok((commits.len() <= limit).then_some(commits))
}
