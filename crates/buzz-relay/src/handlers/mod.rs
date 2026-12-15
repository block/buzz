#[cfg(test)]
mod addressed_postgres_tests;
/// NIP-42 authentication handler.
pub mod admin_action_worker;
#[cfg(test)]
mod admin_adds_postgres_tests;
pub mod admin_outbox_worker;
mod agent_grant;
#[cfg(test)]
mod agent_grant_postgres_tests;
/// NIP-AR Sync subscriptions.
pub mod artifact_sync;
#[cfg(test)]
mod artifact_sync_postgres_tests;
pub mod auth;
pub mod authority_discovery_worker;
#[cfg(test)]
mod authority_metadata_postgres_tests;
/// Pure NIP-29 channel membership-authority decisions (kinds 9000/9001/9022).
pub mod channel_authz;
/// Publishes the roster and channel notice of an operator's channel owner grant.
pub mod channel_owner_grant_notice;
#[cfg(test)]
mod channel_owner_grant_notice_postgres_tests;
/// Subscription close (CLOSE) handler.
pub mod close;
/// Per-key single-flight refresh with a minimum interval.
pub mod coalesced_refresh;
/// Command executor — transactional processing for command kinds.
pub mod command_executor;
#[cfg(test)]
mod community_grants_postgres_tests;
/// Relay-operator community provisioning HTTP support.
pub mod community_provisioning;
/// NIP-45 COUNT handler.
pub mod count;
#[cfg(test)]
mod create_with_members_postgres_tests;
#[cfg(test)]
mod deletion_postgres_tests;
/// Republishing channel discovery events a failed emission left missing.
pub mod discovery_repair;
#[cfg(test)]
mod discovery_repair_postgres_tests;
#[cfg(test)]
mod dm_growth_postgres_tests;
#[cfg(test)]
mod edit_metadata_postgres_tests;
/// EVENT handler — WS dispatcher → ingest pipeline → fan-out.
pub mod event;
#[cfg(test)]
mod event_virtual_fanout_postgres_tests;
#[cfg(test)]
mod git_grant_postgres_tests;
mod governance;
#[cfg(test)]
mod governance_postgres_tests;
#[cfg(test)]
mod group_gates_postgres_tests;
#[cfg(test)]
mod group_mentions_postgres_tests;
#[cfg(test)]
pub(crate) mod group_state_postgres_tests;
/// Rules for groups (`channel_type = group`).
pub(crate) mod groups;
#[cfg(test)]
mod groups_postgres_tests;
#[cfg(test)]
mod home_id_h_tag_postgres_tests;
/// NIP-IA identity archive request handler (kinds 9035–9036).
pub mod identity_archive;
/// imeta tag validation helpers.
pub mod imeta;
/// Transport-neutral event ingestion pipeline.
pub mod ingest;
/// Local media publication authorization.
pub mod media_access;
pub(crate) mod membership_authority;
#[cfg(test)]
mod membership_authority_authority_only_handoff_postgres_tests;
#[cfg(test)]
mod membership_authority_authority_only_postgres_tests;
#[cfg(test)]
mod membership_authority_authority_only_requests_postgres_tests;
#[cfg(test)]
mod membership_authority_current_list_postgres_tests;
#[cfg(test)]
mod membership_authority_effects_postgres_tests;
#[cfg(test)]
mod membership_authority_legacy_postgres_tests;
#[cfg(test)]
mod membership_authority_list_grants_postgres_tests;
#[cfg(test)]
mod membership_authority_list_postgres_tests;
#[cfg(test)]
mod membership_authority_postgres_tests;
#[cfg(test)]
mod membership_authority_retry_postgres_tests;
#[cfg(test)]
mod membership_authority_starter_postgres_tests;
#[cfg(test)]
mod membership_authority_token_postgres_tests;
#[cfg(test)]
mod membership_decision_postgres_tests;
#[cfg(test)]
mod membership_notice_postgres_tests;
pub(crate) mod membership_request;
#[cfg(test)]
mod membership_request_postgres_tests;
#[cfg(test)]
mod membership_request_read_postgres_tests;
#[cfg(test)]
mod membership_request_store_postgres_tests;
#[cfg(test)]
mod mentionable_groups_postgres_tests;
/// Community moderation authorization seam (capability helper).
pub mod moderation_authz;
/// Community moderation command handler (kinds 9040–9044).
pub mod moderation_commands;
/// Relay-signed moderation notice DMs.
pub mod moderation_notices;
/// Multi-node fan-out: Redis events to local subscribers, with lossless lag handling.
pub mod multinode_fanout;
#[cfg(test)]
mod nip34_visibility_postgres_tests;
#[cfg(test)]
mod observer_postgres_tests;
#[cfg(test)]
mod payload_metrics_postgres_tests;
mod pins;
#[cfg(test)]
mod pins_postgres_tests;
/// Product-feedback validation + deployment sidecar persistence.
pub mod product_feedback;
#[allow(dead_code, missing_docs)]
pub mod push_lease;
#[cfg(test)]
mod put_user_postgres_tests;
/// NIP-43 relay membership admin command handler (kinds 9030–9032).
pub mod relay_admin;
/// NIP-ER due-time delivery of reminders: the due-item worker and the shared delivery.
pub mod reminder_delivery;
#[cfg(test)]
mod reminder_delivery_postgres_tests;
#[cfg(test)]
mod remove_user_postgres_tests;
/// NIP-56 report (kind:1984) validation + moderation queue persistence.
pub mod report;
/// HTTP report-resolution orchestrations for the deployment admin API (Phase 2).
pub mod report_resolution;
/// REQ handler — subscribe, deliver historical events, then EOSE.
pub mod req;
#[cfg(test)]
mod schedule_privacy_postgres_tests;
/// NIP-SL release of due schedules.
pub mod scheduled_release;
#[cfg(test)]
mod scheduled_release_postgres_tests;
#[cfg(test)]
mod scheduled_release_ungranted_postgres_tests;
/// NIP-SL scheduled sends.
pub(crate) mod scheduled_send;
#[cfg(test)]
mod scheduled_send_postgres_tests;
#[cfg(test)]
mod search_backend_postgres_tests;
/// NIP-29 and NIP-25 side-effect handlers.
pub mod side_effects;
mod solo_member_role;
#[cfg(test)]
mod solo_member_role_postgres_tests;
#[cfg(test)]
mod system_channel_postgres_tests;
/// Per-filter query scope for system channels.
pub(crate) mod system_channels;
#[cfg(test)]
mod tag_pushdown_postgres_tests;

/// Extract an optional TTL (in seconds) from a Nostr event's `ttl` tag,
/// applying the server-side override when configured.
///
/// Returns `None` when the event carries no `ttl` tag — the channel is permanent.
pub fn resolve_ttl(event: &nostr::Event, ephemeral_ttl_override: Option<i32>) -> Option<i32> {
    let from_tag: Option<i32> = event.tags.iter().find_map(|t| {
        if t.kind().to_string() == "ttl" {
            t.content().and_then(|s| s.parse::<i32>().ok())
        } else {
            None
        }
    });

    match (from_tag, ephemeral_ttl_override) {
        (Some(original), Some(ovr)) => {
            tracing::debug!(
                original,
                override_val = ovr,
                "Applying BUZZ_EPHEMERAL_TTL_OVERRIDE"
            );
            Some(ovr)
        }
        (ttl, _) => ttl,
    }
}

/// NIP-AR artifact lifecycle.
pub mod artifact;
