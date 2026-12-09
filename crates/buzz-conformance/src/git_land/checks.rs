//! Independent replay of check admission and selection in GitGovernance.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{illegal, LandVerdict};
use crate::transitions::TransitionError;
use crate::{ActorLabel, OpaqueId};

/// Which parts of a signed subject bind a check to the proposed update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckContext {
    /// The incoming commit.
    Commit,
    /// The incoming commit at a particular destination ref and base.
    Target,
    /// The target context and the exact result that would be published.
    Merge,
}

/// The signed subject as admitted, before applying context-specific matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSubject {
    /// Community that admitted the statement.
    pub community: OpaqueId,
    /// Repository coordinate.
    pub repo: OpaqueId,
    /// Destination ref.
    pub git_ref: String,
    /// Incoming commit.
    pub head: OpaqueId,
    /// Base under test.
    pub base: OpaqueId,
    /// Binding declared by the producer.
    pub context: CheckContext,
    /// Merge result under test. The wire must carry null outside merge context.
    #[serde(deserialize_with = "Option::deserialize")]
    pub merge_oid: Option<OpaqueId>,
}

/// Identity of a producer run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CheckRun {
    /// An older statement with no signed sequence. Its audit sequence is its run.
    Legacy,
    /// A statement naming a producer's signed run.
    Signed {
        /// Sequence signed by the producer.
        run: u64,
    },
}

/// Status signed by the producer for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Started, without a terminal result.
    Pending,
    /// Completed successfully.
    Passed,
    /// Completed unsuccessfully.
    Failed,
}

/// A statement copied from the evidence log, including its audit identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckStatement {
    /// Audit sequence. This identifies the statement in decision and receipt checks.
    pub seq: u64,
    /// Signing key label.
    pub producer: ActorLabel,
    /// Check name.
    pub check: String,
    /// Subject and binding.
    pub subject: CheckSubject,
    /// Producer run.
    pub run: CheckRun,
    /// Status of the named run.
    pub status: CheckStatus,
}

/// An effective check requirement for this ref update.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRequirement {
    /// Check name from the policy.
    pub check: String,
    /// Trusted producer named by the policy, or null when it has none.
    #[serde(deserialize_with = "Option::deserialize")]
    pub producer: Option<ActorLabel>,
    /// Binding required by the policy.
    pub context: CheckContext,
}

/// Raw check inputs read under the decision's authority fence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSnapshot {
    /// Community of the proposed update.
    pub community: OpaqueId,
    /// Incoming commit, which may differ from the published merge result.
    pub head: OpaqueId,
    /// Observed tip before the proposed update.
    pub base: OpaqueId,
    /// Effective policy requirements before evaluating any results.
    pub requirements: Vec<CheckRequirement>,
    /// Admitted history for the decision, before selecting or filtering on run or status.
    pub statements: Vec<CheckStatement>,
}

/// Canonical subject for the run relation. Community, repo, and head are
/// shared across all contexts. Target adds ref/base, and merge adds the result.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RunSubject<'a> {
    community: &'a OpaqueId,
    repo: &'a OpaqueId,
    head: &'a OpaqueId,
    target: Option<(&'a str, &'a OpaqueId)>,
    merge_oid: Option<&'a OpaqueId>,
}

impl CheckStatement {
    fn run_order(&self) -> (bool, u64) {
        match self.run {
            CheckRun::Legacy => (false, self.seq),
            CheckRun::Signed { run } => (true, run),
        }
    }

    fn run_subject(&self) -> RunSubject<'_> {
        let subject = &self.subject;
        RunSubject {
            community: &subject.community,
            repo: &subject.repo,
            head: &subject.head,
            target: (subject.context != CheckContext::Commit)
                .then_some((&subject.git_ref, &subject.base)),
            merge_oid: subject.merge_oid.as_ref(),
        }
    }

    fn matches(&self, requirement: &CheckRequirement, subject: &RunSubject<'_>) -> bool {
        self.check == requirement.check
            && requirement.producer.as_ref() == Some(&self.producer)
            && self.subject.context == requirement.context
            && self.run_subject() == *subject
    }
}

type RunKey<'a> = (&'a ActorLabel, &'a str, RunSubject<'a>, (bool, u64));

type RepoAdmissions<'a> = BTreeMap<u64, &'a CheckStatement>;

#[derive(Default)]
pub(super) struct CheckReplay<'a> {
    statements: BTreeMap<(&'a OpaqueId, u64), &'a CheckStatement>,
    terminals: BTreeMap<RunKey<'a>, CheckStatus>,
    admissions: BTreeMap<(&'a OpaqueId, &'a OpaqueId), RepoAdmissions<'a>>,
    admitted: BTreeSet<(&'a OpaqueId, u64)>,
}

impl<'a> CheckReplay<'a> {
    pub(super) fn observe(
        &mut self,
        step: usize,
        statement: &'a CheckStatement,
    ) -> Result<(), TransitionError> {
        let subject = &statement.subject;
        if (subject.context == CheckContext::Merge) != subject.merge_oid.is_some() {
            return Err(illegal(step, "merge context and merge_oid disagree".into()));
        }
        if statement.run == CheckRun::Legacy
            && (subject.context != CheckContext::Commit || statement.status == CheckStatus::Pending)
        {
            return Err(illegal(step, "invalid legacy check statement".into()));
        }
        let identity = (&subject.community, statement.seq);
        if let Some(prior) = self.statements.insert(identity, statement) {
            if prior != statement {
                return Err(TransitionError::StateMismatch {
                    step_index: step,
                    detail: format!("check audit sequence {} changed", statement.seq),
                });
            }
        }
        if statement.status != CheckStatus::Pending {
            let run = (
                &statement.producer,
                statement.check.as_str(),
                statement.run_subject(),
                statement.run_order(),
            );
            if *self.terminals.entry(run).or_insert(statement.status) != statement.status {
                return Err(illegal(
                    step,
                    format!("conflicting terminal check status for {}", statement.check),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn admit(
        &mut self,
        step: usize,
        version: u64,
        statement: &'a CheckStatement,
    ) -> Result<(), TransitionError> {
        self.observe(step, statement)?;
        let subject = &statement.subject;
        if !self.admitted.insert((&subject.community, statement.seq)) {
            return Err(illegal(
                step,
                format!("check {} admitted twice", statement.seq),
            ));
        }
        let repo = self
            .admissions
            .entry((&subject.community, &subject.repo))
            .or_default();
        if repo.insert(version, statement).is_some() {
            return Err(illegal(
                step,
                format!("two check admissions at repo version {version}"),
            ));
        }
        Ok(())
    }

    pub(super) fn verify_visible_admissions(
        &self,
        step: usize,
        decision: &CheckDecision<'_>,
    ) -> Result<(), TransitionError> {
        let snapshot = decision.snapshot;
        let Some(repo_admissions) = self.admissions.get(&(&snapshot.community, decision.repo))
        else {
            return Ok(());
        };
        let snapshot_seqs: BTreeSet<_> = snapshot.statements.iter().map(|s| s.seq).collect();
        for (&version, statement) in repo_admissions {
            let is_present = snapshot_seqs.contains(&statement.seq);
            if version <= decision.read_version {
                let is_candidate = snapshot
                    .requirements
                    .iter()
                    .any(|r| statement.matches(r, &decision.subject(r.context)));
                if is_candidate && !is_present {
                    return Err(TransitionError::StateMismatch {
                        step_index: step,
                        detail: format!(
                            "visible admitted check {} missing from snapshot",
                            statement.seq
                        ),
                    });
                }
            } else if is_present {
                return Err(TransitionError::StateMismatch {
                    step_index: step,
                    detail: format!("check {} admitted after decision snapshot", statement.seq),
                });
            }
        }
        Ok(())
    }
}

pub(super) struct CheckDecision<'a> {
    pub(super) repo: &'a OpaqueId,
    pub(super) git_ref: &'a str,
    pub(super) new_tip: &'a OpaqueId,
    pub(super) read_version: u64,
    pub(super) snapshot: &'a CheckSnapshot,
}

impl CheckDecision<'_> {
    fn subject(&self, context: CheckContext) -> RunSubject<'_> {
        RunSubject {
            community: &self.snapshot.community,
            repo: self.repo,
            head: &self.snapshot.head,
            target: (context != CheckContext::Commit)
                .then_some((self.git_ref, &self.snapshot.base)),
            merge_oid: (context == CheckContext::Merge).then_some(self.new_tip),
        }
    }

    pub(super) fn verify(
        &self,
        step: usize,
        verdict: LandVerdict,
        counted: &BTreeSet<OpaqueId>,
    ) -> Result<(), TransitionError> {
        let mut expected = BTreeSet::new();
        let mut missing = Vec::new();
        for requirement in &self.snapshot.requirements {
            let subject = self.subject(requirement.context);
            let candidates = self
                .snapshot
                .statements
                .iter()
                .filter(|statement| statement.matches(requirement, &subject));
            let current = candidates.clone().map(CheckStatement::run_order).max();
            let passing = candidates
                .filter(|statement| {
                    Some(statement.run_order()) == current
                        && statement.status == CheckStatus::Passed
                })
                .map(|statement| statement.seq)
                .min();
            if let Some(seq) = passing {
                // Later statements repeating a terminal result do not change the credited statement.
                expected.insert(OpaqueId(seq.to_string()));
            } else {
                missing.push(requirement.check.as_str());
            }
        }
        if expected != *counted {
            return Err(illegal(
                step,
                format!(
                    "{} counted checks differ from current passing runs: expected {expected:?}, got {counted:?}",
                    self.git_ref
                ),
            ));
        }
        if verdict == LandVerdict::Allow && !missing.is_empty() {
            return Err(illegal(
                step,
                format!("{} allowed with unmet checks: {missing:?}", self.git_ref),
            ));
        }
        Ok(())
    }
}
