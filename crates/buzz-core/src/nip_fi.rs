//! Shared NIP-FI protocol constants, mode and deterministic community rollout policy.

/// Reserved namespace for community allowlist issuers.
pub const VIRTUAL_ISSUER_PREFIX: &str = "urn:buzz:nip-fi:allowlist:";

/// Maximum clock difference for an allowlist command, including its replay receipt.
pub const MAX_COMMAND_AGE_SECONDS: u64 = 120;

/// Variant names are stable contract values; do not rename without a
/// `VERIFIER_CONTRACT_VERSION` bump. The default is `Off`, so a `Db` built
/// without relay configuration never enforces NIP-FI on delegated writes;
/// relay startup always sets the configured mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NipFiMode {
    /// NIP-FI is disabled. Protected ingresses are unreachable or absent.
    #[default]
    Off,
    /// Production enforcement: every protected ingress requires valid
    /// federated assertion evidence. The relay must validate its runtime
    /// configuration before accepting traffic in this mode.
    Enforce,
    /// All protected routes deny unconditionally. Used when a prior
    /// enforce-mode deployment was misconfigured and must fail closed while
    /// the operator repairs configuration. [FI-INV-14]
    DenyProtected,
    /// Evaluates evidence as `Enforce` would but only records the verdict;
    /// admission is identical to `Off`.
    Shadow,
}

impl NipFiMode {
    /// Enforce stored community requirements only in Shadow; Off disables FI.
    /// Repair mode remains unconditional.
    pub const fn with_requirement(self, required: bool) -> Self {
        if self.denies_unconditionally() {
            self
        } else if self.observes_only() && required {
            Self::Enforce
        } else {
            self
        }
    }

    /// Relay modes govern only the configured JWT issuers. Virtual evidence
    /// names a community's own allowlist, which its operator switch governs,
    /// so a request presenting it is enforced in every mode but repair.
    pub const fn with_virtual_evidence(self, presented: bool) -> Self {
        if presented && !self.denies_unconditionally() {
            Self::Enforce
        } else {
            self
        }
    }

    /// Fail closed when a dependency needed to decide policy is unavailable.
    pub const fn unavailable() -> Self {
        Self::DenyProtected
    }

    /// NIP-FI is disabled.
    pub const fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    /// Admission may deny on NIP-FI grounds; other modes admit as `Off`.
    pub const fn restricts(self) -> bool {
        match self {
            Self::Enforce | Self::DenyProtected => true,
            Self::Off | Self::Shadow => false,
        }
    }

    /// The full enforce configuration is loaded and evidence is evaluated.
    pub const fn evaluates(self) -> bool {
        match self {
            Self::Enforce | Self::Shadow => true,
            Self::Off | Self::DenyProtected => false,
        }
    }

    /// Evidence is evaluated and its verdict is authoritative.
    pub const fn enforces(self) -> bool {
        self.restricts() && self.evaluates()
    }

    /// Every protected request is denied without evaluating evidence.
    pub const fn denies_unconditionally(self) -> bool {
        self.restricts() && !self.evaluates()
    }

    /// Evidence is evaluated only to record its would-be verdict.
    pub const fn observes_only(self) -> bool {
        self.evaluates() && !self.restricts()
    }
}

/// Process-wide settings that combine with a community's stored requirement.
#[derive(Clone, Copy, Debug, Default)]
pub struct CommunityPolicy {
    /// The serving process's configured NIP-FI mode.
    pub mode: NipFiMode,
    /// Percentage of communities that enforce NIP-FI in shadow mode.
    pub enforce_percent: u8,
}

impl CommunityPolicy {
    /// The stored requirement plus the shadow rollout cohort.
    pub fn required(self, community_id: uuid::Uuid, stored: bool) -> bool {
        stored || (self.mode.observes_only() && rollout_bucket(community_id) < self.enforce_percent)
    }

    /// What the serving process enforces for this community.
    pub fn effective_mode(self, community_id: uuid::Uuid, stored: bool) -> NipFiMode {
        self.mode
            .with_requirement(self.required(community_id, stored))
    }
}

/// Stable rollout bucket in `0..100`: SHA-256 of the UUID's RFC 4122 bytes,
/// first 8 bytes as a big-endian `u64`, mod 100. Raising the percentage only
/// adds communities.
pub fn rollout_bucket(community_id: uuid::Uuid) -> u8 {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(community_id.as_bytes());
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(&digest[..8]);
    let head = u64::from_be_bytes(prefix);
    (head % 100) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    // Frozen: changing the hash reshuffles every rollout cohort.
    #[test]
    fn rollout_bucket_golden_vectors() {
        for (id, bucket) in [
            ("00000000-0000-0000-0000-000000000000", 69),
            ("ffffffff-ffff-ffff-ffff-ffffffffffff", 77),
            ("6ba7b810-9dad-11d1-80b4-00c04fd430c8", 11),
            ("123e4567-e89b-12d3-a456-426614174000", 22),
        ] {
            assert_eq!(rollout_bucket(id.parse().unwrap()), bucket, "{id}");
        }
    }
}
