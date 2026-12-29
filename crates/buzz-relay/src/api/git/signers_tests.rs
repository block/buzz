//! A reader that fails partway keeps every commit it read in full.

use super::*;
use base64::Engine;
use nostr::Keys;
use sha2::{Digest, Sha256};

fn git(repo: &Path, args: &[&str], stdin: Option<&[u8]>) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .current_dir(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.unwrap_or_default())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository holding `n` distinct commits NIP-GS-signed by `keys`, as
/// `(oid, object bytes)` sorted by oid, the order `cat-file` is fed.
fn signed_commits(keys: &Keys, n: usize) -> (tempfile::TempDir, Vec<(String, Vec<u8>)>) {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"], None);
    let tree = git(
        dir.path(),
        &["hash-object", "-t", "tree", "-w", "--stdin"],
        None,
    );
    let mut commits: Vec<_> = (0..n)
        .map(|i| {
            let payload = format!(
                "tree {tree}\nauthor t <t@e> 0 +0000\ncommitter t <t@e> 0 +0000\n\nc{i}\n"
            );
            let t = 1_800_000_000u64;
            let digest: [u8; 32] = Sha256::new()
                .chain_update(format!("nostr:git:v1:{t}:"))
                .chain_update(&payload)
                .finalize()
                .into();
            let sig = keys.sign_schnorr(&nostr::secp256k1::Message::from_digest(digest));
            let pk = keys.public_key().to_hex();
            let armor = base64::engine::general_purpose::STANDARD
                .encode(format!(r#"{{"v":1,"pk":"{pk}","sig":"{sig}","t":{t}}}"#));
            let (headers, message) = payload.split_once("\n\n").unwrap();
            let object = format!(
                "{headers}\ngpgsig -----BEGIN SIGNED MESSAGE-----\n {armor}\n -----END SIGNED MESSAGE-----\n\n{message}"
            )
            .into_bytes();
            let oid = git(
                dir.path(),
                &["hash-object", "-t", "commit", "-w", "--stdin"],
                Some(&object),
            );
            (oid, object)
        })
        .collect();
    commits.sort();
    (dir, commits)
}

/// A stand-in `cat-file --batch` running `script` in a scratch dir holding
/// `obj`, the first commit's bytes, fed `oids`. Returns what `batch`
/// recorded, its result, and the pid the script wrote to `pid`, if any.
async fn stand_in(
    commits: &[(String, Vec<u8>)],
    oids: &BTreeSet<&str>,
    script: &str,
    timeout: Duration,
) -> (
    HashMap<String, Option<String>>,
    io::Result<()>,
    Option<String>,
) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("obj"), &commits[0].1).unwrap();
    let mut sh = Command::new("sh");
    sh.current_dir(dir.path()).args(["-c", script]);
    let mut found = HashMap::new();
    let ran = batch(sh, oids, timeout, signer, &mut found, &mut BTreeSet::new()).await;
    let pid = std::fs::read_to_string(dir.path().join("pid")).ok();
    (found, ran, pid)
}

/// The script that serves the first commit in full and then does `then`.
fn first_then(commits: &[(String, Vec<u8>)], then: &str) -> String {
    let (oid, object) = &commits[0];
    format!(
        "echo $$ > pid; printf '{oid} commit {}\\n'; cat obj; printf '\\n'; {then}",
        object.len()
    )
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn a_corrupt_object_leaves_a_sibling_ref_its_signer() {
    let keys = Keys::generate();
    let (repo, commits) = signed_commits(&keys, 2);
    let [(good, _), (bad, _)] = &commits[..] else {
        unreachable!()
    };
    // Truncating the later loose object makes `cat-file` die on it, after
    // it has served the earlier one.
    let path = repo
        .path()
        .join(format!(".git/objects/{}/{}", &bad[..2], &bad[2..]));
    let bytes = std::fs::read(&path).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&path, perms).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 8]).unwrap();

    let cache = Cache::new();
    let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
    let per_ref = [Some(vec![good.clone()]), Some(vec![bad.clone()])];
    let read = read(&cache, community, repo.path(), &per_ref).await;
    let key = keys.public_key().to_hex();
    assert_eq!(
        read[0].commits,
        [(good.clone(), Outcome::Verified(key.clone()))]
    );
    assert_eq!(
        read[0].status(per_ref[0].as_deref()),
        gate::Signatures::AllSigned
    );
    assert_eq!(read[1].commits, [(bad.clone(), Outcome::Unreadable)]);
    assert_eq!(
        read[1].status(per_ref[1].as_deref()),
        gate::Signatures::Incomplete
    );
    assert_eq!(cache.0.get(&(community, good.clone())), Some(Some(key)));
    assert_eq!(
        cache.0.get(&(community, bad.clone())),
        None,
        "Unreadable is never cached"
    );
}

/// A commit's signer cached for one community never answers for another's
/// repository: there the same id is read from that repository, or is
/// unreadable.
#[tokio::test]
async fn the_cache_answers_only_its_own_community() {
    let keys = Keys::generate();
    let (repo, commits) = signed_commits(&keys, 1);
    let oid = commits[0].0.clone();
    let cache = Cache::new();
    let (ours, theirs) = (
        CommunityId::from_uuid(uuid::Uuid::new_v4()),
        CommunityId::from_uuid(uuid::Uuid::new_v4()),
    );
    let per_ref = [Some(vec![oid.clone()])];
    let read_ours = read(&cache, ours, repo.path(), &per_ref).await;
    let key = keys.public_key().to_hex();
    assert_eq!(
        read_ours[0].commits,
        [(oid.clone(), Outcome::Verified(key))]
    );
    let empty = tempfile::tempdir().unwrap();
    git(empty.path(), &["init", "-q"], None);
    let read_theirs = read(&cache, theirs, empty.path(), &per_ref).await;
    assert_eq!(read_theirs[0].commits, [(oid, Outcome::Unreadable)]);
}

/// The status is the walk's: a read that is not exactly the commits the
/// walk listed, or a walk that stopped, is incomplete.
#[test]
fn status_follows_the_walk() {
    let sig = RefSignatures {
        commits: vec![("c1".into(), Outcome::Verified("k".into()))],
    };
    let (c1, c2) = ("c1".to_string(), "c2".to_string());
    assert_eq!(
        sig.status(Some(std::slice::from_ref(&c1))),
        gate::Signatures::AllSigned
    );
    for walked in [None, Some(&[c1, c2][..]), Some(&[][..])] {
        assert_eq!(
            sig.status(walked),
            gate::Signatures::Incomplete,
            "{walked:?}"
        );
    }
    let none = RefSignatures { commits: vec![] };
    assert_eq!(none.status(Some(&[])), gate::Signatures::AllSigned);
    assert_eq!(none.status(None), gate::Signatures::Incomplete);
}

#[tokio::test]
async fn a_reader_stopping_partway_keeps_what_it_read() {
    let keys = Keys::generate();
    let (_repo, commits) = signed_commits(&keys, 2);
    let oids = commits.iter().map(|(o, _)| o.as_str()).collect();
    let key = Some(keys.public_key().to_hex());
    let read_first = HashMap::from([(commits[0].0.clone(), key.clone())]);
    for (then, timeout) in [
        // The child fails.
        ("exit 1", TIMEOUT),
        // Its output stops making sense.
        ("printf 'x commit nan\\n'", TIMEOUT),
        // It stops answering.
        ("exec sleep 30", Duration::from_millis(500)),
    ] {
        let script = first_then(&commits, then);
        let (found, ran, pid) = stand_in(&commits, &oids, &script, timeout).await;
        assert!(ran.is_err(), "{then}");
        assert_eq!(found, read_first, "{then}");
        assert!(!alive(&pid.unwrap()), "{then}: the child is reaped");
    }
    // Control: the same reader finishing cleanly is not an error.
    let one = BTreeSet::from([commits[0].0.as_str()]);
    let (found, ran, _) = stand_in(&commits, &one, &first_then(&commits, "exit 0"), TIMEOUT).await;
    assert!(ran.is_ok());
    assert_eq!(found, read_first);
}

#[tokio::test]
async fn a_failed_parse_does_not_wait_on_a_full_stdin() {
    let keys = Keys::generate();
    let (_repo, commits) = signed_commits(&keys, 1);
    // Far more than a pipe holds, to a reader that never reads its stdin:
    // the feed blocks until the parse gives up and drops it.
    let many: Vec<String> = (0..20_000).map(|i| format!("{i:040x}")).collect();
    let mut oids: BTreeSet<&str> = many.iter().map(String::as_str).collect();
    oids.insert(&commits[0].0);
    let key = Some(keys.public_key().to_hex());
    let script = first_then(&commits, "printf 'x commit nan\\n'; exec sleep 30");
    let started = std::time::Instant::now();
    let (found, ran, pid) = stand_in(&commits, &oids, &script, Duration::from_secs(20)).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_ne!(ran.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(found, HashMap::from([(commits[0].0.clone(), key)]));
    assert!(!alive(&pid.unwrap()), "the child is reaped");
}

static ENTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RELEASED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A signer that holds the first batch until the test releases it.
fn held(_: &[u8]) -> Option<String> {
    use std::sync::atomic::Ordering::SeqCst;
    CALLS.fetch_add(1, SeqCst);
    ENTERED.store(true, SeqCst);
    while !RELEASED.load(SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
    Some("k".into())
}

#[tokio::test]
async fn a_timeout_during_verification_keeps_the_batch_in_flight() {
    use std::sync::atomic::Ordering::SeqCst;
    // Ten 900 KB objects: two verify batches. The reader hands off the
    // first, then times out awaiting it at the second handoff while the
    // signer holds it.
    let oids: Vec<String> = (0..10).map(|i| format!("{i:040x}")).collect();
    let dir = tempfile::tempdir().unwrap();
    let mut sh = Command::new("sh");
    sh.current_dir(dir.path()).args([
        "-c",
        "echo $$ > pid; for o; do printf '%s commit 900000\\n' $o; \
         head -c 900000 /dev/zero; printf '\\n'; done; exec sleep 30",
        "sh",
    ]);
    sh.args(&oids);
    // Release the signer only once the reader has timed out and killed
    // the child, so the timeout fired with the batch still in flight.
    let pid = dir.path().join("pid");
    let release = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let killed =
            || ENTERED.load(SeqCst) && std::fs::read_to_string(&pid).is_ok_and(|p| !alive(&p));
        while !killed() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        RELEASED.store(true, SeqCst);
        killed()
    });
    let wanted = oids.iter().map(String::as_str).collect();
    let mut found = HashMap::new();
    let ran = batch(
        sh,
        &wanted,
        Duration::from_millis(500),
        held,
        &mut found,
        &mut BTreeSet::new(),
    )
    .await;
    assert!(release.join().unwrap(), "released only after the kill");
    assert_eq!(ran.unwrap_err().kind(), io::ErrorKind::TimedOut);
    let all: HashMap<_, _> = oids.iter().map(|o| (o.clone(), Some("k".into()))).collect();
    assert_eq!(found, all, "both batches kept");
    assert_eq!(CALLS.load(SeqCst), 10, "each object verified once");
}

#[tokio::test]
async fn oversized_commit_is_incomplete_and_not_cached() {
    let (repo, commits) = signed_commits(&Keys::generate(), 1);
    let mut bytes = commits[0].1.clone();
    bytes.resize(MAX_COMMIT_BYTES as usize + 1, b'x');
    let oid = git(
        repo.path(),
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        Some(&bytes),
    );
    let cache = Cache::new();
    let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
    let per_ref = [Some(vec![oid.clone()])];
    let facts = read(&cache, community, repo.path(), &per_ref).await;
    assert_eq!(facts[0].commits, [(oid.clone(), Outcome::TooLarge)]);
    assert_eq!(
        facts[0].status(per_ref[0].as_deref()),
        gate::Signatures::Incomplete
    );
    assert_eq!(cache.0.get(&(community, oid)), None);
}
