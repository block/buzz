use super::*;

#[test]
fn backup_ids_are_exact_utc_timestamps() {
    assert!(is_backup_id("20261229T224500Z"));
    for id in [
        "",
        ".",
        "..",
        "20261229t224500z",
        "20261229T224500",
        "20261329T224500Z",
        "20261229T246000Z",
        "20261229T224500Z/..",
        " 20261229T224500Z",
    ] {
        assert!(!is_backup_id(id), "{id:?}");
    }
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-29T22:45:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(backup_id(now), "20261229T224500Z");
}

#[test]
fn object_path_refuses_keys_that_leave_the_folder() {
    let root = Path::new("/b/objects");
    for key in [
        "", "/abs", "a//b", "../x", "a/./b", "a/../b", "a\\b", "a\0b", "a/",
    ] {
        assert!(object_path(root, key).is_err(), "{key:?}");
    }
    assert_eq!(
        object_path(root, "repos/c/o/r/pointer").unwrap(),
        root.join("repos/c/o/r/pointer")
    );
}

const COMMUNITY: &str = "00000000-0000-0000-0000-000000000001";

/// A backup folder with a manifest, the given objects and sums, but a dump
/// pg_restore can't read: tests below stop before or ignore the dump.
fn folder(objects: &[(&str, &[u8])]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("20261229T224500Z");
    std::fs::create_dir_all(dir.join(OBJECTS)).unwrap();
    let manifest = Manifest {
        id: "20261229T224500Z".into(),
        format: FORMAT,
        created_at: "2026-12-29T22:45:00Z".into(),
        buzz_version: "test".into(),
        schema_version: 1,
        migration_set: migration_set(&[1]),
        postgres_version: "17.0".into(),
        pg_dump_version: "pg_dump (PostgreSQL) 17.0".into(),
        object_count: objects.len() as u64,
        size_bytes: 0,
        keep_separately: vec![],
    };
    std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
    std::fs::write(dir.join(DUMP), b"not a dump").unwrap();
    std::fs::write(dir.join(REPOSITORIES), b"[]").unwrap();
    for (key, bytes) in objects {
        let path = dir.join(OBJECTS).join(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    write_sums(&dir).unwrap();
    root
}

fn dir(root: &tempfile::TempDir) -> PathBuf {
    root.path().join("20261229T224500Z")
}

fn sums_findings(dir: &Path) -> Findings {
    let mut findings = Findings::default();
    check_sums(dir, &mut findings, &AtomicBool::new(false)).unwrap();
    findings
}

#[test]
fn sums_pass_for_an_untouched_backup() {
    let root = folder(&[("abc.png", b"image")]);
    assert_eq!(sums_findings(&dir(&root)), Findings::default());
    assert_eq!(list(root.path()).unwrap().len(), 1);
}

#[test]
fn sums_find_changed_removed_and_added_files() {
    let root = folder(&[("a.png", b"a"), ("b.png", b"b")]);
    let d = dir(&root);
    std::fs::write(d.join("objects/a.png"), b"changed").unwrap();
    std::fs::remove_file(d.join("objects/b.png")).unwrap();
    std::fs::write(d.join("objects/c.png"), b"extra").unwrap();
    let kinds: Vec<_> = sums_findings(&d)
        .findings
        .into_iter()
        .map(|f| (f.kind, f.detail))
        .collect();
    assert_eq!(
        kinds,
        [
            (
                "checksum".into(),
                "objects/a.png does not match its checksum".into()
            ),
            (
                "unlisted".into(),
                "objects/c.png is not in SHA256SUMS".into()
            ),
            ("missing".into(), "objects/b.png is missing".into()),
        ]
    );
}

#[cfg(unix)]
#[test]
fn sums_refuse_a_symlink_out_of_the_folder() {
    let root = folder(&[]);
    let d = dir(&root);
    std::os::unix::fs::symlink("/etc/hosts", d.join("objects/hosts")).unwrap();
    let findings = sums_findings(&d);
    assert_eq!(findings.findings[0].kind, "unlisted");
    assert!(!findings.findings[0].detail.contains("/etc"));
}

#[test]
fn a_backup_without_sums_did_not_finish() {
    let root = folder(&[]);
    std::fs::remove_file(dir(&root).join(SUMS)).unwrap();
    assert_eq!(sums_findings(&dir(&root)).findings[0].kind, "missing");
}

#[cfg(unix)]
#[test]
fn sums_must_be_a_regular_file() {
    let root = folder(&[]);
    let d = dir(&root);
    std::fs::remove_file(d.join(SUMS)).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", d.join(SUMS)).unwrap();
    let findings = sums_findings(&d);
    assert_eq!(
        findings.findings[0].detail,
        "SHA256SUMS is not a regular file"
    );
}

/// Hashing runs off the caller's task: on a one-thread runtime another task
/// keeps running while a large file is checked. The checksum fails, so
/// verify returns before pg_restore.
#[tokio::test(flavor = "current_thread")]
async fn verify_leaves_the_task_free_while_hashing() {
    let big = vec![7u8; 64 << 20];
    let root = folder(&[("big.bin", &big)]);
    let d = dir(&root);
    std::fs::write(d.join(DUMP), b"changed").unwrap();
    let ticks = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counter = ticks.clone();
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });
    let findings = verify(&d).await.unwrap();
    ticker.abort();
    assert_eq!(findings.findings[0].kind, "checksum");
    assert!(
        ticks.load(Ordering::Relaxed) > 0,
        "the task was blocked while hashing"
    );
}

#[test]
fn a_manifest_must_name_its_own_folder() {
    let root = folder(&[]);
    let moved = root.path().join("20261229T224501Z");
    std::fs::rename(dir(&root), &moved).unwrap();
    assert!(read_manifest(&moved).is_err());
    assert!(list(root.path()).unwrap().is_empty());
}

#[test]
fn an_unreadable_root_is_an_error_not_an_empty_list() {
    assert!(list(Path::new("/nonexistent/buzz-backups")).is_err());
}

fn manifest(parent: Option<&str>, packs: &[&str]) -> (String, Vec<u8>) {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "version": 1, "head": "refs/heads/main", "refs": {},
        "packs": packs, "parent": parent,
    }))
    .unwrap();
    (hex::encode(Sha256::digest(&bytes)), bytes)
}

fn repository(manifest: Option<&str>) -> Repository {
    Repository {
        community: COMMUNITY.parse().unwrap(),
        owner: "b".repeat(64),
        repo: "repo".into(),
        manifest: manifest.map(str::to_string),
    }
}

fn pointer_key() -> String {
    format!("repos/{COMMUNITY}/{}/repo/pointer", "b".repeat(64))
}

#[test]
fn a_repository_needs_a_pointer_or_a_committed_manifest() {
    let root = folder(&[]);
    let error = check_repository(
        &dir(&root).join(OBJECTS),
        &repository(None),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(error.to_string().contains("no pointer"));
}

#[test]
fn a_repository_needs_its_manifest_and_packs() {
    let pack = format!("packs/{}", "c".repeat(64));
    let (digest, bytes) = manifest(None, &[&pack]);
    let key = format!("manifests/{digest}");
    let objects: Vec<(&str, &[u8])> = vec![(&key, &bytes)];
    let root = folder(&objects);
    let error = check_repository(
        &dir(&root).join(OBJECTS),
        &repository(Some(&digest)),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(error.to_string().contains("is missing"), "{error}");

    let wrong_pack: Vec<(&str, &[u8])> = vec![(&key, &bytes), (&pack, b"pack")];
    let root = folder(&wrong_pack);
    let error = check_repository(
        &dir(&root).join(OBJECTS),
        &repository(Some(&digest)),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("does not match its digest"),
        "{error}"
    );

    let pack = format!("packs/{}", hex::encode(Sha256::digest(b"pack")));
    let (digest, bytes) = manifest(None, &[&pack]);
    let key = format!("manifests/{digest}");
    let with_pack: Vec<(&str, &[u8])> = vec![(&key, &bytes), (&pack, b"pack")];
    let root = folder(&with_pack);
    check_repository(
        &dir(&root).join(OBJECTS),
        &repository(Some(&digest)),
        &AtomicBool::new(false),
    )
    .unwrap();
}

#[test]
fn a_pointer_may_trail_or_lead_the_committed_manifest_by_its_history() {
    let (first, first_bytes) = manifest(None, &[]);
    let (second, second_bytes) = manifest(Some(&first), &[]);
    let first_key = format!("manifests/{first}");
    let second_key = format!("manifests/{second}");
    let pointer = pointer_key();
    for (pointer_digest, row) in [(&first, &second), (&second, &first)] {
        let objects: Vec<(&str, &[u8])> = vec![
            (&first_key, &first_bytes),
            (&second_key, &second_bytes),
            (&pointer, pointer_digest.as_bytes()),
        ];
        let root = folder(&objects);
        check_repository(
            &dir(&root).join(OBJECTS),
            &repository(Some(row)),
            &AtomicBool::new(false),
        )
        .unwrap();
    }

    let (unrelated, unrelated_bytes) = manifest(Some(&"d".repeat(64)), &[]);
    let unrelated_key = format!("manifests/{unrelated}");
    let objects: Vec<(&str, &[u8])> = vec![
        (&first_key, &first_bytes),
        (&unrelated_key, &unrelated_bytes),
        (&pointer, unrelated.as_bytes()),
    ];
    let root = folder(&objects);
    assert!(check_repository(
        &dir(&root).join(OBJECTS),
        &repository(Some(&first)),
        &AtomicBool::new(false)
    )
    .is_err());
}

#[test]
fn findings_are_capped() {
    let mut findings = Findings::default();
    for i in 0..=MAX_FINDINGS {
        findings.push("git", i.to_string());
    }
    assert_eq!(findings.findings.len(), MAX_FINDINGS);
    assert!(findings.truncated);
    assert!(
        findings.restorable(),
        "broken repositories alone don't block a restore"
    );
    // A damaged backup refuses even when its finding is past the cap.
    findings.push("checksum", "dropped");
    assert!(!findings.restorable());
}

#[cfg(unix)]
#[test]
fn an_unreadable_manifest_fails_the_list_but_an_invalid_one_is_skipped() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = folder(&[]);
    let invalid = root.path().join("20261229T224501Z");
    std::fs::create_dir(&invalid).unwrap();
    std::fs::write(invalid.join(MANIFEST), b"not json").unwrap();
    std::fs::create_dir(root.path().join("20261229T224502Z")).unwrap();
    assert_eq!(list(root.path()).unwrap().len(), 1);

    let locked = dir(&root);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = list(root.path());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = result.unwrap_err();
    assert!(is_unreadable(&error), "{error:#}");
}

#[cfg(unix)]
#[test]
fn a_symlinked_backup_folder_is_not_a_backup() {
    let real = folder(&[]);
    read_manifest(&dir(&real)).unwrap();
    let root = tempfile::tempdir().unwrap();
    let link = root.path().join("20261229T224500Z");
    std::os::unix::fs::symlink(dir(&real), &link).unwrap();
    let error = read_manifest(&link).unwrap_err();
    assert!(error.to_string().contains("not a folder"), "{error}");
}

fn check(objects: &[(&str, &[u8])], row: Option<&str>) -> Result<()> {
    let root = folder(objects);
    check_repository(
        &dir(&root).join(OBJECTS),
        &repository(row),
        &AtomicBool::new(false),
    )
}

#[test]
fn a_seed_pointer_alone_is_an_empty_repository() {
    let (seed, seed_bytes) = manifest(None, &[]);
    let key = format!("manifests/{seed}");
    let pointer = pointer_key();
    check(&[(&key, &seed_bytes), (&pointer, seed.as_bytes())], None).unwrap();
    // Like any pointer, its manifest must be there.
    assert!(check(&[(&pointer, seed.as_bytes())], None).is_err());
}

#[test]
fn a_seed_pointer_over_a_committed_manifest_counts_as_missing() {
    let (seed, seed_bytes) = manifest(None, &[]);
    let (gone, _) = manifest(None, &["packs/x"]);
    let (row, row_bytes) = manifest(Some(&gone), &[]);
    let (seed_key, row_key) = (format!("manifests/{seed}"), format!("manifests/{row}"));
    let pointer = pointer_key();
    // Missing, the pointer is rebuilt from the row's history, so its parent
    // must be there even though the seed pointer is valid on its own.
    let error = check(
        &[
            (&seed_key, &seed_bytes),
            (&row_key, &row_bytes),
            (&pointer, seed.as_bytes()),
        ],
        Some(&row),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("manifest {gone} is missing")),
        "{error}"
    );
}

#[test]
fn a_missing_pointer_needs_the_committed_manifests_parents() {
    let (gone, _) = manifest(None, &["packs/x"]);
    let (row, row_bytes) = manifest(Some(&gone), &[]);
    let row_key = format!("manifests/{row}");
    let error = check(&[(&row_key, &row_bytes)], Some(&row)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("manifest {gone} is missing")),
        "{error}"
    );
}

#[test]
fn a_trailing_pointer_needs_no_older_history() {
    let (gone, _) = manifest(None, &["packs/x"]);
    let (old, old_bytes) = manifest(Some(&gone), &[]);
    let (row, row_bytes) = manifest(Some(&old), &[]);
    let (old_key, row_key) = (format!("manifests/{old}"), format!("manifests/{row}"));
    let pointer = pointer_key();
    check(
        &[
            (&old_key, &old_bytes),
            (&row_key, &row_bytes),
            (&pointer, old.as_bytes()),
        ],
        Some(&row),
    )
    .unwrap();
}

#[test]
fn a_manifest_without_the_relays_fields_is_not_an_empty_repository() {
    let bytes = br#"{"head":"refs/heads/main"}"#;
    let digest = hex::encode(Sha256::digest(bytes));
    let key = format!("manifests/{digest}");
    let pointer = pointer_key();
    let error = check(&[(&key, bytes), (&pointer, digest.as_bytes())], None).unwrap_err();
    assert!(
        error.to_string().contains("is not a git manifest"),
        "{error}"
    );
}
