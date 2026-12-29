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
/// The most commits one walk lists: the repository-new set, or one ref's
/// gained set. Past it the walk stops and that set is unknown.
#[cfg(test)]
pub(super) const MAX_BROUGHT: usize = 4;
#[cfg(not(test))]
pub(super) const MAX_BROUGHT: usize = 10_000;
/// The most commits a push's per-ref walks list together. A ref whose walk
/// would pass it is unknown, like one over its own budget.
pub(super) const MAX_WALKED: usize = 5 * MAX_BROUGHT;

#[derive(Debug)]
pub(super) struct Attribution {
    pub brought: Option<Vec<String>>,
    /// Each update's gained commits (`new ^old`, all of `new`'s history
    /// for a created ref), or `None` when its walk stopped at a budget.
    pub per_ref: Vec<Option<Vec<String>>>,
}

pub(super) async fn read(
    repo: &Path,
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    updates: &[RefUpdate],
) -> io::Result<Attribution> {
    tokio::time::timeout(Duration::from_secs(300), async {
        let revisions = super::scan::revs(before, after);
        let brought = walk(repo, &revisions, MAX_BROUGHT).await?;
        let mut remaining = MAX_WALKED;
        let mut per_ref = Vec::with_capacity(updates.len());
        for update in updates {
            if update.new_oid == ZERO_OID {
                per_ref.push(Some(Vec::new()));
                continue;
            }
            // A spent push budget leaves every later ref that may gain
            // commits unknown, without running Git for it.
            if remaining == 0 {
                per_ref.push(None);
                continue;
            }
            let mut revisions = format!("{}\n", update.new_oid);
            if update.old_oid != ZERO_OID {
                revisions.push_str(&format!("^{}\n", update.old_oid));
            }
            // Each ref has its own budget, so one long history leaves the
            // other refs of a batched push known.
            let limit = MAX_BROUGHT.min(remaining);
            let commits = walk(repo, &revisions, limit).await?;
            remaining -= commits.as_ref().map_or(limit, Vec::len);
            per_ref.push(commits);
        }
        Ok(Attribution { brought, per_ref })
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

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::git_perms::UpdateKind;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A fresh root commit and `n - 1` children on it; the tip.
    fn chain(repo: &Path, tag: &str, n: usize) -> String {
        let tree = git(repo, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let id = ["-c", "user.name=r", "-c", "user.email=r@example.invalid"];
        let mut tip: Option<String> = None;
        for i in 0..n {
            let msg = format!("{tag}{i}");
            let mut args = [&id[..], &["commit-tree", &tree, "-m", &msg]].concat();
            if let Some(parent) = &tip {
                args.extend(["-p", parent.as_str()]);
            }
            tip = Some(git(repo, &args));
        }
        tip.unwrap()
    }

    fn create(name: &str, new: &str) -> RefUpdate {
        RefUpdate {
            ref_name: format!("refs/heads/{name}"),
            kind: UpdateKind::Create,
            old_oid: ZERO_OID.into(),
            new_oid: new.into(),
        }
    }

    /// Each ref walks within its own budget and the push's remainder. An
    /// over-budget ref spends its allowance and is unknown; once the push
    /// budget is spent, a ref that may gain commits is unknown without a
    /// walk, and a deletion stays known-empty.
    #[tokio::test]
    async fn a_spent_push_budget_leaves_later_refs_unknown_without_walking() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "--bare", "--quiet"]);
        let mut updates = vec![create("long", &chain(repo, "l", MAX_BROUGHT + 1))];
        updates.push(create("short", &chain(repo, "s", 2)));
        for i in 0..4 {
            updates.push(create(
                &format!("full{i}"),
                &chain(repo, &format!("f{i}"), MAX_BROUGHT),
            ));
        }
        // No such commit: walking it would fail the whole read.
        updates.push(create("unwalked", &"e".repeat(40)));
        updates.push(RefUpdate {
            kind: UpdateKind::Delete,
            new_oid: ZERO_OID.into(),
            old_oid: updates[1].new_oid.clone(),
            ..create("gone", ZERO_OID)
        });
        let after: BTreeMap<_, _> = updates[..6]
            .iter()
            .map(|u| (u.ref_name.clone(), u.new_oid.clone()))
            .collect();
        let read = read(repo, &BTreeMap::new(), &after, &updates)
            .await
            .unwrap();
        let lens: Vec<_> = read
            .per_ref
            .iter()
            .map(|r| r.as_ref().map(Vec::len))
            .collect();
        // 20 = 4 (over budget) + 2 + 4 + 4 + 4 + 2 (the last full ref's share).
        assert_eq!(
            lens,
            [
                None,
                Some(2),
                Some(MAX_BROUGHT),
                Some(MAX_BROUGHT),
                Some(MAX_BROUGHT),
                None,
                None,
                Some(0)
            ]
        );
    }
}
