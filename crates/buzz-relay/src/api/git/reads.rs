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
//! A pinned, ungoverned read is decided in a read-only primary snapshot.
//! For a governed read, the decision is one step ([`decide_in`]) under the
//! locks a land holds (`git_land::hold`) and a share of the repository row
//! (`git_land::hold_manifest`): what the door picked is still committed,
//! the reader may still read it, and the read is recorded with the manifest
//! a Git door shows. A land that moved the repository since the pick sends
//! the door back to pick again; a revocation that commits first refuses the
//! read; either one committing later waits for it. A
//! state door selects what it shows in the decision's transaction.
use buzz_audit::{AuditAction, AuditError, AuditService, NewAuditEntry};
use buzz_conformance::git_land::{self as trace, LandAction, LandGuard, LandStep, LandTracer};
use buzz_core::channel::MemberRole;
use buzz_core::{governance::RepoCoordinate, CommunityId};
use buzz_db::git_land;
use std::sync::Arc;

/// What a door shows.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Door {
    /// The repository's refs and objects.
    Fetch,
    /// Its governance state: policy in force, receipts, documents.
    State,
}

/// A read's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The reader may read the repository, and a governed read is
    /// recorded: show what the door picked.
    Shown,
    /// The reader may not: show nothing, record nothing.
    Refused,
    /// A land moved the repository after the door picked: pick again.
    Moved,
}

/// Project the raw roles at the decision point, before applying the grant cap.
pub(super) fn trace_authority(
    facts: &git_land::KeyFacts,
    admitted: bool,
    grant: Option<MemberRole>,
    ceiling: Option<MemberRole>,
) -> trace::Authority {
    fn role(role: Option<MemberRole>) -> trace::Role {
        match role {
            Some(MemberRole::Owner | MemberRole::Admin) => trace::Role::Admin,
            Some(MemberRole::Bot | MemberRole::Member) => trace::Role::Member,
            Some(MemberRole::Guest) => trace::Role::Guest,
            // A grant level or ceiling is never a writer.
            Some(MemberRole::Writer) | None => trace::Role::None,
        }
    }
    /// A stored channel role: a writer is recorded as one, not as no role.
    fn channel(stored: Option<&str>) -> trace::ChannelRole {
        match stored.and_then(|r| r.parse().ok()) {
            Some(MemberRole::Writer) => trace::ChannelRole::Writer,
            r => trace::ChannelRole::Ranked(role(r)),
        }
    }
    trace::Authority::Read {
        admitted,
        own_role: channel(facts.key.channel_role.as_deref()),
        owner_role: facts
            .owner
            .as_ref()
            .map(|(_, o)| channel(o.channel_role.as_deref())),
        grant_level: role(grant),
        cap: role(ceiling.or(Some(MemberRole::Admin))),
    }
}

pub(crate) struct ReadTrace<'a> {
    _guard: LandGuard,
    tracer: Arc<dyn LandTracer>,
    repo: &'a RepoCoordinate,
    reader: &'a [u8],
    door: Door,
}

impl<'a> ReadTrace<'a> {
    pub(crate) fn arm(
        state: &crate::state::AppState,
        repo: &'a RepoCoordinate,
        reader: &'a [u8],
        door: Door,
    ) -> Self {
        let (guard, tracer) = LandGuard::arm(state.land_tracer.clone(), "git_read");
        Self {
            _guard: guard,
            tracer,
            repo,
            reader,
            door,
        }
    }

    fn decision(
        &self,
        version: Option<u64>,
        authority: trace::Authority,
        decision: Decision,
    ) -> Decision {
        if self.tracer.enabled() {
            self.tracer.record(LandStep::new(LandAction::Read {
                repo: buzz_conformance::OpaqueId(self.repo.to_string()),
                actor: buzz_conformance::ActorLabel(hex::encode(self.reader)),
                door: match self.door {
                    Door::Fetch => trace::ReadDoor::Fetch,
                    Door::State => trace::ReadDoor::State,
                },
                read_version: version,
                authority,
                outcome: match decision {
                    Decision::Shown => trace::ReadOutcome::Shown,
                    Decision::Refused => trace::ReadOutcome::Refused,
                    Decision::Moved => trace::ReadOutcome::Moved,
                },
            }));
        }
        decision
    }
}

/// Decide `reader`'s read of `repo` through `door`, after the door picked
/// what it shows (`manifest`, the digest a Git door shows), in a
/// transaction of its own: [`decide_in`], then [`record_in`]. A shown
/// read comes with the audit sequence number it was recorded at, if it was.
#[allow(clippy::too_many_arguments)] // the reader's identity, authority and what it is shown
pub(crate) async fn decide(
    state: &crate::state::AppState,
    community: CommunityId,
    repo: &RepoCoordinate,
    reader: &[u8],
    open: bool,
    door: Door,
    manifest: Option<&str>,
) -> Result<(Decision, Option<u64>), AuditError> {
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_git_read_picked(community).await;
    let trace = ReadTrace::arm(state, repo, reader, door);
    let db = &state.db;
    if let Some(snapshot) = db
        .git_ungoverned_read_snapshot(community, repo, reader, open)
        .await?
    {
        if manifest.is_some()
            && snapshot.manifest.is_some()
            && snapshot.manifest.as_deref() != manifest
        {
            let decision = trace.decision(
                Some(snapshot.version),
                trace::Authority::Unavailable,
                Decision::Moved,
            );
            return Ok((decision, None));
        }
        let facts = snapshot.facts;
        let grant = snapshot.grant.map(super::authority::grant_role);
        let authority = trace_authority(&facts, snapshot.admitted, grant, None);
        let allowed = snapshot.admitted
            && super::authority::credit(
                facts.key.channel_role.as_deref(),
                facts
                    .owner
                    .as_ref()
                    .map(|(_, owner)| owner.channel_role.as_deref()),
                grant,
                None,
            )
            .is_some();
        if !allowed {
            let decision = trace.decision(Some(snapshot.version), authority, Decision::Refused);
            return Ok((decision, None));
        }
        #[cfg(test)]
        crate::nip_fi_test_hooks::after_git_read_decided(community).await;
        let decision = trace.decision(Some(snapshot.version), authority, Decision::Shown);
        return Ok((decision, None));
    }
    let mut tx = db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
        .await?;
    let decision = decide_in(&mut tx, &trace, open, manifest).await?;
    if decision != Decision::Shown {
        tx.rollback().await?;
        return Ok((decision, None));
    }
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_git_read_held(community).await;
    let record = record_in(&mut tx, repo, reader, door, manifest).await?;
    tx.commit().await?;
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_git_read_decided(community).await;
    Ok((decision, record))
}

/// Decide the read in `tx`, taking the locks a land holds, in its order:
/// the repository is still at `manifest` if the door picked one, and the
/// reader may still read it. Nothing either depends on changes until `tx`
/// ends, so a state door selects what it shows after this, in `tx`, and a
/// shown read is then recorded ([`record_in`]).
pub(crate) async fn decide_in(
    tx: &mut buzz_db::CommunityTx,
    trace: &ReadTrace<'_>,
    open: bool,
    manifest: Option<&str>,
) -> Result<Decision, buzz_db::DbError> {
    let (repo, reader) = (trace.repo, trace.reader);
    let Some(held) = git_land::hold(tx, repo).await? else {
        return Ok(trace.decision(None, trace::Authority::Unavailable, Decision::Refused));
    };
    let mut version = held.version;
    let channel = match held.channel {
        Some(channel) => channel,
        // Unpinned: the announcement seeds the pin, as at every door; hold
        // the channel it pins.
        None => match buzz_db::governance::repo_channel(tx, repo).await {
            Ok(_) => match git_land::hold(tx, repo).await? {
                Some(git_land::Held {
                    channel: Some(channel),
                    version: pinned,
                    ..
                }) => {
                    version = pinned;
                    channel
                }
                _ => {
                    return Ok(trace.decision(
                        Some(version),
                        trace::Authority::Unavailable,
                        Decision::Refused,
                    ))
                }
            },
            Err(buzz_db::DbError::AccessDenied(_)) => {
                return Ok(trace.decision(
                    Some(version),
                    trace::Authority::Unavailable,
                    Decision::Refused,
                ))
            }
            Err(e) => return Err(e),
        },
    };
    // A row without a manifest has never landed: the door shows the cache.
    let held = git_land::hold_manifest(tx, repo).await?;
    if manifest.is_some() && held.is_some() && held.as_deref() != manifest {
        return Ok(trace.decision(
            Some(version),
            trace::Authority::Unavailable,
            Decision::Moved,
        ));
    }
    // The door's `open` is a cached pre-check; the decision rereads the
    // community's setting under its fence, so a close is serialized with it.
    let open = open && !git_land::members_only(tx).await?;
    let facts = git_land::key_facts(tx, channel, reader).await?;
    let snapshot =
        super::authority::credited_snapshot(tx, &facts, repo, reader, open, true).await?;
    let authority = trace_authority(
        &facts,
        snapshot.admitted,
        snapshot.grant_level.map(super::authority::grant_role),
        snapshot.cap.map(super::authority::grant_role),
    );
    let decision = if snapshot.credited.is_some() {
        Decision::Shown
    } else {
        Decision::Refused
    };
    Ok(trace.decision(Some(version), authority, decision))
}

/// Record a shown read of `repo` in `tx`, if it is governed, with the
/// manifest a Git door shows: the audit sequence number of the row.
pub(crate) async fn record_in(
    tx: &mut buzz_db::CommunityTx,
    repo: &RepoCoordinate,
    reader: &[u8],
    door: Door,
    manifest: Option<&str>,
) -> Result<Option<u64>, AuditError> {
    if !buzz_db::governance::governed(tx, repo).await? {
        return Ok(None);
    }
    let door = match door {
        Door::Fetch => "fetch",
        Door::State => "state",
    };
    let mut detail = serde_json::json!({ "door": door });
    if let Some(manifest) = manifest {
        detail["manifest"] = manifest.into();
    }
    let entry = NewAuditEntry {
        community_id: tx.community(),
        action: AuditAction::GitRead,
        actor_pubkey: Some(reader.to_vec()),
        object_id: Some(repo.to_string()),
        detail,
    };
    let entry = AuditService::log_in_transaction(tx, entry).await?;
    Ok(u64::try_from(entry.seq).ok())
}
