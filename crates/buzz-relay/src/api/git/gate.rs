//! The governed decision at the land: `buzz_git_gate::decide` over inputs
//! resolved from the governance heads and evidence, read in the land's own
//! transaction after `hold()`.
//!
//! ```text
//!   floor, trusted, labels:<repo>, rules:<repo>  ─┐
//!   evidence (approvals, checks) for the new tips ─┼─► intern ─► Input ─► decide
//!   pusher's and approvers' facts, read now       ─┘
//! ```
//!
//! The announcement's `buzz-protect` rules are not translated: the caller
//! still evaluates them with the existing evaluator, and a push lands only
//! if both allow it. Anything the gate has no input for is mapped to a
//! requirement that denies, never dropped.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use buzz_core::git_perms::{Denial, RefPattern, RefUpdate, UpdateKind};
use buzz_core::governance::{
    effective_labels, Body, CheckContext, CheckStatus, Document, DocumentId, EvidenceBody,
    GrantAction, LabelDefinition, RepoCoordinate, Requirement, Rule as DocRule,
};
use buzz_db::git_evidence::{EvidenceRow, WantedCheck};
use buzz_db::git_land;
use buzz_db::{CommunityTx, DbError};
use buzz_git_gate as gate;

use super::land::Authority;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// Why a push whose scan was not clean is refused.
pub(super) const SECRET_DETECTED: &str = "the push brings a detected secret";
pub(super) const SCAN_INCOMPLETE: &str = "the secret scan did not complete";

/// A value and the governance head it came from (`None`: no head).
#[derive(Debug, Clone)]
pub(crate) struct Sourced<T> {
    pub value: T,
    pub head: Option<nostr::EventId>,
}

/// Governance in force for one repository.
#[derive(Debug, Clone)]
pub(crate) struct Policy {
    /// The floor's rules and protected-label schema.
    pub floor: Sourced<(Vec<DocRule>, BTreeMap<String, LabelDefinition>)>,
    /// Trusted check names and their producer keys.
    pub trusted: Sourced<BTreeMap<String, BTreeSet<String>>>,
    /// The repo's protected labels; without a head, the floor's defaults.
    pub labels: Sourced<BTreeMap<String, String>>,
    /// The repo's own rules.
    pub rules: Sourced<Vec<DocRule>>,
}

/// Read the governance in force for `repo`. Call after `hold()`. A head that
/// does not parse is an error, never an empty document.
pub(crate) async fn read_policy(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
) -> Result<Policy, DbError> {
    let floor = match head(tx, &DocumentId::Floor).await? {
        Some((Body::Floor { rules, labels, .. }, id)) => Sourced {
            value: (rules, labels),
            head: Some(id),
        },
        _ => Sourced {
            value: Default::default(),
            head: None,
        },
    };
    let trusted = match head(tx, &DocumentId::Trusted).await? {
        Some((Body::Trusted { checks }, id)) => Sourced {
            value: checks,
            head: Some(id),
        },
        _ => Sourced {
            value: Default::default(),
            head: None,
        },
    };
    let labels = match head(tx, &DocumentId::Labels(repo.clone())).await? {
        Some((Body::Labels { values }, id)) => Sourced {
            value: values,
            head: Some(id),
        },
        // No head: the floor's defaults apply. No labels at all would make
        // every label-scoped floor rule inapplicable, which fails open.
        _ => Sourced {
            value: effective_labels(&floor.value.1, None),
            head: None,
        },
    };
    let rules = match head(tx, &DocumentId::Rules(repo.clone())).await? {
        Some((Body::Rules { rules }, id)) => Sourced {
            value: rules,
            head: Some(id),
        },
        _ => Sourced {
            value: Vec::new(),
            head: None,
        },
    };
    Ok(Policy {
        floor,
        trusted,
        labels,
        rules,
    })
}

async fn head(
    tx: &mut CommunityTx,
    id: &DocumentId,
) -> Result<Option<(Body, nostr::EventId)>, DbError> {
    let Some(event) = buzz_db::governance::head(tx, id).await? else {
        return Ok(None);
    };
    let doc = Document::parse(&event.content, id)
        .map_err(|e| DbError::InvalidData(format!("unavailable: governance head {id}: {e}")))?;
    Ok(Some((doc.body, event.id)))
}

/// What one ref's decision relied on, as audit sequence numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Counted {
    /// The operation judged for this ref, projected from the gate input.
    pub command: Option<buzz_conformance::git_land::Command>,
    /// Approvals that fill a human slot for this ref change.
    pub evidence: BTreeSet<String>,
    /// The passed statements of current runs its check rules rely on.
    pub checks: BTreeSet<String>,
}

/// What check evaluation read for a push: each ref's effective check
/// requirements, and every check row the land read.
#[derive(Debug, Clone, Default)]
pub(super) struct CheckInputs {
    pub requirements: BTreeMap<String, Vec<(String, CheckContext, BTreeSet<String>)>>,
    pub statements: Vec<EvidenceRow>,
}

/// The governed verdict for a push, with what each ref relied on.
pub(super) struct Decision {
    pub verdict: Result<(), Vec<Denial>>,
    pub counted: BTreeMap<String, Counted>,
    /// What check evaluation read, for the trace.
    pub checks: CheckInputs,
    /// The governance heads in force (`None`: the change consults none).
    pub heads: Option<Heads>,
}

/// The governance documents a decision read, by head id (`None`: no head).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Heads {
    pub floor: Option<nostr::EventId>,
    pub trusted: Option<nostr::EventId>,
    pub labels: Option<nostr::EventId>,
    pub rules: Option<nostr::EventId>,
}

/// A push's verdict: the repository's legacy protections AND governance.
/// Legacy rules stay in their own evaluator so `require-patch`, owner-only
/// pushes and tag defaults are exactly what they were.
#[allow(clippy::result_large_err)] // The land's closures return its Axum response.
#[allow(clippy::too_many_arguments)]
pub(super) async fn push(
    tx: &mut CommunityTx,
    authority: &Authority,
    repo: &RepoCoordinate,
    actor: &[u8],
    updates: &[RefUpdate],
    brought: Option<&[Vec<String>]>,
    scan: gate::Scan,
    attested: bool,
    trace_checks: bool,
) -> Result<Decision, axum::response::Response> {
    let legacy = match authority.role {
        Some(role) => buzz_core::git_perms::evaluate_push(updates, role, &authority.rules),
        None => Err(updates
            .iter()
            .map(|u| Denial {
                ref_name: u.ref_name.clone(),
                reason: super::authority::NOT_A_MEMBER.into(),
            })
            .collect()),
    };
    let governed = decide(
        tx,
        authority,
        repo,
        actor,
        updates,
        brought,
        scan,
        authority.open,
        attested,
        trace_checks,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "git land: governance unavailable");
        axum::response::IntoResponse::into_response((
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "authorization unavailable",
        ))
    })?;
    let verdict = match (legacy, governed.verdict) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(a), Ok(())) | (Ok(()), Err(a)) => Err(a),
        (Err(mut a), Err(b)) => {
            a.extend(b);
            Err(a)
        }
    };
    Ok(Decision {
        verdict,
        counted: governed.counted,
        checks: governed.checks,
        heads: governed.heads,
    })
}

/// The rules in force for `update`'s ref: the floor's for the repo's labels,
/// then the repo's own.
fn rules_for<'a>(policy: &'a Policy, update: &'a RefUpdate) -> impl Iterator<Item = &'a DocRule> {
    policy
        .floor
        .value
        .0
        .iter()
        .filter(|r| {
            r.labels
                .iter()
                .all(|(k, v)| policy.labels.value.get(k) == Some(v))
        })
        .chain(&policy.rules.value)
        .filter(|r| {
            r.refs
                .iter()
                .filter_map(|p| RefPattern::parse(p).ok())
                .any(|p| p.matches(&update.ref_name))
        })
}

/// Each check `update`'s rules require, with the keys whose results count:
/// the trusted keys for the name, narrowed to the rule's pin. A check with
/// none stays required, and is unmet.
fn required_checks<'a>(policy: &'a Policy, update: &'a RefUpdate) -> Vec<WantedCheck<'a>> {
    let mut checks: Vec<_> = rules_for(policy, update)
        .flat_map(|r| &r.require)
        .filter_map(|requirement| match requirement {
            Requirement::Check {
                name,
                context,
                producer,
            } => Some(WantedCheck {
                name,
                context: *context,
                producers: policy
                    .trusted
                    .value
                    .get(name)
                    .into_iter()
                    .flatten()
                    .filter(|k| producer.as_ref().is_none_or(|p| p == *k))
                    .map(String::as_str)
                    .collect(),
            }),
            _ => None,
        })
        .collect();
    checks.sort();
    checks.dedup();
    checks
}

fn evidence_subject<'a>(
    policy: &'a Policy,
    update: &'a RefUpdate,
) -> Option<buzz_db::git_evidence::DecisionSubject<'a>> {
    if update.new_oid == ZERO_OID {
        return None;
    }
    let reviews = rules_for(policy, update)
        .flat_map(|r| &r.require)
        .any(|r| matches!(r, Requirement::Review { .. }));
    let checks: Vec<_> = required_checks(policy, update)
        .into_iter()
        .filter(|c| !c.producers.is_empty())
        .collect();
    (reviews || !checks.is_empty()).then_some(buzz_db::git_evidence::DecisionSubject {
        head: &update.new_oid,
        base: &update.old_oid,
        git_ref: &update.ref_name,
        reviews,
        checks,
    })
}

/// Decide `updates` by `actor` under the governance read in `tx`.
/// `scan` is the secret scan of what the push brings (`super::scan`);
/// `open` is whether the community admits non-members; `attested` is whether
/// the community enforces NIP-FI, so a human slot needs a verified person.
#[allow(clippy::too_many_arguments)]
pub(super) async fn decide(
    tx: &mut CommunityTx,
    authority: &Authority,
    repo: &RepoCoordinate,
    actor: &[u8],
    updates: &[RefUpdate],
    brought: Option<&[Vec<String>]>,
    scan: gate::Scan,
    open: bool,
    attested: bool,
    trace_checks: bool,
) -> Result<Decision, DbError> {
    let policy = read_policy(tx, repo).await?;
    let subjects: Vec<_> = updates
        .iter()
        .filter_map(|u| evidence_subject(&policy, u))
        .collect();
    let rows = if subjects.is_empty() {
        Vec::new()
    } else {
        buzz_db::git_evidence::read_in_transaction(tx, repo, authority.channel, &subjects, attested)
            .await?
    };
    // Approvers' standing is read now, under the land's locks, not when
    // they approved.
    let mut approvers = HashMap::new();
    for row in latest_approvals(&rows) {
        if approvers.contains_key(&row.actor) {
            continue;
        }
        let key = hex::decode(&row.actor)
            .map_err(|_| DbError::InvalidData("invalid evidence producer".into()))?;
        let facts = git_land::key_facts(tx, authority.channel, &key).await?;
        approvers.insert(row.actor.clone(), facts);
    }
    let pusher = Principal {
        key: hex::encode(actor),
        controller: &authority.controller,
        facts: &authority.facts,
        grant: authority.grant,
        ceiling: authority.ceiling,
    };
    let authors = if let Some(brought) = brought {
        if brought.len() != updates.len() {
            return Err(DbError::InvalidData("missing ref attribution".into()));
        }
        let mut authors = Vec::with_capacity(updates.len());
        for commits in brought {
            authors.push(if approvers.is_empty() || commits.is_empty() {
                Vec::new()
            } else {
                git_land::introducers(tx, repo, Some(commits)).await?
            });
        }
        authors
    } else {
        let prior = if approvers.is_empty() {
            Vec::new()
        } else {
            git_land::introducers(tx, repo, None).await?
        };
        vec![prior; updates.len()]
    };
    let mut decision = assemble(
        &policy, repo, &pusher, updates, &authors, scan, &rows, &approvers, open, attested,
    )?;
    if trace_checks {
        decision.checks.requirements = updates
            .iter()
            .map(|u| {
                let wanted = required_checks(&policy, u)
                    .into_iter()
                    .map(|c| {
                        let keys = c.producers.into_iter().map(String::from).collect();
                        (c.name.to_string(), c.context, keys)
                    })
                    .collect();
                (u.ref_name.clone(), wanted)
            })
            .collect();
        decision.checks.statements = rows
            .into_iter()
            .filter(|row| !matches!(row.evidence.body, EvidenceBody::Approval { .. }))
            .collect();
    }
    Ok(decision)
}

/// The pusher as the land read it.
pub(super) struct Principal<'a> {
    pub controller: &'a [u8],
    pub key: String,
    pub facts: &'a git_land::KeyFacts,
    pub grant: Option<buzz_core::channel::MemberRole>,
    pub ceiling: Option<GrantAction>,
}

/// The latest approval statement per producer and subject, by audit
/// sequence, that still approves; a withdrawal leaves none.
fn latest_approvals(rows: &[EvidenceRow]) -> Vec<&EvidenceRow> {
    let mut latest: BTreeMap<(&str, &str, &str, &str), &EvidenceRow> = BTreeMap::new();
    for row in rows {
        let e = &row.evidence;
        if let EvidenceBody::Approval { .. } = e.body {
            let k = (&*row.actor, &*e.git_ref, &*e.head, &*e.base);
            if latest.get(&k).is_none_or(|r| r.seq < row.seq) {
                latest.insert(k, row);
            }
        }
    }
    latest
        .into_values()
        .filter(|r| matches!(r.evidence.body, EvidenceBody::Approval { approved: true }))
        .collect()
}

/// The gate's input from what the land read, and its verdict. Pure.
#[allow(clippy::too_many_arguments)] // One per gate input, each read apart.
fn assemble(
    policy: &Policy,
    repo: &RepoCoordinate,
    pusher: &Principal<'_>,
    updates: &[RefUpdate],
    authors: &[Vec<String>],
    scan: gate::Scan,
    rows: &[EvidenceRow],
    approvers: &HashMap<String, git_land::KeyFacts>,
    open: bool,
    attested: bool,
) -> Result<Decision, DbError> {
    let mut ids = Interner::default();
    let mut post_seqs = Vec::new();
    let mut trusted = Vec::new();
    for (name, keys) in &policy.trusted.value {
        for key in keys {
            trusted.push(gate::Reporter {
                check: ids.check(name),
                key: ids.key(key),
            });
        }
    }
    let trusted_keys: BTreeSet<u64> = trusted.iter().map(|r| r.key).collect();
    let pusher = key_facts(
        &mut ids,
        &pusher.key,
        pusher.facts,
        Some(pusher.controller),
        (pusher.grant, pusher.ceiling),
        open,
        &trusted_keys,
    );

    let cmds: Vec<gate::Cmd> = updates
        .iter()
        .zip(authors)
        .map(|(u, principals)| gate::Cmd {
            git_ref: ids.git_ref(&u.ref_name),
            is_branch: u.ref_name.starts_with("refs/heads/"),
            old: ids.oid(&u.old_oid),
            // The swap is conditioned on the manifest this push was built
            // on (`git_land::swap`'s compare-and-set), so the tip it
            // replaces is the tip in force: `current` is `old` by
            // construction.
            current: ids.oid(&u.old_oid),
            new: ids.oid(&u.new_oid),
            fast_forward: u.kind == UpdateKind::FastForward,
            // Stricter than the truth: any new tip may bring commits, so
            // the pusher never approves its own push.
            brings: u.new_oid != ZERO_OID,
            authors: principals.iter().map(|p| ids.key(p)).collect(),
            // Not resolved yet: a codeowners requirement denies instead.
            owners: Vec::new(),
        })
        .collect();

    let (mut floor, mut labels) = (Vec::new(), Vec::new());
    for rule in &policy.floor.value.0 {
        let scope = if rule.labels.is_empty() {
            gate::Scope::All
        } else {
            let label = ids.label(&rule.labels);
            if rule
                .labels
                .iter()
                .all(|(k, v)| policy.labels.value.get(k) == Some(v))
            {
                labels.push(label);
            }
            gate::Scope::Label(label)
        };
        floor.extend(expand(&mut ids, rule, scope, updates));
    }
    let mut repo_rules = Vec::new();
    for rule in &policy.rules.value {
        repo_rules.extend(expand(&mut ids, rule, gate::Scope::All, updates));
    }

    let mut posts = Vec::new();
    for row in rows {
        let e = &row.evidence;
        let seq = u64::try_from(row.seq)
            .map_err(|_| DbError::InvalidData("invalid evidence sequence".into()))?;
        // A stored version 1 result is a run of its own, ordered by its
        // audit sequence and older than every signed run.
        let (name, signed, run, status) = match &e.body {
            EvidenceBody::Approval { .. } => continue,
            EvidenceBody::Check { name, passed } => {
                let status = if *passed {
                    gate::Status::Passed
                } else {
                    gate::Status::Failed
                };
                (name, false, seq, status)
            }
            EvidenceBody::CheckRun { name, run, status } => (
                name,
                true,
                *run,
                match status {
                    CheckStatus::Pending => gate::Status::Pending,
                    CheckStatus::Passed => gate::Status::Passed,
                    CheckStatus::Failed => gate::Status::Failed,
                },
            ),
        };
        posts.push(gate::Post {
            by: ids.key(&row.actor),
            check: ids.check(name),
            context: context(e.context),
            git_ref: ids.git_ref(&e.git_ref),
            head: ids.oid(&e.head),
            base: ids.oid(&e.base),
            merge: e.merge.as_deref().map_or(gate::NO_COMMIT, |m| ids.oid(m)),
            signed,
            run,
            status,
        });
        post_seqs.push(seq);
    }
    let (mut approvals, mut approval_seqs) = (Vec::new(), Vec::new());
    for row in latest_approvals(rows) {
        // Under NIP-FI every approval is a human slot (`reviews`, and the
        // code owners who must be among them), so one whose signer no
        // verified assertion called a person, at admission, is left out.
        // Withdrawals were folded first, so this only removes credit.
        if attested && row.issuer != Some(buzz_db::git_evidence::Issuer::Person) {
            continue;
        }
        let read = approvers
            .get(&row.actor)
            .ok_or_else(|| DbError::InvalidData("approver facts not read".into()))?;
        // An approver acts for itself; it holds no grant.
        let by = key_facts(
            &mut ids,
            &row.actor,
            read,
            None,
            (None, None),
            open,
            &trusted_keys,
        );
        let e = &row.evidence;
        approvals.push(gate::Approval {
            by,
            repo: ids.repo(&e.repo),
            git_ref: ids.git_ref(&e.git_ref),
            head: ids.oid(&e.head),
            base: ids.oid(&e.base),
        });
        approval_seqs.push(row.seq);
    }

    let input = gate::Input {
        repo: ids.repo(&repo.to_string()),
        pusher,
        scan,
        cmds,
        floor,
        labels,
        repo_rules,
        trusted,
        approvals,
        posts,
    };
    let counted = counted(&input, updates, &approval_seqs, &post_seqs);
    let verdict = if gate::decide(&input) {
        Ok(())
    } else {
        // A scan that is not clean refuses every ref; otherwise name the
        // refs whose rules are not met.
        let scan = match input.scan {
            gate::Scan::Clean => None,
            gate::Scan::Dirty => Some(SECRET_DETECTED),
            gate::Scan::Unknown => Some(SCAN_INCOMPLETE),
        };
        let denied: Vec<Denial> = updates
            .iter()
            .zip(&input.cmds)
            .filter_map(|(u, c)| {
                let reason = scan.or(
                    (!gate::ref_ok(&input, c)).then_some("governance requirements are not met")
                )?;
                Some(Denial {
                    ref_name: u.ref_name.clone(),
                    reason: reason.into(),
                })
            })
            .collect();
        Err(if denied.is_empty() {
            updates
                .iter()
                .map(|u| Denial {
                    ref_name: u.ref_name.clone(),
                    reason: "governance refused the push".into(),
                })
                .collect()
        } else {
            denied
        })
    };
    let heads = Some(Heads {
        floor: policy.floor.head,
        trusted: policy.trusted.head,
        labels: policy.labels.head,
        rules: policy.rules.head,
    });
    Ok(Decision {
        verdict,
        counted,
        checks: CheckInputs::default(),
        heads,
    })
}

fn context(c: CheckContext) -> gate::Context {
    match c {
        CheckContext::Commit => gate::Context::Commit,
        CheckContext::Target => gate::Context::Target,
        CheckContext::Merge => gate::Context::Merge,
    }
}

/// The gate's view of a key from the facts read under the land's locks.
fn key_facts(
    ids: &mut Interner,
    hex_key: &str,
    read: &git_land::KeyFacts,
    controller: Option<&[u8]>,
    delegation: (Option<buzz_core::channel::MemberRole>, Option<GrantAction>),
    open: bool,
    trusted: &BTreeSet<u64>,
) -> gate::KeyFacts {
    let (grant, ceiling) = delegation;
    let key = ids.key(hex_key);
    gate::KeyFacts {
        key,
        // The strict rule the land enforces, so the proof covers it.
        admitted: read.git_admitted(open),
        role: role(read.key.channel_role.as_deref()),
        who: match &read.owner {
            Some((owner, f)) => gate::Who::Agent(gate::Owner {
                // Verus takes a flat owner. For the pusher the land resolved the
                // controller under the admission fence. Owned signers cannot review.
                key: ids.key(&hex::encode(controller.unwrap_or(owner))),
                admitted: f.admitted(open),
                role: role(f.channel_role.as_deref()),
            }),
            None => gate::Who::Person,
        },
        grant: role(grant.map(|r| r.as_str())),
        ceiling: ceiling_role(ceiling),
        check_key: trusted.contains(&key),
    }
}

/// Map a floor delegation ceiling (`None`: uncapped) into the gate's role rank,
/// through [`super::authority::grant_role`] so every door maps levels the same way.
fn ceiling_role(ceiling: Option<GrantAction>) -> gate::Role {
    match ceiling {
        Some(cap) => role(Some(super::authority::grant_role(cap).as_str())),
        None => gate::Role::Admin,
    }
}

/// A stored channel role as the gate ranks it; an unknown role is none.
fn role(stored: Option<&str>) -> gate::Role {
    match stored {
        Some("owner" | "admin") => gate::Role::Admin,
        Some("member" | "bot") => gate::Role::Member,
        Some("guest") => gate::Role::Guest,
        _ => gate::Role::None,
    }
}

/// One document rule as gate rules, for each pushed ref it names.
fn expand(
    ids: &mut Interner,
    rule: &DocRule,
    scope: gate::Scope,
    updates: &[RefUpdate],
) -> Vec<gate::Rule> {
    let patterns: Vec<RefPattern> = rule
        .refs
        .iter()
        .filter_map(|p| RefPattern::parse(p).ok())
        .collect();
    // Approvals are strict about the target tip unless this rule says not.
    let freshness = rule
        .require
        .iter()
        .find_map(|r| match r {
            Requirement::FreshTarget { required } => Some(*required),
            _ => None,
        })
        .unwrap_or_else(|| {
            rule.require
                .iter()
                .any(|r| matches!(r, Requirement::Review { .. } | Requirement::Codeowners))
        });
    let mut out = Vec::new();
    for u in updates {
        // A pattern that no longer parses governs every ref: deny, not skip.
        if patterns.len() != rule.refs.len() || patterns.iter().any(|p| p.matches(&u.ref_name)) {
            let git_ref = ids.git_ref(&u.ref_name);
            let mk = |req, n, check| gate::Rule {
                req,
                git_ref,
                scope,
                n,
                check,
                context: gate::Context::Commit,
                pin: gate::NO_PIN,
            };
            if patterns.len() != rule.refs.len() {
                out.push(mk(gate::Req::Unknown, 0, 0));
                continue;
            }
            if freshness {
                out.push(mk(gate::Req::FreshTarget, 0, 0));
            }
            for req in &rule.require {
                out.push(match req {
                    Requirement::AdminPush => mk(gate::Req::AdminPush, 0, 0),
                    Requirement::NoForce => mk(gate::Req::NoForce, 0, 0),
                    Requirement::NoDelete => mk(gate::Req::NoDelete, 0, 0),
                    Requirement::Review { count, group: None } => {
                        mk(gate::Req::Review, u64::from(*count), 0)
                    }
                    // No reviewer-group input yet.
                    Requirement::Review { group: Some(_), .. } => mk(gate::Req::Unknown, 0, 0),
                    Requirement::FreshTarget { .. } => continue,
                    Requirement::Check {
                        name,
                        context: c,
                        producer,
                    } => gate::Rule {
                        context: context(*c),
                        pin: producer.as_deref().map_or(gate::NO_PIN, |k| ids.key(k)),
                        ..mk(gate::Req::Check, 0, ids.check(name))
                    },
                    // Owners from the old tree are not resolved yet; an
                    // empty owner list would pass vacuously.
                    Requirement::Codeowners => mk(gate::Req::Unknown, 0, 0),
                });
            }
        }
    }
    out
}

/// What each ref's decision credited, by the gate's own tests: the
/// approvals that fill a human slot and the check results its rules rely
/// on. `approval_seqs[j]` is the audit sequence of `input.approvals[j]`.
fn counted(
    input: &gate::Input,
    updates: &[RefUpdate],
    approval_seqs: &[i64],
    post_seqs: &[u64],
) -> BTreeMap<String, Counted> {
    let mut out = BTreeMap::new();
    for (u, c) in updates.iter().zip(&input.cmds) {
        let needs_review = gate::has_rule(input, c, gate::Req::Review);
        let needs_owner = gate::has_rule(input, c, gate::Req::CodeOwners);
        let mut reviewers = BTreeSet::new();
        let evidence = approval_seqs
            .iter()
            .enumerate()
            .filter(|&(j, _)| {
                (needs_review || (needs_owner && c.owners.contains(&input.approvals[j].by.key)))
                    && gate::credits_approval(input, c, j)
                    && reviewers.insert(input.approvals[j].by.key)
            })
            .map(|(_, seq)| seq.to_string())
            .collect();
        let checks = (0..input.posts.len())
            .filter(|&j| gate::credits_post(input, c, j))
            .map(|j| post_seqs[j].to_string())
            .collect();
        let command = buzz_conformance::git_land::Command::Push {
            create: c.old == gate::NO_COMMIT,
            delete: c.old != gate::NO_COMMIT && c.new == gate::NO_COMMIT,
            fast_forward: c.fast_forward,
            is_branch: c.is_branch,
            admin_push: gate::has_rule(input, c, gate::Req::AdminPush),
        };
        out.insert(
            u.ref_name.clone(),
            Counted {
                evidence,
                checks,
                command: Some(command),
            },
        );
    }
    out
}

/// Strings to the gate's opaque ids, one namespace per kind. Id 0 is
/// `NO_COMMIT`, the zero object id.
#[derive(Default)]
struct Interner(HashMap<String, u64>);

impl Interner {
    fn id(&mut self, s: String) -> u64 {
        let next = self.0.len() as u64 + 1;
        *self.0.entry(s).or_insert(next)
    }
    fn oid(&mut self, oid: &str) -> u64 {
        if oid == ZERO_OID {
            gate::NO_COMMIT
        } else {
            self.id(format!("oid:{oid}"))
        }
    }
    fn key(&mut self, hex: &str) -> u64 {
        self.id(format!("key:{}", hex.to_ascii_lowercase()))
    }
    fn git_ref(&mut self, name: &str) -> u64 {
        self.id(format!("ref:{name}"))
    }
    fn check(&mut self, name: &str) -> u64 {
        self.id(format!("check:{name}"))
    }
    fn repo(&mut self, coordinate: &str) -> u64 {
        self.id(format!("repo:{coordinate}"))
    }
    fn label(&mut self, labels: &BTreeMap<String, String>) -> u64 {
        let conj: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        self.id(format!("label:{}", conj.join("&")))
    }
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
