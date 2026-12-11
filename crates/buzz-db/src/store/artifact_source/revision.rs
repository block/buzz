//! Validate source membership under the same transaction as artifact CAS.
use super::{has_blocking_binding, inventory, lock_writer, ScopeState, SourceScope, UNAVAILABLE};
use crate::artifact::{ArtifactOutcome, ArtifactWrite};
use crate::{CommunityTx, Result};
use buzz_core::{
    artifact::{self, ArtifactEnvelope, ArtifactOp},
    artifact_source::{Binding, Revision},
};
use nostr::PublicKey;
use sqlx::FromRow;
use uuid::Uuid;

#[derive(FromRow)]
struct Membership {
    scope_id: Uuid,
    event_id: Vec<u8>,
    worker: Vec<u8>,
    resource: Vec<u8>,
    source: String,
    archived: bool,
}

pub(in crate::store) async fn check_revision(
    tx: &mut CommunityTx,
    write: &ArtifactWrite<'_>,
) -> Result<Option<ArtifactOutcome>> {
    let declaration = match Revision::decode(write.event, write.relay_keys) {
        Ok(declaration) => declaration,
        Err(reason) => return Ok(Some(ArtifactOutcome::Rejected(reason))),
    };
    let admitted = admit_revision(tx, write, declaration.as_ref()).await?;
    Ok((!admitted).then_some(ArtifactOutcome::Conflict(UNAVAILABLE)))
}

async fn admit_revision(
    tx: &mut CommunityTx,
    write: &ArtifactWrite<'_>,
    declaration: Option<&Revision>,
) -> Result<bool> {
    let ArtifactWrite {
        event,
        envelope: env,
        source_epoch: epoch,
        ..
    } = *write;
    let owner = event.pubkey;
    lock_writer(tx, owner, &env.artifact_type, false).await?;
    let community = tx.community();
    let prior: Option<Membership> = sqlx::query_as(
        "SELECT scope_id,event_id,worker,resource,source,archived FROM artifact_source_bindings
         WHERE community_id=$1 AND artifact_id=$2",
    )
    .bind(community.as_uuid())
    .bind(env.id)
    .fetch_optional(tx.conn())
    .await?;
    match declaration {
        Some(Revision::Bound(binding)) => {
            BoundWrite::apply(
                tx,
                Write {
                    env,
                    owner,
                    event_id: event.id.as_bytes(),
                    binding,
                    epoch,
                },
                prior,
            )
            .await
        }
        _ if prior.is_some() => Ok(false),
        Some(Revision::Unbound) => Ok(true),
        None => Ok(sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM artifact_source_scopes
             WHERE community_id=$1 AND owner=$2 AND artifact_type=$3)",
        )
        .bind(community.as_uuid())
        .bind(owner.as_bytes())
        .bind(&env.artifact_type)
        .fetch_one(tx.conn())
        .await?),
    }
}

struct Write<'a> {
    env: &'a ArtifactEnvelope,
    owner: PublicKey,
    event_id: &'a [u8],
    binding: &'a Binding,
    epoch: Option<Uuid>,
}

struct BoundWrite<'a> {
    scope: SourceScope,
    artifact: Uuid,
    event_id: &'a [u8],
    resource: Vec<u8>,
    binding: &'a Binding,
}

impl<'a> BoundWrite<'a> {
    async fn apply(
        tx: &mut CommunityTx,
        write: Write<'a>,
        prior: Option<Membership>,
    ) -> Result<bool> {
        let Write {
            env,
            owner,
            event_id,
            binding,
            epoch,
        } = write;
        let Ok(resource) = artifact::event_id(&binding.resource) else {
            return Ok(false);
        };
        if prior
            .as_ref()
            .is_some_and(|saved| !saved.matches(binding, &resource, env.prev.as_deref()))
        {
            return Ok(false);
        }
        let community = tx.community();
        let row = sqlx::query_as::<_, BoundScope>(
            "SELECT channel_id,complete,coverage_generation,generation,admission_epoch FROM artifact_source_scopes
             WHERE community_id=$1 AND scope_id=$2 AND owner=$3 AND artifact_type=$4 FOR UPDATE",
        )
        .bind(community.as_uuid())
        .bind(binding.scope)
        .bind(owner.as_bytes())
        .bind(&env.artifact_type)
        .fetch_optional(tx.conn())
        .await?;
        let Some(BoundScope { channel_id, state }) = row else {
            return Ok(false);
        };
        let scope = SourceScope {
            community,
            owner,
            channel: channel_id,
            id: binding.scope,
            epoch,
        };
        let bound = Self {
            scope,
            artifact: env.id,
            event_id,
            resource,
            binding,
        };
        if !bound.route_is_readable(tx, env.home).await? {
            return Ok(false);
        }
        let transition = transition(env.op, binding, prior.as_ref(), state.complete);
        let allowed = match transition {
            Admission::Dispatch(_) => state.permits_new_admission(epoch),
            _ => prior
                .as_ref()
                .is_none_or(|saved| saved.worker == binding.worker.as_bytes()),
        };
        if !allowed || !bound.admit(tx, transition).await? {
            return Ok(false);
        }
        bound.persist(tx).await?;
        Ok(true)
    }

    async fn route_is_readable(&self, tx: &mut CommunityTx, home: Uuid) -> Result<bool> {
        let channels = [self.scope.channel, home, self.binding.channel];
        Ok(inventory::can_read(tx.conn(), self.scope, &channels).await?
            && inventory::valid_root(tx.conn(), self.scope, self.binding).await?)
    }

    async fn admit(&self, tx: &mut CommunityTx, admission: Admission) -> Result<bool> {
        match admission {
            Admission::Accept => Ok(true),
            Admission::Refuse => Ok(false),
            Admission::Dispatch(operation) => self.consume_dispatch(tx, operation).await,
            Admission::Adopt => self.can_adopt(tx).await,
        }
    }

    async fn consume_dispatch(&self, tx: &mut CommunityTx, operation: Uuid) -> Result<bool> {
        if has_blocking_binding(tx, self.scope, &self.resource).await? {
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE artifact_source_operations SET artifact_id=$5
             WHERE community_id=$1 AND scope_id=$2 AND operation_id=$3 AND resource=$4 AND NOT sweep
             AND NOT released AND artifact_id IS NULL",
        )
        .bind(self.scope.community.as_uuid())
        .bind(self.scope.id)
        .bind(operation)
        .bind(&self.resource)
        .bind(self.artifact)
        .execute(tx.conn())
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    async fn can_adopt(&self, tx: &mut CommunityTx) -> Result<bool> {
        // Legacy admission cannot race either kind of reservation.
        Ok(sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM artifact_source_operations
             WHERE community_id=$1 AND scope_id=$2 AND resource=$3 AND NOT released)",
        )
        .bind(self.scope.community.as_uuid())
        .bind(self.scope.id)
        .bind(&self.resource)
        .fetch_one(tx.conn())
        .await?)
    }

    async fn persist(&self, tx: &mut CommunityTx) -> Result<()> {
        sqlx::query(
            "INSERT INTO artifact_source_bindings
             (community_id,artifact_id,event_id,scope_id,resource,source,worker,route_channel,route_root,archived)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
             ON CONFLICT (community_id,artifact_id) DO UPDATE SET
               event_id=EXCLUDED.event_id,worker=EXCLUDED.worker,
               route_channel=EXCLUDED.route_channel,route_root=EXCLUDED.route_root,
               archived=EXCLUDED.archived",
        )
        .bind(self.scope.community.as_uuid()).bind(self.artifact).bind(self.event_id).bind(self.scope.id)
        .bind(&self.resource).bind(&self.binding.source).bind(self.binding.worker.as_bytes())
        .bind(self.binding.channel).bind(self.binding.root.map(|root| root.to_bytes().to_vec()))
        .bind(self.binding.archived).execute(tx.conn()).await?;
        sqlx::query(
            "UPDATE artifact_source_scopes SET generation=generation+1 WHERE community_id=$1 AND scope_id=$2",
        )
        .bind(self.scope.community.as_uuid()).bind(self.scope.id).execute(tx.conn()).await?;
        Ok(())
    }
}

#[derive(FromRow)]
struct BoundScope {
    channel_id: Uuid,
    #[sqlx(flatten)]
    state: ScopeState,
}

impl Membership {
    fn matches(&self, declaration: &Binding, resource: &[u8], previous: Option<&[u8]>) -> bool {
        (
            Some(self.event_id.as_slice()),
            self.scope_id,
            self.resource.as_slice(),
            self.source.as_str(),
        ) == (
            previous,
            declaration.scope,
            resource,
            declaration.source.as_str(),
        )
    }
}

enum Admission {
    Accept,
    Adopt,
    Dispatch(Uuid),
    Refuse,
}

fn transition(
    op: ArtifactOp,
    binding: &Binding,
    prior: Option<&Membership>,
    complete: bool,
) -> Admission {
    use ArtifactOp::{Create, Delete, Update};
    let previous = prior.map(|saved| saved.archived);
    match (op, previous, binding.archived, binding.dispatch) {
        (Delete, Some(true), true, None) => Admission::Accept,
        (Delete, ..) => Admission::Refuse,
        (Create, None, false, Some(operation)) | (_, Some(true), false, Some(operation)) => {
            Admission::Dispatch(operation)
        }
        (Update, None, _, None) if !complete => Admission::Adopt,
        (Create, ..) | (_, None, ..) | (_, _, _, Some(_)) | (_, Some(true), false, None) => {
            Admission::Refuse
        }
        _ => Admission::Accept,
    }
}
