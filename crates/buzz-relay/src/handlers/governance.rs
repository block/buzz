//! Direct governance commands: one signed outcome and audit-chain append.
use super::ingest::IngestError;
use crate::state::AppState;
use buzz_audit::{AuditAction, AuditService, NewAuditEntry};
use buzz_core::{governance::Command, TenantContext};
use nostr::Event;

fn db_error(error: buzz_db::DbError) -> IngestError {
    match error {
        buzz_db::DbError::AccessDenied(message) => IngestError::AuthFailed(message),
        buzz_db::DbError::InvalidData(message) => IngestError::Rejected(message),
        error => {
            tracing::error!(%error, "governance transaction failed");
            IngestError::Internal("error: governance unavailable".into())
        }
    }
}

/// Record a verified plain NIP-OA owner before repository authorization so an
/// agent cannot appear unowned even if its command or evidence is later refused.
async fn link_nip_oa_owner(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
) -> Result<(), IngestError> {
    use crate::api::relay_members::{
        extract_nip_oa_owner, link_agent_owner, OwnerLink, OWNER_MISMATCH,
    };
    let owner = extract_nip_oa_owner(
        event.pubkey.as_bytes(),
        super::auth::extract_auth_tag_json(event).as_deref(),
        Some(event.created_at.as_secs()),
    );
    if let Some(owner) = owner {
        match link_agent_owner(state, tenant, &event.pubkey, &owner).await {
            OwnerLink::Linked => {}
            OwnerLink::Conflict | OwnerLink::Revoked => {
                return Err(IngestError::AuthFailed(OWNER_MISMATCH.into()))
            }
            OwnerLink::Unavailable => {
                return Err(IngestError::Internal(
                    "error: owner link unavailable".into(),
                ))
            }
        }
    }
    Ok(())
}

/// A document's first version brings the repositories in its scope that
/// nothing governs yet under governance. Adopt each one's pending legacy
/// pushes first, which governance would otherwise strand
/// (`docs/git-on-object-storage.md`, rollout). The command's own checks run
/// first, in a transaction that commits nothing, so a command that will be
/// refused, or is a replay, touches no repository and no object; the
/// governance transaction checks everything again, freshness as of this
/// preflight, so a long sweep can't make the command stale.
async fn adopt_before_governing(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
) -> Result<Option<buzz_db::governance::Fresh>, IngestError> {
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .map_err(db_error)?;
    let open = !crate::members_only::in_tx(state, &mut tx)
        .await
        .map_err(db_error)?;
    let (repos, fresh) = buzz_db::governance::newly_governed(&mut tx, event, open)
        .await
        .map_err(db_error)?;
    tx.rollback().await.map_err(db_error)?;
    #[cfg(test)]
    if !repos.is_empty() {
        crate::nip_fi_test_hooks::before_git_governance_sweep(tenant.community()).await;
    }
    for repo in &repos {
        crate::api::git::land::adopt_before_governing(state, tenant, repo)
            .await
            .map_err(|_| {
                IngestError::Internal(format!(
                    "error: governance unavailable: could not check {repo} for a pending push"
                ))
            })?;
    }
    Ok(fresh)
}

pub(super) async fn apply(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
) -> Result<(), IngestError> {
    let command = Command::parse(event).map_err(IngestError::Rejected)?;
    if command.community != *tenant.community().as_uuid() {
        return Err(IngestError::AuthFailed(
            "restricted: command community mismatch".into(),
        ));
    }
    link_nip_oa_owner(tenant, state, event).await?;
    let fresh = adopt_before_governing(tenant, state, event).await?;
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .map_err(db_error)?;
    buzz_db::governance::fence_authority_write(&mut tx, &command.document)
        .await
        .map_err(db_error)?;
    let open = !crate::members_only::in_tx(state, &mut tx)
        .await
        .map_err(db_error)?;
    let prepared = state
        .db
        .prepare_governance_command(&mut tx, event, &state.relay_keypair, open, fresh.as_ref())
        .await
        .map_err(db_error)?;
    if !prepared.replay {
        AuditService::log_in_transaction_before(&mut tx, NewAuditEntry {
            community_id: tenant.community(),
            action: AuditAction::GovernanceChanged,
            actor_pubkey: Some(event.pubkey.to_bytes().to_vec()),
            object_id: Some(event.id.to_hex()),
            detail: serde_json::json!({"document": command.document.to_string(), "command_id": event.id.to_hex(), "document_body": command.body, "previous": prepared.previous, "state": prepared.state}),
        }, prepared.valid_until).await.map_err(|error| match error {
            buzz_audit::AuditError::Admission(error) => db_error(error),
            error => {
                tracing::error!(%error, "governance audit failed");
                IngestError::Internal("error: governance unavailable".into())
            }
        })?;
    }
    tx.commit().await.map_err(db_error)?;
    Ok(())
}

/// Apply a signed `KIND_GIT_GRANT` command (create or revoke relay-side repo grant).
pub(super) async fn grant_command(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
) -> Result<(), IngestError> {
    let command =
        buzz_core::governance::GrantCommand::parse(event).map_err(IngestError::Rejected)?;
    if command.community != *tenant.community().as_uuid() {
        return Err(IngestError::AuthFailed(
            "restricted: grant community mismatch".into(),
        ));
    }
    link_nip_oa_owner(tenant, state, event).await?;
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .map_err(db_error)?;
    // A community grant holds the fence alone; take it before `open` shares it.
    if command.scope == buzz_core::governance::GrantScope::Community {
        buzz_db::governance::fence_community_exclusive(&mut tx, tenant.community())
            .await
            .map_err(db_error)?;
    }
    let open = !crate::members_only::in_tx(state, &mut tx)
        .await
        .map_err(db_error)?;
    let outcome = buzz_db::git_grants::prepare_command(&mut tx, event, open)
        .await
        .map_err(db_error)?;
    match outcome {
        buzz_db::git_grants::GrantOutcome::Granted { replay: true, .. }
        | buzz_db::git_grants::GrantOutcome::Revoked { replay: true, .. } => {
            tx.rollback().await.map_err(db_error)?;
            return Ok(());
        }
        buzz_db::git_grants::GrantOutcome::Granted {
            id,
            scope,
            agent,
            level,
            expires_at,
            replay: false,
        } => {
            AuditService::log_in_transaction(
                &mut tx,
                NewAuditEntry {
                    community_id: tenant.community(),
                    action: AuditAction::GitGrantChanged,
                    actor_pubkey: Some(event.pubkey.to_bytes().to_vec()),
                    object_id: Some(scope.to_string()),
                    detail: serde_json::json!({
                        "op": "grant",
                        "grant_id": id,
                        "scope": scope.to_string(),
                        "agent": agent,
                        "level": level,
                        "expires_at": expires_at,
                        "event_id": event.id.to_hex(),
                    }),
                },
            )
            .await
            .map_err(|error| {
                tracing::error!(%error, "grant audit failed");
                IngestError::Internal("error: governance unavailable".into())
            })?;
        }
        buzz_db::git_grants::GrantOutcome::Revoked {
            id,
            scope,
            replay: false,
        } => {
            AuditService::log_in_transaction(
                &mut tx,
                NewAuditEntry {
                    community_id: tenant.community(),
                    action: AuditAction::GitGrantChanged,
                    actor_pubkey: Some(event.pubkey.to_bytes().to_vec()),
                    object_id: Some(scope.to_string()),
                    detail: serde_json::json!({
                        "op": "revoke",
                        "grant_id": id,
                        "scope": scope.to_string(),
                        "event_id": event.id.to_hex(),
                    }),
                },
            )
            .await
            .map_err(|error| {
                tracing::error!(%error, "revoke audit failed");
                IngestError::Internal("error: governance unavailable".into())
            })?;
        }
    }
    tx.commit().await.map_err(db_error)?;
    Ok(())
}

/// Evidence is private audit data, never an ordinary stored/fanned-out event.
/// `issuer` is the signer's class from the assertion that admitted it; a
/// replay keeps the class first recorded.
pub(super) async fn evidence(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
    issuer: Option<buzz_auth::ActorClass>,
) -> Result<(), IngestError> {
    let evidence = buzz_core::governance::Evidence::parse(event).map_err(IngestError::Rejected)?;
    if evidence.community != *tenant.community().as_uuid() {
        return Err(IngestError::AuthFailed(
            "restricted: evidence community mismatch".into(),
        ));
    }
    link_nip_oa_owner(tenant, state, event).await?;
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .map_err(db_error)?;
    let open = !crate::members_only::in_tx(state, &mut tx)
        .await
        .map_err(db_error)?;
    let (evidence, version) = buzz_db::git_evidence::prepare(&mut tx, event, open)
        .await
        .map_err(db_error)?;
    let Some(version) = version else {
        // Nothing to append, so nothing is admitted: the rollback also
        // undoes the fence's version bump.
        tx.rollback().await.map_err(db_error)?;
        return Ok(());
    };
    let mut detail = serde_json::json!({"evidence": evidence, "event_id": event.id.to_hex()});
    if let Some(class) = issuer {
        use buzz_db::git_evidence::Issuer;
        let issuer = match class {
            buzz_auth::ActorClass::Person => Issuer::Person,
            buzz_auth::ActorClass::Agent => Issuer::Agent,
            buzz_auth::ActorClass::Client => Issuer::Client,
        };
        detail["issuer"] = issuer.as_str().into();
    }
    let entry = AuditService::log_in_transaction(
        &mut tx,
        NewAuditEntry {
            community_id: tenant.community(),
            action: AuditAction::GitEvidence,
            actor_pubkey: Some(event.pubkey.to_bytes().to_vec()),
            object_id: Some(event.id.to_hex()),
            detail,
        },
    )
    .await
    .map_err(|error| {
        tracing::error!(%error, "evidence audit failed");
        IngestError::Internal("error: evidence unavailable".into())
    })?;
    // Armed once a check row is appended: a commit that is not followed by
    // its admission step, including one whose outcome is unknown, traces
    // as a coverage breach.
    let (_guard, tracer) = (evidence.body.check_name().is_some())
        .then(|| {
            buzz_conformance::git_land::LandGuard::arm(
                state.land_tracer.clone(),
                "git_check_admission",
            )
        })
        .unzip();
    tx.commit().await.map_err(db_error)?;
    if let Some(tracer) = tracer.filter(|t| t.enabled()) {
        let row = buzz_db::git_evidence::EvidenceRow {
            seq: entry.seq,
            actor: event.pubkey.to_hex(),
            evidence,
            issuer: None,
        };
        let statement = u64::try_from(entry.seq)
            .ok()
            .and_then(|seq| crate::api::git::land::check_statement(seq, &row));
        if let Some(statement) = statement {
            tracer.record(buzz_conformance::git_land::LandStep::new(
                buzz_conformance::git_land::LandAction::EvidenceAdmitted {
                    statement,
                    repo_version: version,
                },
            ));
        }
    }
    Ok(())
}
