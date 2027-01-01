//! Domain-owned persistence implementations.

/// The activity list: conversations, threads and mentions for one person.
pub mod activity;
/// Explicit deployment-global admin report reads.
pub mod admin_moderation;
/// Agent roles an owner delegates to groups (NIP-OA).
pub mod agent_grant;
/// Community-scoped authentication allowlist persistence.
pub mod allowlist;
/// API token storage and lookup.
pub mod api_token;
/// Relay-scoped archived identity persistence (NIP-IA).
pub mod archived_identities;
/// Per-community hash-chain audit log storage.
pub mod audit_log;
/// Durable data backfills: lifecycle, claims, fenced batches and validation.
pub mod backfill;
/// Channel lifecycle and metadata persistence.
pub mod channel;
/// Opt-in per-channel historical import jobs and batched event writes.
pub mod channel_import;
/// Channel membership and roster persistence.
pub mod channel_members;
/// A relay operator makes a person an owner of a channel.
pub mod channel_owner_grant;
/// Community lifecycle and host-map persistence.
pub mod community;
/// Monotonic community auth policy and operator acceptance receipts.
pub mod community_auth;
/// Durable whole-community deletion lifecycle and PostgreSQL adapter.
pub mod deletion;
/// Direct message channel persistence.
pub mod dm;
/// Shared operator-global deletion workflow persistence.
pub mod entity_deletion;
/// Event storage and retrieval.
pub mod event;
/// Atomic event deletion and retention-free purging.
mod event_deletion;
/// App-owned push enqueue and channel TTL refresh for inserted events.
pub(crate) mod event_follow_up;
mod event_hydration;
/// Read-time repository access for NIP-34 metadata.
pub mod git_visibility;
/// Applying a membership authority's member list (NIP-MA).
pub mod membership_authority;
/// What changing a channel's membership authority writes.
pub(crate) mod membership_authority_change;
/// The lists a membership authority's channel accepted, kept for decisions.
pub(crate) mod membership_authority_lists;
/// The requests a membership authority's channel holds for it to decide.
pub mod membership_authority_requests;
/// Per-community NIP-FI issuer bindings.
pub mod nip_fi_binding;
/// Operator-global NIP-FI command replay seen-set and durable disconnect store.
pub mod nip_fi_disconnect;
/// Community allowlist storage and grant generations.
pub mod nip_fi_virtual;
/// Recent-first passes for newest-first `events` page reads.
pub(crate) mod recent_pass;
/// In-transaction parent checks for channel, user and relay-member references.
pub(crate) mod reference_check;
/// User-specific deletion submission and inventory preparation.
pub mod user_deletion;
/// Operator-global user restrictions and identity-lock primitives.
pub mod user_deletion_fences;
/// The per-user mentions index, written by an outbox worker.
pub mod user_mentions;
#[cfg(test)]
mod user_mentions_postgres_tests;

#[cfg(test)]
mod event_follow_up_postgres_tests;

#[cfg(test)]
mod event_floor_postgres_tests;

#[cfg(test)]
mod home_channel_postgres_tests;

#[cfg(test)]
mod home_channel_writers_postgres_tests;

#[cfg(test)]
mod moderation_home_backfill_postgres_tests;

#[cfg(test)]
mod deleted_reaction_removal_postgres_tests;

/// Backfill: the home channel id on old moderation rows.
pub mod moderation_home_backfill;

/// Backfill: the community tag on historical channel metadata.
pub mod channel_metadata_community_tag_backfill;

#[cfg(test)]
mod channel_metadata_community_tag_backfill_postgres_tests;

/// Home feed queries.
pub mod feed;
/// The governed Git land transaction.
pub mod git_land;
/// Git repository name registry (NIP-34 kind:30617).
pub mod git_repo;
/// Channels missing their relay-signed discovery events (kinds 39000–39002).
pub mod group_discovery;
/// Deployment-wide leader election over session advisory locks.
pub mod leader_lock;
pub mod media_backfill;
/// Compact viewer membership projections.
pub mod membership_snapshot;
/// Community moderation: reports, bans/timeouts, audit actions.
pub mod moderation;
/// Deployment-global operator-listener mention registrations and delivery queues.
pub mod operator_listener;
/// The generic transactional outbox.
pub mod outbox;
#[cfg(test)]
mod outbox_postgres_tests;
/// Monthly table partition management.
pub mod partition;
/// Private signer-owned accessory read progress.
pub mod personal_read;
/// NIP-PM channel pin list persistence.
pub mod pins;
/// Buzz product-feedback sidecar persistence.
pub mod product_feedback;
/// Community-scoped push lease and durable wake-outbox persistence.
pub mod push;
/// Reaction persistence.
pub mod reaction;
/// Complete own-author read-state snapshots.
pub mod read_state;
/// HTTP report-resolution enforcement state machine persistence.
pub mod relay_admin_actions;
/// Use-limited relay invite persistence (v2 opaque tokens).
pub mod relay_invite;
/// Relay-level membership persistence (NIP-43).
pub mod relay_members;
/// Deployment-global relay operator/moderator roster persistence.
pub mod relay_operators;
/// Event-reminder delivery query, claim, and release persistence.
pub mod reminder;
/// Replaceable-event persistence and coordinate locking.
pub mod replaceable;
/// NIP-SL schedule state and its conditional transitions.
pub mod scheduled_send;
/// Postgres full-text message and profile search.
pub mod search;
/// Queuing events stored before the search index existed.
pub mod search_backfill;
/// The deployment's search index generations: which index searches read.
pub mod search_index;
/// The durable queue between event admission and the search index.
pub mod search_outbox;
#[cfg(test)]
mod search_outbox_postgres_tests;
/// Durable completed snapshots from the isolated media-storage worker.
pub mod storage_accounting;
/// Thread metadata persistence.
pub mod thread;
/// Strict newest-first thread windows and auxiliary scans.
pub mod thread_window;
/// User profile persistence.
pub mod user;
/// Workflow, run, and approval persistence.
pub mod workflow;

/// NIP-AR artifact lifecycle and durable delivery.
pub mod artifact;

mod artifact_query;
/// Timestamp-based incremental artifact reads.
pub mod artifact_sync;
pub use artifact_query::{ArtifactSnapshot, SnapshotDenied};

#[cfg(test)]
mod artifact_postgres_tests;

#[cfg(test)]
mod legacy_channel_types_postgres_tests;

#[cfg(test)]
mod unlisted_channels_postgres_tests;

#[cfg(test)]
mod admin_adds_postgres_tests;

#[cfg(test)]
mod membership_authority_postgres_tests;

mod authority_metadata;

#[cfg(test)]
mod authority_metadata_postgres_tests;

#[cfg(test)]
mod membership_authority_lists_postgres_tests;

#[cfg(test)]
mod membership_authority_requests_postgres_tests;

#[cfg(test)]
mod membership_authority_change_postgres_tests;
#[cfg(test)]
mod membership_authority_plan_postgres_tests;

#[cfg(test)]
mod row_id_postgres_tests;

#[cfg(test)]
mod named_only_channels_postgres_tests;

#[cfg(test)]
mod channel_name_postgres_tests;

#[cfg(test)]
mod admission_postgres_tests;

#[cfg(test)]
mod agent_grant_postgres_tests;

#[cfg(test)]
mod channel_owner_grant_postgres_tests;

#[cfg(test)]
mod reference_check_postgres_tests;

/// Durable NIP-FI verified-profile projection state.
pub mod verified_profiles;

/// Live reference authorization and upload possession.
pub mod media;

#[cfg(test)]
mod media_postgres_tests;
#[cfg(test)]
mod message_edit_state_postgres_tests;

/// Transaction-bound audit-chain persistence.
pub mod audit;

/// Accepted Git governance documents.
pub mod governance;

/// Git approval and check evidence.
pub mod git_evidence;

/// Git grants an owner issues its agents, held by the community.
pub mod git_grants;

/// Authorized Git decision receipt pages.
pub mod git_receipts;
