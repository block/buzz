use std::{cell::RefCell, path::Path, process::Command};

use buzz_conformance::git_auth::{GitAuthDecision, GitAuthGuard, GitAuthRecord};

#[test]
fn replay_cli_checks_desktop_laps() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/git_auth");
    for (provider, relay, expected, reason) in [
        ("provider", "good", 3, ""),
        ("provider", "nip98", 1, "accepted without NIP-98"),
        ("provider", "fi", 1, "accepted without FI"),
        ("provider", "repo", 1, "outside repo scope"),
        ("provider", "service", 1, "outside operation scope"),
        (
            "provider",
            "key_mismatch",
            1,
            "FI subject differs from NIP-98 signer",
        ),
        ("provider", "missing_signer", 1, "missing NIP-98 signer"),
        ("provider", "missing_subject", 1, "missing FI subject"),
        ("provider", "invalid_keys", 1, "invalid public key encoding"),
        ("provider", "missing_id", 1, "missing event ID"),
        ("provider", "missing_issuance", 1, "missing issuance"),
        ("provider", "missing_decision", 1, "missing decision"),
        ("provider", "guard", 1, "missing decision"),
        (
            "provider",
            "dropped_pair",
            2,
            "upstream request count mismatch",
        ),
        (
            "provider",
            "duplicate_begin",
            2,
            "invalid or duplicate begin",
        ),
        ("provider", "orphan", 1, "decision without pending begin"),
        ("provider", "reused", 2, "accepted proof reused"),
        ("bad_issuance", "good", 3, "invalid issuance"),
        ("duplicate_issuance", "good", 3, "duplicate issuance"),
        ("good", "good", 3, "unexpected provider record"),
        ("provider", "provider", 0, "unexpected relay record"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_git-auth-replay"))
            .arg(fixtures.join(format!("{provider}.jsonl")))
            .arg(fixtures.join(format!("{relay}.jsonl")))
            .arg(expected.to_string())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            output.status.success(),
            reason.is_empty(),
            "{relay}: {stderr}"
        );
        assert_eq!(stderr.trim(), reason, "{provider} / {relay}");
    }
}

#[test]
fn guard_records_early_exit_and_completed_decision() {
    let records = RefCell::new(Vec::new());
    let emit = |record| records.borrow_mut().push(record);
    drop(GitAuthGuard::arm("r1".into(), emit));
    GitAuthGuard::arm("r2".into(), emit).decide(GitAuthDecision {
        event_id: None,
        repo: None,
        service: None,
        nip98_ok: false,
        fi_ok: false,
        nip98_pubkey: None,
        fi_pubkey: None,
        proofs_accepted: false,
    });
    assert!(matches!(&records.borrow()[..], [
        GitAuthRecord::Begin{request_id:a}, GitAuthRecord::MissingDecision{request_id:b},
        GitAuthRecord::Begin{request_id:c}, GitAuthRecord::Decision{request_id:d,..}
    ] if a=="r1" && a==b && c=="r2" && c==d));
}
