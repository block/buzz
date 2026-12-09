//! `verify_commit` against commits real git signed with this program.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

use std::path::Path;
use std::process::{Command, Output};

use git_sign_nostr::verify::{verify_commit, OwnerStatus, Rejection};

const SECRET: &str = "0000000000000000000000000000000000000000000000000000000000000003";
const PK: &str = "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
const OTHER_SECRET: &str = "0000000000000000000000000000000000000000000000000000000000000005";
// NIP-GS owner attestation vector: owner 0x01 authorizes agent 0x03.
const AUTH_TAG: &str = r#"["auth","79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","","54b97dfd2b7d61c1bc1b5facab9d12a991fe0ac3dcb9044b3176f63bebb6f67340eb0ad866f2d5568b78b58ba234ee9f490f8c41e64a949c200315801520ed25"]"#;

fn git(repo: &Path, secret: &str, auth_tag: Option<&str>, args: &[&str]) -> Output {
    let key = nostr::Keys::parse(secret).unwrap().public_key().to_hex();
    let mut cmd = Command::new("git");
    cmd.current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("NOSTR_PRIVATE_KEY", secret)
        .env_remove("BUZZ_PRIVATE_KEY")
        .env_remove("BUZZ_AUTH_TAG")
        .args(["-c", "gpg.format=x509"])
        .args([
            "-c",
            &format!("gpg.x509.program={}", env!("CARGO_BIN_EXE_git-sign-nostr")),
        ])
        .args(["-c", "user.name=Example", "-c", "user.email=a@example.org"])
        .args(["-c", &format!("user.signingkey={key}")])
        .args(args);
    if let Some(tag) = auth_tag {
        cmd.env("BUZZ_AUTH_TAG", tag);
    }
    let out = cmd.output().expect("run git");
    assert!(
        out.status.success() || args[0] == "verify-commit",
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn commit(repo: &Path, secret: &str, auth_tag: Option<&str>, extra: &[&str]) -> Vec<u8> {
    let msg = format!("change\n\ngpgsig in the message\n {}", extra.len());
    let mut args = vec!["commit", "-q", "--allow-empty", "-m", &msg];
    args.extend_from_slice(extra);
    git(repo, secret, auth_tag, &args);
    git(repo, secret, None, &["cat-file", "commit", "HEAD"]).stdout
}

#[test]
fn commits_git_signed_verify_and_unsigned_ones_do_not() {
    let dir = std::env::temp_dir().join(format!("git-sign-nostr-verify-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, SECRET, None, &["init", "-q", "--object-format=sha1"]);

    let unsigned = commit(&dir, SECRET, None, &[]);
    assert_eq!(verify_commit(&unsigned), Err(Rejection::Unsigned));

    let signed = commit(&dir, SECRET, None, &["-S"]);
    let verified = verify_commit(&signed).expect("git-signed commit verifies");
    assert_eq!(
        (verified.signer.to_hex(), verified.owner),
        (PK.to_string(), None)
    );
    // git itself agrees on the same object.
    assert!(git(&dir, SECRET, None, &["verify-commit", "HEAD"])
        .status
        .success());

    let attested = commit(&dir, SECRET, Some(AUTH_TAG), &["-S"]);
    let owner = verify_commit(&attested).unwrap().owner.unwrap();
    assert_eq!(owner.status, OwnerStatus::Valid);

    let other = commit(&dir, OTHER_SECRET, None, &["-S"]);
    assert_ne!(verify_commit(&other).unwrap().signer.to_hex(), PK);

    // One byte of the message changed after signing.
    let mut tampered = signed.clone();
    *tampered.last_mut().unwrap() ^= 1;
    assert_eq!(
        verify_commit(&tampered),
        Err(Rejection::BadSignature { pk: PK.to_string() })
    );
    let _ = std::fs::remove_dir_all(&dir);
}
