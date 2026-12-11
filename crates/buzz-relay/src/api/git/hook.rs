//! Pre-receive hook script generation and injection.
//!
//! The hook is a shell script that:
//! 1. Reads `old_oid new_oid ref_name` lines from stdin
//! 2. For each non-create/non-delete, runs `git merge-base --is-ancestor`
//!    (inheriting quarantine env vars)
//! 3. POSTs the payload to the relay's internal policy endpoint with HMAC
//! 4. Exits non-zero on ANY non-200 response (fail-closed)
//!
//! Security invariants:
//! - Fail-closed: curl failure, timeout, non-200 → exit 1
//! - Quarantine vars inherited for ancestry checks
//! - HMAC binds callback to specific push operation

use std::path::Path;

use tokio::fs;
use tracing::{error, info};

/// The pre-receive hook script content.
///
/// Environment variables set by the relay before spawning git receive-pack:
/// - `BUZZ_HOOK_URL` — internal policy endpoint (http://127.0.0.1:{port}/internal/git/policy)
/// - `BUZZ_HOOK_SECRET` — per-push HMAC secret
/// - `BUZZ_REPO_ID` — repo identifier (d-tag)
/// - `BUZZ_COMMUNITY_ID` — server-resolved community UUID for the git HTTP request
/// - `BUZZ_PUSHER_PUBKEY` — authenticated pusher's hex pubkey
///
/// Git sets automatically (quarantine):
/// - `GIT_OBJECT_DIRECTORY` — quarantine object store
/// - `GIT_ALTERNATE_OBJECT_DIRECTORIES` — includes the real object store
///
/// The script body without its shebang line; [`render_pre_receive_hook`] adds it.
const PRE_RECEIVE_HOOK_BODY: &str = r#"# Buzz pre-receive hook — FAIL-CLOSED
# ANY error, timeout, or non-200 response → reject the push.
set -eo pipefail

# Force C locale for deterministic sort order and byte-accurate string lengths.
# Rust uses byte-order comparison and byte lengths — locale-aware sort/strlen would mismatch.
export LC_ALL=C

ZERO="0000000000000000000000000000000000000000"

# Fail-closed: required env vars must be set by the relay.
: "${BUZZ_REPO_ID:?error: BUZZ_REPO_ID not set}"
: "${BUZZ_REPO_OWNER:?error: BUZZ_REPO_OWNER not set}"
: "${BUZZ_COMMUNITY_ID:?error: BUZZ_COMMUNITY_ID not set}"
: "${BUZZ_PUSHER_PUBKEY:?error: BUZZ_PUSHER_PUBKEY not set}"
: "${BUZZ_HOOK_URL:?error: BUZZ_HOOK_URL not set}"
: "${BUZZ_HOOK_SECRET:?error: BUZZ_HOOK_SECRET not set}"

WORK_DIR=$(mktemp -d) || { echo "error: cannot create temp dir" >&2; exit 1; }
REFS_FILE="$WORK_DIR/refs"
HMAC_FILE="$WORK_DIR/hmac"
RESP_FILE="$WORK_DIR/resp"
trap 'rm -rf "$WORK_DIR"' EXIT

# Phase 1: Read ref updates from stdin, classify each, build JSON + HMAC lines.
# We write two files in parallel:
#   REFS_FILE: JSON entries (unsorted, for the request body)
#   HMAC_FILE: "ref_name old_oid new_oid" lines (for sorting → HMAC input)
REFS=""
while read -r old_oid new_oid ref_name; do
    # Ancestry check for FF detection.
    # CRITICAL: GIT_OBJECT_DIRECTORY and GIT_ALTERNATE_OBJECT_DIRECTORIES are
    # inherited from our environment (git sets them for quarantine). Any git
    # subprocess we call sees the quarantined objects automatically.
    IS_ANCESTOR="false"
    if [ "$old_oid" != "$ZERO" ] && [ "$new_oid" != "$ZERO" ]; then
        # Exit 0 = is ancestor (FF), exit 1 = not ancestor (NFF),
        # exit 128 = error → treat as NFF (fail-closed).
        if git merge-base --is-ancestor "$old_oid" "$new_oid" 2>/dev/null; then
            IS_ANCESTOR="true"
        fi
    fi

    # JSON entry for request body.
    # Escape any special JSON characters in ref_name (defense against injection).
    # Git ref names can't contain most special chars, but belt-and-suspenders.
    SAFE_REF=$(printf '%s' "$ref_name" | sed 's/\\/\\\\/g; s/"/\\"/g')

    if [ -n "$REFS" ]; then
        REFS="${REFS},"
    fi
    REFS="${REFS}{\"old_oid\":\"${old_oid}\",\"new_oid\":\"${new_oid}\",\"ref_name\":\"${SAFE_REF}\",\"is_ancestor\":${IS_ANCESTOR}}"

    # HMAC line: ref_name first (for sorting), then oids + is_ancestor.
    # is_ancestor as "1" or "0" to match Rust's b"1"/b"0".
    if [ "$IS_ANCESTOR" = "true" ]; then
        echo "${ref_name} ${old_oid} ${new_oid} 1" >> "$HMAC_FILE"
    else
        echo "${ref_name} ${old_oid} ${new_oid} 0" >> "$HMAC_FILE"
    fi
done

# Phase 2: Compute HMAC-SHA256 signature.
# Payload format MUST match relay's compute_hmac() in policy.rs:
#   repo_id | repo_owner | community_id | pusher_pubkey | grant | (old_oid + new_oid + ref_name + is_ancestor) per ref sorted by ref_name | timestamp
TIMESTAMP=$(date +%s)

# Structurally unambiguous HMAC format (matches Rust's compute_hmac):
# len(repo_id):repo_id | repo_owner | community_id | pusher | (old_oid + new_oid + len(ref):ref + is_anc)* | timestamp
REPO_ID_LEN=${#BUZZ_REPO_ID}
HMAC_INPUT="${REPO_ID_LEN}:${BUZZ_REPO_ID}|${BUZZ_REPO_OWNER}|${BUZZ_COMMUNITY_ID}|${BUZZ_PUSHER_PUBKEY}|"
# Sort by ref_name (field 1) — matches Rust's sort_by(|a, b| a.ref_name.cmp(&b.ref_name))
if [ -f "$HMAC_FILE" ]; then
    sort "$HMAC_FILE" | while IFS=' ' read ref_name old_oid new_oid is_anc; do
        REF_LEN=${#ref_name}
        printf '%s%s%s:%s%s' "$old_oid" "$new_oid" "$REF_LEN" "$ref_name" "$is_anc"
    done > "$HMAC_FILE.concat"
    HMAC_INPUT="${HMAC_INPUT}$(cat "$HMAC_FILE.concat")"
    rm -f "$HMAC_FILE.concat"
fi
HMAC_INPUT="${HMAC_INPUT}|${TIMESTAMP}"

SIGNATURE=$(printf '%s' "$HMAC_INPUT" | openssl dgst -sha256 -hmac "$BUZZ_HOOK_SECRET" -hex 2>/dev/null | sed 's/.*= //')
if [ -z "$SIGNATURE" ]; then
    echo "error: failed to compute HMAC signature" >&2
    exit 1
fi

# Phase 3: POST to policy endpoint — FAIL-CLOSED.
# repo_id is free-form (user-chosen d-tag) — must be escaped for JSON safety.
# repo_owner, community_id, and pusher_pubkey are validated fixed-shape strings — no escaping needed.
SAFE_REPO_ID=$(printf '%s' "$BUZZ_REPO_ID" | sed 's/\\/\\\\/g; s/"/\\"/g')
BODY="{\"repo_id\":\"${SAFE_REPO_ID}\",\"repo_owner\":\"${BUZZ_REPO_OWNER}\",\"community_id\":\"${BUZZ_COMMUNITY_ID}\",\"pusher_pubkey\":\"${BUZZ_PUSHER_PUBKEY}\",\"ref_updates\":[${REFS}],\"timestamp\":${TIMESTAMP},\"signature\":\"${SIGNATURE}\"}"

HTTP_CODE=$(curl --silent --max-time 10 \
    -o "$RESP_FILE" \
    -w "%{http_code}" \
    -X POST \
    -H "Content-Type: application/json" \
    -d "$BODY" \
    "$BUZZ_HOOK_URL" 2>/dev/null) || {
    echo "error: push authorization failed (network error reaching policy service)" >&2
    exit 1
}

if [ "$HTTP_CODE" != "200" ]; then
    echo "error: push denied by policy (HTTP $HTTP_CODE)" >&2
    cat "$RESP_FILE" >&2 2>/dev/null
    exit 1
fi

exit 0
"#;

/// Shebang interpreter used unless `BUZZ_BASH_PATH` names one.
const DEFAULT_INTERPRETER: &str = "/usr/bin/env bash";

/// Render the hook script with its shebang line.
///
/// `interpreter` comes from `BUZZ_BASH_PATH` (validated in config): an absolute
/// path to bash for hosts without `/usr/bin/env`, such as minimal containers.
/// `None` keeps the portable `#!/usr/bin/env bash`.
fn render_pre_receive_hook(interpreter: Option<&str>) -> String {
    format!("{}{PRE_RECEIVE_HOOK_BODY}", shebang(interpreter))
}

/// The hook's first line.
fn shebang(interpreter: Option<&str>) -> String {
    format!("#!{}\n", interpreter.unwrap_or(DEFAULT_INTERPRETER))
}

/// Run a one-line script with the hook's `#!` line in `dir`, the way git runs
/// the hook, so whatever the kernel or file system refuses there (permissions,
/// a `noexec` mount, an older kernel's shorter `#!` limit) shows up at startup.
#[cfg(unix)]
pub(crate) fn probe_interpreter(interpreter: &str, dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    // A `TempPath` holds no open handle, which exec would refuse (ETXTBSY).
    let script = tempfile::Builder::new()
        .prefix(".interpreter-probe")
        .tempfile_in(dir)?
        .into_temp_path();
    std::fs::write(&script, format!("{}exit 0\n", shebang(Some(interpreter))))?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;
    let status = retry_while_busy(|| {
        Command::new(&script)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "a script run with it exited with {status}"
        )))
    }
}

/// Hooks with a `#!` line are a Unix mechanism; there is nothing to probe.
#[cfg(not(unix))]
pub(crate) fn probe_interpreter(_interpreter: &str, _dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Exec of a just-written script fails with ETXTBSY while a fork elsewhere in
/// the process still holds a copy of its write handle; that clears quickly.
#[cfg(unix)]
pub(crate) fn retry_while_busy<T>(
    mut run: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    for _ in 0..10 {
        match run() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "runs once while the config loads at startup, before any task; ETXTBSY clears within milliseconds"
                )]
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            result => return result,
        }
    }
    run()
}

/// Install the pre-receive hook into a bare repository.
///
/// Creates a `hooks/` directory and writes the hook script with execute permission.
/// Called during repo creation (kind:30617 handling) and can be called to
/// retrofit existing repos.
pub async fn install_hook(repo_path: &Path, interpreter: Option<&str>) -> anyhow::Result<()> {
    let hooks_dir = repo_path.join("hooks");
    fs::create_dir_all(&hooks_dir).await.map_err(|e| {
        error!(path = %hooks_dir.display(), error = %e, "failed to create hooks dir");
        anyhow::anyhow!("failed to create hooks directory: {e}")
    })?;

    let hook_path = hooks_dir.join("pre-receive");
    let hook = render_pre_receive_hook(interpreter);
    fs::write(&hook_path, hook.as_bytes()).await.map_err(|e| {
        error!(path = %hook_path.display(), error = %e, "failed to write hook");
        anyhow::anyhow!("failed to write pre-receive hook: {e}")
    })?;

    // Make executable (Unix only).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&hook_path, perms).map_err(|e| {
            error!(path = %hook_path.display(), error = %e, "failed to chmod hook");
            anyhow::anyhow!("failed to set hook permissions: {e}")
        })?;
    }

    info!(repo = %repo_path.display(), "pre-receive hook installed");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{render_pre_receive_hook, PRE_RECEIVE_HOOK_BODY};

    #[test]
    fn runtime_image_installs_pre_receive_hook_tools() {
        let dockerfile = include_str!("../../../../../Dockerfile");
        let runtime_stage = dockerfile
            .split("FROM debian:${DEBIAN_VERSION}-slim AS runtime")
            .nth(1)
            .expect("Dockerfile should have a runtime stage");
        let runtime_setup = runtime_stage
            .split("COPY --from=builder")
            .next()
            .expect("runtime stage should copy built artifacts after package setup");

        for tool in ["curl", "openssl"] {
            assert!(
                PRE_RECEIVE_HOOK_BODY.contains(tool),
                "test setup expected the pre-receive hook to invoke {tool}"
            );
            assert!(
                runtime_setup.contains(&format!("\n        {tool} \\")),
                "relay runtime image must install {tool}; the git pre-receive hook uses it and fails closed without it"
            );
        }
    }

    #[test]
    fn default_hook_keeps_env_shebang() {
        let hook = render_pre_receive_hook(None);
        assert_eq!(
            hook,
            format!("#!/usr/bin/env bash\n{PRE_RECEIVE_HOOK_BODY}")
        );
    }

    /// The executable `name` the test process finds on `PATH`, as an absolute path.
    #[cfg(unix)]
    pub(crate) fn executable_on_path(name: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::var_os("PATH").expect("the tests find tools on PATH");
        let found = std::env::split_paths(&path)
            .map(|directory| directory.join(name))
            .find(|candidate| {
                candidate
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .unwrap_or_else(|| panic!("an executable {name} is on PATH"));
        std::path::absolute(found).expect("an absolute path")
    }

    /// Install the hook with `interpreter` (a symlink to bash) and run it the
    /// way git does; `Err` means the kernel could not start the interpreter.
    #[cfg(unix)]
    async fn run_hook_with_interpreter(
        repo: &std::path::Path,
        interpreter: &std::path::Path,
    ) -> std::io::Result<std::process::Output> {
        std::fs::create_dir_all(interpreter.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(executable_on_path("bash"), interpreter).unwrap();
        super::install_hook(repo, Some(interpreter.to_str().unwrap()))
            .await
            .unwrap();
        super::retry_while_busy(|| {
            std::process::Command::new(repo.join("hooks/pre-receive"))
                .env_clear()
                .stdin(std::process::Stdio::null())
                .output()
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_longest_accepted_interpreter_runs_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("i");
        let used = base.to_str().unwrap().len() + "/bash".len() + 1;
        let max = crate::config::MAX_GIT_HOOK_INTERPRETER_BYTES;
        assert!(
            used < max,
            "temporary directory path is too long for this test"
        );
        let interpreter = base.join("p".repeat(max - used)).join("bash");
        assert_eq!(interpreter.to_str().unwrap().len(), max);

        let output = run_hook_with_interpreter(dir.path(), &interpreter)
            .await
            .expect("the kernel starts the interpreter");
        // The hook ran: with no environment it fails closed on its first check.
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("BUZZ_REPO_ID not set"),
            "unexpected hook output: {output:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_interpreter_path_with_a_space_cannot_run_the_hook() {
        // Why config rejects whitespace: the kernel splits the #! line at it.
        let dir = tempfile::tempdir().unwrap();
        let interpreter = dir.path().join("team tools/bash");
        let started = run_hook_with_interpreter(dir.path(), &interpreter).await;
        // The kernel looks for an interpreter named `.../team`.
        let error = started.expect_err("the kernel ran a #! line with a space in the path");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    }

    #[test]
    fn custom_interpreter_replaces_only_the_shebang() {
        let hook = render_pre_receive_hook(Some("/nix/store/abc-bash/bin/bash"));
        let (first, rest) = hook.split_once('\n').expect("hook has a body");
        assert_eq!(first, "#!/nix/store/abc-bash/bin/bash");
        assert_eq!(rest, PRE_RECEIVE_HOOK_BODY);
    }
}
