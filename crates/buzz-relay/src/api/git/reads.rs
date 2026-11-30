//! The record of governed reads. Every door that shows a governed
//! repository's content or state picks what it will show, then records
//! whom it is showing it to, then shows exactly that
//! (`ReadsAreGovernedAndRecorded`, docs/spec/GitGovernance.tla). A row
//! proves an authorized read attempt, not delivery: a read refused by
//! authorization leaves no row, while one that fails after recording
//! (say, a malformed request) keeps it. Reads of an ungoverned repository
//! are not recorded, and since governance only grows, a repository found
//! ungoverned was ungoverned when the door picked its state. A governed
//! read whose record cannot be written is not served.
//!
//! The decision is one step ([`decide`]): the reader's authority is
//! checked, and the read recorded with the manifest a Git door shows, in
//! one transaction under the locks a land holds (`git_land::hold`). A
//! revocation that commits first refuses the read; one that commits later
//! waits for it, and the read shows what it picked.
use buzz_audit::{AuditAction, AuditError, AuditService, NewAuditEntry};
use buzz_core::{
    governance::{GitGrant, RepoCoordinate},
    CommunityId,
};
use buzz_db::git_land;

/// What a door shows.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Door {
    /// The repository's refs and objects.
    Fetch,
    /// Its governance state: policy in force, receipts, documents.
    State,
}

/// Decide `reader`'s read of `repo` through `door`, after the door picked
/// what it shows (`manifest`, the digest a Git door shows): in one
/// transaction under the locks a land holds, the reader may still read the
/// repository, and a governed read is recorded. False: refused, unrecorded.
#[allow(clippy::too_many_arguments)] // the reader's identity, authority and what it is shown
pub(crate) async fn decide(
    db: &buzz_db::Db,
    community: CommunityId,
    repo: &RepoCoordinate,
    reader: &[u8],
    grant: Option<&GitGrant>,
    open: bool,
    door: Door,
    manifest: Option<&str>,
) -> Result<bool, AuditError> {
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_git_read_picked(community).await;
    let mut tx = db.begin_event_write_transaction(community).await?;
    let channel = git_land::hold(&mut tx, repo).await?.and_then(|h| h.channel);
    let allowed = match channel {
        Some(channel) => {
            let facts = git_land::key_facts(&mut tx, channel, reader).await?;
            super::authority::credited(&mut tx, &facts, repo, grant, open)
                .await?
                .is_ok()
        }
        None => false,
    };
    if !allowed {
        tx.rollback().await?;
        return Ok(false);
    }
    if buzz_db::governance::governed(&mut tx, repo).await? {
        let door = match door {
            Door::Fetch => "fetch",
            Door::State => "state",
        };
        let mut detail = serde_json::json!({ "door": door });
        if let Some(manifest) = manifest {
            detail["manifest"] = manifest.into();
        }
        let entry = NewAuditEntry {
            community_id: community,
            action: AuditAction::GitRead,
            actor_pubkey: Some(reader.to_vec()),
            object_id: Some(repo.to_string()),
            detail,
        };
        AuditService::log_in_transaction(&mut tx, entry).await?;
    }
    tx.commit().await?;
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_git_read_decided(community).await;
    Ok(true)
}
