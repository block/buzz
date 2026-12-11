//! Owner-scoped source admission for NIP-AR artifacts.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The signed revision's optional source admission tag.
pub const TAG: &str = "ar-source";
/// A fenced writer's declaration that a revision has no external source.
pub const UNBOUND: &str = "unbound";
/// Maximum bindings in one complete inventory response.
pub const MAX_INVENTORY: usize = 10_000;
/// Maximum serialized row bytes in one inventory response.
pub const MAX_INVENTORY_BYTES: usize = 4 * 1024 * 1024;
/// A snapshot can authorize a reservation only for this many seconds.
pub const PROOF_SECONDS: u64 = 45;
/// Maximum UTF-8 bytes in an application binding payload.
pub const MAX_SOURCE_BYTES: usize = 1_024;

/// A command signed by the scope's owner. Commands are receipts on the write
/// path only. The relay never publishes their signed contents.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Enroll a scope and require explicit source admission for the owner's
    /// subsequent writes of this artifact type.
    Enroll {
        /// Immutable owner-supplied scope identity.
        scope: Uuid,
        /// Stable namespace assigned to the integration by the host.
        namespace: String,
        /// Namespaced NIP-AR artifact type.
        artifact_type: String,
    },
    /// Record whether the owner has reconciled the legacy writer baseline.
    Coverage {
        /// Enrolled scope.
        scope: Uuid,
        /// Current generation from an owner inventory read.
        expected_generation: i64,
        /// True only after all legacy dispatch and coverage have been resolved.
        complete: bool,
    },
    /// Reserve a resource before dispatch or an external effect.
    Reserve {
        /// Enrolled scope.
        scope: Uuid,
        /// A unique, durable operation ID chosen before attempting the reserve.
        operation: Uuid,
        /// Canonical resource hash, encoded as 64 lowercase hex characters.
        resource: String,
        /// The operation protected by the reservation.
        mode: Mode,
        /// Relay-signed proof required for a sweep.
        proof: Option<Box<nostr::Event>>,
    },
    /// Release a reservation after obtaining a definitive operation outcome.
    Release {
        /// Enrolled scope.
        scope: Uuid,
        /// Exact operation ID originally reserved.
        operation: Uuid,
    },
}

impl Command {
    /// Immutable scope named by this command.
    pub const fn scope(&self) -> Uuid {
        match self {
            Self::Enroll { scope, .. }
            | Self::Coverage { scope, .. }
            | Self::Reserve { scope, .. }
            | Self::Release { scope, .. } => *scope,
        }
    }
}

/// The purpose of a source reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Admit one new or reactivated worker.
    Dispatch,
    /// Reserve verified absence of a worker.
    Sweep,
}

/// Source metadata carried in a signed revision, encrypted to the relay.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// Enrolled scope. This never changes for an admitted artifact.
    pub scope: Uuid,
    /// Canonical resource hash. This never changes for an admitted artifact.
    pub resource: String,
    /// Application-defined source and task reference. Immutable once bound.
    pub source: String,
    /// Worker public key.
    pub worker: nostr::PublicKey,
    /// Channel where the work takes place. It can differ from the artifact home.
    pub channel: Uuid,
    /// Optional conversation root within the work channel.
    pub root: Option<nostr::EventId>,
    /// True only after the client confirms the worker is inactive.
    pub archived: bool,
    /// Held dispatch reservation required to create or reactivate a worker.
    pub dispatch: Option<Uuid>,
}

/// Relay-private source admission declaration for an artifact write.
#[derive(Debug)]
pub enum Revision {
    /// Explicitly unbound write by a writer subject to admission.
    Unbound,
    /// Bound artifact metadata.
    Bound(Binding),
}

impl Revision {
    /// Decode the private declaration from a validated signed envelope.
    pub fn decode(
        event: &nostr::Event,
        executor: &nostr::Keys,
    ) -> Result<Option<Self>, &'static str> {
        let Some(value) = event.tags.iter().find_map(|tag| {
            let parts = tag.as_slice();
            (parts.first()?.as_str() == TAG)
                .then(|| parts.get(1))
                .flatten()
        }) else {
            return Ok(None);
        };
        if value == UNBOUND {
            return Ok(Some(Self::Unbound));
        }
        let plaintext = nostr::nips::nip44::decrypt(executor.secret_key(), &event.pubkey, value)
            .map_err(|_| "invalid artifact source admission")?;
        let binding: Binding =
            serde_json::from_str(&plaintext).map_err(|_| "invalid artifact source admission")?;
        if !(1..=MAX_SOURCE_BYTES).contains(&binding.source.len()) || binding.source.contains('\0')
        {
            return Err("invalid artifact source payload");
        }
        Ok(Some(Self::Bound(binding)))
    }
}

/// The content of the signed terminal inventory receipt.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    /// Tenant selected by the authenticated relay host.
    pub community: Uuid,
    /// Exact authenticated reader and scope owner.
    pub owner: nostr::PublicKey,
    /// Original source channel.
    pub channel: Uuid,
    /// Enrolled scope.
    pub scope: Uuid,
    /// Inventory generation captured in the reader's snapshot.
    pub generation: i64,
    /// Time that the relay opened the snapshot.
    pub started_at: u64,
}
