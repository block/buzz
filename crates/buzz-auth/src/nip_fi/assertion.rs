//! The closed, provider-neutral normalized result of assertion validation
//! (`FI-INV-16`, canonical verifier).
//!
//! [`VerifiedAssertion`] is an origin-sealed value: its constructor is
//! crate-private, so an unverified claim set cannot be promoted into authority.
//! Every assertion transport feeds this one contract and none can fork final
//! admission.
//!
//! Per the settled spec ([NIP-FI.md](../../../../docs/nips/NIP-FI.md),
//! "Assertion validation"), the result carries the issuer-qualified identity,
//! the optional asserted key, the canonical claims/capabilities, the non-empty
//! `authority_deadlines`, both semantic contract identities, and the
//! `revalidation_dependencies`. Request/connection binding is *not* part of this
//! value: the actor comes from fresh Nostr proof and the request is sealed
//! separately during preparation.

use super::config::{AssertionPolicyId, TransportContractId};
use chrono::{DateTime, Utc};
use nostr::PublicKey;
use std::fmt;

/// The issuer-qualified identity `(iss, sub)` returned by validation. Email,
/// display name, employee number, and a bare `sub` are not identities. Equal
/// `sub` under different `iss` are distinct identities.
#[derive(Clone, PartialEq, Eq)]
pub struct FederatedIdentity {
    issuer: String,
    subject: String,
}

impl FederatedIdentity {
    /// The exact issuer.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The exact opaque subject.
    pub fn subject(&self) -> &str {
        &self.subject
    }
}

impl fmt::Debug for FederatedIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Redacted: identity is a private per-principal fact.
        f.write_str("FederatedIdentity([REDACTED])")
    }
}

/// A confidential handle to the exact compact JWS that produced a
/// [`VerifiedAssertion`]. Final admission revalidates the byte-identical
/// assertion against current state, so carrying the exact token lets a changed
/// key snapshot re-verify the same evidence and a removed key deny
/// (NIP-FI.md:240-249, :371-395). The handle is confidential: it deliberately
/// has no `Debug`, `Display`, or `serde` implementation, so the token cannot
/// leak through a formatting, logging, or serialization path. The exact bytes
/// are exposed only through [`Self::compact_jws`] for in-deployment
/// revalidation. Equality is by exact bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct ConfidentialAssertion {
    compact_jws: String,
}

impl ConfidentialAssertion {
    /// The exact compact JWS, for final-admission revalidation only. This is
    /// the sole read path; there is no `Debug`/`Display`/`serde` exposure.
    pub fn compact_jws(&self) -> &str {
        &self.compact_jws
    }
}

/// The exact key-snapshot member of `revalidation_dependencies`: the
/// verification-key identity, the snapshot generation that authenticated the
/// assertion, the key-snapshot hard deadline, and a confidential handle to the
/// exact compact JWS. A changed generation requires revalidation; a removed key
/// denies (NIP-FI.md:240-249).
#[derive(Clone, PartialEq, Eq)]
pub struct RevalidationDependencies {
    verification_key_id: String,
    key_snapshot_generation: u64,
    key_snapshot_hard_deadline: DateTime<Utc>,
    confidential_assertion: ConfidentialAssertion,
}

impl RevalidationDependencies {
    /// The `kid` of the JWK that verified the signature.
    pub fn verification_key_id(&self) -> &str {
        &self.verification_key_id
    }

    /// The generation of the key snapshot used for verification.
    pub const fn key_snapshot_generation(&self) -> u64 {
        self.key_snapshot_generation
    }

    /// The hard deadline of the key snapshot that authenticated the assertion.
    /// A bounds-class dependency: the sealed authority ends no later than this.
    pub const fn key_snapshot_hard_deadline(&self) -> DateTime<Utc> {
        self.key_snapshot_hard_deadline
    }

    /// The confidential handle to the exact compact JWS, for revalidation.
    pub const fn confidential_assertion(&self) -> &ConfidentialAssertion {
        &self.confidential_assertion
    }
}

impl fmt::Debug for RevalidationDependencies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RevalidationDependencies([REDACTED])")
    }
}

/// Who the verified key acts as, decided by the verifier from the token class,
/// the owner claim and the OAuth subject class. Never from profile evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorClass {
    /// A person acting for themselves: `nip-fi+jwt`, or `at+jwt` for a
    /// resource owner.
    Person,
    /// An agent key acting for a verified owner (`nip-fi-agent+jwt`).
    Agent,
    /// An OAuth client acting as itself (`at+jwt` client subject).
    Client,
}

/// The closed normalized result of a successful assertion validation.
///
/// Origin-sealed: only [`super::verifier`] can construct one.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedAssertion {
    identity: FederatedIdentity,
    virtual_issuer: bool,
    grant_generation: Option<i64>,
    profile_assertion: Option<super::public_profile::ProfileAssertion>,
    device_primary: Option<PublicKey>,
    asserted_key: Option<PublicKey>,
    owner: Option<PublicKey>,
    actor_class: ActorClass,
    capabilities: CanonicalCapabilities,
    authority_deadlines: Vec<DateTime<Utc>>,
    issued_at: DateTime<Utc>,
    assertion_policy_id: AssertionPolicyId,
    transport_contract_id: TransportContractId,
    revalidation_dependencies: RevalidationDependencies,
}

impl VerifiedAssertion {
    /// Crate-private constructor invoked only by the verifier after every check
    /// has passed. `authority_deadlines` must be non-empty.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn seal(
        issuer: String,
        subject: String,
        asserted_key: Option<PublicKey>,
        owner: Option<PublicKey>,
        actor_class: ActorClass,
        capabilities: CanonicalCapabilities,
        authority_deadlines: Vec<DateTime<Utc>>,
        issued_at: DateTime<Utc>,
        assertion_policy_id: AssertionPolicyId,
        transport_contract_id: TransportContractId,
        revalidation_dependencies: RevalidationDependencies,
    ) -> Self {
        debug_assert!(
            !authority_deadlines.is_empty(),
            "authority_deadlines must be non-empty"
        );
        Self {
            identity: FederatedIdentity { issuer, subject },
            virtual_issuer: false,
            grant_generation: None,
            profile_assertion: None,
            device_primary: None,
            asserted_key,
            owner,
            actor_class,
            capabilities,
            authority_deadlines,
            issued_at,
            assertion_policy_id,
            transport_contract_id,
            revalidation_dependencies,
        }
    }

    /// Crate-private constructor invoked only by [`super::virtual_issuer`]
    /// after every virtual-issuer verification check has passed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn seal_virtual(
        issuer: String,
        subject: String,
        asserted_key: PublicKey,
        owner: Option<PublicKey>,
        actor_class: ActorClass,
        authority_deadlines: Vec<DateTime<Utc>>,
        issued_at: DateTime<Utc>,
        assertion_policy_id: AssertionPolicyId,
        transport_contract_id: TransportContractId,
        revalidation_dependencies: RevalidationDependencies,
    ) -> Self {
        debug_assert!(
            !authority_deadlines.is_empty(),
            "authority_deadlines must be non-empty"
        );
        Self {
            identity: FederatedIdentity { issuer, subject },
            virtual_issuer: true,
            grant_generation: None,
            profile_assertion: None,
            device_primary: None,
            asserted_key: Some(asserted_key),
            owner,
            actor_class,
            capabilities: CanonicalCapabilities::from_pairs(Vec::new()),
            authority_deadlines,
            issued_at,
            assertion_policy_id,
            transport_contract_id,
            revalidation_dependencies,
        }
    }

    /// Optional output-only evidence; absent for OAuth client-subject assertions.
    pub fn profile_assertion(&self) -> Option<&super::public_profile::ProfileAssertion> {
        self.profile_assertion.as_ref()
    }

    /// A person’s original device key, only for an explicitly trusted DM service.
    /// Never substitutes for the asserted signer or grants general access.
    pub fn device_primary(&self) -> Option<PublicKey> {
        self.device_primary
    }

    pub(super) fn with_device_primary(mut self, key: Option<PublicKey>) -> Self {
        self.device_primary = key;
        self
    }

    pub(super) fn with_profile_assertion(
        mut self,
        value: Option<super::public_profile::ProfileAssertion>,
    ) -> Self {
        self.profile_assertion = value;
        self
    }

    /// The issuer-qualified identity.
    pub fn identity(&self) -> &FederatedIdentity {
        &self.identity
    }

    /// Returns `true` when this assertion was verified by the NIP-FI Nostr
    /// virtual issuer rather than an external JWT issuer.
    pub const fn is_virtual_issuer(&self) -> bool {
        self.virtual_issuer
    }

    /// The generation of the durable grant that admitted a virtual-issuer
    /// assertion, recorded by the relay after its authoritative grant read.
    /// Always `None` for a JWT issuer.
    pub const fn grant_generation(&self) -> Option<i64> {
        self.grant_generation
    }

    /// Record the grant generation the relay read for this virtual-issuer
    /// assertion. A JWT assertion is returned unchanged, so it can never carry
    /// one.
    pub fn with_grant_generation(mut self, generation: i64) -> Self {
        if self.virtual_issuer {
            self.grant_generation = Some(generation);
        }
        self
    }

    /// The key the assertion attests, when present. In attested-key enrollment
    /// this must equal the proven actor.
    pub const fn asserted_key(&self) -> Option<PublicKey> {
        self.asserted_key
    }

    /// The verified `nostr_owner_pubkey` of an agent assertion; `None` for a
    /// key acting for itself.
    pub const fn owner(&self) -> Option<PublicKey> {
        self.owner
    }

    /// The verifier's class for the asserted key.
    pub const fn actor_class(&self) -> ActorClass {
        self.actor_class
    }

    /// The canonical closed claims/capabilities carried by the assertion.
    pub const fn capabilities(&self) -> &CanonicalCapabilities {
        &self.capabilities
    }

    /// The non-empty set of authority deadlines. Every member bounds a lease.
    pub fn authority_deadlines(&self) -> &[DateTime<Utc>] {
        &self.authority_deadlines
    }

    /// The earliest offline authority deadline — the `upstream_authority_deadline`
    /// for `offline-jwt`, before any status witness is applied.
    pub fn upstream_authority_deadline(&self) -> DateTime<Utc> {
        self.authority_deadlines
            .iter()
            .copied()
            .min()
            .expect("authority_deadlines is non-empty by construction")
    }

    /// The verified signed `iat`: the time-checked claim, never optional
    /// profile evidence.  A `revoke_through` cutoff compares against this.
    pub const fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// The stable assertion-policy identity.
    pub const fn assertion_policy_id(&self) -> AssertionPolicyId {
        self.assertion_policy_id
    }

    /// The stable transport-contract identity.
    pub const fn transport_contract_id(&self) -> TransportContractId {
        self.transport_contract_id
    }

    /// The mutable dependencies that must be revalidated under current state.
    pub const fn revalidation_dependencies(&self) -> &RevalidationDependencies {
        &self.revalidation_dependencies
    }

    /// Test-only constructor: mint a minimal `VerifiedAssertion` for a given
    /// `asserted_key`.  All other fields are set to safe, arbitrary defaults.
    ///
    /// Used in unit tests that need to supply a `VerifiedAssertion` with a
    /// specific `asserted_key` without performing a real JWKS verification.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_for_test(asserted_key: nostr::PublicKey) -> Self {
        use chrono::Duration;
        Self::seal(
            "https://test.issuer.example".to_owned(),
            "test-subject".to_owned(),
            Some(asserted_key),
            None,
            ActorClass::Person,
            CanonicalCapabilities::from_pairs(vec![]),
            vec![Utc::now() + Duration::seconds(3600)],
            Utc::now(),
            AssertionPolicyId::zero(),
            TransportContractId::zero(),
            RevalidationDependencies::new(
                "test-kid".to_owned(),
                1,
                Utc::now() + Duration::seconds(3600),
                "test.header.sig".to_owned(),
            ),
        )
    }
}

impl fmt::Debug for VerifiedAssertion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VerifiedAssertion([REDACTED])")
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl VerifiedAssertion {
    /// Test-only factory for building `VerifiedAssertion` fixtures without
    /// going through the full JWT/JWKS verification path. NOT available in
    /// production builds.
    ///
    /// # Panics
    ///
    /// Panics when `authority_deadlines` is empty — an empty set violates the
    /// non-empty invariant that `upstream_authority_deadline()` relies on.
    pub fn for_test(
        asserted_key: Option<PublicKey>,
        authority_deadlines: Vec<DateTime<Utc>>,
    ) -> Self {
        assert!(
            !authority_deadlines.is_empty(),
            "VerifiedAssertion::for_test: authority_deadlines must be non-empty \
             (upstream_authority_deadline() panics on empty)"
        );
        use super::config::{AssertionPolicyId, TransportContractId};
        Self {
            identity: FederatedIdentity {
                issuer: "test-issuer".to_string(),
                subject: "test-subject".to_string(),
            },
            virtual_issuer: false,
            grant_generation: None,
            asserted_key,
            profile_assertion: None,
            device_primary: None,
            owner: None,
            actor_class: ActorClass::Person,
            capabilities: CanonicalCapabilities::from_pairs(vec![]),
            authority_deadlines,
            issued_at: Utc::now(),
            assertion_policy_id: AssertionPolicyId::zero(),
            transport_contract_id: TransportContractId::zero(),
            revalidation_dependencies: RevalidationDependencies {
                verification_key_id: "test-kid".to_string(),
                key_snapshot_generation: 0,
                key_snapshot_hard_deadline: DateTime::<Utc>::MAX_UTC,
                confidential_assertion: ConfidentialAssertion {
                    compact_jws: "test.test.test".to_string(),
                },
            },
        }
    }

    /// Test-only: the same assertion as an agent assertion owned by `owner`.
    #[must_use]
    pub fn with_owner_for_test(mut self, owner: PublicKey) -> Self {
        self.owner = Some(owner);
        self.actor_class = ActorClass::Agent;
        self
    }

    /// Test-only: the same assertion with verified signed `iat` `issued_at`.
    #[must_use]
    pub fn with_issued_at_for_test(mut self, issued_at: DateTime<Utc>) -> Self {
        self.issued_at = issued_at;
        self
    }
}

impl RevalidationDependencies {
    pub(super) fn new(
        verification_key_id: String,
        key_snapshot_generation: u64,
        key_snapshot_hard_deadline: DateTime<Utc>,
        compact_jws: String,
    ) -> Self {
        Self {
            verification_key_id,
            key_snapshot_generation,
            key_snapshot_hard_deadline,
            confidential_assertion: ConfidentialAssertion { compact_jws },
        }
    }
}

/// A closed, deterministically encoded set of authorization claims/capabilities
/// captured from the assertion. Only claim names the policy explicitly reads
/// enter it; unchecked claims never do. The canonical encoding sorts by
/// `(name, value)` and deduplicates so equal authoritative input yields
/// byte-equal capabilities regardless of token order or repetition.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct CanonicalCapabilities {
    // Sorted by (key, value) and deduplicated for a deterministic canonical
    // encoding.
    entries: Vec<(String, String)>,
}

impl CanonicalCapabilities {
    /// Build from a set of `(claim_name, value)` pairs, canonicalized by
    /// `(name, value)` order with duplicates removed. Membership-set semantics:
    /// a repeated pair carries no more authority than a single occurrence.
    pub(super) fn from_pairs(mut entries: Vec<(String, String)>) -> Self {
        entries.sort();
        entries.dedup();
        Self { entries }
    }

    /// The canonical `(name, value)` entries in sorted order.
    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    /// Whether any capability claim was captured.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl fmt::Debug for CanonicalCapabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CanonicalCapabilities([REDACTED])")
    }
}
