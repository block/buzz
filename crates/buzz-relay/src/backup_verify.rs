//! The background verify of `buzz-admin backup` folders (docs/backups.md).
//!
//! Runs only when `BUZZ_BACKUP_DIR` is set. Each relay runs at most one
//! verify at a time. A run holds an expiring claim it renews while it works;
//! a relay that dies loses its claim, and another takes the run over. Only
//! the latest claim's generation can record a result.

use std::path::PathBuf;
use std::time::Duration;

use buzz_db::backup::VerifyClaim;
use buzz_db::Db;
use tokio_util::sync::CancellationToken;

/// How long a claim lasts without renewal.
const LEASE: Duration = Duration::from_secs(60);
/// How often a running verify renews its claim.
const RENEW: Duration = Duration::from_secs(20);
/// How often an idle relay looks for queued runs.
const POLL: Duration = Duration::from_secs(5);

/// Claim and run queued verifies until `cancel`.
pub async fn run(db: Db, root: PathBuf, cancel: CancellationToken) {
    loop {
        match db.claim_backup_verify(LEASE).await {
            Ok(Some(claim)) => run_one(&db, &root, claim, &cancel).await,
            Ok(None) => {}
            Err(error) => tracing::warn!(error = %error.kind(), "backup verify claim failed"),
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(POLL) => {}
        }
    }
}

async fn run_one(db: &Db, root: &std::path::Path, claim: VerifyClaim, cancel: &CancellationToken) {
    let dir = buzz_backup::backup_dir(root, &claim.backup_id);
    let verify = async move { buzz_backup::verify(&dir?).await };
    tokio::pin!(verify);
    let mut renew = tokio::time::interval_at(tokio::time::Instant::now() + RENEW, RENEW);
    // Dropping `verify` on any early return kills its pg_restore.
    let outcome = loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            outcome = &mut verify => break outcome,
            _ = renew.tick() => match db.renew_backup_verify(&claim, LEASE).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => tracing::warn!(error = %error.kind(), "backup verify renew failed"),
            },
        }
    };
    let finished = match outcome {
        Ok(findings) => {
            let passed = findings.passed();
            let list = serde_json::to_value(&findings.findings).unwrap_or_default();
            db.finish_backup_verify(&claim, passed, list, findings.truncated, None)
                .await
        }
        Err(error) => {
            // The raw error can name paths; record only that the folder failed.
            tracing::warn!(backup = %claim.backup_id, error = %error, "backup verify could not read the backup");
            db.finish_backup_verify(
                &claim,
                false,
                serde_json::Value::Array(Vec::new()),
                false,
                Some("the backup could not be read"),
            )
            .await
        }
    };
    if let Err(error) = finished {
        tracing::warn!(error = %error.kind(), "backup verify result not recorded");
    }
}
