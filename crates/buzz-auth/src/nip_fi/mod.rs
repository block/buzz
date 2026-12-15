//! NIP-FI federated-identity authorization — assertion verifier, JWKS runtime,
//! startup validation, and discovery.

/// The client-attached transport header for federated-identity assertions.
///
/// `Authorization` remains reserved for NIP-98; this separate header avoids
/// conflating authentication schemes at the relay ingress.
/// ([NIP-FI.md](../../../docs/nips/NIP-FI.md), "Client-attached transport")
pub const CLIENT_ATTACHED_HEADER: &str = "Nostr-Federated-Identity";

pub mod assertion;
pub mod command;
pub mod command_replay;
pub mod community;
pub mod config;
pub mod denial;
pub mod deny_map;
pub mod discovery;
pub mod jwks;
pub mod provision;
pub mod public_profile;
pub mod startup;
pub mod verifier;
pub mod virtual_issuer;

pub use assertion::{
    ActorClass, CanonicalCapabilities, ConfidentialAssertion, FederatedIdentity,
    RevalidationDependencies, VerifiedAssertion,
};
pub use command::{
    CommandError, CommandIssuerPolicy, CommandPolicyError, CommandResult, CommandVerifier,
    COMMAND_JWT_TYP, MAX_COMMAND_AGE_SECONDS,
};
#[cfg(any(test, feature = "test-utils"))]
pub use command_replay::InMemoryCommandReplayGuard;
pub use command_replay::{
    command_replay_key, namespaced_command_replay_key, ClaimOutcome, CommandClaim,
    CommandReplayGuard, LoadDenies, LoadDeniesError, COMMAND_REPLAY_PREFIX,
    SHADOW_COMMAND_REPLAY_PREFIX,
};
pub use community::{CommunityBinding, CommunityBindingError};
pub use config::{
    AssertionPolicyId, ClientSubjectPosture, FreshnessClass, IssuerPolicy, IssuerPolicyError,
    IssuerRegistry, SubjectClass, SubjectClassContract, TokenClass, TransportContractId,
    NOSTR_OWNER_PUBKEY_CLAIM, NOSTR_PUBKEY_CLAIM, OAUTH_CLIENT_ID_CLAIM,
};
pub use denial::DenialClass;
pub use deny_map::{
    CrossPodMergeResult, DenyEntry, DenyScope, DenySetFull, DenyStatus, IssuerCapacity,
    NipFiDenyMap,
};
pub use discovery::{
    AssertionFreshnessDiscovery, FederatedIdentityDiscovery, FreshnessClassDiscovery,
};
pub use jwks::{
    HttpJwksFetcher, IssuerJwksConfig, JwksFetchError, JwksFetcher, JwksSourceContract,
    ProductionJwksSource,
};

#[cfg(any(test, feature = "test-utils"))]
pub use jwks::ToggleJwksFetcher;
pub use provision::{BindRefusal, ProvisionBindingError, ProvisionBindingPolicy};
pub use startup::{
    validate_nip_fi_config, validate_nip_fi_config_allow_empty_registry, NipFiMode,
    NipFiStartupError,
};
pub use verifier::{
    AssertionKeySet, FederatedAssertionVerifier, IssuerKeySource, VerifierError, VerifyAssertion,
};
pub use virtual_issuer::{
    build_delegated_virtual_assertion_event, build_delegated_virtual_assertion_event_with_auth_tag,
    build_self_virtual_assertion_event, default_delegation_conditions,
    encode_virtual_assertion_header, encode_virtual_assertion_payload, is_virtual_issuer,
    verify_virtual_issuer_event, verify_virtual_issuer_event_at, virtual_issuer_audience,
    virtual_issuer_id, VirtualAssertionBuildError, VirtualIssuerPolicy, VirtualIssuerPolicyError,
    DEFAULT_VIRTUAL_MAX_ASSERTION_AGE_SECONDS, DEFAULT_VIRTUAL_SKEW_SECONDS,
    MAX_VIRTUAL_EVENT_BYTES, VIRTUAL_ISSUER_EVENT_KIND, VIRTUAL_ISSUER_PREFIX,
    VIRTUAL_ISSUER_SCHEME,
};

#[cfg(any(test, feature = "test-utils"))]
pub use verifier::StaticIssuerKeySource;
