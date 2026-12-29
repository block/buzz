//! NIP-FI admission and disconnect fencing for NIP-OA grants.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use sqlx::PgConnection;
use uuid::Uuid;

use super::nip_fi_grant_fence_sql;
use crate::nip_fi_disconnect::lock_nip_fi_targets_shared;
use crate::nip_fi_virtual::virtual_grant_is_current;
use crate::observability::{acquire_writer, WriterOperation};
use crate::scheduled_send::{
    deferred_disconnect_modes, is_admission_fenced, is_authority_expired,
    latest_disconnect_recorded, NipFiAdmissionContext,
};
use crate::{CommunityTx, Db, DbError, NipFiDisconnectMode, Result};

pub(super) struct GrantAdmission<'a> {
    fi: NipFiAdmissionContext<'a>,
    admitted_at: (i64, i32),
}

impl<'a> GrantAdmission<'a> {
    pub(super) async fn resolve(
        tx: &mut CommunityTx,
        fi: NipFiAdmissionContext<'a>,
    ) -> Result<Self> {
        let admitted_at = fi.admission.on_storage_clock(tx.conn()).await?;
        Ok(Self { fi, admitted_at })
    }

    pub(super) async fn is_fenced(&self, tx: &mut CommunityTx, owner: &[u8; 32]) -> Result<bool> {
        let modes = disconnect_modes(tx.conn()).await?;
        if is_admission_fenced(
            tx.conn(),
            modes,
            self.fi.issuer,
            self.fi.iat_secs,
            self.fi.iat_nanos,
            self.admitted_at.0,
            self.admitted_at.1,
            owner,
            self.fi.admission_owner,
        )
        .await?
        {
            return Ok(true);
        }
        if let Some(generation) = self.fi.grant_generation {
            let principal = self.fi.admission_owner.as_ref().unwrap_or(owner);
            let community = tx.community();
            if !virtual_grant_is_current(tx.conn(), community, principal, generation).await? {
                return Ok(true);
            }
        }
        is_authority_expired(tx.conn(), self.fi.authority_deadline).await
    }
}

async fn disconnect_modes(conn: &mut PgConnection) -> Result<&'static [NipFiDisconnectMode]> {
    let accept_shadow = sqlx::query_scalar(
        "SELECT current_setting('buzz.nip_fi_accept_shadow_disconnects', true) IS NOT DISTINCT FROM 'on'",
    )
    .fetch_one(conn)
    .await?;
    Ok(deferred_disconnect_modes(accept_shadow))
}

/// Keep admission metadata for the new event only, under the address lock.
pub(super) async fn replace(
    tx: &mut CommunityTx,
    event: &nostr::Event,
    address: &str,
    admission: Option<GrantAdmission<'_>>,
) -> Result<()> {
    let community = *tx.community().as_uuid();
    let owner = event.pubkey.as_bytes().as_slice();
    if let Some(admission) = admission {
        sqlx::query(
            "INSERT INTO agent_grant_admissions \
                (community_id, event_id, owner, d_tag, issuer, iat_secs, iat_nanos, admitted_at_secs, admitted_at_nanos, virtual_grant_generation) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (community_id, owner, d_tag) DO UPDATE SET \
                event_id = EXCLUDED.event_id, issuer = EXCLUDED.issuer, \
                iat_secs = EXCLUDED.iat_secs, iat_nanos = EXCLUDED.iat_nanos, \
                admitted_at_secs = EXCLUDED.admitted_at_secs, admitted_at_nanos = EXCLUDED.admitted_at_nanos, \
                virtual_grant_generation = EXCLUDED.virtual_grant_generation, \
                disabled = false",
        )
        .bind(community)
        .bind(event.id.as_bytes().as_slice())
        .bind(owner)
        .bind(address)
        .bind(admission.fi.issuer)
        .bind(admission.fi.iat_secs)
        .bind(admission.fi.iat_nanos)
        .bind(admission.admitted_at.0)
        .bind(admission.admitted_at.1)
        .bind(admission.fi.grant_generation)
        .execute(tx.conn())
        .await?;
    } else {
        sqlx::query("DELETE FROM agent_grant_admissions WHERE community_id = $1 AND owner = $2 AND d_tag = $3")
            .bind(community)
            .bind(owner)
            .bind(address)
            .execute(tx.conn())
            .await?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(super) struct AdminGrant {
    pub(super) agent: Vec<u8>,
    pub(super) event_id: Vec<u8>,
    owner: Vec<u8>,
    pub(super) issuer: Option<String>,
    pub(super) virtual_grant_generation: Option<i64>,
    pub(super) requires_nip_fi: bool,
}

pub(super) async fn lock_and_find_disabled(
    tx: &mut CommunityTx,
    grants: &[AdminGrant],
) -> Result<HashSet<Vec<u8>>> {
    let admitted: Vec<_> = grants
        .iter()
        .filter(|grant| grant.issuer.is_some())
        .collect();
    if admitted.is_empty() {
        return Ok(HashSet::new());
    }
    let targets: BTreeSet<_> = admitted
        .iter()
        .filter_map(|grant| Some((grant.issuer.as_deref()?, grant.owner.as_slice())))
        .collect();
    let modes = disconnect_modes(tx.conn()).await?;
    for (issuer, owner) in targets {
        let owner = owner
            .try_into()
            .map_err(|_| DbError::InvalidData("grant owner must be 32 bytes".to_string()))?;
        lock_nip_fi_targets_shared(tx.conn(), modes, issuer, owner, None).await?;
    }

    let ids: Vec<_> = admitted
        .iter()
        .map(|grant| grant.event_id.as_slice())
        .collect();
    let modes: Vec<_> = modes.iter().map(|mode| mode.as_str()).collect();
    // Use one snapshot after taking the locks: the sweep may mark the grant and
    // let the pruner delete the fence while this transaction is waiting.
    // scope-lint: manual: a.community_id = $1; the fence macro matches operator-global disconnects
    let mut disabled: HashSet<Vec<u8>> = sqlx::query_scalar(concat!(
        "SELECT a.event_id FROM agent_grant_admissions a \
         WHERE a.community_id = $1 AND a.event_id = ANY($2) \
           AND (a.disabled OR EXISTS (SELECT 1 FROM nip_fi_disconnects d WHERE d.mode = ANY($3) AND ",
        nip_fi_grant_fence_sql!(),
        "))"
    ))
    .bind(tx.community().as_uuid())
    .bind(&ids)
    .bind(&modes)
    .fetch_all(tx.conn())
    .await?
    .into_iter()
    .collect();

    // Enforce virtual grant generation with row locks (`FOR SHARE`) so removal,
    // disablement, and regrant serialize with agent placement.
    let community = tx.community();
    for grant in &admitted {
        let Some(generation) = grant.virtual_grant_generation else {
            continue;
        };
        if disabled.contains(&grant.event_id) {
            continue;
        }
        let owner: [u8; 32] = grant
            .owner
            .as_slice()
            .try_into()
            .map_err(|_| DbError::InvalidData("grant owner must be 32 bytes".to_string()))?;
        if !virtual_grant_is_current(tx.conn(), community, &owner, generation).await? {
            disabled.insert(grant.event_id.clone());
        }
    }
    Ok(disabled)
}

/// Progress of a bounded disconnect sweep over stored grants.
#[derive(Default)]
pub struct GrantDisconnectSweep {
    /// Revisions durably disabled in this batch.
    pub disabled: u64,
    /// Latest disconnect record observed, including in-place scope merges.
    pub max_recorded: Option<(i64, i32)>,
    /// Whether the scan found fewer candidates than the batch limit and disabled them all.
    pub drained: bool,
}

impl Db {
    /// Durably disable grant revisions fenced by a NIP-FI disconnect, with a
    /// bounded candidate scan and an admitted write per affected community.
    #[buzz_datastore_tracing::datastore_span(
        name = "disable_disconnected_grants",
        system = "postgresql"
    )]
    pub async fn disable_disconnected_grants(
        &self,
        modes: &[NipFiDisconnectMode],
        after_recorded: Option<(i64, i32)>,
        limit: i64,
    ) -> Result<GrantDisconnectSweep> {
        let mut conn = acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        let max_recorded = latest_disconnect_recorded(&mut conn, modes).await?;
        if limit <= 0 || max_recorded <= after_recorded {
            return Ok(GrantDisconnectSweep {
                max_recorded,
                drained: true,
                disabled: 0,
            });
        }

        let mode_strs: Vec<_> = modes.iter().map(|mode| mode.as_str()).collect();
        let (after_secs, after_nanos) = after_recorded.unwrap_or((i64::MIN, -1));
        // scope-lint: fleet: find fenced grant candidates across active communities, then write per community
        let candidates: Vec<(Uuid, Vec<u8>)> = sqlx::query_as(concat!(
            "SELECT DISTINCT a.community_id, a.event_id \
             FROM nip_fi_disconnects d \
             JOIN agent_grant_admissions a ON NOT a.disabled AND ",
            nip_fi_grant_fence_sql!(),
            " JOIN communities c ON c.id = a.community_id AND c.deletion_state = 'active' AND c.deleted_at IS NULL \
              WHERE d.mode = ANY($2) AND (d.recorded_at_secs, d.recorded_at_nanos) > ($3, $4) \
              ORDER BY a.community_id, a.event_id LIMIT $1"
        ))
        .bind(limit)
        .bind(&mode_strs)
        .bind(after_secs)
        .bind(after_nanos)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);

        let candidate_count = candidates.len() as u64;
        let mut by_community: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (community, event_id) in candidates {
            by_community.entry(community).or_default().push(event_id);
        }
        let communities: Vec<_> = by_community.keys().copied().collect();
        let results = crate::sweep_admitted_communities(
            &self.pool,
            communities,
            WriterOperation::Maintenance,
            "disable_disconnected_grants",
            |community, mut tx| {
                let event_ids = by_community.remove(&community).unwrap_or_default();
                async move {
                    let disabled = sqlx::query(
                        "UPDATE agent_grant_admissions SET disabled = true \
                     WHERE community_id = $1 AND event_id = ANY($2) AND NOT disabled",
                    )
                    .bind(community)
                    .bind(&event_ids)
                    .execute(tx.conn())
                    .await?
                    .rows_affected();
                    tx.commit().await?;
                    Ok(disabled)
                }
            },
        )
        .await;
        let disabled = results.into_iter().sum();
        Ok(GrantDisconnectSweep {
            disabled,
            max_recorded,
            drained: candidate_count < limit as u64 && disabled == candidate_count,
        })
    }

    /// Durably disable virtual-issuer grant admissions whose captured
    /// `virtual_grant_generation` is no longer current in `nip_fi_virtual_grants`.
    /// Returns `(disabled, drained)`.
    #[buzz_datastore_tracing::datastore_span(
        name = "disable_ungranted_grants",
        system = "postgresql"
    )]
    pub async fn disable_ungranted_grants(&self, limit: i64) -> Result<(u64, bool)> {
        if limit <= 0 {
            return Ok((0, true));
        }
        let mut conn = acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        // scope-lint: fleet: find retired virtual grant admissions across active communities, then write per community
        let candidates: Vec<(Uuid, Vec<u8>)> = sqlx::query_as(
            "SELECT a.community_id, a.event_id              FROM agent_grant_admissions a              JOIN communities c                ON c.id = a.community_id AND c.deletion_state = 'active' AND c.deleted_at IS NULL              WHERE NOT a.disabled AND a.virtual_grant_generation IS NOT NULL                AND NOT EXISTS (                    SELECT 1 FROM nip_fi_virtual_grants g                    WHERE g.community_id = a.community_id                      AND g.pubkey = a.owner                      AND g.generation = a.virtual_grant_generation)              ORDER BY a.community_id, a.event_id              LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);

        let candidate_count = candidates.len() as u64;
        let mut by_community: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (community, event_id) in candidates {
            by_community.entry(community).or_default().push(event_id);
        }
        let communities: Vec<_> = by_community.keys().copied().collect();
        let results = crate::sweep_admitted_communities(
            &self.pool,
            communities,
            WriterOperation::Maintenance,
            "disable_ungranted_grants",
            |community, mut tx| {
                let event_ids = by_community.remove(&community).unwrap_or_default();
                async move {
                    let disabled = sqlx::query(
                        "UPDATE agent_grant_admissions SET disabled = true                          WHERE community_id = $1 AND event_id = ANY($2) AND NOT disabled",
                    )
                    .bind(community)
                    .bind(&event_ids)
                    .execute(tx.conn())
                    .await?
                    .rows_affected();
                    tx.commit().await?;
                    Ok(disabled)
                }
            },
        )
        .await;
        let disabled: u64 = results.into_iter().sum();
        Ok((
            disabled,
            candidate_count < limit as u64 && disabled == candidate_count,
        ))
    }
}
