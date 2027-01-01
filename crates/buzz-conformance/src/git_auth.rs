//! Independent action-fact replay for Desktop Git requests in enforce mode.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
/// Smart HTTP service selected by the Git client.
pub enum GitService {
    #[serde(rename = "git-upload-pack")]
    /// Discovery and RPC for reads.
    UploadPack,
    #[serde(rename = "git-receive-pack")]
    /// Discovery and RPC for writes.
    ReceivePack,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Facts consumed and outcome returned at the relay authentication boundary.
pub struct GitAuthDecision {
    /// Verified NIP-98 public event identifier, when available.
    pub event_id: Option<String>,
    /// Canonical absolute repository root from routing.
    pub repo: Option<String>,
    /// Service identified by the inbound endpoint.
    pub service: Option<GitService>,
    /// Whether the request-bound NIP-98 verification passed.
    pub nip98_ok: bool,
    /// Whether FI verification including signer pairing passed.
    pub fi_ok: bool,
    /// Public signer from the verified NIP-98 event.
    pub nip98_pubkey: Option<String>,
    /// Nostr public key from the independently verified FI assertion.
    pub fi_pubkey: Option<String>,
    /// Actual outcome of enforce-mode ingress authentication.
    pub proofs_accepted: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
/// One observation from the provider or relay.
pub enum GitAuthRecord {
    /// Provider returned a scoped proof.
    Issued {
        /// Public NIP-98 event identifier.
        event_id: String,
        /// Canonical root stored on the handle.
        scope_repo: String,
        /// Service stored on the handle.
        scope_op: GitService,
    },
    /// A request entered the decision boundary.
    Begin {
        /// Unique identifier assigned at ingress.
        request_id: String,
    },
    /// The relay completed an authentication decision.
    Decision {
        /// Unique identifier assigned at ingress.
        request_id: String,
        /// Snapshot retained by the decision.
        #[serde(flatten)]
        decision: GitAuthDecision,
    },
    /// An armed guard exited without recording the outcome.
    MissingDecision {
        /// Unique identifier assigned at ingress.
        request_id: String,
    },
}

/// Arm before any enforce-mode early return. An interrupted request remains visible.
pub struct GitAuthGuard<F: Fn(GitAuthRecord)> {
    request_id: Option<String>,
    emit: F,
}

impl<F: Fn(GitAuthRecord)> GitAuthGuard<F> {
    /// Record entry into the decision boundary.
    pub fn arm(request_id: String, emit: F) -> Self {
        emit(GitAuthRecord::Begin {
            request_id: request_id.clone(),
        });
        Self {
            request_id: Some(request_id),
            emit,
        }
    }

    /// Emit the decision and disarm the coverage guard.
    pub fn decide(mut self, decision: GitAuthDecision) {
        if let Some(request_id) = self.request_id.take() {
            (self.emit)(GitAuthRecord::Decision {
                request_id,
                decision,
            });
        }
    }
}

impl<F: Fn(GitAuthRecord)> Drop for GitAuthGuard<F> {
    fn drop(&mut self) {
        if let Some(request_id) = self.request_id.take() {
            (self.emit)(GitAuthRecord::MissingDecision { request_id });
        }
    }
}

fn lowercase_hex_32(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Both files must come from the same isolated lap. The harness counts requests
/// independently before authentication, including requests refused by the relay.
pub fn check_git_auth(
    provider: &[GitAuthRecord],
    relay: &[GitAuthRecord],
    expected: usize,
) -> Result<(), &'static str> {
    use GitAuthRecord::*;
    let mut scopes = HashMap::new();
    for observation in provider {
        let Issued {
            event_id,
            scope_repo,
            scope_op,
        } = observation
        else {
            return Err("unexpected provider record");
        };
        if !lowercase_hex_32(event_id) || scope_repo.is_empty() {
            return Err("invalid issuance");
        }
        if scopes.insert(event_id, (scope_repo, scope_op)).is_some() {
            return Err("duplicate issuance");
        }
    }
    let mut seen = HashSet::new();
    let mut pending = HashSet::new();
    let mut accepted_ids = HashSet::new();
    for record in relay {
        match record {
            Begin { request_id } => {
                if request_id.is_empty() || !seen.insert(request_id) {
                    return Err("invalid or duplicate begin");
                }
                pending.insert(request_id);
            }
            Decision {
                request_id,
                decision,
            } => {
                if !pending.remove(request_id) {
                    return Err("decision without pending begin");
                }
                if !decision.proofs_accepted {
                    continue;
                }
                if !decision.nip98_ok {
                    return Err("accepted without NIP-98");
                }
                if !decision.fi_ok {
                    return Err("accepted without FI");
                }
                let signer = decision
                    .nip98_pubkey
                    .as_deref()
                    .ok_or("missing NIP-98 signer")?;
                let subject = decision.fi_pubkey.as_deref().ok_or("missing FI subject")?;
                if !lowercase_hex_32(signer) || !lowercase_hex_32(subject) {
                    return Err("invalid public key encoding");
                }
                if signer != subject {
                    return Err("FI subject differs from NIP-98 signer");
                }
                let id = decision.event_id.as_ref().ok_or("missing event ID")?;
                let (repo, op) = scopes.get(id).ok_or("missing issuance")?;
                if decision.repo.as_ref() != Some(*repo) {
                    return Err("outside repo scope");
                }
                if decision.service.as_ref() != Some(*op) {
                    return Err("outside operation scope");
                }
                if !accepted_ids.insert(id) {
                    return Err("accepted proof reused");
                }
            }
            MissingDecision { .. } => return Err("missing decision"),
            Issued { .. } => return Err("unexpected relay record"),
        }
    }
    if !pending.is_empty() {
        return Err("missing decision");
    }
    if seen.len() != expected {
        return Err("upstream request count mismatch");
    }
    Ok(())
}
