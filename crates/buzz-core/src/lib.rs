#![deny(unsafe_code)]
#![warn(missing_docs)]
//! `buzz-core` — zero-I/O foundation types for the Buzz relay.
//!
//! Provides [`StoredEvent`], filter matching, kind constants, and event
//! verification. All other Buzz crates depend on this one.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

/// NIP-AM: Agent Turn Metric — payload type and encrypt/decrypt helpers.
pub mod agent_turn_metric;
/// Whether a message earns a person's attention: the one rule unread,
/// mentions and DM resurfacing share.
pub mod attention;
/// Channel and membership enums shared across crates.
pub mod channel;
/// One-shot WebSocket lookup of a listed channel's signed metadata.
pub mod channel_lookup;
/// Community roles, grants and settings shared across crates.
pub mod community;
/// NIP-AE Agent Engrams — slug grammar, conversation key, d-tag derivation,
/// body parse/serialize, envelope build/validate, head selection.
pub mod engram;
/// Relay-side error types.
pub mod error;
/// Relay-side event wrapper with verification tracking.
pub mod event;
/// NIP-01 subscription filter matching.
pub mod filter;
/// Git permission types — ref patterns, protection rules, policy evaluation.
pub mod git_perms;
/// Signed governance command and document contract.
pub mod governance;
/// Shared outbound HTTP client builder with safe defaults (`http-client` feature).
#[cfg(feature = "http-client")]
pub mod http;
/// Shared invite-link contract constants.
pub mod invite;
/// Buzz kind number registry — custom event type constants.
pub mod kind;
/// NIP-MA membership authority — reading an authority-signed member list.
pub mod membership_authority;
/// Network utilities — SSRF-safe IP classification.
pub mod network;
/// NIP-10 thread-marker parsing — shared `root`/`reply` marker resolver.
pub mod nip10;
/// NIP-FI mode and community rollout policy, shared by the relay and DB writes.
pub mod nip_fi;
/// Agent observer frame helpers.
pub mod observer;
/// NIP-AB device pairing — crypto primitives, message types, and errors.
pub mod pairing;
/// Signed, channel-scoped extension-panel manifest types.
pub mod panel;
/// Presence status types shared across crates.
pub mod presence;
/// NIP-PMA owner-encrypted private managed-agent wire codec.
pub mod private_managed_agent;
/// Canonical relay runtime identities.
pub mod relay;
/// Application-generated row ids (UUIDv7).
pub mod row_id;
/// Tenant identity — the server-resolved community key carried on scoped paths.
pub mod tenant;
/// NIP-CW thread-mode normalized newest-first window contract.
pub mod thread_window;
/// Schnorr signature and event ID verification.
pub mod verification;

pub use error::VerificationError;
pub use event::StoredEvent;
pub use nostr::{Event, EventId, Filter, Keys, Kind, PublicKey};
pub use panel::{PanelManifest, PanelManifestError};
pub use presence::PresenceStatus;
pub use row_id::new_row_id;
pub use tenant::{normalize_host, CommunityId, TenantContext};
pub use verification::verify_event;

#[cfg(any(test, feature = "test-utils"))]
/// Test helper utilities for creating events and stored events.
pub mod test_helpers {
    use crate::StoredEvent;
    use chrono::Utc;
    use nostr::{EventBuilder, Keys, Kind};

    /// Create a signed test event with the given kind and random keys.
    pub fn make_event(kind: Kind) -> nostr::Event {
        let keys = Keys::generate();
        EventBuilder::new(kind, "test")
            .tags([])
            .sign_with_keys(&keys)
            .expect("sign")
    }

    /// Create a signed test event with the given keys and kind.
    pub fn make_event_with_keys(keys: &Keys, kind: Kind) -> nostr::Event {
        EventBuilder::new(kind, "test")
            .tags([])
            .sign_with_keys(keys)
            .expect("sign")
    }

    /// Create a [`StoredEvent`] wrapper around a test event.
    pub fn make_stored_event(kind: Kind, channel_id: Option<uuid::Uuid>) -> StoredEvent {
        StoredEvent::with_received_at(make_event(kind), Utc::now(), channel_id, true)
    }
}

/// NIP-AR channel artifact envelope and limits.
pub mod artifact;
/// NIP-AR sync filter parsing and limits.
pub mod artifact_sync;

/// Local media reference extraction.
pub mod media;
