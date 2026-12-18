use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{breach, illegal, LandVerdict};
use crate::transitions::TransitionError;
use crate::{ActorLabel, OpaqueId};

/// What the object verifier observed for one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommitVerification {
    /// The object could not be read and may carry a valid signature.
    Unreadable,
    /// Readable, with no valid NIP-GS commit signature.
    Unverified,
    /// A valid NIP-GS commit signature.
    Verified {
        /// The signing key's label, before any ownership lookup.
        signer: ActorLabel,
    },
}

/// Signature status passed to the gate for one ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureStatus {
    /// The walk completed and every gained commit had a verified signature.
    AllSigned,
    /// The walk completed and at least one readable commit was unverified.
    Unsigned,
    /// The walk exceeded its budget or a commit object was unreadable.
    Incomplete,
}

/// One recorded owner edge as read for the decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecordedOwner {
    /// The relay has no recorded owner for this key.
    Unowned,
    /// The relay recorded an immediate owner for this key.
    Owned {
        /// Label of the immediate owner.
        owner: ActorLabel,
    },
}

/// Facts the land read and the corresponding inputs handed to the Git gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SignatureDecision {
    /// Authorization refused before signature facts were read.
    Unavailable,
    /// The signature facts used to decide the ref update.
    Read {
        /// Gained commits observed by the ref walk.
        introduced: BTreeSet<OpaqueId>,
        /// Whether the walk stayed within its budget.
        walk_complete: bool,
        /// Whether the selected policy required signed commits for this ref.
        requires_signed: bool,
        /// The actual signature status passed to the gate.
        status: SignatureStatus,
        /// The signer exclusions passed to the gate after recorded principal resolution.
        signers: BTreeSet<ActorLabel>,
        /// Candidate approval evidence ID to actor label, before taking signers into account.
        approval_actors: BTreeMap<OpaqueId, ActorLabel>,
        /// Recorded owner edges from the decision snapshot, including terminal keys.
        owners: BTreeMap<ActorLabel, RecordedOwner>,
    },
}

#[derive(Default)]
pub(super) struct SignatureReceipt {
    pub(super) signers: BTreeSet<ActorLabel>,
    pub(super) complete: bool,
}

impl SignatureDecision {
    pub(super) fn check(
        &self,
        index: usize,
        git_ref: &str,
        verdict: LandVerdict,
        evidence: &BTreeSet<OpaqueId>,
        checks: &BTreeSet<OpaqueId>,
        commits: Option<&BTreeMap<OpaqueId, CommitVerification>>,
    ) -> Result<SignatureReceipt, TransitionError> {
        let Self::Read {
            introduced,
            walk_complete,
            requires_signed,
            status,
            signers,
            approval_actors,
            owners,
        } = self
        else {
            if commits.is_some()
                || !evidence.is_empty()
                || !checks.is_empty()
                || verdict == LandVerdict::Allow
            {
                return Err(illegal(
                    index,
                    format!(
                        "{git_ref} decided or credited evidence with unavailable signature facts"
                    ),
                ));
            }
            return Ok(SignatureReceipt::default());
        };

        let missing = |detail: &str| breach(&format!("{git_ref}: {detail}"));
        let mismatch = |detail: &str| TransitionError::StateMismatch {
            step_index: index,
            detail: format!("{git_ref}: {detail}"),
        };
        let commits = commits.ok_or_else(|| missing("missing commit verification"))?;
        if !commits.keys().eq(introduced.iter()) {
            return Err(missing("verification does not cover the gained commits"));
        }

        let complete = *walk_complete
            && commits
                .values()
                .all(|c| *c != CommitVerification::Unreadable);
        let raw_signers: BTreeSet<_> = commits
            .values()
            .filter_map(|c| match c {
                CommitVerification::Verified { signer } => Some(signer),
                _ => None,
            })
            .collect();
        let expected_status = if !complete {
            SignatureStatus::Incomplete
        } else if commits
            .values()
            .all(|c| matches!(c, CommitVerification::Verified { .. }))
        {
            SignatureStatus::AllSigned
        } else {
            SignatureStatus::Unsigned
        };
        if *requires_signed
            && verdict == LandVerdict::Allow
            && expected_status != SignatureStatus::AllSigned
        {
            return Err(illegal(
                index,
                format!("{git_ref} allowed without satisfying SignedCommits"),
            ));
        }
        if *status != expected_status {
            return Err(mismatch(
                "gate signature status disagrees with verification",
            ));
        }

        let owner_of = |actor: &ActorLabel| {
            owners
                .get(actor)
                .ok_or_else(|| missing("missing recorded owner edge"))
        };
        let mut expected = BTreeSet::new();
        for &signer in &raw_signers {
            let mut actor = signer;
            while expected.insert(actor) {
                match owner_of(actor)? {
                    RecordedOwner::Unowned => break,
                    RecordedOwner::Owned { owner } => actor = owner,
                }
            }
        }
        for actor in approval_actors.values() {
            owner_of(actor)?;
        }
        for approval in evidence {
            let actor = approval_actors
                .get(approval)
                .ok_or_else(|| missing("counted approval has no actor"))?;
            if !complete {
                return Err(illegal(
                    index,
                    format!("{git_ref} counted approval with incomplete signature coverage"),
                ));
            }
            if expected.contains(actor) {
                return Err(illegal(
                    index,
                    format!("{git_ref} counted approval by a verified signer principal"),
                ));
            }
            if *owner_of(actor)? != RecordedOwner::Unowned {
                return Err(illegal(
                    index,
                    format!("{git_ref} credited a recorded agent as a person"),
                ));
            }
        }
        if !signers.iter().eq(expected) {
            return Err(mismatch(
                "gate signer exclusions disagree with recorded principals",
            ));
        }
        Ok(SignatureReceipt {
            signers: raw_signers.into_iter().cloned().collect(),
            complete,
        })
    }
}
