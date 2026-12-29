//! The governed land: the one Postgres transaction in which a Git change
//! takes effect (`docs/spec/GitGovernanceLand.tla`, protocol "row").
//!
//! ```text
//!   prepare   packs + manifest into the object store (content-addressed, inert)
//!   land      hold ─► read authority ─► decide ─► swap the row ─► kind:30618 ─► receipt ─► commit
//!   notify    the committed kind:30618 to live subscribers, here and on other relays
//!   cache     pointer CAS to the committed manifest
//! ```
//!
//! The kind:30618 that announces a land's refs commits with it, so a
//! committed change always has its notice and a failed notice lands nothing.
//!
//! The repository row's manifest is the committed state; the object-store
//! pointer is a cache of it, written after commit and only under the serving
//! lease. Each manifest names its parent, so a reader tells a cache that
//! trails the row (a relay died between commit and cache write, or the
//! announce-time seed beat a first push's cache write) from writes the row
//! never made (a relay that predates governed lands). Those are adopted when
//! they were built on the row and the repository is ungoverned; otherwise
//! writes refuse until an operator reconciles it. Old relays are drained
//! before new ones take writes, so this covers only the pushes of the drain.
//!
//! The pre-receive hook still answers the client early with the same rules;
//! this is the decision that binds, taken under the authority in force at
//! the commit.

// Response is the natural error type for axum handlers.
#![allow(clippy::result_large_err)]

use std::collections::BTreeMap;
use std::path::Path;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use buzz_core::channel::MemberRole;
use buzz_core::git_perms::{parse_protection_tags, Denial, ProtectionRule, RefUpdate, UpdateKind};
use buzz_core::governance::{GrantAction, RepoCoordinate};
use buzz_core::TenantContext;
use buzz_db::git_land;
use serde_json::json;
use tokio::process::Command;
use tracing::{error, warn};

use super::binding::{resolve_binding_tags, RepoBinding};
use super::gate::{CheckInputs, Counted, Decision};
use super::hydrate::{get_verified_limited, load_pointer, HydrateError, MAX_MANIFEST_BYTES};
use super::manifest::{pointer_key, Manifest};
use super::manifest_event::{build_ref_state_event, RefStateInputs};
use super::store::{CasOutcome, ETag, GitStore, Precond};
use crate::state::AppState;
use buzz_conformance::git_land::{self as trace, LandAction, LandGuard, LandStep, LandTracer};

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// The repository a Git route names, as the land keys it: `repo` is the id
/// `validate_repo_id` returned, used as is.
pub(super) fn coordinate(owner: &str, repo: &str) -> RepoCoordinate {
    RepoCoordinate {
        owner: owner.to_string(),
        name: repo.to_string(),
    }
}

/// What the land read, under its locks, for the decision.
pub(super) struct Authority {
    /// The role the actor is credited with in the bound channel.
    pub role: Option<MemberRole>,
    /// The repository's protection rules.
    pub rules: Vec<ProtectionRule>,
    /// The bound channel the authority was read in.
    pub channel: uuid::Uuid,
    /// The actor's facts and, for an agent, its owner's.
    pub facts: git_land::KeyFacts,
    /// Ultimate controlling person for Git review attribution and the receipt.
    pub controller: Vec<u8>,
    /// The role supplied by a live owner grant, before the owner cap.
    pub grant: Option<MemberRole>,
    /// The repository's floor delegation ceiling, if capped (`None`: uncapped).
    pub ceiling: Option<GrantAction>,
    /// When the authority relied on lapses with no write, if it does.
    pub valid_until: Option<chrono::DateTime<chrono::Utc>>,
    /// Whether the community admitted non-members when this was read.
    pub open: bool,
    /// Whether the land's conformance trace observes the decision, so the
    /// decision builds what only the trace reads.
    pub observed: bool,
    /// Every way the actor may act, weakest first; the last is the one above.
    routes: Vec<Route>,
}

/// One way to act: direct membership, or a grant level and when the grants
/// that reach it lapse.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    grant: Option<MemberRole>,
    role: Option<MemberRole>,
    valid_until: Option<chrono::DateTime<chrono::Utc>>,
}

/// One change to land.
pub(super) struct Change<'a> {
    /// `"push"` or `"default_branch"`, recorded on the receipt.
    pub kind: &'static str,
    /// The repository.
    pub repo: &'a RepoCoordinate,
    /// The key the change is credited to.
    pub actor: &'a [u8],
    /// The committed manifest the change was built on.
    pub seen: Option<&'a str>,
    /// The manifest it installs.
    pub new: &'a str,
    /// The ref changes it makes.
    pub updates: &'a [RefUpdate],
    pub brought: Option<&'a [String]>,
    /// When the actor's NIP-FI assertion lapses, in enforce mode only.
    pub issuer_until: Option<chrono::DateTime<chrono::Utc>>,
    pub virtual_grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
    /// The kind:30618 to commit with the change. `None` only when the change
    /// leaves the refs and HEAD as they are.
    pub notice: Option<Notice<'a>>,
}

/// The relay-signed kind:30618 a land commits for the manifest it installs,
/// crediting the change's actor.
pub(super) struct Notice<'a> {
    /// The tenant whose subscribers it is delivered to.
    pub tenant: &'a TenantContext,
    /// The manifest the change installs.
    pub manifest: &'a Manifest,
}

/// How a land ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The change committed.
    Landed,
    /// The authority in force refused it.
    Refused(Vec<Denial>),
    /// Another change committed first.
    Superseded,
    /// It would have landed, but the actor's NIP-FI assertion had expired.
    Expired,
}

/// Land `change` if `decide` allows it under the authority read in the land.
/// Every committed verdict has a receipt. A lost COMMIT acknowledgement
/// leaves the outcome uncertain.
/// `decide` must only read: it runs once per route until one permits the
/// change, so the receipt names the weakest authority that sufficed.
pub(super) async fn land(
    state: &AppState,
    lease: &buzz_db::deletion::ServingWriteLease,
    change: Change<'_>,
    decide: impl AsyncFnOnce(&mut buzz_db::CommunityTx, &Authority) -> Result<Decision, Response>
        + Clone,
) -> Result<Verdict, Response> {
    let (_guard, tracer) = LandGuard::arm(state.land_tracer.clone(), "git_land");
    let trace = Trace::new(&tracer, &change, lease.community_id);
    let mut tx = state
        .db
        .begin_serving_write_transaction(buzz_db::WriteScope::Community(lease.community_id), lease)
        .await
        .map_err(unavailable)?;
    let mut counted = BTreeMap::new();
    let (mut heads, mut principal) = (None, None);
    let mut stored = None;
    let (verdict, role, version) = match judge(state, &mut tx, &change).await? {
        Judged::Refused(reason) => {
            let denials = refuse_all(&change, reason);
            trace.decide(
                &denials,
                0,
                None,
                &counted,
                None,
                trace::Authority::Unavailable,
            );
            (Verdict::Refused(denials), None, None)
        }
        Judged::Held(mut authority, version) => {
            // Each route is tried weakest first under the same locks: the
            // land credits the first that permits this exact change, so it
            // relies on no more authority, and no earlier deadline, than it
            // needs. Direct membership comes first and has no deadline.
            authority.observed = trace.observed();
            let routes = std::mem::take(&mut authority.routes);
            let (last, weaker) = routes.split_last().expect("a direct route");
            let mut chosen = None;
            for route in weaker {
                authority.grant = route.grant;
                authority.role = route.role;
                authority.valid_until = route.valid_until;
                let tried = decide.clone()(&mut tx, &authority).await?;
                if tried.verdict.is_ok() {
                    chosen = Some(tried);
                    break;
                }
            }
            let decision = match chosen {
                Some(decision) => decision,
                None => {
                    authority.grant = last.grant;
                    authority.role = last.role;
                    authority.valid_until = last.valid_until;
                    decide(&mut tx, &authority).await?
                }
            };
            let Decision {
                verdict,
                counted: credited,
                checks,
                heads: read,
            } = decision;
            counted = credited;
            heads = read;
            principal = Some(hex::encode(&authority.controller));
            let denials = verdict.err().unwrap_or_default();
            // The trace bounds the land by the earliest deadline present.
            let until = [authority.valid_until, change.issuer_until]
                .into_iter()
                .flatten()
                .min();
            trace.decide(
                &denials,
                version,
                until,
                &counted,
                Some(&checks),
                super::reads::trace_authority(
                    &authority.facts,
                    authority.facts.git_admitted(authority.open),
                    authority.grant,
                    authority.ceiling.map(super::authority::grant_role),
                ),
            );
            if !denials.is_empty() {
                (Verdict::Refused(denials), authority.role, Some(version))
            } else {
                #[cfg(test)]
                crate::nip_fi_test_hooks::before_git_swap(tx.community()).await;
                let grant_until = authority.valid_until;
                #[cfg(test)]
                let grant_until = swap_hooks::grant_until(grant_until);
                let swapped = git_land::swap(
                    &mut tx,
                    change.repo,
                    change.seen,
                    change.new,
                    grant_until,
                    change.issuer_until,
                    change.virtual_grant,
                )
                .await
                .map_err(unavailable)?;
                trace.land(swapped.as_ref().ok());
                match swapped {
                    Ok(swapped) => {
                        if let Some(notice) = &change.notice {
                            stored = Some(commit_notice(state, &mut tx, &change, notice).await?);
                        }
                        (Verdict::Landed, authority.role, Some(swapped.version))
                    }
                    Err(git_land::Miss::GrantRetired) => (
                        Verdict::Refused(refuse_all(&change, "authorization denied")),
                        authority.role,
                        Some(version),
                    ),
                    Err(git_land::Miss::Superseded) => {
                        (Verdict::Superseded, authority.role, Some(version))
                    }
                    Err(git_land::Miss::IssuerExpired) => {
                        (Verdict::Expired, authority.role, Some(version))
                    }
                }
            }
        }
    };
    let reasons: Vec<_> = match &verdict {
        Verdict::Refused(denials) => denials
            .iter()
            .map(|d| json!({"ref": d.ref_name, "reason": d.reason}))
            .collect(),
        Verdict::Superseded => vec![json!({"reason": "superseded"})],
        Verdict::Expired => vec![json!({"reason": "nip_fi_expired"})],
        Verdict::Landed => vec![],
    };
    let mut entry = buzz_audit::NewAuditEntry {
        community_id: tx.community(),
        action: if verdict == Verdict::Landed {
            buzz_audit::AuditAction::GitLanded
        } else {
            buzz_audit::AuditAction::GitRefused
        },
        actor_pubkey: Some(change.actor.to_vec()),
        object_id: Some(change.repo.to_string()),
        detail: json!({
            "kind": change.kind,
            "stage": "land",
            "manifest": change.new,
            "parent": change.seen,
            "updates": change.updates.iter().map(|u| json!({
                "ref": u.ref_name, "old": u.old_oid, "new": u.new_oid, "kind": format!("{:?}", u.kind),
            })).collect::<Vec<_>>(),
            "for": principal,
            "role": role.map(|r| r.as_str()),
            "heads": heads.map(|h: super::gate::Heads| json!({
                "floor": h.floor.map(|id| id.to_hex()),
                "trusted": h.trusted.map(|id| id.to_hex()),
                "labels": h.labels.map(|id| id.to_hex()),
                "rules": h.rules.map(|id| id.to_hex()),
            })),
            "authority_version": version,
            "reasons": reasons,
            "counted": counted.iter().map(|(r, c): (&String, &Counted)| {
                let mut entry = json!({"evidence": c.evidence, "checks": c.checks});
                // Present only when there is something to say, so a complete
                // push of unsigned commits keeps the receipt it always had.
                if let Some(s) = &c.signatures {
                    if !s.signers.is_empty() {
                        entry["signers"] = json!(s.signers);
                    }
                    if s.status == buzz_git_gate::Signatures::Incomplete {
                        entry["signatures_complete"] = json!(false);
                    }
                }
                (r.clone(), entry)
            }).collect::<serde_json::Map<_, _>>(),
        }),
    };
    if let Some(brought) = change.brought {
        entry.detail["brought"] = json!(brought);
    }
    let receipt = buzz_audit::AuditService::log_in_transaction_before(&mut tx, entry, None)
        .await
        .map_err(|e| {
            error!(repo = %change.repo, error = %e, "git land: receipt failed; nothing landed");
            internal()
        })?;
    tx.commit()
        .await
        .map_err(|e| outcome_unknown(e, &verdict))?;
    trace.receipts(&receipt.detail);
    if let (Some(notice), Some(stored)) = (&change.notice, stored) {
        crate::handlers::event::deliver_relay_event(state, notice.tenant, &stored).await;
    }
    Ok(verdict)
}

/// Sign and insert `notice` in the land's transaction, after the swap, so the
/// repository row's lock orders it after every earlier notice for the repo.
/// An insert that stores no row fails the land: the notice must be new to be
/// the effective one.
async fn commit_notice(
    state: &AppState,
    tx: &mut buzz_db::CommunityTx,
    change: &Change<'_>,
    notice: &Notice<'_>,
) -> Result<buzz_core::StoredEvent, Response> {
    let relay = state.relay_keypair.public_key().to_bytes();
    let at = notice
        .manifest
        .published_at
        .unwrap_or_else(|| nostr::Timestamp::now().as_secs());
    let at = git_land::next_ref_state_at(tx, &relay, &change.repo.name, at)
        .await
        .map_err(unavailable)?;
    let event = build_ref_state_event(
        &RefStateInputs {
            repo_id: &change.repo.name,
            head: &notice.manifest.head,
            refs: &notice.manifest.refs,
            actor_pubkey_hex: &hex::encode(change.actor),
            published_at: Some(at),
        },
        &state.relay_keypair,
    )
    .map_err(|e| {
        error!(repo = %change.repo, error = %e, "git land: kind:30618 build failed; nothing landed");
        internal()
    })?;
    #[cfg(test)]
    if super::manifest_event::notice_hooks::failing(tx.community()) {
        return Err(unavailable(buzz_db::DbError::InvalidData(
            "injected kind:30618 insert failure".into(),
        )));
    }
    let (stored, inserted) = buzz_db::event::insert_event_in_serving_transaction(tx, &event, None)
        .await
        .map_err(unavailable)?;
    if !inserted {
        error!(repo = %change.repo, event = %event.id, "git land: kind:30618 conflicted with a stored event; nothing landed");
        return Err(unavailable(buzz_db::DbError::InvalidData(
            "unexpected kind:30618 conflict".into(),
        )));
    }
    Ok(stored)
}

/// Test-only: inside a future scoped with `LAPSED`, a swap deadline equal to
/// the carried one has already passed, as if that grant lapsed after the
/// decision. Other deadlines are untouched.
#[cfg(test)]
pub(crate) mod swap_hooks {
    use chrono::{DateTime, Utc};

    tokio::task_local! {
        pub(crate) static LAPSED: DateTime<Utc>;
    }

    pub(crate) fn grant_until(until: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
        until.map(|until| match LAPSED.try_with(|lapsed| *lapsed == until) {
            Ok(true) => DateTime::UNIX_EPOCH,
            _ => until,
        })
    }
}

enum Judged {
    Held(Authority, u64),
    Refused(&'static str),
}

/// Hold the repository and read the authority the decision needs.
async fn judge(
    state: &AppState,
    tx: &mut buzz_db::CommunityTx,
    change: &Change<'_>,
) -> Result<Judged, Response> {
    let Some(held) = git_land::hold(tx, change.repo).await.map_err(unavailable)? else {
        return Ok(Judged::Refused("repository not found"));
    };
    let Some(tags) = git_land::announcement_tags(tx, change.repo)
        .await
        .map_err(unavailable)?
    else {
        return Ok(Judged::Refused("repository not found"));
    };
    // The pinned channel is the binding. The announcement's tag only seeds a
    // pin the row does not have yet; a re-announcement moves nothing.
    let channel = match held.channel {
        Some(pinned) => pinned,
        None => {
            let announced = match resolve_binding_tags(tags.iter().map(Vec::as_slice)) {
                RepoBinding::Bound(channel) => channel,
                RepoBinding::NotBound => {
                    return Ok(Judged::Refused(
                        buzz_core::git_perms::GIT_NO_CHANNEL_BINDING_BODY,
                    ))
                }
                RepoBinding::Broken => return Ok(Judged::Refused("invalid channel binding")),
            };
            git_land::pin_channel(tx, change.repo, announced)
                .await
                .map_err(unavailable)?
                .unwrap_or(announced)
        }
    };
    if git_land::channel_closed(tx, channel)
        .await
        .map_err(unavailable)?
    {
        return Ok(Judged::Refused("channel is archived (read-only)"));
    }
    let rules = match parse_protection_tags(&tags) {
        Ok(parsed) if parsed.unknown_rules.is_empty() => parsed.rules,
        Ok(_) => {
            return Ok(Judged::Refused(
                "unknown protection rule: this relay does not enforce it, so it denies",
            ))
        }
        Err(_) => return Ok(Judged::Refused("malformed protection rules")),
    };
    let facts = git_land::key_facts(tx, channel, change.actor)
        .await
        .map_err(unavailable)?;
    let grants = match &facts.owner {
        Some((owner, _)) => buzz_db::git_grants::live(tx, change.repo, change.actor, owner)
            .await
            .map_err(unavailable)?,
        None => Vec::new(),
    };
    let ceiling = buzz_db::governance::repo_delegation_ceiling(tx, change.repo)
        .await
        .map_err(unavailable)?;
    let open = !crate::members_only::in_tx(state, tx)
        .await
        .map_err(unavailable)?;
    let controller = if facts.owner.is_some() {
        match git_land::controlling_person(tx, channel, change.actor, open)
            .await
            .map_err(unavailable)?
        {
            Ok(key) => key,
            Err(reason) => return Ok(Judged::Refused(reason)),
        }
    } else {
        change.actor.to_vec()
    };
    let routes = routes(&facts, open, &grants, ceiling);
    let last = routes.last().expect("a direct route").clone();
    Ok(Judged::Held(
        Authority {
            role: last.role,
            rules,
            channel,
            controller,
            facts,
            grant: last.grant,
            ceiling,
            valid_until: last.valid_until,
            open,
            observed: false,
            routes,
        },
        held.version,
    ))
}

/// The ways `facts` may act, weakest first: direct membership, then each
/// grant level that raises the credited role under `ceiling`, with the latest
/// expiry among the grants that reach it. Equivalent credited routes collapse
/// to one route keeping the longest eligible deadline; when a ceiling caps a
/// stronger grant sharing that exact deadline, the route carries that stronger
/// grant level into the gate and trace.
fn routes(
    facts: &git_land::KeyFacts,
    open: bool,
    grants: &[buzz_db::git_grants::Grant],
    ceiling: Option<GrantAction>,
) -> Vec<Route> {
    let ceiling_role = ceiling.map(super::authority::grant_role);
    let mut routes = vec![Route {
        grant: None,
        role: admitted_role(facts, open, None, ceiling_role),
        valid_until: None,
    }];
    for level in [GrantAction::Read, GrantAction::Push, GrantAction::Manage] {
        let Some(valid_until) = buzz_db::git_grants::deadline(grants, &level) else {
            continue;
        };
        let grant = Some(super::authority::grant_role(level));
        let role = admitted_role(facts, open, grant, ceiling_role);
        if let Some(last) = routes.last_mut() {
            if last.role == role {
                if last.grant.is_some()
                    && last.valid_until == valid_until
                    && ceiling.is_some_and(|c| c < level)
                {
                    last.grant = grant;
                }
                continue;
            }
        }
        routes.push(Route {
            grant,
            role,
            valid_until,
        });
    }
    routes
}

/// Admission and owner bans apply to both independent access routes.
fn admitted_role(
    facts: &git_land::KeyFacts,
    open: bool,
    grant: Option<MemberRole>,
    ceiling: Option<MemberRole>,
) -> Option<MemberRole> {
    if !facts.git_admitted(open) {
        return None;
    }
    super::authority::credit(
        facts.key.channel_role.as_deref(),
        facts.owner.as_ref().map(|(_, o)| o.channel_role.as_deref()),
        grant,
        ceiling,
    )
}

fn refuse_all(change: &Change<'_>, reason: &str) -> Vec<Denial> {
    let refs: Vec<&str> = if change.updates.is_empty() {
        vec!["HEAD"]
    } else {
        change.updates.iter().map(|u| u.ref_name.as_str()).collect()
    };
    refs.into_iter()
        .map(|ref_name| Denial {
            ref_name: ref_name.to_string(),
            reason: reason.to_string(),
        })
        .collect()
}

/// The ref changes from `before` to `after`, classified with the ancestry
/// `repo_path` holds. Run before the land: it spawns Git, and the land holds
/// locks.
pub(super) async fn ref_updates(
    repo_path: &Path,
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<RefUpdate> {
    let deadline = tokio::time::Instant::now() + ANCESTRY_TIMEOUT;
    classify(repo_path, before, after, deadline).await
}

/// Ancestry checks share one bound, like the other push-path Git work.
const ANCESTRY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

async fn classify(
    repo_path: &Path,
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    deadline: tokio::time::Instant,
) -> Vec<RefUpdate> {
    let mut updates = Vec::new();
    let names = before
        .keys()
        .chain(after.keys().filter(|k| !before.contains_key(*k)));
    for name in names {
        let old = before.get(name).map_or(ZERO_OID, String::as_str);
        let new = after.get(name).map_or(ZERO_OID, String::as_str);
        if old == new {
            continue;
        }
        let is_ancestor =
            old != ZERO_OID && new != ZERO_OID && is_ancestor(repo_path, old, new, deadline).await;
        updates.push(RefUpdate {
            ref_name: name.clone(),
            kind: UpdateKind::classify(old, new, is_ancestor),
            old_oid: old.to_string(),
            new_oid: new.to_string(),
        });
    }
    updates
}

/// `git merge-base --is-ancestor` by `deadline`; anything but a yes in time
/// is a no, which can only make the decision stricter.
async fn is_ancestor(
    repo_path: &Path,
    old: &str,
    new: &str,
    deadline: tokio::time::Instant,
) -> bool {
    let mut cmd = Command::new("git");
    cmd.args(["merge-base", "--is-ancestor", old, new])
        .current_dir(repo_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    super::transport::harden_git_env(&mut cmd);
    // On timeout the dropped child is killed (`kill_on_drop`).
    matches!(
        tokio::time::timeout_at(deadline, cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

/// Write the cache under `serving_write`, conditioned on `seen`; its new
/// ETag, or `None` when it was not written. Losing the race is benign: the
/// only other writers are later lands and loads advancing it to the row.
pub(super) async fn write_cache(
    serving_write: &buzz_deletion::ServingWriteGuard,
    store: &GitStore,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
    seen: Option<&ETag>,
    digest: &str,
) -> Option<ETag> {
    let pointer = pointer_key(tenant.community(), &repo.owner, &repo.name);
    let precond = seen.map_or(Precond::IfNoneMatchStar, |e| Precond::IfMatch(e.clone()));
    let put = store.put_pointer(&pointer, digest.as_bytes(), precond);
    match serving_write.protect(put).await {
        Ok(Ok(CasOutcome::Won(etag))) => Some(etag),
        Ok(Ok(CasOutcome::LostRace)) => {
            warn!(repo = %repo, "git land: cache moved; leaving it to its writer");
            None
        }
        Ok(Err(e)) => {
            warn!(repo = %repo, error = %e, "git land: cache write failed");
            None
        }
        Err(e) => {
            warn!(repo = %repo, error = %e, "git land: serving lease lost; cache write unconfirmed");
            None
        }
    }
}

/// How many manifests a cache may trail the row by, or legacy pushes lead
/// it by, and still be followed. Past it, writes refuse with 409, so a
/// write's load advances a cache this far behind before building on it.
pub(super) const CHAIN_HOPS: usize = 32;

/// The committed state a write builds on: the row's manifest, and the cache
/// ETag the land's cache write is conditioned on. A cache that trails the
/// row is left for that write, which runs under the serving lease, unless
/// it is [`CHAIN_HOPS`] behind: one more lost cache write would strand the
/// repository, so it is advanced to the row first ([`advance`]). `None`
/// for a repository with no state yet.
pub(super) async fn committed_for_write(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
) -> Result<Option<(Option<ETag>, String, Manifest)>, Response> {
    let store = &state.git_store;
    let cache = load_pointer(store, tenant, &repo.owner, &repo.name)
        .await
        .map_err(|e| hydrate_failed(repo, e))?;
    let Some(row) = row_manifest(state, tenant, repo, cache.as_ref(), true).await? else {
        return Ok(cache.map(|(etag, digest, manifest)| (Some(etag), digest, manifest)));
    };
    if cache.as_ref().is_some_and(|(_, digest, _)| *digest == row) {
        return Ok(cache.map(|(etag, digest, manifest)| (Some(etag), digest, manifest)));
    }
    let manifest = read_manifest(store, repo, &row).await?;
    if let Some(behind) = trails(store, repo, &manifest, cache.as_ref()).await? {
        let etag = cache.map(|(etag, _, _)| etag);
        let etag = if behind == CHAIN_HOPS {
            Some(advance(state, tenant, repo, etag.as_ref(), &row).await?)
        } else {
            etag
        };
        return Ok(Some((etag, row, manifest)));
    }
    if adopted(state, tenant, repo, &row, cache.as_ref()).await? {
        return Ok(cache.map(|(etag, digest, manifest)| (Some(etag), digest, manifest)));
    }
    error!(repo = %repo, committed = %row, cache = ?cache.as_ref().map(|c| &c.1), "git: object-store pointer was written outside the land");
    Err((
        StatusCode::CONFLICT,
        "repository state was changed outside this relay's commit point; writes are refused until an operator reconciles it",
    )
        .into_response())
}

/// The committed manifest a read serves, and its digest: the row's, else
/// the cache's.
pub(super) async fn committed_for_read(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
) -> Result<Option<(String, Manifest)>, Response> {
    let store = &state.git_store;
    let cache = load_pointer(store, tenant, &repo.owner, &repo.name)
        .await
        .map_err(|e| hydrate_failed(repo, e))?;
    let Some(row) = row_manifest(state, tenant, repo, cache.as_ref(), false).await? else {
        return Ok(cache.map(|(_, digest, manifest)| (digest, manifest)));
    };
    if let Some((_, digest, manifest)) = cache.as_ref().filter(|(_, digest, _)| *digest == row) {
        return Ok(Some((digest.clone(), manifest.clone())));
    }
    // Only adoption can serve the cache instead of the row, so a read walks
    // from the cache alone: a cache the row descends from can't descend from
    // the row, and the row stays readable when its ancestors are not.
    match adopted(state, tenant, repo, &row, cache.as_ref()).await {
        Ok(true) => return Ok(cache.map(|(_, digest, manifest)| (digest, manifest))),
        Ok(false) => {}
        Err(_) => warn!(repo = %repo, "git: adoption check failed; serving the committed row"),
    }
    let manifest = read_manifest(store, repo, &row).await?;
    Ok(Some((row, manifest)))
}

/// Move the cache at `seen` (absent if `None`) to `row` under a serving
/// lease of its own; its new ETag. Refuses while the repository can still
/// recover: the cache is left within the bound for the next load to retry.
async fn advance(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
    seen: Option<&ETag>,
    row: &str,
) -> Result<ETag, Response> {
    let serving_write =
        buzz_deletion::acquire_serving_write(&state.db, tenant.community(), "git_cache")
            .await
            .map_err(|_| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "community writes are fenced",
                )
                    .into_response()
            })?;
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_git_cache_advance(tenant.community()).await;
    let advanced = write_cache(&serving_write, &state.git_store, tenant, repo, seen, row).await;
    if let Err(e) = serving_write.finish().await {
        warn!(repo = %repo, error = %e, "git: failed to release the cache advance's serving lease");
    }
    advanced.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "repository cache could not be advanced; retry",
        )
            .into_response()
    })
}

/// Before governance first applies to `repo`, adopt any legacy chain built
/// on its row, as a load would while it is still ungoverned: once governed,
/// adoption is refused and that chain would strand every later write. A
/// reservation without a committed manifest is initialized only if its
/// pointer exists. The pin commits during the sweep and survives a later
/// refusal of the governance command. A cache at or trailing the row, or
/// already stranded (a fork, a longer chain), is left as it is. Errors refuse
/// the governance write.
pub(crate) async fn adopt_before_governing(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
) -> Result<(), Response> {
    let cache = load_pointer(&state.git_store, tenant, &repo.owner, &repo.name)
        .await
        .map_err(|e| hydrate_failed(repo, e))?;
    let row = row_manifest(state, tenant, repo, cache.as_ref(), true).await?;
    let Some(row) = row else {
        return Ok(());
    };
    if cache.as_ref().is_some_and(|(_, digest, _)| *digest != row) {
        adopted(state, tenant, repo, &row, cache.as_ref()).await?;
    }
    Ok(())
}

/// How many lands `cache` trails the committed `row` by, if it trails. A
/// cache holding no state (absent, or exactly the announce-time seed, which
/// can win its race with a first push's cache write) trails by the row's
/// depth: a delayed cache write conditioned on it can still land any of the
/// row's ancestors. Else its distance as an ancestor of the row within
/// [`CHAIN_HOPS`] (lands whose cache writes were lost).
async fn trails(
    store: &GitStore,
    repo: &RepoCoordinate,
    row: &Manifest,
    cache: Option<&(ETag, String, Manifest)>,
) -> Result<Option<usize>, Response> {
    match cache {
        None => depth(store, repo, row).await.map(Some),
        Some((_, _, cached)) if cached.is_seed() => depth(store, repo, row).await.map(Some),
        Some((_, digest, _)) => descends(store, repo, row, digest).await,
    }
}

/// How many parents `from` has, up to [`CHAIN_HOPS`].
async fn depth(
    store: &GitStore,
    repo: &RepoCoordinate,
    from: &Manifest,
) -> Result<usize, Response> {
    let mut parent = from.parent.clone();
    for hop in 0..CHAIN_HOPS {
        let Some(digest) = parent else {
            return Ok(hop);
        };
        parent = read_manifest(store, repo, &digest).await?.parent;
    }
    Ok(CHAIN_HOPS)
}

/// Which of `from`'s first [`CHAIN_HOPS`] parents `ancestor` is, if any.
async fn descends(
    store: &GitStore,
    repo: &RepoCoordinate,
    from: &Manifest,
    ancestor: &str,
) -> Result<Option<usize>, Response> {
    let mut parent = from.parent.clone();
    for hop in 1..=CHAIN_HOPS {
        match parent {
            None => return Ok(None),
            Some(digest) if digest == ancestor => return Ok(Some(hop)),
            Some(digest) => parent = read_manifest(store, repo, &digest).await?.parent,
        }
    }
    Ok(None)
}

/// Whether the row now holds `cache`: manifests a relay that predates
/// governed lands published outside the land on top of `row`, within
/// [`CHAIN_HOPS`], adopted because the repository is ungoverned.
async fn adopted(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
    row: &str,
    cache: Option<&(ETag, String, Manifest)>,
) -> Result<bool, Response> {
    let Some((_, digest, manifest)) = cache else {
        return Ok(false);
    };
    if descends(&state.git_store, repo, manifest, row)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    let adopted = state
        .db
        .git_repo_adopt(tenant.community(), repo, row, digest)
        .await
        .map_err(unavailable)?;
    if adopted {
        warn!(repo = %repo, from = %row, to = %digest, parent = ?manifest.parent, "git: adopted an ungoverned push published outside the land");
    }
    Ok(adopted)
}

/// The row's manifest, seeding a row that has none from the cache.
async fn row_manifest(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
    cache: Option<&(ETag, String, Manifest)>,
    pin: bool,
) -> Result<Option<String>, Response> {
    let community = tenant.community();
    let row = state
        .db
        .git_repo_manifest(community, repo)
        .await
        .map_err(unavailable)?;
    match (row, cache) {
        (Some(row), _) => Ok(Some(row)),
        (None, None) => Ok(None),
        (None, Some((_, digest, manifest))) => state
            .db
            .git_repo_bootstrap_manifest(community, repo, digest, manifest.is_seed(), pin)
            .await
            .map_err(unavailable)?
            .map(Some)
            .ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "repository has no committed manifest for this pointer",
                )
                    .into_response()
            }),
    }
}

async fn read_manifest(
    store: &GitStore,
    repo: &RepoCoordinate,
    digest: &str,
) -> Result<Manifest, Response> {
    let read = async {
        let key = format!("manifests/{digest}");
        let bytes = get_verified_limited(store, &key, digest, MAX_MANIFEST_BYTES).await?;
        let manifest = Manifest::from_bytes(&bytes)?;
        manifest.validate()?;
        Ok::<_, HydrateError>(manifest)
    };
    read.await.map_err(|e| hydrate_failed(repo, e))
}

fn hydrate_failed(repo: &RepoCoordinate, e: HydrateError) -> Response {
    super::transport::hydrate_error_to_response(&repo.owner, &repo.name, e)
}

/// Record a pre-publication refusal before returning the per-ref denials.
pub(super) async fn record_scan_refusal(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
    actor: &[u8],
    updates: &[RefUpdate],
    denials: &[Denial],
) {
    let entry = buzz_audit::NewAuditEntry {
        community_id: tenant.community(),
        action: buzz_audit::AuditAction::GitRefused,
        actor_pubkey: Some(actor.to_vec()),
        object_id: Some(repo.to_string()),
        detail: json!({
            "kind": "push",
            "stage": "scan",
            "updates": updates.iter().map(|u| json!({
                "ref": u.ref_name, "old": u.old_oid, "new": u.new_oid, "kind": format!("{:?}", u.kind),
            })).collect::<Vec<_>>(),
            "reasons": denials.iter().map(|d| json!({"ref": d.ref_name, "reason": d.reason})).collect::<Vec<_>>(),
        }),
    };
    let written = async {
        let mut tx = state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
            .await?;
        buzz_audit::AuditService::log_in_transaction(&mut tx, entry).await?;
        tx.commit().await?;
        Ok::<_, buzz_audit::AuditError>(())
    };
    if let Err(e) = written.await {
        error!(%repo, error = %e, "git push: refusal receipt failed");
    }
}

pub(super) fn superseded() -> Response {
    (
        StatusCode::CONFLICT,
        "push superseded by a concurrent writer; pull and retry",
    )
        .into_response()
}

/// The response the request door gives a presented, expired assertion.
pub(super) fn expired() -> Response {
    crate::nip_fi_core::http_denial(buzz_auth::DenialClass::EvidenceRejected)
}

fn unavailable(e: buzz_db::DbError) -> Response {
    error!(error = %e, "git land: database unavailable");
    (StatusCode::SERVICE_UNAVAILABLE, "authorization unavailable").into_response()
}

/// A COMMIT that returned an error may still have committed: its
/// acknowledgement can be lost after the database made it durable. The
/// client gets the uncertainty appropriate to the transaction's verdict.
fn outcome_unknown(e: buzz_db::DbError, verdict: &Verdict) -> Response {
    let detail = match verdict {
        Verdict::Landed => "outcome unknown: the change may have landed; fetch to check",
        Verdict::Refused(_) | Verdict::Superseded | Verdict::Expired => {
            "the change did not land; its receipt may have been recorded"
        }
    };
    error!(error = %e, ?verdict, "git land: COMMIT failed");
    (StatusCode::SERVICE_UNAVAILABLE, detail).into_response()
}

fn internal() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "git backend error").into_response()
}

/// The land's conformance trace (`buzz_conformance::git_land`). Steps are
/// built only when the tracer observes them.
struct Trace<'a> {
    tracer: &'a std::sync::Arc<dyn LandTracer>,
    push: trace_id::Push,
    operation: &'static str,
    /// Every ref the change publishes, the tip it replaces and the tip it
    /// publishes there.
    refs: Vec<(String, String, String)>,
    community: String,
    repo: String,
    actor: String,
    /// The change moves only `HEAD`, so `refs` is that pseudo-ref.
    refs_are_head: bool,
    /// Each ref decided, its verdict and whether its signature facts
    /// were read.
    decided: std::cell::RefCell<Vec<(String, trace::LandVerdict, bool)>>,
}

mod trace_id {
    /// The push's opaque id: the manifest it installs.
    pub(super) type Push = buzz_conformance::OpaqueId;
}

impl<'a> Trace<'a> {
    fn new(
        tracer: &'a std::sync::Arc<dyn LandTracer>,
        change: &Change<'_>,
        community: buzz_core::CommunityId,
    ) -> Self {
        let refs = if change.updates.is_empty() {
            let seen = change.seen.unwrap_or_default().to_string();
            vec![("HEAD".to_string(), seen, change.new.to_string())]
        } else {
            change
                .updates
                .iter()
                .map(|u| (u.ref_name.clone(), u.old_oid.clone(), u.new_oid.clone()))
                .collect()
        };
        Self {
            tracer,
            push: buzz_conformance::OpaqueId(change.new.to_string()),
            operation: change.kind,
            refs,
            community: community.as_uuid().to_string(),
            repo: change.repo.to_string(),
            actor: hex::encode(change.actor),
            refs_are_head: change.updates.is_empty(),
            decided: Default::default(),
        }
    }

    fn record(&self, action: LandAction) {
        self.tracer.record(LandStep::new(action));
    }

    fn observed(&self) -> bool {
        self.tracer.enabled()
    }

    fn decide(
        &self,
        denials: &[Denial],
        read_version: u64,
        valid_until: Option<chrono::DateTime<chrono::Utc>>,
        counted: &BTreeMap<String, Counted>,
        checks: Option<&CheckInputs>,
        authority: trace::Authority,
    ) {
        if !self.tracer.enabled() {
            return;
        }
        for (git_ref, base, tip) in &self.refs {
            let verdict = if denials.iter().any(|d| &d.ref_name == git_ref) {
                trace::LandVerdict::Deny
            } else if denials.is_empty() {
                trace::LandVerdict::Allow
            } else {
                // The push lands whole or not at all.
                trace::LandVerdict::Deny
            };
            let c = counted.get(git_ref);
            let facts = c.and_then(|c| c.signatures.as_ref());
            // An observed decision always carries its trace facts; without
            // them the decision reads as unavailable rather than panicking.
            debug_assert!(
                facts.is_none_or(|f| f.trace.is_some()),
                "an observed decision traces its facts"
            );
            let signatures = match facts {
                Some(facts) => facts
                    .trace
                    .as_ref()
                    .map(|trace| signature_decision(trace, facts.status)),
                // A default-branch change brings no commits and has no rules.
                None => self.refs_are_head.then(|| (BTreeMap::new(), head_read())),
            };
            self.decided
                .borrow_mut()
                .push((git_ref.clone(), verdict, signatures.is_some()));
            let (evidence, counted_checks) = c.map_or_else(Default::default, |c| {
                (opaque(&c.evidence), opaque(&c.checks))
            });
            let signatures = match signatures {
                Some((commits, decision)) => {
                    self.record(LandAction::CommitsVerified {
                        push: self.push.clone(),
                        git_ref: git_ref.clone(),
                        commits,
                    });
                    decision
                }
                None => trace::SignatureDecision::Unavailable,
            };
            self.record(LandAction::Decide {
                push: self.push.clone(),
                repo: buzz_conformance::OpaqueId(self.repo.clone()),
                git_ref: git_ref.clone(),
                new_tip: buzz_conformance::OpaqueId(tip.clone()),
                actor: buzz_conformance::ActorLabel(self.actor.clone()),
                read_version,
                authority,
                command: match self.operation {
                    "default_branch" => trace::Command::Settings,
                    "push" => c
                        .and_then(|c| c.command)
                        .unwrap_or(trace::Command::Unavailable),
                    _ => trace::Command::Unavailable,
                },
                verdict,
                valid_until: valid_until.and_then(|t| u64::try_from(t.timestamp_millis()).ok()),
                evidence,
                counted_checks,
                checks: match checks {
                    None => trace::Checks::Unavailable,
                    Some(inputs) => self.check_inputs(inputs, git_ref, base, tip),
                },
                signatures,
            });
        }
    }

    /// The check inputs `git_ref`'s decision read, as the trace states them.
    fn check_inputs(
        &self,
        inputs: &CheckInputs,
        git_ref: &str,
        base: &str,
        tip: &str,
    ) -> trace::Checks {
        let requirements = inputs
            .requirements
            .get(git_ref)
            .into_iter()
            .flatten()
            .map(|(check, context, producers)| trace::CheckRequirement {
                check: check.clone(),
                context: check_context(*context),
                producers: producers
                    .iter()
                    .cloned()
                    .map(buzz_conformance::ActorLabel)
                    .collect(),
            })
            .collect();
        let statements = inputs
            .statements
            .iter()
            .filter(|row| row.evidence.head == tip || row.evidence.merge.as_deref() == Some(tip))
            .filter_map(|row| {
                u64::try_from(row.seq)
                    .ok()
                    .and_then(|seq| check_statement(seq, row))
            })
            .collect();
        trace::Checks::Read {
            community: buzz_conformance::OpaqueId(self.community.clone()),
            base: buzz_conformance::OpaqueId(base.to_string()),
            requirements,
            statements,
        }
    }

    fn land(&self, swapped: Option<&git_land::Swapped>) {
        if !self.tracer.enabled() {
            return;
        }
        let refs = self
            .refs
            .iter()
            .map(|(r, _, t)| (r.clone(), buzz_conformance::OpaqueId(t.clone())))
            .collect();
        self.record(match swapped {
            Some(s) => LandAction::Land {
                push: self.push.clone(),
                refs,
                cas_version: s.version,
                swapped_at: u64::try_from(s.swapped_at.timestamp_millis()).unwrap_or(0),
                cas: trace::CasOutcome::Won,
            },
            None => LandAction::Land {
                push: self.push.clone(),
                refs,
                cas_version: 0,
                swapped_at: 0,
                cas: trace::CasOutcome::Lost,
            },
        });
    }

    /// Recorded after commit, from the committed receipt's own `counted`,
    /// never from what the decision held: a receipt exists only once it is
    /// durable, and says only what it stores.
    fn receipts(&self, detail: &serde_json::Value) {
        if !self.tracer.enabled() {
            return;
        }
        for (git_ref, verdict, read) in self.decided.borrow().iter() {
            let counted = &detail["counted"][git_ref];
            let ids = |field: &str| -> std::collections::BTreeSet<String> {
                counted[field]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            };
            self.record(LandAction::Receipt {
                push: self.push.clone(),
                git_ref: git_ref.clone(),
                verdict: *verdict,
                evidence: opaque(&ids("evidence")),
                checks: opaque(&ids("checks")),
                signers: ids("signers")
                    .into_iter()
                    .map(buzz_conformance::ActorLabel)
                    .collect(),
                // Written only when false; facts never read prove nothing.
                signatures_complete: *read
                    && counted["signatures_complete"].as_bool() != Some(false),
            });
        }
    }
}

/// One ref's signature facts as the trace's verification map and decision.
fn signature_decision(
    facts: &super::gate::SignatureTrace,
    status: buzz_git_gate::Signatures,
) -> (
    BTreeMap<buzz_conformance::OpaqueId, trace::CommitVerification>,
    trace::SignatureDecision,
) {
    use buzz_conformance::{ActorLabel, OpaqueId};
    let commits = facts
        .read
        .commits
        .iter()
        .map(|(oid, outcome)| {
            let verification = match outcome {
                super::signers::Outcome::Unreadable | super::signers::Outcome::TooLarge => {
                    trace::CommitVerification::Unreadable
                }
                super::signers::Outcome::Unverified => trace::CommitVerification::Unverified,
                super::signers::Outcome::Verified(key) => trace::CommitVerification::Verified {
                    signer: ActorLabel(key.clone()),
                },
            };
            (OpaqueId(oid.clone()), verification)
        })
        .collect();
    // What the ref gained comes from the walk, not from what was read, so
    // a commit the read dropped shows as unverified coverage.
    let decision = trace::SignatureDecision::Read {
        introduced: facts
            .walked
            .iter()
            .flatten()
            .map(|oid| OpaqueId(oid.clone()))
            .collect(),
        walk_complete: facts.walked.is_some(),
        requires_signed: facts.requires_signed,
        status: match status {
            buzz_git_gate::Signatures::AllSigned => trace::SignatureStatus::AllSigned,
            buzz_git_gate::Signatures::SomeUnsigned => trace::SignatureStatus::Unsigned,
            buzz_git_gate::Signatures::Incomplete => trace::SignatureStatus::Incomplete,
        },
        signers: facts.principals.iter().cloned().map(ActorLabel).collect(),
        approval_actors: facts
            .approval_actors
            .iter()
            .map(|(seq, actor)| (OpaqueId(seq.clone()), ActorLabel(actor.clone())))
            .collect(),
        owners: facts
            .owners
            .iter()
            .map(|(key, owner)| {
                let owner = match owner {
                    Some(owner) => trace::RecordedOwner::Owned {
                        owner: ActorLabel(owner.clone()),
                    },
                    None => trace::RecordedOwner::Unowned,
                };
                (ActorLabel(key.clone()), owner)
            })
            .collect(),
    };
    (commits, decision)
}

/// The metadata pseudo-ref `HEAD`: an empty, complete read with no rules.
fn head_read() -> trace::SignatureDecision {
    trace::SignatureDecision::Read {
        introduced: Default::default(),
        walk_complete: true,
        requires_signed: false,
        status: trace::SignatureStatus::AllSigned,
        signers: Default::default(),
        approval_actors: Default::default(),
        owners: Default::default(),
    }
}

fn check_context(c: buzz_core::governance::CheckContext) -> trace::CheckContext {
    use buzz_core::governance::CheckContext as C;
    match c {
        C::Commit => trace::CheckContext::Commit,
        C::Target => trace::CheckContext::Target,
        C::Merge => trace::CheckContext::Merge,
    }
}

/// A stored check row as the trace states it; `None` for an approval.
pub(crate) fn check_statement(
    seq: u64,
    row: &buzz_db::git_evidence::EvidenceRow,
) -> Option<trace::CheckStatement> {
    use buzz_core::governance::{CheckStatus, EvidenceBody};
    let e = &row.evidence;
    let (check, run, status) = match &e.body {
        EvidenceBody::Approval { .. } => return None,
        EvidenceBody::Check { name, passed } => (
            name,
            trace::CheckRun::Legacy,
            if *passed {
                CheckStatus::Passed
            } else {
                CheckStatus::Failed
            },
        ),
        EvidenceBody::CheckRun { name, run, status } => {
            (name, trace::CheckRun::Signed { run: *run }, *status)
        }
    };
    let id = |s: &str| buzz_conformance::OpaqueId(s.to_string());
    Some(trace::CheckStatement {
        seq,
        producer: buzz_conformance::ActorLabel(row.actor.clone()),
        check: check.clone(),
        subject: trace::CheckSubject {
            community: id(&e.community.to_string()),
            repo: id(&e.repo),
            git_ref: e.git_ref.clone(),
            head: id(&e.head),
            base: id(&e.base),
            context: check_context(e.context),
            merge_oid: e.merge.as_deref().map(id),
        },
        run,
        status: match status {
            CheckStatus::Pending => trace::CheckStatus::Pending,
            CheckStatus::Passed => trace::CheckStatus::Passed,
            CheckStatus::Failed => trace::CheckStatus::Failed,
        },
    })
}

fn opaque(
    ids: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<buzz_conformance::OpaqueId> {
    ids.iter()
        .cloned()
        .map(buzz_conformance::OpaqueId)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::git_perms::UpdateKind;
    use std::time::Duration;

    async fn git(repo: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.current_dir(repo).args(args);
        super::super::transport::harden_git_env(&mut cmd);
        let out = cmd.output().await.expect("spawn git");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// The land's COMMIT, and only it, answers with the unknown outcome: a
    /// lost acknowledgement cannot be produced in a test, so the source is
    /// pinned (docs/spec/GitPushPath.qnt, FIX_UNKNOWN_ACK).
    #[test]
    fn only_the_commit_answers_that_the_outcome_is_unknown() {
        let source = include_str!("land.rs");
        let code = &source[..source
            .find("#[cfg(test)]\nmod tests")
            .expect("tests module")];
        let start = code.find("pub(super) async fn land(").expect("fn land");
        let land: String = code
            [start..start + code[start..].find("\n}\n").expect("end of fn land")]
            .split_whitespace()
            .collect();
        let commits: Vec<_> = land.match_indices(".commit().await").collect();
        assert_eq!(commits.len(), 1, "the land has one COMMIT");
        assert!(
            land[commits[0].0..]
                .starts_with(".commit().await.map_err(|e|outcome_unknown(e,&verdict))?;"),
            "the COMMIT's error must reflect the decided verdict"
        );
        assert_eq!(
            code.matches("outcome_unknown(").count(),
            2,
            "nothing before the COMMIT claims an unknown outcome"
        );
    }

    // Missing trace facts must trip the observer assertion in debug builds.
    // With assertions off, the decision must report unavailable signatures.
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "an observed decision traces its facts")
    )]
    #[test]
    fn missing_signature_trace_is_unavailable() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<LandAction>>);
        impl LandTracer for Recorder {
            fn record(&self, step: LandStep) {
                self.0.lock().unwrap().push(step.action);
            }
        }
        let recorder = std::sync::Arc::new(Recorder::default());
        let tracer: std::sync::Arc<dyn LandTracer> = recorder.clone();
        let name = "refs/heads/main".to_owned();
        let trace = Trace {
            tracer: &tracer,
            push: buzz_conformance::OpaqueId("push".into()),
            operation: "push",
            refs: vec![(name.clone(), "base".into(), "tip".into())],
            community: "community".into(),
            repo: "repo".into(),
            actor: "actor".into(),
            refs_are_head: false,
            decided: Default::default(),
        };
        let counted = Counted {
            signatures: Some(super::super::gate::SignatureFacts {
                status: buzz_git_gate::Signatures::AllSigned,
                signers: Default::default(),
                trace: None,
            }),
            ..Default::default()
        };
        trace.decide(
            &[],
            1,
            None,
            &BTreeMap::from([(name, counted)]),
            None,
            trace::Authority::Unavailable,
        );
        assert!(matches!(
            recorder.0.lock().unwrap().as_slice(),
            [LandAction::Decide {
                signatures: trace::SignatureDecision::Unavailable,
                ..
            }]
        ));
    }

    #[tokio::test]
    async fn commit_error_distinguishes_a_change_from_its_receipt() {
        for (verdict, expected) in [
            (
                Verdict::Landed,
                "outcome unknown: the change may have landed; fetch to check",
            ),
            (
                Verdict::Refused(Vec::new()),
                "the change did not land; its receipt may have been recorded",
            ),
            (
                Verdict::Superseded,
                "the change did not land; its receipt may have been recorded",
            ),
            (
                Verdict::Expired,
                "the change did not land; its receipt may have been recorded",
            ),
        ] {
            let response =
                outcome_unknown(buzz_db::DbError::InvalidData("commit".into()), &verdict);
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), expected.as_bytes(), "{verdict:?}");
        }
    }

    /// A Git that never answers ends at the deadline, as a no: the update is
    /// classified as the rewrite it might be, never waited on forever.
    #[tokio::test]
    async fn a_stalled_ancestry_check_ends_at_its_deadline_as_a_no() {
        let root = tempfile::TempDir::new().expect("tempdir");
        let repo = root.path();
        git(repo, &["init", "--bare", "--quiet"]).await;
        let tree = git(repo, &["hash-object", "-t", "tree", "-w", "/dev/null"]).await;
        let id = ["-c", "user.name=r", "-c", "user.email=r@example.invalid"];
        let old = git(
            repo,
            &[&id[..], &["commit-tree", &tree, "-m", "old"]].concat(),
        )
        .await;
        let new = git(
            repo,
            &[&id[..], &["commit-tree", &tree, "-p", &old, "-m", "new"]].concat(),
        )
        .await;
        let name = "refs/heads/main".to_string();
        let before = BTreeMap::from([(name.clone(), old)]);
        let after = BTreeMap::from([(name, new)]);
        let soon = || tokio::time::Instant::now() + Duration::from_millis(500);
        let fast = classify(repo, &before, &after, soon()).await;
        assert_eq!(fast[0].kind, UpdateKind::FastForward);

        // Opening a FIFO blocks until a writer comes, and none will.
        let fifo = repo.join("objects/info/alternates");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.expect("spawn mkfifo").success());
        let stalled = tokio::time::timeout(
            Duration::from_secs(10),
            classify(repo, &before, &after, soon()),
        )
        .await
        .expect("the ancestry check ends by its deadline");
        assert_eq!(stalled[0].kind, UpdateKind::NonFastForward);
    }
    /// The trace's gained commits come from the walk, not the read: a
    /// commit the read dropped stays in `introduced`, has no verification,
    /// and replay refuses the decision.
    #[test]
    fn a_walked_commit_the_read_dropped_fails_replay() {
        use super::super::gate::SignatureTrace;
        use super::super::signers::{Outcome, RefSignatures};
        use buzz_conformance::OpaqueId;
        use buzz_git_gate::Signatures;
        let (c1, c2) = ("c1".repeat(20), "c2".repeat(20));
        let key = "aa".repeat(32);
        let facts = |read: Vec<(String, Outcome)>| SignatureTrace {
            walked: Some(vec![c1.clone(), c2.clone()]),
            read: RefSignatures { commits: read },
            requires_signed: true,
            principals: [key.clone()].into(),
            approval_actors: Default::default(),
            owners: std::sync::Arc::new([(key.clone(), None)].into()),
        };
        let replay = |facts: &SignatureTrace, status| {
            let (commits, signatures) = signature_decision(facts, status);
            let push = OpaqueId("p".into());
            let steps = [
                LandAction::CommitsVerified {
                    push: push.clone(),
                    git_ref: "refs/heads/main".into(),
                    commits,
                },
                LandAction::Decide {
                    push: push.clone(),
                    repo: OpaqueId("r".into()),
                    git_ref: "refs/heads/main".into(),
                    new_tip: OpaqueId(c1.clone()),
                    actor: buzz_conformance::ActorLabel("b".into()),
                    read_version: 1,
                    verdict: trace::LandVerdict::Deny,
                    valid_until: None,
                    evidence: Default::default(),
                    counted_checks: Default::default(),
                    checks: trace::Checks::Unavailable,
                    authority: trace::Authority::Unavailable,
                    command: trace::Command::Unavailable,
                    signatures: signatures.clone(),
                },
                LandAction::Receipt {
                    push: OpaqueId("p".into()),
                    git_ref: "refs/heads/main".into(),
                    verdict: trace::LandVerdict::Deny,
                    evidence: Default::default(),
                    checks: Default::default(),
                    signers: [buzz_conformance::ActorLabel(key.clone())].into(),
                    signatures_complete: true,
                },
            ]
            .map(LandStep::new);
            (
                signatures,
                trace::check_land_trace(&steps, &["decide", "receipt"]),
            )
        };
        let both = facts(vec![
            (c1.clone(), Outcome::Verified(key.clone())),
            (c2.clone(), Outcome::Verified(key.clone())),
        ]);
        let ok = replay(&both, Signatures::AllSigned).1;
        assert!(ok.is_ok(), "{ok:?}");

        let dropped = facts(vec![(c1.clone(), Outcome::Verified(key.clone()))]);
        let (signatures, replayed) = replay(&dropped, Signatures::Incomplete);
        let trace::SignatureDecision::Read { introduced, .. } = signatures else {
            panic!("read facts project as Read");
        };
        assert_eq!(
            introduced,
            [OpaqueId(c1.clone()), OpaqueId(c2.clone())].into()
        );
        assert_eq!(
            signature_decision(&dropped, Signatures::Incomplete).0.len(),
            1,
            "only c1 was read"
        );
        let err = replayed.expect_err("replay refuses the uncovered commit");
        assert!(
            err.to_string()
                .contains("verification does not cover the gained commits"),
            "{err}"
        );
    }

    #[test]
    fn routes_preserve_stored_grant_level_under_cap() {
        let at = |h: i64| Some(chrono::DateTime::from_timestamp(h * 3600, 0).unwrap());
        let facts = git_land::KeyFacts {
            key: git_land::Facts {
                banned: false,
                community_member: true,
                channel_role: None,
            },
            owner: Some((
                vec![1u8; 32],
                git_land::Facts {
                    banned: false,
                    community_member: true,
                    channel_role: Some("admin".into()),
                },
            )),
        };

        // Single push grant under a read ceiling keeps stored push grant + guest role.
        let single = [buzz_db::git_grants::Grant {
            level: GrantAction::Push,
            expires_at: at(17),
        }];
        let r = routes(&facts, false, &single, Some(GrantAction::Read));
        assert_eq!(
            r,
            vec![
                Route {
                    grant: None,
                    role: None,
                    valid_until: None,
                },
                Route {
                    grant: Some(MemberRole::Member),
                    role: Some(MemberRole::Guest),
                    valid_until: at(17),
                },
            ]
        );

        // Equivalent credited routes collapse to one route with the longest
        // eligible deadline and its source grant.
        let both = [
            buzz_db::git_grants::Grant {
                level: GrantAction::Manage,
                expires_at: at(12),
            },
            buzz_db::git_grants::Grant {
                level: GrantAction::Push,
                expires_at: at(17),
            },
        ];
        let r = routes(&facts, false, &both, Some(GrantAction::Push));
        assert_eq!(
            r,
            vec![
                Route {
                    grant: None,
                    role: None,
                    valid_until: None,
                },
                Route {
                    grant: Some(MemberRole::Guest),
                    role: Some(MemberRole::Guest),
                    valid_until: at(17),
                },
                Route {
                    grant: Some(MemberRole::Member),
                    role: Some(MemberRole::Member),
                    valid_until: at(17),
                },
            ]
        );

        // Under a read cap, a longer read grant beats a shorter push grant on
        // the collapsed guest route.
        let longer_read = [
            buzz_db::git_grants::Grant {
                level: GrantAction::Read,
                expires_at: at(20),
            },
            buzz_db::git_grants::Grant {
                level: GrantAction::Push,
                expires_at: at(17),
            },
        ];
        let r = routes(&facts, false, &longer_read, Some(GrantAction::Read));
        assert_eq!(
            r,
            vec![
                Route {
                    grant: None,
                    role: None,
                    valid_until: None,
                },
                Route {
                    grant: Some(MemberRole::Guest),
                    role: Some(MemberRole::Guest),
                    valid_until: at(20),
                },
            ]
        );
    }

    #[test]
    fn routes_keep_weakest_role_for_unexpiring_grants_without_floor() {
        let facts = git_land::KeyFacts {
            key: git_land::Facts {
                banned: false,
                community_member: true,
                channel_role: None,
            },
            owner: Some((
                vec![1u8; 32],
                git_land::Facts {
                    banned: false,
                    community_member: true,
                    channel_role: Some("admin".into()),
                },
            )),
        };
        let both = [
            buzz_db::git_grants::Grant {
                level: GrantAction::Push,
                expires_at: None,
            },
            buzz_db::git_grants::Grant {
                level: GrantAction::Manage,
                expires_at: None,
            },
        ];
        let r = routes(&facts, false, &both, None);
        assert_eq!(
            r,
            vec![
                Route {
                    grant: None,
                    role: None,
                    valid_until: None,
                },
                Route {
                    grant: Some(MemberRole::Guest),
                    role: Some(MemberRole::Guest),
                    valid_until: None,
                },
                Route {
                    grant: Some(MemberRole::Member),
                    role: Some(MemberRole::Member),
                    valid_until: None,
                },
                Route {
                    grant: Some(MemberRole::Admin),
                    role: Some(MemberRole::Admin),
                    valid_until: None,
                },
            ],
            "uncapped unexpiring push + manage grants must preserve the weakest-first Member route"
        );
    }
}
