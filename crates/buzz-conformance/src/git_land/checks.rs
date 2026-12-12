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
    /// Producers currently authorized by the policy. An empty set is unmet.
    pub producers: BTreeSet<ActorLabel>,
    /// Binding required by the policy.
    pub context: CheckContext,
}

/// Check inputs read under the decision's authority fence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Checks {
    /// The ref was denied before its check inputs were read.
    Unavailable,
    /// Check inputs from the deciding snapshot.
    Read {
        /// Community of the proposed update.
        community: OpaqueId,
        /// Observed tip before the proposed update.
        base: OpaqueId,
        /// Effective policy requirements before evaluating any results.
        requirements: Vec<CheckRequirement>,
        /// All rows of each matching producer and subject's current run.
        statements: Vec<CheckStatement>,
    },
}

/// Canonical run subject. A merge's signed head is provenance.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RunSubject<'a> {
    community: &'a OpaqueId,
    repo: &'a OpaqueId,
    head: Option<&'a OpaqueId>,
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
            head: (subject.context != CheckContext::Merge).then_some(&subject.head),
            target: (subject.context != CheckContext::Commit)
                .then_some((&subject.git_ref, &subject.base)),
            merge_oid: subject.merge_oid.as_ref(),
        }
    }

    fn matches(&self, requirement: &CheckRequirement, subject: &RunSubject<'_>) -> bool {
        self.check == requirement.check
            && requirement.producers.contains(&self.producer)
            && self.subject.context == requirement.context
            && self.run_subject() == *subject
    }
}

type RunKey<'a> = (&'a ActorLabel, &'a str, RunSubject<'a>, (bool, u64));

#[derive(Default)]
struct RunFacts {
    pending: Option<u64>,
    terminal: Option<(u64, CheckStatus)>,
}

type RepoAdmissions<'a> = BTreeMap<u64, &'a CheckStatement>;

#[derive(Default)]
pub(super) struct CheckReplay<'a> {
    statements: BTreeMap<(&'a OpaqueId, u64), &'a CheckStatement>,
    runs: BTreeMap<RunKey<'a>, RunFacts>,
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
        if let CheckRun::Signed { run } = statement.run {
            if !(1..=(1 << 53) - 1).contains(&run) {
                return Err(illegal(step, "signed check run is out of range".into()));
            }
        }
        let identity = (&subject.community, statement.seq);
        if let Some(prior) = self.statements.insert(identity, statement) {
            if prior != statement {
                return Err(TransitionError::StateMismatch {
                    step_index: step,
                    detail: format!("check audit sequence {} changed", statement.seq),
                });
            }
            return Ok(());
        }
        let run = self
            .runs
            .entry((
                &statement.producer,
                statement.check.as_str(),
                statement.run_subject(),
                statement.run_order(),
            ))
            .or_default();
        match statement.status {
            CheckStatus::Pending => {
                if run.pending.replace(statement.seq).is_some() {
                    return Err(illegal(
                        step,
                        format!("duplicate pending check for {}", statement.check),
                    ));
                }
            }
            status => {
                if let Some((_, prior)) = run.terminal.replace((statement.seq, status)) {
                    let reason = if prior == status {
                        "duplicate terminal check status"
                    } else {
                        "conflicting terminal check status"
                    };
                    return Err(illegal(step, format!("{reason} for {}", statement.check)));
                }
            }
        }
        if let (Some(pending), Some((terminal, _))) = (run.pending, run.terminal) {
            if pending > terminal {
                return Err(illegal(
                    step,
                    format!("pending admitted after terminal for {}", statement.check),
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
        if statement.run == CheckRun::Legacy {
            return Err(illegal(step, "legacy check admitted".into()));
        }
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
        let Some(repo_admissions) = self.admissions.get(&(decision.community, decision.repo))
        else {
            return Ok(());
        };
        let snapshot_seqs: BTreeSet<_> = decision.statements.iter().map(|s| s.seq).collect();
        for (&version, statement) in repo_admissions {
            let is_present = snapshot_seqs.contains(&statement.seq);
            if version <= decision.read_version && !is_present {
                let should_be_present = decision.requirements.iter().any(|requirement| {
                    let subject = decision.subject(requirement.context);
                    statement.matches(requirement, &subject)
                        && !decision
                            .producer_rows(requirement, &subject, &statement.producer)
                            .any(|row| row.run_order() > statement.run_order())
                });
                if should_be_present {
                    return Err(TransitionError::StateMismatch {
                        step_index: step,
                        detail: format!(
                            "visible admitted check {} missing from snapshot",
                            statement.seq
                        ),
                    });
                }
            } else if version > decision.read_version && is_present {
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
    pub(super) community: &'a OpaqueId,
    pub(super) base: &'a OpaqueId,
    pub(super) requirements: &'a [CheckRequirement],
    pub(super) statements: &'a [CheckStatement],
}

impl CheckDecision<'_> {
    fn subject(&self, context: CheckContext) -> RunSubject<'_> {
        RunSubject {
            community: self.community,
            repo: self.repo,
            head: (context != CheckContext::Merge).then_some(self.new_tip),
            target: (context != CheckContext::Commit).then_some((self.git_ref, self.base)),
            merge_oid: (context == CheckContext::Merge).then_some(self.new_tip),
        }
    }

    fn producer_rows<'a>(
        &'a self,
        requirement: &'a CheckRequirement,
        subject: &'a RunSubject<'_>,
        producer: &'a ActorLabel,
    ) -> impl Iterator<Item = &'a CheckStatement> {
        self.statements.iter().filter(move |statement| {
            &statement.producer == producer && statement.matches(requirement, subject)
        })
    }

    pub(super) fn verify(
        &self,
        step: usize,
        verdict: LandVerdict,
        counted: &BTreeSet<OpaqueId>,
    ) -> Result<(), TransitionError> {
        let mut expected = BTreeSet::new();
        let mut missing = Vec::new();
        for requirement in self.requirements {
            let subject = self.subject(requirement.context);
            let mut passed = false;
            let mut veto = false;
            for producer in &requirement.producers {
                let mut run = None;
                let mut terminal = None;
                for statement in self.producer_rows(requirement, &subject, producer) {
                    let order = statement.run_order();
                    if run.replace(order).is_some_and(|prior| prior != order) {
                        return Err(TransitionError::StateMismatch {
                            step_index: step,
                            detail: format!(
                                "{} snapshot includes more than one run for a producer",
                                requirement.check
                            ),
                        });
                    }
                    if statement.status != CheckStatus::Pending {
                        terminal = Some(statement);
                    }
                }
                if let Some(statement) = terminal.filter(|s| s.status == CheckStatus::Passed) {
                    passed = true;
                    expected.insert(OpaqueId(statement.seq.to_string()));
                } else if run.is_some() {
                    veto = true;
                }
            }
            if !passed || veto {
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
