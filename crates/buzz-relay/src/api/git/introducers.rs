//! Enumerate commits newly reachable on each updated ref, even if they are
//! already visible on another ref. The manifest CAS validates the parent.
use buzz_core::git_perms::RefUpdate;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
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

pub(super) async fn read(
    repo: &Path,
    updates: &[RefUpdate],
) -> Result<Option<Vec<Vec<String>>>, Error> {
    tokio::time::timeout(Duration::from_secs(300), async {
        let mut remaining = MAX_BROUGHT;
        let mut result = Vec::with_capacity(updates.len());
        for update in updates {
            if update.new_oid == ZERO_OID {
                result.push(Vec::new());
                continue;
            }
            let mut git = Command::new("git");
            git.current_dir(repo).args([
                "rev-list",
                &format!("--max-count={}", remaining + 1),
                &update.new_oid,
            ]);
            if update.old_oid != ZERO_OID {
                git.arg(format!("^{}", update.old_oid));
            }
            git.arg("--").stderr(Stdio::null()).kill_on_drop(true);
            super::transport::harden_git_env(&mut git);
            let out = git.output().await?;
            if !out.status.success() {
                return Err(io::Error::other("git rev-list failed").into());
            }
            let listed = String::from_utf8(out.stdout).map_err(io::Error::other)?;
            let commits: Vec<_> = listed.lines().map(str::to_owned).collect();
            let Some(left) = remaining.checked_sub(commits.len()) else {
                if updates.iter().any(|u| u.old_oid == ZERO_OID) {
                    return Err(Error::NewRefLimit);
                }
                return Ok(None);
            };
            remaining = left;
            result.push(commits);
        }
        Ok(Some(result))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "push attribution timed out"))?
}
