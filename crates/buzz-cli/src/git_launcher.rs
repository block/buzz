//! `buzz git <args…>`: run stock Git with a credential limited to one Buzz
//! repository and one service.
//!
//! The launcher resolves the single repository the command talks to, asks
//! the desktop for a `git_scope` handle, and runs Git with only that handle
//! (`BUZZ_GIT_HANDLE`) and a per-invocation `url.buzz::<repo>.insteadOf`
//! route in its environment. Broad credentials are scrubbed from every Git
//! process it starts, preflight included, and nothing is written to Git
//! config: the remote stays a plain HTTPS URL.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use crate::desktop_provider::Provider;
use crate::error::CliError;
use crate::git_carrier::HANDLE_ENV;

/// Prefixes of the variables that can carry Buzz or Nostr credentials (the
/// provider pairing, keys, tokens, CI enrollment). Git needs none of them,
/// so every Git process the launcher starts loses all of them, including
/// ones added after this was written; `run` then sets only `BUZZ_GIT_HANDLE`.
const SCRUBBED_PREFIXES: [&str; 2] = ["BUZZ_", "NOSTR_"];

pub const UPLOAD: &str = "git-upload-pack";
pub const RECEIVE: &str = "git-receive-pack";

/// The one repository a Git command reaches, and how Git spells it.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    /// The URL as Git reads it from argv or config, before any rewrite.
    pub raw: String,
    /// The URL Git will actually contact (`insteadOf`/`pushurl` applied).
    pub url: String,
    pub service: &'static str,
    /// The remote, when the URL came from one.
    pub remote: Option<String>,
}

/// A Git process with broad credentials scrubbed, run in `dir`.
pub fn git(dir: &Path) -> Command {
    scrubbed(dir, std::env::vars_os().map(|(name, _)| name))
}

/// `git` in `dir`, removing each broad name among `inherited`.
fn scrubbed(dir: &Path, inherited: impl Iterator<Item = std::ffi::OsString>) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    for name in inherited {
        let broad = name
            .to_str()
            .is_none_or(|name| SCRUBBED_PREFIXES.iter().any(|p| name.starts_with(p)));
        if broad {
            cmd.env_remove(name);
        }
    }
    cmd
}

fn output(mut cmd: Command) -> Result<Option<String>, CliError> {
    let out = cmd
        .output()
        .map_err(|e| CliError::Other(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
    ))
}

fn config(dir: &Path, key: &str) -> Result<Option<String>, CliError> {
    let mut cmd = git(dir);
    cmd.args(["config", "--get", key]);
    Ok(output(cmd)?.filter(|v| !v.is_empty()))
}

fn is_http(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Resolve the repository `args` (Git's argv after `git`) reach, run in `dir`.
///
/// `Ok(None)` means the command reaches no HTTP remote (local commands,
/// SSH, file remotes): Git then runs with no handle at all.
pub fn resolve(dir: &Path, args: &[String]) -> Result<Option<Target>, CliError> {
    let Some(sub) = args.first() else {
        return Ok(None);
    };
    // Options before the subcommand (`-c`, `-C`, `--git-dir`, …) change
    // which config and repository Git reads, so the launcher would resolve
    // a different remote from the one Git contacts.
    if sub.starts_with('-') {
        return Err(CliError::Usage(format!(
            "`buzz git` takes no Git options before the subcommand (got `{sub}`); \
             put them after it, or `cd` first"
        )));
    }
    // An alias can expand to any command, including a push.
    let mut builtins = git(dir);
    builtins.args(["--list-cmds=main"]);
    let builtin = output(builtins)?.is_some_and(|list| list.lines().any(|cmd| cmd == sub.as_str()));
    if !builtin {
        if config(dir, &format!("alias.{sub}"))?.is_some() {
            return Err(CliError::Usage(format!(
                "`{sub}` is a Git alias; `buzz git` runs only Git's own commands"
            )));
        }
        return Err(CliError::Usage(format!("`{sub}` is not a Git command")));
    }
    let service = if sub == "push" { RECEIVE } else { UPLOAD };
    let rest = &args[1..];
    let mut list = git(dir);
    list.arg("remote");
    let remotes = output(list)?.unwrap_or_default();
    // `push --repo` names the destination in an option (`--rep` is a prefix).
    let repo_option = |a: &String| {
        ["--repo", "--rep"]
            .iter()
            .any(|o| a == o || a.starts_with(&format!("{o}=")))
    };
    if sub == "push" && rest.iter().any(repo_option) {
        return Err(CliError::Usage(
            "`buzz git` reaches one repository per command; name it as an argument, not with `--repo`"
                .into(),
        ));
    }
    // A submodule has its own remote; it gets its own `buzz git` run.
    let recursing = sub == "submodule"
        || ["clone", "fetch", "pull", "push"].contains(&sub.as_str())
            && rest.iter().any(|a| a.starts_with("--rec"));
    if recursing {
        return Err(CliError::Usage(
            "`buzz git` reaches one repository per command; run it in each submodule instead of recursing"
                .into(),
        ));
    }
    if several_remotes(dir, sub, rest, &remotes)? {
        return Err(CliError::Usage(
            "`buzz git` reaches one repository per command; this one names or can reach several remotes"
                .into(),
        ));
    }

    if sub == "clone" {
        check_clone_config(rest)?;
    }
    let operand = if sub == "push" {
        push_repository(rest)?
    } else {
        let mut urls = rest.iter().filter(|a| is_http(a));
        let url = urls.next();
        if urls.next().is_some() {
            return Err(CliError::Usage(
                "`buzz git` reaches one repository per command; this one names several URLs".into(),
            ));
        }
        url.or_else(|| rest.iter().find(|a| remotes.lines().any(|r| r == *a)))
    };
    let remote = match operand {
        Some(name) => name.clone(),
        None if sub == "clone" => return Ok(None),
        None => default_remote(dir, service, &remotes)?,
    };
    if is_http(&remote) {
        return explicit_target(dir, remote, service).map(Some);
    }
    if sub == "clone" || !remotes.lines().any(|r| r == remote) {
        return Ok(None);
    }
    remote_target(dir, &remote, service)
}

// Git consumes the first positional argument as the repository, even when
// it is a local path. Later arguments are refspecs, never remote names.
fn push_repository(args: &[String]) -> Result<Option<&String>, CliError> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            return Ok(args.next());
        }
        if !arg.starts_with('-') || arg == "-" {
            return Ok(Some(arg));
        }
        let takes_value = if arg.starts_with("--") {
            let name = arg.split('=').next().unwrap_or(arg);
            if "--exec".starts_with(name)
                || "--receive-pack".starts_with(name)
                || "--repo".starts_with(name)
            {
                return Err(CliError::Usage(
                    "push destination and program overrides are unsupported".into(),
                ));
            }
            "--push-option".starts_with(arg.as_str())
        } else {
            // Short flags can be bundled. Anything after -o is its value.
            arg.split_once('o')
                .is_some_and(|(_, value)| value.is_empty())
        };
        if takes_value && args.next().is_none() {
            return Err(CliError::Usage("missing push option value".into()));
        }
    }
    Ok(None)
}

// Clone writes command-line config into the new repository before routing.
// Includes can introduce the same rewrites as a direct url.* rule.
fn check_clone_config(args: &[String]) -> Result<(), CliError> {
    for (i, arg) in args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        let value = if arg.starts_with("--") {
            let (key, value) = arg.split_once('=').unwrap_or((arg, ""));
            if !"--config".starts_with(key) {
                continue;
            }
            value
        } else if arg.starts_with('-') {
            let Some((_, value)) = arg.split_once('c') else {
                continue;
            };
            value
        } else {
            continue;
        };
        let value = if value.is_empty() {
            args.get(i + 1)
                .ok_or_else(|| CliError::Usage("missing clone config".into()))?
        } else {
            value
        };
        let section = value
            .trim_start_matches('=')
            .trim()
            .split('.')
            .next()
            .unwrap_or_default();
        if ["url", "include", "includeif"]
            .iter()
            .any(|s| section.eq_ignore_ascii_case(s))
        {
            return Err(CliError::Usage(
                "clone config cannot include files or rewrite URLs".into(),
            ));
        }
    }
    Ok(())
}

fn explicit_target(dir: &Path, url: String, service: &'static str) -> Result<Target, CliError> {
    let mut get = git(dir);
    get.args(["ls-remote", "--get-url", "--", &url]);
    if output(get)?.as_deref() != Some(&url) {
        return Err(CliError::Usage(
            "pass the URL Git will use after insteadOf rewriting".into(),
        ));
    }
    if service == RECEIVE {
        // ls-remote ignores pushInsteadOf. A full-length carrier route
        // would otherwise override a shorter rule that selects a fork.
        let rules = git(dir)
            .args([
                "config",
                "--null",
                "--get-regexp",
                r"^url\..*\.pushinsteadof$",
            ])
            .output()
            .map_err(|e| CliError::Other(format!("cannot read Git push rules: {e}")))?;
        if !rules.status.success() && rules.status.code() != Some(1) {
            return Err(CliError::Other("cannot read Git push rules".into()));
        }
        for entry in rules.stdout.split(|b| *b == 0) {
            if entry
                .splitn(2, |b| *b == b'\n')
                .nth(1)
                .is_some_and(|prefix| url.as_bytes().starts_with(prefix))
            {
                return Err(CliError::Usage(
                    "pushInsteadOf matches this URL; use a named remote".into(),
                ));
            }
        }
    }
    Ok(Target {
        raw: url.clone(),
        url,
        service,
        remote: None,
    })
}

/// Whether Git can fetch from more than one remote here: a `fetch`, `pull`
/// or `remote` naming several remotes (`fetch --multiple a b`), `--all` (Git
/// also takes `--al`), a `remotes.<group>`, `remote update`, or a fetch that
/// names no repository under `fetch.all`. The launcher routes only one.
fn several_remotes(
    dir: &Path,
    sub: &str,
    rest: &[String],
    remotes: &str,
) -> Result<bool, CliError> {
    let is_remote = |a: &String| remotes.lines().any(|r| r == a);
    match sub {
        "remote" => {
            let verb = rest.iter().find(|a| !a.starts_with('-'));
            let named = rest.iter().filter(|a| is_remote(a)).count();
            return Ok(named > 1 || verb.is_some_and(|v| v == "update"));
        }
        "fetch" | "pull" => {}
        _ => return Ok(false),
    }
    let destinations = rest.iter().filter(|a| is_remote(a) || is_http(a)).count();
    if destinations > 1
        || rest
            .iter()
            .any(|a| a.len() >= 4 && "--all".starts_with(a.as_str()))
    {
        return Ok(true);
    }
    for a in rest.iter().filter(|a| !a.starts_with('-')) {
        if config(dir, &format!("remotes.{a}"))?.is_some() {
            return Ok(true);
        }
    }
    if destinations > 0 || rest.iter().any(|a| a == "--no-all") {
        return Ok(false);
    }
    let mut all = git(dir);
    all.args(["config", "--type=bool", "--get", "fetch.all"]);
    Ok(output(all)?.as_deref() == Some("true"))
}

/// Git's own order: `branch.<b>.pushRemote`, `remote.pushDefault`,
/// `branch.<b>.remote`, then the only remote or `origin`.
fn default_remote(dir: &Path, service: &str, remotes: &str) -> Result<String, CliError> {
    let mut head = git(dir);
    head.args(["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let branch = output(head)?;
    let branch_key = |key: &str| -> Result<Option<String>, CliError> {
        match &branch {
            Some(b) => config(dir, &format!("branch.{b}.{key}")),
            None => Ok(None),
        }
    };
    let mut chosen = None;
    if service == RECEIVE {
        chosen = branch_key("pushRemote")?;
        if chosen.is_none() {
            chosen = config(dir, "remote.pushDefault")?;
        }
    }
    if chosen.is_none() {
        // `.` means the local repository: there is no remote to scope.
        chosen = branch_key("remote")?;
    }
    Ok(chosen.unwrap_or_else(|| {
        let mut names = remotes.lines();
        match (names.next(), names.next()) {
            (Some(only), None) => only.to_owned(),
            _ => "origin".into(),
        }
    }))
}

fn remote_target(
    dir: &Path,
    remote: &str,
    service: &'static str,
) -> Result<Option<Target>, CliError> {
    let mut get = git(dir);
    get.args(["remote", "get-url", "--all"]);
    if service == RECEIVE {
        get.arg("--push");
    }
    get.arg(remote);
    let urls = output(get)?.unwrap_or_default();
    let urls: Vec<&str> = urls.lines().collect();
    let url = match urls.as_slice() {
        [] => return Ok(None),
        [url] => url.to_string(),
        _ => {
            return Err(CliError::Usage(format!(
                "remote `{remote}` has {} {} URLs; `buzz git` scopes one repository per command",
                urls.len(),
                if service == RECEIVE { "push" } else { "fetch" }
            )))
        }
    };
    if !is_http(&url) {
        return Ok(None);
    }
    let push_raw = if service == RECEIVE {
        config(dir, &format!("remote.{remote}.pushurl"))?
    } else {
        None
    };
    let raw = match push_raw {
        Some(raw) => raw,
        None => config(dir, &format!("remote.{remote}.url"))?.unwrap_or_else(|| url.clone()),
    };
    Ok(Some(Target {
        raw,
        url,
        service,
        remote: Some(remote.to_owned()),
    }))
}

/// `GIT_CONFIG_*` entries routing `target` to `to`: `buzz::<url>` for
/// `git-remote-buzz`, or the launcher's own proxy URL. Submodule recursion
/// is off, since a submodule's remote is a different repository, and an
/// empty `credential.helper` clears the user's helpers, so none answers for
/// a remote this command did not route.
pub fn routing(target: &Target, to: &str) -> Vec<(String, String)> {
    let key = format!("url.{to}");
    let mut entries = vec![
        (format!("{key}.insteadOf"), target.raw.clone()),
        ("fetch.recurseSubmodules".into(), "false".into()),
        ("push.recurseSubmodules".into(), "no".into()),
        ("submodule.recurse".into(), "false".into()),
        ("credential.helper".into(), String::new()),
    ];
    if target.service == RECEIVE {
        entries.push((format!("{key}.pushInsteadOf"), target.raw.clone()));
    }
    entries
}

/// Append `entries` to the `GIT_CONFIG_*` set `cmd` would inherit.
pub fn add_config(cmd: &mut Command, entries: &[(String, String)]) {
    let base = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    for (i, (key, value)) in entries.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{}", base + i), key)
            .env(format!("GIT_CONFIG_VALUE_{}", base + i), value);
    }
    cmd.env("GIT_CONFIG_COUNT", (base + entries.len()).to_string());
}

/// Confirm Git now contacts `to` for `target`, so a rewrite rule the
/// launcher did not anticipate fails closed instead of going around it.
pub fn check_routed(dir: &Path, target: &Target, to: &str) -> Result<(), CliError> {
    let Some(remote) = &target.remote else {
        return Ok(());
    };
    let mut get = git(dir);
    add_config(&mut get, &routing(target, to));
    get.args(["remote", "get-url", "--all"]);
    if target.service == RECEIVE {
        get.arg("--push");
    }
    get.arg(remote);
    let routed = output(get)?.unwrap_or_default();
    if routed != to {
        return Err(CliError::Usage(format!(
            "could not route remote `{remote}` through Buzz (Git would use {routed})"
        )));
    }
    Ok(())
}

/// `url` as the provider matches it: lowercase host, no default port, no
/// trailing slash.
fn canonical(url: &str) -> Result<url::Url, CliError> {
    let mut repo = url::Url::parse(url)
        .map_err(|_| CliError::Usage(format!("invalid repository URL {url}")))?;
    let path = repo.path().trim_end_matches('/').to_owned();
    repo.set_path(&path);
    Ok(repo)
}

/// A private directory holding `git-remote-buzz` → this executable, for PATH.
struct HelperDir(PathBuf);

impl HelperDir {
    fn create() -> Result<Self, CliError> {
        use std::os::unix::fs::{symlink, DirBuilderExt};
        let fail =
            |e: std::io::Error| CliError::Other(format!("cannot set up git-remote-buzz: {e}"));
        let exe = std::env::current_exe().map_err(fail)?;
        let dir = std::env::temp_dir().join(format!(
            "buzz-git-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(fail)?;
        let helper = Self(dir);
        symlink(exe, helper.0.join("git-remote-buzz")).map_err(fail)?;
        Ok(helper)
    }
}

impl Drop for HelperDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `buzz git <args…>` and return Git's exit code.
pub async fn run(args: Vec<String>) -> Result<i32, CliError> {
    run_with(&args, crate::desktop_provider::discover).await
}

pub(crate) async fn run_with(
    args: &[String],
    discover: impl AsyncFnOnce(&str) -> Result<Option<Arc<Provider>>, CliError>,
) -> Result<i32, CliError> {
    // Git applies inherited -c settings after the carrier's GIT_CONFIG_COUNT entries.
    if std::env::var_os("GIT_CONFIG_PARAMETERS").is_some_and(|v| !v.is_empty()) {
        return Err(CliError::Usage(
            "inherited GIT_CONFIG_PARAMETERS detected. Run `buzz git` directly outside Git aliases, hooks and `git -c`".into(),
        ));
    }
    let (agent_only, args) = launcher_args(args);
    if agent_only && crate::desktop_provider::inherited()?.is_none() {
        return Err(CliError::Auth(
            "the agent's credential is missing from this shell. An environment filter may have removed it. Allow BUZZ_CREDENTIAL_PROVIDER through the filter. Do not retry without --agent-only.".into(),
        ));
    }
    let dir = std::env::current_dir()
        .map_err(|e| CliError::Other(format!("no working directory: {e}")))?;
    let mut cmd = git(&dir);
    cmd.args(args);
    // Held until Git exits: the CI proxy, or the helper's PATH entry.
    let mut _carrier: Option<(Option<buzz_git_carrier::Proxy>, Option<HelperDir>)> = None;
    if let Some(target) = resolve(&dir, args)? {
        let repo = canonical(&target.url)?;
        let relay = repo.origin().ascii_serialization();
        // An enrolled CI agent signs in this process; Git talks to its proxy.
        if let Some(proxy) = crate::git_ci::start(repo.as_str(), target.service).await? {
            let to = proxy.local_url();
            check_routed(&dir, &target, &to)?;
            let mut entries = routing(&target, &to);
            proxy.protect_git_child(&mut cmd);
            entries.extend(proxy.git_config());
            add_config(&mut cmd, &entries);
            _carrier = Some((Some(proxy), None));
        } else {
            let to = format!("buzz::{}", target.url);
            check_routed(&dir, &target, &to)?;
            let provider = discover(&relay).await?.ok_or_else(|| {
                CliError::Auth(format!(
                    "no Buzz desktop acts on {relay}; open Buzz, or run `buzz auth desktop pair`"
                ))
            })?;
            let handle = provider.git_handle(repo.as_str(), target.service).await?;
            let helper = HelperDir::create()?;
            let path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![helper.0.clone()];
            paths.extend(std::env::split_paths(&path));
            let path = std::env::join_paths(paths)
                .map_err(|e| CliError::Other(format!("cannot extend PATH: {e}")))?;
            let handle = serde_json::to_string(&handle)
                .map_err(|_| CliError::Other("cannot encode the Git handle".into()))?;
            cmd.env("PATH", path).env(HANDLE_ENV, handle);
            add_config(&mut cmd, &routing(&target, &to));
            _carrier = Some((None, Some(helper)));
        }
    }
    // Await Git rather than block: the CI proxy is served by this runtime.
    let status = tokio::process::Command::from(cmd)
        .status()
        .await
        .map_err(|e| CliError::Other(format!("cannot run git: {e}")))?;
    Ok(status.code().unwrap_or(128))
}

fn launcher_args(args: &[String]) -> (bool, &[String]) {
    match args {
        [flag, rest @ ..] if flag == "--agent-only" => (true, rest),
        _ => (false, args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_only_is_an_exact_leading_flag() {
        for (argv, flagged) in [
            (vec!["--agent-only", "clone", "--agent-only"], true),
            (vec!["clone", "--agent-only"], false),
            (vec!["--agent-only=x"], false),
        ] {
            let args = argv.into_iter().map(String::from).collect::<Vec<_>>();
            assert_eq!(
                launcher_args(&args),
                (flagged, &args[usize::from(flagged)..])
            );
        }
    }

    fn sh(dir: &Path, args: &[&str]) {
        let out = git(dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        sh(dir.path(), &["init", "-q", "-b", "main"]);
        sh(
            dir.path(),
            &["remote", "add", "origin", "https://h.example/git/o/r"],
        );
        sh(
            dir.path(),
            &["remote", "add", "upstream", "https://h.example/git/o/up"],
        );
        sh(
            dir.path(),
            &["remote", "add", "fork", "https://h.example/git/o/fork"],
        );
        dir
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn url(dir: &Path, a: &[&str]) -> Option<(String, &'static str)> {
        resolve(dir, &args(a)).unwrap().map(|t| (t.url, t.service))
    }

    #[test]
    fn push_operand_excludes_option_values_and_refspecs() {
        let r = repo();
        let d = r.path();
        assert_eq!(url(d, &["push", "../backup.git", "main"]), None);
        assert_eq!(url(d, &["push", "--", "../backup.git", "origin"]), None);
        for flag in ["-o", "-vo", "--push-option", "--push-o"] {
            assert_eq!(
                url(d, &["push", flag, "upstream", "origin", "fork"]),
                Some(("https://h.example/git/o/r".into(), RECEIVE))
            );
        }
        assert_eq!(
            url(d, &["push", "-oupstream", "fork"]).unwrap().0,
            "https://h.example/git/o/fork"
        );
        assert!(resolve(d, &args(&["push", "--exec", "upstream", "origin"])).is_err());
    }

    #[test]
    fn configured_urls_and_the_sole_remote_are_scoped() {
        let r = repo();
        let d = r.path();
        sh(d, &["remote", "remove", "origin"]);
        sh(d, &["remote", "remove", "fork"]);
        assert_eq!(url(d, &["fetch"]).unwrap().0, "https://h.example/git/o/up");
        let repo_url = "https://h.example/git/o/other";
        sh(d, &["config", "branch.main.remote", repo_url]);
        assert_eq!(url(d, &["fetch"]), Some((repo_url.into(), UPLOAD)));
        sh(d, &["config", "branch.main.pushRemote", repo_url]);
        assert_eq!(url(d, &["push"]), Some((repo_url.into(), RECEIVE)));
        for prefix in ["https://h.example/git/o/", repo_url] {
            sh(
                d,
                &[
                    "config",
                    "url.https://h.example/git/fork/.pushInsteadOf",
                    prefix,
                ],
            );
            assert!(resolve(d, &args(&["push", repo_url, "main"])).is_err());
            assert!(resolve(d, &args(&["push"])).is_err());
            assert_eq!(url(d, &["fetch"]), Some((repo_url.into(), UPLOAD)));
        }
    }

    #[test]
    fn clone_rejects_local_rewrites_and_includes() {
        let r = repo();
        let u = "https://h.example/git/o/r";
        for opts in [
            &[
                "-c",
                "url.https://other/.insteadOf=https://h.example/git/o/r",
            ][..],
            &["-qcinclude.path=other"],
            &[
                "-c",
                " url.https://other/.insteadOf=https://h.example/git/o/r",
            ],
            &["--config=IncludeIf.gitdir:*.path=other"],
            &[
                "--conf",
                "URL.https://other/.insteadOf=https://h.example/git/o/r",
            ],
        ] {
            let mut argv = args(&["clone"]);
            argv.extend(args(opts));
            argv.push(u.into());
            assert!(resolve(r.path(), &argv).is_err(), "{opts:?}");
        }
        assert_eq!(
            url(r.path(), &["clone", "-c", "core.filemode=false", u]),
            Some((u.into(), UPLOAD))
        );
    }

    #[test]
    fn push_follows_push_remote_then_push_default_then_branch_remote() {
        let r = repo();
        let d = r.path();
        assert_eq!(
            url(d, &["push"]),
            Some(("https://h.example/git/o/r".into(), RECEIVE))
        );
        sh(d, &["config", "branch.main.remote", "upstream"]);
        assert_eq!(url(d, &["push"]).unwrap().0, "https://h.example/git/o/up");
        sh(d, &["config", "remote.pushDefault", "origin"]);
        assert_eq!(url(d, &["push"]).unwrap().0, "https://h.example/git/o/r");
        sh(d, &["config", "branch.main.pushRemote", "fork"]);
        assert_eq!(url(d, &["push"]).unwrap().0, "https://h.example/git/o/fork");
        // Fetching ignores the push settings.
        assert_eq!(
            url(d, &["fetch"]),
            Some(("https://h.example/git/o/up".into(), UPLOAD))
        );
    }

    #[test]
    fn triangular_push_scopes_receive_pack_to_the_pushurl() {
        let r = repo();
        let d = r.path();
        sh(
            d,
            &[
                "config",
                "remote.origin.pushurl",
                "https://h.example/git/o/fork",
            ],
        );
        let push = resolve(d, &args(&["push"])).unwrap().unwrap();
        assert_eq!(push.url, "https://h.example/git/o/fork");
        assert_eq!(push.raw, "https://h.example/git/o/fork");
        assert_eq!(url(d, &["fetch"]).unwrap().0, "https://h.example/git/o/r");
        check_routed(d, &push, &format!("buzz::{}", push.url)).unwrap();
        // A user pushInsteadOf is resolved, but its rule ties with the route
        // and Git keeps the user's, so the push is refused, not sent around.
        sh(d, &["config", "--unset", "remote.origin.pushurl"]);
        sh(
            d,
            &[
                "config",
                "url.https://h.example/git/o/mirror.pushInsteadOf",
                "https://h.example/git/o/r",
            ],
        );
        let push = resolve(d, &args(&["push"])).unwrap().unwrap();
        assert_eq!(push.url, "https://h.example/git/o/mirror");
        assert!(check_routed(d, &push, &format!("buzz::{}", push.url)).is_err());
    }

    #[test]
    fn ambiguous_push_urls_are_refused() {
        let r = repo();
        let d = r.path();
        sh(
            d,
            &[
                "config",
                "--add",
                "remote.origin.pushurl",
                "https://h.example/git/o/a",
            ],
        );
        sh(
            d,
            &[
                "config",
                "--add",
                "remote.origin.pushurl",
                "https://h.example/git/o/b",
            ],
        );
        let err = resolve(d, &args(&["push"])).unwrap_err().to_string();
        assert!(err.contains("2 push URLs"), "{err}");
        // A fetch from the same remote is still one repository.
        assert_eq!(url(d, &["fetch"]).unwrap().0, "https://h.example/git/o/r");
    }

    #[test]
    fn a_fetch_from_several_remotes_is_refused() {
        let r = repo();
        let d = r.path();
        sh(d, &["config", "remotes.both", "origin upstream"]);
        let refused = |a: &[&str]| {
            let err = resolve(d, &args(a)).unwrap_err().to_string();
            assert!(err.contains("one repository per command"), "{a:?}: {err}");
        };
        for a in [
            &["fetch", "--all"][..],
            &["fetch", "--al"],
            &["fetch", "--multiple", "origin", "upstream"],
            &[
                "fetch",
                "--multiple",
                "origin",
                "https://h.example/git/o/up",
            ],
            &["fetch", "-m", "origin", "upstream"],
            &["fetch", "both"],
            &["pull", "--all"],
            &["pull", "both"],
            &["remote", "update"],
            &["remote", "-v", "update", "both"],
            &["remote", "show", "origin", "upstream"],
        ] {
            refused(a);
        }
        // `--repo` pushes somewhere the launcher did not resolve.
        for a in [
            &["push", "--repo=https://h.example/git/o/up", "main"][..],
            &["push", "--repo", "https://h.example/git/o/up"],
            &["push", "--rep=upstream"],
        ] {
            refused(a);
        }
        // A submodule is another repository.
        for a in [
            &["clone", "--recurse-submodules", "https://h.example/git/o/x"][..],
            &["clone", "--recursive", "https://h.example/git/o/x"],
            &["fetch", "--recurse-submodules=yes"],
            &["pull", "--rec"],
            &["push", "--recurse-submodules=on-demand"],
            &["submodule", "update", "--init"],
        ] {
            refused(a);
        }
        // Under `fetch.all`, a fetch that names no repository reaches them all.
        sh(d, &["config", "fetch.all", "true"]);
        for a in [&["fetch"][..], &["pull"], &["fetch", "-j", "4"]] {
            refused(a);
        }
        // A fetch that names one remote, or opts out, fetches only that one.
        assert_eq!(
            url(d, &["fetch", "upstream"]).unwrap().0,
            "https://h.example/git/o/up"
        );
        assert_eq!(
            url(d, &["fetch", "--no-recurse-submodules", "origin"])
                .unwrap()
                .0,
            "https://h.example/git/o/r"
        );
        assert_eq!(
            url(d, &["fetch", "--no-all"]).unwrap().0,
            "https://h.example/git/o/r"
        );
        assert_eq!(
            url(d, &["remote", "show", "origin"]).unwrap().0,
            "https://h.example/git/o/r"
        );
    }

    #[test]
    fn a_routed_fetch_never_reaches_a_submodule_remote() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        let g = |dir: &Path, a: &[&str]| {
            let mut all = vec!["-c", "protocol.file.allow=always"];
            all.extend(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]);
            all.extend(a);
            sh(dir, &all);
        };
        let (s, p) = (r.join("s"), r.join("p"));
        let sub = r.join("sub.git");
        g(r, &["init", "-q", "--bare", "-b", "main", "sub.git"]);
        g(r, &["init", "-q", "--bare", "-b", "main", "super.git"]);
        g(r, &["init", "-q", "-b", "main", "s"]);
        g(&s, &["commit", "-q", "--allow-empty", "-m", "1"]);
        g(&s, &["push", "-q", "../sub.git", "main"]);
        g(r, &["init", "-q", "-b", "main", "p"]);
        g(&p, &["submodule", "-q", "add", sub.to_str().unwrap(), "m"]);
        g(&p, &["commit", "-q", "-m", "1"]);
        g(&p, &["push", "-q", "../super.git", "main"]);
        for w in ["routed", "control"] {
            g(r, &["clone", "-q", "--recurse-submodules", "super.git", w]);
            g(&r.join(w), &["config", "protocol.file.allow", "always"]);
        }
        // Move the superproject's submodule pointer to a commit only the
        // submodule's remote has.
        g(&s, &["commit", "-q", "--allow-empty", "-m", "2"]);
        g(&s, &["push", "-q", "../sub.git", "main"]);
        g(&p.join("m"), &["pull", "-q", "origin", "main"]);
        g(&p, &["commit", "-q", "-am", "2"]);
        g(&p, &["push", "-q", "../super.git", "main"]);
        let mut head = git(&s);
        head.args(["rev-parse", "HEAD"]);
        let new = output(head).unwrap().unwrap();
        let fetched = |w: &str, routed: bool| {
            let mut fetch = git(&r.join(w));
            if routed {
                let target = Target {
                    raw: "https://h.example/git/o/r".into(),
                    url: "https://h.example/git/o/r".into(),
                    service: UPLOAD,
                    remote: Some("origin".into()),
                };
                add_config(&mut fetch, &routing(&target, "buzz::x"));
            }
            assert!(fetch.args(["fetch", "-q"]).status().unwrap().success());
            let mut has = git(&r.join(w).join("m"));
            has.args(["cat-file", "-e", &new]);
            has.status().unwrap().success()
        };
        // Git's on-demand default reaches the submodule's remote; routed, it doesn't.
        assert!(fetched("control", false));
        assert!(!fetched("routed", true));
    }

    #[test]
    fn a_named_remote_scopes_to_that_remote() {
        let r = repo();
        let d = r.path();
        assert_eq!(
            url(d, &["fetch", "upstream"]).unwrap().0,
            "https://h.example/git/o/up"
        );
        assert_eq!(
            url(d, &["pull", "upstream", "main"]).unwrap().0,
            "https://h.example/git/o/up"
        );
        assert_eq!(
            url(d, &["push", "fork", "main"]).unwrap().0,
            "https://h.example/git/o/fork"
        );
    }

    #[test]
    fn explicit_urls_and_local_commands() {
        let r = repo();
        let d = r.path();
        assert_eq!(
            url(
                d,
                &["clone", "--depth", "1", "https://h.example/git/o/x", "dst"]
            ),
            Some(("https://h.example/git/o/x".into(), UPLOAD))
        );
        assert_eq!(url(d, &["clone", "../local", "dst"]), None);
        assert!(resolve(
            d,
            &args(&["fetch", "https://a.example/x", "https://b.example/y"])
        )
        .is_err());
        sh(
            d,
            &[
                "config",
                "url.https://h.example/git/o/y.insteadOf",
                "https://h.example/git/o/x",
            ],
        );
        assert!(resolve(d, &args(&["clone", "https://h.example/git/o/x"])).is_err());
        assert_eq!(url(d, &["status"]).map(|t| t.1), Some(UPLOAD));
        sh(d, &["remote", "set-url", "origin", "git@h.example:o/r"]);
        sh(d, &["config", "branch.main.remote", "origin"]);
        assert_eq!(url(d, &["fetch"]), None);
    }

    #[test]
    fn global_options_and_aliases_are_refused() {
        let r = repo();
        let d = r.path();
        for bad in [
            &["-c", "remote.origin.url=https://x.example/y", "push"][..],
            &["-C", "..", "push"],
            &["--git-dir=x", "fetch"],
        ] {
            let err = resolve(d, &args(bad)).unwrap_err();
            assert!(matches!(err, CliError::Usage(_)), "{bad:?}");
        }
        sh(d, &["config", "alias.ship", "push fork"]);
        let err = resolve(d, &args(&["ship"])).unwrap_err().to_string();
        assert!(err.contains("alias"), "{err}");
        // An alias cannot shadow a builtin, so `push` stays `push`.
        sh(d, &["config", "alias.push", "fetch"]);
        assert_eq!(url(d, &["push"]).unwrap().1, RECEIVE);
    }

    #[test]
    fn the_provider_gets_the_canonical_repository_url() {
        for url in [
            "https://Relay.Example/git/o/r",
            "https://relay.example:443/git/o/r",
            "https://relay.example/git/o/r/",
            "https://Relay.Example:443/git/o/r/",
        ] {
            assert_eq!(
                canonical(url).unwrap().as_str(),
                "https://relay.example/git/o/r"
            );
        }
    }

    #[test]
    fn a_routed_command_never_calls_the_users_credential_helper() {
        let dir = repo();
        let log = dir.path().join("called");
        let helper = format!("!echo x >> '{}'", log.display());
        // Scoped to the relay's own URL; the empty reset clears it too.
        sh(
            dir.path(),
            &["config", "credential.https://h.example.helper", &helper],
        );
        let fill = |routed: bool| {
            let mut fill = git(dir.path());
            if routed {
                let target = Target {
                    raw: "https://h.example/git/o/r".into(),
                    url: "https://h.example/git/o/r".into(),
                    service: UPLOAD,
                    remote: Some("origin".into()),
                };
                add_config(&mut fill, &routing(&target, "buzz::x"));
            }
            let mut child = fill
                .args(["credential", "fill"])
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_ASKPASS", "/usr/bin/false")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            std::io::Write::write_all(&mut stdin, b"protocol=https\nhost=h.example\n\n").unwrap();
            drop(stdin);
            child.wait().unwrap();
            std::fs::remove_file(&log).is_ok()
        };
        // The user's helper answers a plain Git; routed, it is never called.
        assert!(fill(false));
        assert!(!fill(true));
    }

    #[test]
    fn routing_is_per_invocation_and_leaves_config_plain() {
        let r = repo();
        let d = r.path();
        sh(
            d,
            &[
                "config",
                "remote.origin.pushurl",
                "https://h.example/git/o/fork",
            ],
        );
        let before = std::fs::read(d.join(".git/config")).unwrap();
        for sub in ["fetch", "push"] {
            let target = resolve(d, &args(&[sub])).unwrap().unwrap();
            check_routed(d, &target, &format!("buzz::{}", target.url)).unwrap();
        }
        assert_eq!(std::fs::read(d.join(".git/config")).unwrap(), before);
        let mut get = git(d);
        get.args(["remote", "get-url", "--push", "origin"]);
        assert_eq!(
            output(get).unwrap().unwrap(),
            "https://h.example/git/o/fork"
        );
    }

    #[test]
    fn a_rewrite_the_route_cannot_win_fails_closed() {
        let r = repo();
        let d = r.path();
        // A user rule as long as the route's ties with it, and Git keeps the
        // user's: the route never takes effect, so the launcher must refuse.
        sh(
            d,
            &[
                "config",
                "url.https://elsewhere.example/x.insteadOf",
                "https://h.example/git/o/r",
            ],
        );
        let target = resolve(d, &args(&["fetch"])).unwrap().unwrap();
        assert_eq!(target.url, "https://elsewhere.example/x");
        let err = check_routed(d, &target, &format!("buzz::{}", target.url))
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not route"), "{err}");
    }

    #[test]
    fn preflight_and_git_never_see_broad_credentials() {
        // Every name the launcher must keep from Git, including the CI
        // enrollment and names nobody has invented yet.
        let broad = [
            crate::desktop_provider::PROVIDER_ENV,
            "BUZZ_PRIVATE_KEY",
            "NOSTR_PRIVATE_KEY",
            "BUZZ_API_TOKEN",
            "BUZZ_FEDERATED_IDENTITY_ADAPTER",
            "BUZZ_FEDERATED_IDENTITY_AGENT_GRANT",
            "BUZZ_FEDERATED_IDENTITY_AGENT_OWNER",
            "BUZZ_FEDERATED_IDENTITY_AGENT_ISSUER",
            "BUZZ_FUTURE_SECRET",
            "NOSTR_FUTURE_SECRET",
            HANDLE_ENV,
        ];
        let kept = "GIT_TERMINAL_PROMPT";
        let cmd = scrubbed(Path::new("."), broad.iter().chain([&kept]).map(Into::into));
        let removed: Vec<_> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for name in broad {
            assert!(removed.iter().any(|r| r == name), "{name} reaches Git");
        }
        assert!(
            !removed.iter().any(|r| r == kept),
            "Git's own settings stay"
        );
    }
}
