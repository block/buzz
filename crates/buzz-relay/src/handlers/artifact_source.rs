use super::ingest::{check_channel_write, IngestAuth, IngestError, IngestResult};
use crate::api::artifact_source::SOURCE_WORK;
use crate::state::AppState;
use buzz_core::{
    artifact::{canonical_uuid, event_id, valid_artifact_type},
    artifact_source::{Command, Mode, Proof},
    kind::KIND_ARTIFACT_SOURCE,
    TenantContext,
};
use buzz_db::artifact_source::{Reservation, SourceCommand, SourceScope, UNAVAILABLE};
use nostr::{Event, PublicKey};
use uuid::Uuid;

const MAX_COMMAND_BYTES: usize = 4_096;
const COMMAND_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

pub(super) async fn accept(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    if auth.channel_ids().is_some() || matches!(auth, IngestAuth::Scheduled { .. }) {
        return Err(denied());
    }
    let channel = command_channel(event)?;
    let command: Command = serde_json::from_str(&event.content).map_err(|_| denied())?;
    let scope = SourceScope {
        community: tenant.community(),
        owner: event.pubkey,
        channel,
        id: command.scope(),
        epoch: state.config.artifact_source_epoch,
    };
    if scope.id.is_nil() {
        return Err(denied());
    }
    let action = parse_command(command, state, scope)?;
    check_channel_write(tenant, state, auth, channel)
        .await
        .map_err(|error| match error {
            IngestError::Internal(_) => error,
            _ => denied(),
        })?;
    if !submit(state, scope, action).await? {
        return Err(denied());
    }
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: String::new(),
    })
}

async fn submit(
    state: &AppState,
    scope: SourceScope,
    action: SourceCommand,
) -> Result<bool, IngestError> {
    let result = if matches!(&action, SourceCommand::Reserve(reservation) if reservation.mode == Mode::Sweep)
    {
        let permit = SOURCE_WORK.try_acquire().map_err(|_| denied())?;
        let db = state.db.clone();
        let worker = tokio::spawn(async move {
            let _permit = permit;
            db.artifact_source_command(scope, action).await
        });
        // Keep the work slot through transaction cleanup if the response is lost.
        tokio::time::timeout(COMMAND_BUDGET, worker)
            .await
            .map_err(|_| timed_out())?
            .map_err(|error| IngestError::Internal(format!("artifact source worker: {error}")))?
    } else {
        tokio::time::timeout(
            COMMAND_BUDGET,
            state.db.artifact_source_command(scope, action),
        )
        .await
        .map_err(|_| timed_out())?
    };
    result.map_err(|error| IngestError::Internal(format!("artifact source admission: {error}")))
}

fn timed_out() -> IngestError {
    IngestError::Internal("artifact source admission timed out".into())
}

fn command_channel(event: &Event) -> Result<Uuid, IngestError> {
    let mut tags = event.tags.iter();
    let tag = tags.next().ok_or_else(denied)?;
    let [name, channel] = tag.as_slice() else {
        return Err(denied());
    };
    if (name.as_str(), tags.next().is_none()) != ("h", true) {
        return Err(denied());
    }
    if event.content.len() > MAX_COMMAND_BYTES {
        return Err(denied());
    }
    canonical_uuid(channel).map_err(|_| denied())
}

fn parse_command(
    command: Command,
    state: &AppState,
    scope: SourceScope,
) -> Result<SourceCommand, IngestError> {
    match command {
        Command::Enroll {
            namespace,
            artifact_type,
            ..
        } => {
            if ![&namespace, &artifact_type]
                .iter()
                .all(|name| valid_artifact_type(name))
            {
                return Err(denied());
            }
            Ok(SourceCommand::Enroll {
                namespace,
                artifact_type,
            })
        }
        Command::Coverage {
            expected_generation,
            complete,
            ..
        } if expected_generation >= 0 => Ok(SourceCommand::Coverage {
            generation: expected_generation,
            complete,
        }),
        Command::Reserve {
            operation,
            resource,
            mode,
            proof,
            ..
        } if !operation.is_nil() => {
            let proof = reservation_proof(
                mode,
                proof.as_deref(),
                state.relay_keypair.public_key(),
                scope,
            )?;
            let resource = event_id(&resource).map_err(|_| denied())?;
            Ok(SourceCommand::Reserve(Reservation {
                operation,
                resource,
                mode,
                proof,
            }))
        }
        Command::Release { operation, .. } if !operation.is_nil() => {
            Ok(SourceCommand::Release(operation))
        }
        _ => Err(denied()),
    }
}

fn reservation_proof(
    mode: Mode,
    event: Option<&Event>,
    relay: PublicKey,
    scope: SourceScope,
) -> Result<Option<(i64, u64)>, IngestError> {
    match (mode, event) {
        (Mode::Dispatch, None) => Ok(None),
        (Mode::Sweep, Some(event)) => verify_proof(event, relay, scope).map(Some),
        _ => Err(denied()),
    }
}

fn verify_proof(
    event: &Event,
    relay: PublicKey,
    scope: SourceScope,
) -> Result<(i64, u64), IngestError> {
    let envelope = (
        event.pubkey,
        u32::from(event.kind.as_u16()),
        event.tags.is_empty(),
    );
    if envelope != (relay, KIND_ARTIFACT_SOURCE, true) {
        return Err(denied());
    }
    event.verify().map_err(|_| denied())?;
    let payload: Proof = serde_json::from_str(&event.content).map_err(|_| denied())?;
    let subject = (
        payload.community,
        payload.owner,
        payload.channel,
        payload.scope,
    );
    if subject
        != (
            *scope.community.as_uuid(),
            scope.owner,
            scope.channel,
            scope.id,
        )
    {
        return Err(denied());
    }
    Ok((payload.generation, payload.started_at))
}

fn denied() -> IngestError {
    IngestError::CanvasConflict(format!("conflict: {UNAVAILABLE}"))
}
