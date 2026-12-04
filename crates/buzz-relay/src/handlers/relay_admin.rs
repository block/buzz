//! NIP-43 relay membership and Buzz community admin command handler (kinds
//! 9030–9034, 9037).
//!
//! These events are processed directly — they mutate the `relay_members` table
//! and return without being stored as regular Nostr events.
//!
//! ## Permission matrix
//!
//! | Kind | Operation       | Required sender role |
//! |------|-----------------|----------------------|
//! | 9030 | Add member      | admin or owner       |
//! | 9031 | Remove member   | admin or owner       |
//! | 9032 | Change role     | owner only           |
//! | 9033 | Set workspace profile (icon) | admin or owner; on an open relay whose community has no admin/owner row at all, any authenticated sender (see [`may_set_workspace_profile`]) |
//! | 9034 | Set grant (such as maintainer) | owner for an admin or member target; admin for a member target |
//! | 9037 | Set community settings (channel creation) | admin or owner |

use buzz_db::Scope;
use std::sync::Arc;

use nostr::Event;
use tracing::{info, warn};

use buzz_core::community::{ChannelCreationPolicy, CommunityGrant};
use buzz_core::kind::{
    RELAY_ADMIN_ADD_MEMBER, RELAY_ADMIN_CHANGE_ROLE, RELAY_ADMIN_REMOVE_MEMBER,
    RELAY_ADMIN_SET_COMMUNITY_SETTINGS, RELAY_ADMIN_SET_GRANT, RELAY_ADMIN_SET_WORKSPACE_PROFILE,
};
use buzz_core::tenant::TenantContext;
use buzz_db::relay_members::{GrantResult, RemoveResult};

use crate::handlers::side_effects::{
    auto_join_default_channels, fan_out_nip43_membership_list, publish_nip43_member_added,
    publish_nip43_member_removed,
};
use crate::state::AppState;

/// Extract the hex pubkey from the first `p` tag, returning it as a `String`.
fn extract_p_tag_hex(event: &Event) -> Option<String> {
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(|s| s.as_str()) == Some("p") {
            if let Some(val) = parts.get(1).map(|s| s.as_str()) {
                // Must be exactly 64 hex chars (uncompressed pubkey representation).
                if val.len() == 64 && val.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

/// The `["grant", <name>, "true"|"false"]` tag of a kind:9034.
fn extract_grant_change(event: &Event) -> Result<(CommunityGrant, bool), String> {
    let mut tags = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) == Some("grant"));
    let (Some(tag), None) = (tags.next(), tags.next()) else {
        return Err("kind:9034 requires exactly one grant tag".to_string());
    };
    match tag.as_slice() {
        [_, name, value] => {
            let grant = name.parse::<CommunityGrant>()?;
            let enabled = match value.as_str() {
                "true" => true,
                "false" => false,
                other => {
                    return Err(format!(
                        "invalid grant value: {other} (must be \"true\" or \"false\")"
                    ))
                }
            };
            Ok((grant, enabled))
        }
        _ => Err("grant tag must be [\"grant\", <name>, \"true\"|\"false\"]".to_string()),
    }
}

/// Extract the value of the first tag with the given name.
fn extract_tag_value(event: &Event, name: &str) -> Option<String> {
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(|s| s.as_str()) == Some(name) {
            return parts.get(1).map(|s| s.to_string());
        }
    }
    None
}

/// Maximum accepted workspace icon https URL length.
const MAX_WORKSPACE_ICON_URL_LEN: usize = 2048;

/// Maximum accepted workspace icon data-URL length (~96 KB of base64 ≈ 72 KB
/// image — generous for a 128px icon).
const MAX_WORKSPACE_ICON_DATA_URL_LEN: usize = 98_304;

/// Validate a workspace icon: empty (clear), an http(s) URL, or an inline
/// `data:image/*` URL (what the desktop publishes — it renders across
/// workspaces without cross-relay media fetches).
fn validate_workspace_icon(icon: &str) -> Result<(), String> {
    if icon.is_empty() {
        return Ok(());
    }
    if icon.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("icon contains invalid characters".to_string());
    }
    if icon.starts_with("data:image/") {
        if icon.len() > MAX_WORKSPACE_ICON_DATA_URL_LEN {
            return Err(format!(
                "icon data URL too long: {} bytes (max {MAX_WORKSPACE_ICON_DATA_URL_LEN})",
                icon.len()
            ));
        }
        return Ok(());
    }
    if !icon.starts_with("https://") && !icon.starts_with("http://") {
        return Err("icon must be an http(s) URL or data:image/* URL".to_string());
    }
    if icon.len() > MAX_WORKSPACE_ICON_URL_LEN {
        return Err(format!(
            "icon URL too long: {} bytes (max {MAX_WORKSPACE_ICON_URL_LEN})",
            icon.len()
        ));
    }
    Ok(())
}

/// Whether `sender_role` may set the workspace profile (kind:9033).
///
/// Closed relays (`membership_enforced == true`) require an `admin`/`owner`
/// row in `relay_members` — the enforced roster is the authority. Open relays
/// don't *enforce* the roster, but the data can still exist: startup
/// bootstraps `RELAY_OWNER_PUBKEY` as `owner` regardless of the flag
/// (`main.rs`), as does operator provisioning. So the rule is steward-wins:
///
/// - a steward (any admin/owner row) exists → admin/owner only, exactly like
///   a closed relay. An open relay with a configured owner keeps its icon
///   owner-controlled instead of last-write-wins for every authenticated key.
/// - genuinely rosterless (e.g. a community created by
///   `ensure_configured_community`, which writes no owner row) → any
///   NIP-42-authenticated sender may set the icon, mirroring how open relays
///   gate every other write. Without this the icon is permanently unsettable:
///   the desktop deliberately shows the icon editor on open relays (see
///   `canEditIcon` in `EditCommunityDialog.tsx`, #2640) and defers to this
///   relay-side check, which used to always say no.
fn may_set_workspace_profile(
    sender_role: &str,
    membership_enforced: bool,
    community_has_steward: bool,
) -> bool {
    if !membership_enforced && !community_has_steward {
        return true;
    }
    sender_role == "admin" || sender_role == "owner"
}

/// A relay-admin command failure, carrying the *category* of the failure so
/// the ingest seam can map it to the right NIP-01 prefix and HTTP status.
///
/// The category is part of the security contract, not cosmetics: a ban must
/// surface as `blocked:` / HTTP 403 (like every other durable-restriction
/// refusal), and a restriction-lookup outage must surface as a 500 rather than
/// a client-side 400 that reads as "your request was malformed". Mirrors
/// [`super::push_lease::AcceptError`] and its `map_push_accept_error` seam.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RelayAdminError {
    /// Sender is under a durable community ban — `blocked:` / HTTP 403. The
    /// source says whether its own row or its owner's decided it.
    Banned(crate::handlers::auth::BanSource),
    /// Validation or authorization refusal, or a legacy command failure.
    /// Encoded as `invalid:` / HTTP 400.
    Rejected(String),
    /// A database lookup or write failed —
    /// `error:` / HTTP 500.
    Internal(String),
    /// Grant persistence failed — `error:` / HTTP 500.
    GrantWriteFailed,
}

impl From<String> for RelayAdminError {
    fn from(reason: String) -> Self {
        Self::Rejected(reason)
    }
}

/// Decide whether a durable restriction state admits a relay-admin command.
///
/// Ban only, deliberately: a timeout is a write-block on *content*, and
/// `ingest_event` exempts relay-admin kinds from its durable write-path gate
/// precisely so restricted-but-not-banned admins retain their administrative
/// capability. Mirrors `moderation_commands::ensure_actor_not_banned`.
///
/// Split out as a pure function so the admission rule itself is unit-testable
/// without a live relay: the end-to-end HTTP test proves the transport, this
/// proves the decision.
fn admits_relay_admin_command(
    restriction: &buzz_db::moderation::RestrictionState,
) -> Result<(), RelayAdminError> {
    if restriction.banned {
        return Err(RelayAdminError::Banned(
            crate::handlers::auth::BanSource::of(restriction),
        ));
    }
    Ok(())
}

/// Maps a grant write's outcome to the command result. A ban first seen under
/// the write's locks is refused as `blocked:`, like the admission check.
fn grant_outcome_result(outcome: GrantResult) -> Result<(), RelayAdminError> {
    match outcome {
        GrantResult::Changed | GrantResult::Unchanged => Ok(()),
        GrantResult::ActorBanned { own_banned } => Err(RelayAdminError::Banned(if own_banned {
            crate::handlers::auth::BanSource::Own
        } else {
            crate::handlers::auth::BanSource::Owner
        })),
        GrantResult::ActorNotAllowed => Err("actor not authorized: must be admin or owner"
            .to_string()
            .into()),
        GrantResult::NotFound => Err("target is not a member of this community"
            .to_string()
            .into()),
        GrantResult::RoleNotAllowed => {
            Err("actor not authorized: cannot change this member's grants"
                .to_string()
                .into())
        }
    }
}

/// A member write that failed after validation.
#[derive(Debug)]
pub(crate) enum MemberWriteError {
    /// The database write failed; nothing changed.
    Database(buzz_db::DbError),
    /// The row is gone, but closing live access failed. Retrying the removal
    /// retries the revoke.
    RevokeIncomplete(String),
}

/// Whose authority a removal uses: an admin removes only members; an owner
/// (or the deployment operator) removes anyone but an owner.
#[derive(Clone, Copy)]
pub(crate) enum RemoveAs {
    Owner,
    Admin,
}

/// Add `target_hex` as `role`, the effect of a kind:9030 add. Idempotent: an
/// existing member keeps its role. Announces kind:8000 only on insert, then
/// resumes default-channel joins and republishes the kind:13534 roster.
/// Returns whether a row was inserted.
pub(crate) async fn add_member(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_hex: &str,
    role: &str,
    actor_hex: &str,
) -> Result<bool, buzz_db::DbError> {
    let write = state
        .db
        .add_relay_member_with_default_channels(
            Scope::Home(tenant.community()),
            target_hex,
            role,
            actor_hex,
            &state.relay_keypair,
        )
        .await?;
    let was_inserted = write.outcome;

    info!(
        sender = %actor_hex,
        target_pubkey = %target_hex,
        role = %role,
        was_inserted,
        "relay member add attempted"
    );

    // Only publish NIP-43 announcements when the row was actually inserted —
    // skip on no-op re-adds to avoid spurious kind:8000 events.
    if was_inserted {
        if let Err(e) = publish_nip43_member_added(tenant, state, target_hex).await {
            warn!(error = %e, "failed to publish NIP-43 member added event");
        }
    }
    // A no-op re-add also resumes unfinished work from the original actor.
    auto_join_default_channels(tenant, state, target_hex, None).await;
    fan_out_nip43_membership_list(tenant, state, write.snapshot).await;
    Ok(was_inserted)
}

/// Remove `target_hex`, the effect of a kind:9031 remove. Only a `Removed`
/// outcome has side effects: it closes the member's and their agents' live
/// sessions, announces kind:8001 and republishes the kind:13534 roster.
/// `cause_id` names the removal in the disconnect; `await_publish` is
/// [`revoke_member_access`]'s.
pub(crate) async fn remove_member(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_hex: &str,
    remove_as: RemoveAs,
    actor_hex: &str,
    cause_id: &str,
    await_publish: bool,
) -> Result<RemoveResult, MemberWriteError> {
    // Both deletes are atomic and conditional, so a target promoted between a
    // role read and the delete cannot slip through; neither removes an owner.
    let write = match remove_as {
        RemoveAs::Admin => {
            state
                .db
                .remove_relay_member_if_role(
                    Scope::Home(tenant.community()),
                    target_hex,
                    "member",
                    &state.relay_keypair,
                )
                .await
        }
        RemoveAs::Owner => {
            state
                .db
                .remove_relay_member(
                    Scope::Home(tenant.community()),
                    target_hex,
                    &state.relay_keypair,
                )
                .await
        }
    }
    .map_err(MemberWriteError::Database)?;
    if !matches!(write.outcome, RemoveResult::Removed) {
        return Ok(write.outcome);
    }

    info!(
        sender = %actor_hex,
        target_pubkey = %target_hex,
        cause_id,
        "relay member removed"
    );

    // Removal ends access now: close the member's and their agents'
    // live sessions (agents hold membership through their owner).
    let revoked = revoke_member_access(tenant, state, target_hex, cause_id, await_publish).await;

    if let Err(e) = publish_nip43_member_removed(tenant, state, target_hex).await {
        warn!(error = %e, "failed to publish NIP-43 member removed event");
    }
    fan_out_nip43_membership_list(tenant, state, write.snapshot).await;
    revoked.map(|()| RemoveResult::Removed)
}

/// Close `target_hex`'s and their agents' live sessions in this community.
/// With `await_publish`, a failed cross-pod publish is an error too, so the
/// caller learns that another pod may still hold a session.
pub(crate) async fn revoke_member_access(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    target_hex: &str,
    cause_id: &str,
    await_publish: bool,
) -> Result<(), MemberWriteError> {
    let target = hex::decode(target_hex)
        .map_err(|e| MemberWriteError::RevokeIncomplete(format!("invalid target pubkey: {e}")))?;
    let reason = "restricted: you were removed from this relay";
    if await_publish {
        state
            .revoke_live_access_awaited(tenant, &target, cause_id, reason)
            .await
    } else {
        state
            .revoke_live_access(tenant, &target, cause_id, reason)
            .await
            .map(|_| ())
    }
    .map_err(MemberWriteError::RevokeIncomplete)
}

/// Validate and execute a relay admin command (kinds 9030–9033).
///
/// Admission: rejects a sender under a durable community ban before any
/// command runs. The command itself is executed by
/// [`execute_relay_admin_command`].
///
/// Returns `Ok(())` on success, or a categorized [`RelayAdminError`].
pub(super) async fn handle_relay_admin_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
) -> Result<(), RelayAdminError> {
    // A ban is an admission boundary, not only a WebSocket-auth check. HTTP
    // NIP-98 requests and already-authenticated sockets reach this handler
    // without passing through a fresh NIP-42 challenge, and `ingest_event`
    // exempts relay-admin kinds from its durable write-path gate so a *timed
    // out* admin can still administer the roster. That exemption is ban-blind,
    // so the ban must be enforced here or not at all: a banned admin otherwise
    // keeps mutating `relay_members` — the very table `moderation_authz`
    // derives moderator capability from — until someone manually deletes the
    // row. Mirrors `moderation_commands.rs`, which defends the same boundary
    // for 9040–9044, and holds that file's stated invariant that a direct
    // command handler rejects a banned actor on every transport.
    //
    // This gate wraps execution rather than opening it so no future early
    // return inside the command body can precede it.
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_command_ban_check(tenant.community()).await;
    let restriction = state
        .db
        .moderation_restriction_state(Scope::Home(tenant.community()), &event.pubkey.to_bytes())
        .await
        // Fail closed: a DB blip must never admit a banned admin.
        .map_err(|e| {
            RelayAdminError::Internal(format!("internal error checking restriction state: {e}"))
        })?;
    admits_relay_admin_command(&restriction)?;

    execute_relay_admin_command(tenant, state, event).await
}

/// Execute an already-admitted relay admin command.
///
/// The handler:
/// 1. Extracts the target pubkey from the `["p", ...]` tag.
/// 2. Extracts the role from the `["role", ...]` tag (kinds 9030 and 9032).
/// 3. Looks up the sender's current role in `relay_members`.
/// 4. Enforces the permission matrix.
/// 5. Applies the change via the DB.
///
/// String errors retain the legacy rejection response.
async fn execute_relay_admin_command(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
) -> Result<(), RelayAdminError> {
    let kind = event.kind.as_u16() as u32;
    let sender_hex = event.pubkey.to_hex();

    // This mirrors the NIP-42 auth event freshness check and prevents replay
    // of captured admin commands. The window is intentionally tight — admin
    // events should be freshly signed.
    {
        let event_ts = event.created_at.as_secs() as i64;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if (event_ts - now).abs() > 120 {
            return Err(RelayAdminError::Rejected(format!(
                "event timestamp out of range: created_at={event_ts}, now={now}, delta={}s (max ±120s)",
                event_ts - now
            )));
        }
    }

    let sender_member = state
        .db
        .get_relay_member(Scope::Home(tenant.community()), &sender_hex)
        .await
        .map_err(|error| {
            if kind == RELAY_ADMIN_SET_COMMUNITY_SETTINGS {
                RelayAdminError::Internal(format!("failed to read community role: {error}"))
            } else {
                RelayAdminError::Rejected(format!("database error: {error}"))
            }
        })?;

    let sender_role = sender_member
        .as_ref()
        .map(|m| m.role.as_str())
        .unwrap_or("");

    // kind:9037 — Set community settings. Like 9033 it targets the community,
    // not a member, but it needs a roster steward on every relay: there is
    // no rosterless exception for a setting that restricts other members.
    if kind == RELAY_ADMIN_SET_COMMUNITY_SETTINGS {
        if sender_role != "admin" && sender_role != "owner" {
            return Err(RelayAdminError::Rejected(
                "actor not authorized: must be admin or owner".to_string(),
            ));
        }
        let policy = extract_tag_value(event, "channel_creation")
            .ok_or_else(|| {
                RelayAdminError::Rejected("kind:9037 requires a channel_creation tag".to_string())
            })?
            .parse::<ChannelCreationPolicy>()
            .map_err(RelayAdminError::Rejected)?;
        state
            .db
            .set_channel_creation_policy(
                Scope::Home(tenant.community()),
                policy,
                &event.pubkey.to_bytes(),
            )
            .await
            .map_err(|error| match error {
                buzz_db::DbError::AccessDenied(reason) => RelayAdminError::Rejected(reason),
                error => RelayAdminError::Internal(format!(
                    "failed to store community settings: {error}"
                )),
            })?;
        info!(sender = %sender_hex, channel_creation = policy.as_str(), "community settings updated");
        return Ok(());
    }

    execute_legacy_relay_admin_command(tenant, state, event, &sender_hex, sender_role)
        .await
        .map_err(RelayAdminError::Rejected)
}

async fn execute_legacy_relay_admin_command(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    sender_hex: &str,
    sender_role: &str,
) -> Result<(), String> {
    let kind = event.kind.as_u16() as u32;
    // kind:9033 — Set workspace profile (icon). Handled before p-tag
    // extraction: it targets the relay itself, not a member pubkey.
    if kind == RELAY_ADMIN_SET_WORKSPACE_PROFILE {
        // Steward detection only matters on open relays (closed relays gate on
        // the sender's own role either way), so skip the extra query there.
        let members_only = crate::members_only::for_tenant(state, tenant).await?;
        let community_has_steward = if members_only {
            true
        } else {
            state
                .db
                .has_admin_or_owner(Scope::Home(tenant.community()))
                .await
                .map_err(|e| format!("database error: {e}"))?
        };
        if !may_set_workspace_profile(sender_role, members_only, community_has_steward) {
            return Err("actor not authorized: must be admin or owner"
                .to_string()
                .into());
        }
        if sender_role != "admin" && sender_role != "owner" {
            // Rosterless-open-relay admit: 9033 writes no audit row and
            // publishes no announcement event (unlike 9030/9031), so this warn
            // is the only durable attribution of who changed the icon.
            warn!(
                sender = %sender_hex,
                "workspace profile change admitted without a roster role (open relay, no steward)"
            );
        }

        // Empty or missing icon tag clears the workspace icon.
        let icon = extract_tag_value(event, "icon").unwrap_or_default();
        validate_workspace_icon(&icon)?;

        state
            .db
            .set_community_icon(
                Scope::Home(tenant.community()),
                (!icon.is_empty()).then_some(icon.as_str()),
            )
            .await
            .map_err(|e| format!("failed to store workspace icon: {e}"))?;

        info!(sender = %sender_hex, icon_len = icon.len(), "workspace profile updated");
        return Ok(());
    }

    let target_hex = extract_p_tag_hex(event)
        .ok_or_else(|| "missing or invalid p tag".to_string())?
        .to_ascii_lowercase();

    match kind {
        // kind:9030 — Add relay member
        k if k == RELAY_ADMIN_ADD_MEMBER => {
            // Sender must be admin or owner.
            if sender_role != "admin" && sender_role != "owner" {
                return Err("actor not authorized: must be admin or owner"
                    .to_string()
                    .into());
            }

            // Default role is "member" when no role tag is present.
            let role = extract_tag_value(event, "role").unwrap_or_else(|| "member".to_string());

            // Owners can add admins or members; admins can only add members.
            if role == "owner" {
                return Err("invalid role: use kind:9032 to promote to owner"
                    .to_string()
                    .into());
            }
            if role == "admin" && sender_role != "owner" {
                return Err("actor not authorized: only owner can grant admin role"
                    .to_string()
                    .into());
            }
            if role != "admin" && role != "member" {
                return Err(format!("invalid role: {role}").into());
            }

            add_member(tenant, state, &target_hex, &role, sender_hex)
                .await
                .map_err(|e| format!("database error: {e}"))?;
        }

        // kind:9031 — Remove relay member
        k if k == RELAY_ADMIN_REMOVE_MEMBER => {
            // Sender must be admin or owner.
            if sender_role != "admin" && sender_role != "owner" {
                return Err("actor not authorized: must be admin or owner"
                    .to_string()
                    .into());
            }

            // Cannot remove yourself.
            if target_hex == sender_hex {
                return Err("cannot remove yourself".to_string().into());
            }

            let remove_as = if sender_role == "admin" {
                RemoveAs::Admin
            } else {
                RemoveAs::Owner
            };
            let outcome = remove_member(
                tenant,
                state,
                &target_hex,
                remove_as,
                &sender_hex,
                &event.id.to_hex(),
                false,
            )
            .await
            .map_err(|e| match e {
                MemberWriteError::Database(e) => format!("database error: {e}"),
                MemberWriteError::RevokeIncomplete(e) => {
                    format!("error: member removed but live revoke incomplete: {e}")
                }
            })?;
            match outcome {
                RemoveResult::Removed => {}
                RemoveResult::IsOwner => {
                    return Err("cannot remove the relay owner".to_string().into());
                }
                RemoveResult::NotFound => {
                    return Err(format!("member not found: {target_hex}").into());
                }
                RemoveResult::RoleMismatch => {
                    return Err("actor not authorized: admins can only remove members"
                        .to_string()
                        .into());
                }
            }
        }

        // kind:9032 — Change relay member role
        k if k == RELAY_ADMIN_CHANGE_ROLE => {
            // Only owners may change roles.
            if sender_role != "owner" {
                return Err("actor not authorized: must be owner".to_string().into());
            }

            // Cannot change your own role.
            if target_hex == sender_hex {
                return Err("cannot change your own role".to_string().into());
            }

            let new_role =
                extract_tag_value(event, "role").ok_or_else(|| "missing role tag".to_string())?;

            // DESIGN: Ownership transfer via kind:9032 is intentionally blocked.
            // Transferring ownership is a high-risk operation that could permanently
            // lock out the current owner. Use RELAY_OWNER_PUBKEY config to change ownership.
            if new_role == "owner" {
                return Err("cannot set role to owner".to_string().into());
            }
            if new_role != "admin" && new_role != "member" {
                return Err(format!("invalid role: {new_role}").into());
            }

            let write = state
                .db
                .update_relay_member_role(
                    Scope::Home(tenant.community()),
                    &target_hex,
                    &new_role,
                    &state.relay_keypair,
                )
                .await
                .map_err(|e| format!("database error: {e}"))?;

            if !write.outcome {
                // Distinguish "owner (protected)" from "doesn't exist"
                let exists = state
                    .db
                    .get_relay_member(Scope::Home(tenant.community()), &target_hex)
                    .await
                    .map_err(|e| format!("database error: {e}"))?;
                return Err(RelayAdminError::Rejected(if exists.is_some() {
                    "cannot change the relay owner's role".to_string()
                } else {
                    format!("member not found: {target_hex}")
                }));
            }

            info!(
                sender = %sender_hex,
                target_pubkey = %target_hex,
                new_role = %new_role,
                "relay member role changed"
            );

            fan_out_nip43_membership_list(tenant, state, write.snapshot).await;
        }

        // kind:9034 — Grant or revoke a community grant on an existing member.
        k if k == RELAY_ADMIN_SET_GRANT => {
            let (grant, enabled) = extract_grant_change(event)?;
            if sender_role != "admin" && sender_role != "owner" {
                return Err("actor not authorized: must be admin or owner"
                    .to_string()
                    .into());
            }
            let write = state
                .db
                .set_relay_member_grant(
                    tenant.community(),
                    sender_hex,
                    &target_hex,
                    grant,
                    enabled,
                    &state.relay_keypair,
                )
                .await
                .map_err(|error| {
                    warn!(%error, "failed to set community grant");
                    RelayAdminError::GrantWriteFailed
                })?;
            grant_outcome_result(write.outcome)?;
            info!(
                sender = %sender_hex,
                target_pubkey = %target_hex,
                grant = grant.as_str(),
                enabled,
                "community grant changed"
            );
            fan_out_nip43_membership_list(tenant, state, write.snapshot).await;
        }

        other => {
            return Err(format!("unexpected relay admin kind: {other}").into());
        }
    }

    Ok(())
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use buzz_db::Scope;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    /// The vulnerability this file's ban gate closes: `ingest_event` exempts
    /// relay-admin kinds 9030–9033 from its durable write-path restriction
    /// gate, so a **banned** admin could add/remove relay members and change
    /// the workspace icon over signed NIP-98 `POST /events`. Deleting the
    /// admission check must fail here, in the default (non-ignored) suite.
    #[test]
    fn banned_actor_is_not_admitted_to_a_relay_admin_command() {
        let banned = buzz_db::moderation::RestrictionState {
            banned: true,
            own_banned: true,
            muted_until: None,
        };
        assert_eq!(
            admits_relay_admin_command(&banned),
            Err(RelayAdminError::Banned(
                crate::handlers::auth::BanSource::Own
            )),
            "a durably banned admin must never reach a relay-admin command"
        );
    }

    /// The counter-invariant, and the reason the ingest exemption exists at
    /// all: a timeout restricts *content* writes, not administrative
    /// capability. Widening this gate to timeouts would silently change policy.
    #[test]
    fn timed_out_actor_is_still_admitted() {
        let timed_out = buzz_db::moderation::RestrictionState {
            banned: false,
            own_banned: false,
            muted_until: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
        };
        assert!(
            admits_relay_admin_command(&timed_out).is_ok(),
            "a timed-out admin must still administer the roster"
        );
    }

    /// A ban that lands between admission and the grant write's locked
    /// recheck must still reach the client as `blocked:`, naming whose row
    /// decided it, not as a role denial.
    #[test]
    fn a_ban_seen_by_the_grant_write_is_refused_as_banned() {
        use crate::handlers::auth::BanSource;
        assert_eq!(
            grant_outcome_result(GrantResult::ActorBanned { own_banned: true }),
            Err(RelayAdminError::Banned(BanSource::Own))
        );
        assert_eq!(
            grant_outcome_result(GrantResult::ActorBanned { own_banned: false }),
            Err(RelayAdminError::Banned(BanSource::Owner))
        );
        assert_eq!(
            grant_outcome_result(GrantResult::ActorNotAllowed),
            Err(RelayAdminError::Rejected(
                "actor not authorized: must be admin or owner".to_string()
            ))
        );
    }

    #[test]
    fn unrestricted_actor_is_admitted() {
        assert!(
            admits_relay_admin_command(&buzz_db::moderation::RestrictionState::default()).is_ok()
        );
    }

    /// Build a minimal signed Event with the given kind and tags.
    /// The pubkey will be randomly generated — sufficient for tag extraction tests.
    fn make_test_event(kind: u16, tags: Vec<Vec<&'static str>>) -> Event {
        let keys = Keys::generate();
        let nostr_tags: Vec<Tag> = tags
            .into_iter()
            .map(|parts| Tag::parse(parts).expect("valid tag"))
            .collect();
        EventBuilder::new(Kind::from(kind), "")
            .tags(nostr_tags)
            .sign_with_keys(&keys)
            .expect("signing failed")
    }

    #[test]
    fn extract_p_tag_valid_hex() {
        let hex = "a".repeat(64);
        let event = make_test_event(
            9030,
            vec![vec!["p", Box::leak(hex.clone().into_boxed_str())]],
        );
        assert_eq!(extract_p_tag_hex(&event), Some(hex));
    }

    #[test]
    fn extract_p_tag_rejects_short_hex() {
        let event = make_test_event(9030, vec![vec!["p", "abcd"]]);
        assert_eq!(extract_p_tag_hex(&event), None);
    }

    #[test]
    fn extract_p_tag_rejects_non_hex() {
        // 'g' is not a hex digit
        let event = make_test_event(
            9030,
            vec![vec![
                "p",
                "gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg",
            ]],
        );
        assert_eq!(extract_p_tag_hex(&event), None);
    }

    #[test]
    fn extract_p_tag_missing() {
        let event = make_test_event(9030, vec![]);
        assert_eq!(extract_p_tag_hex(&event), None);
    }

    #[test]
    fn extract_p_tag_ignores_non_p_tags() {
        let event = make_test_event(9030, vec![vec!["role", "admin"]]);
        assert_eq!(extract_p_tag_hex(&event), None);
    }

    #[test]
    fn extract_tag_value_found() {
        let event = make_test_event(9030, vec![vec!["role", "admin"]]);
        assert_eq!(extract_tag_value(&event, "role"), Some("admin".to_string()));
    }

    #[test]
    fn extract_tag_value_missing() {
        let event = make_test_event(9030, vec![]);
        assert_eq!(extract_tag_value(&event, "role"), None);
    }

    #[test]
    fn extract_tag_value_returns_first_match() {
        let event = make_test_event(9030, vec![vec!["role", "member"], vec!["role", "admin"]]);
        assert_eq!(
            extract_tag_value(&event, "role"),
            Some("member".to_string())
        );
    }

    #[test]
    fn extract_tag_value_wrong_name() {
        let event = make_test_event(9030, vec![vec!["role", "admin"]]);
        assert_eq!(extract_tag_value(&event, "p"), None);
    }

    #[test]
    fn workspace_icon_empty_ok() {
        assert!(validate_workspace_icon("").is_ok());
    }

    /// Closed relay (membership enforced): only an admin/owner row in
    /// `relay_members` may set the workspace profile — a plain member, or a
    /// pubkey with no row at all (empty role), must be refused. The steward
    /// flag is irrelevant when membership is enforced (call sites pass `true`,
    /// but the rule must not depend on it).
    #[test]
    fn closed_relay_requires_admin_or_owner_for_workspace_profile() {
        for steward in [true, false] {
            assert!(may_set_workspace_profile("owner", true, steward));
            assert!(may_set_workspace_profile("admin", true, steward));
            assert!(!may_set_workspace_profile("member", true, steward));
            assert!(!may_set_workspace_profile("", true, steward));
        }
    }

    /// Open relay with a steward: startup bootstraps `RELAY_OWNER_PUBKEY` as
    /// `owner` regardless of `require_relay_membership`, so an open relay's
    /// community can hold admin/owner rows. When one exists, the icon stays
    /// steward-only — the fix must not widen an owner-controlled icon to
    /// every authenticated key.
    #[test]
    fn open_relay_with_steward_keeps_workspace_profile_steward_only() {
        assert!(may_set_workspace_profile("owner", false, true));
        assert!(may_set_workspace_profile("admin", false, true));
        assert!(!may_set_workspace_profile("member", false, true));
        assert!(!may_set_workspace_profile("", false, true));
    }

    /// Open relay, genuinely rosterless (no admin/owner row anywhere): any
    /// authenticated sender may set the icon — including the roleless (empty
    /// role) case, which is *every* sender there. This is the bug being
    /// fixed: the desktop shows the icon editor on open relays (#2640) but
    /// the relay refused every 9033.
    #[test]
    fn rosterless_open_relay_admits_any_authenticated_sender_for_workspace_profile() {
        assert!(may_set_workspace_profile("", false, false));
        assert!(may_set_workspace_profile("member", false, false));
        assert!(may_set_workspace_profile("owner", false, false));
    }

    #[test]
    fn workspace_icon_https_ok() {
        assert!(validate_workspace_icon("https://example.com/icon.png").is_ok());
    }

    #[test]
    fn workspace_icon_data_url_ok() {
        assert!(validate_workspace_icon("data:image/webp;base64,UklGRg==").is_ok());
    }

    #[test]
    fn workspace_icon_rejects_non_url() {
        assert!(validate_workspace_icon("javascript:alert(1)").is_err());
        assert!(validate_workspace_icon("data:text/html;base64,PGI+").is_err());
    }

    #[test]
    fn workspace_icon_rejects_whitespace_and_control() {
        assert!(validate_workspace_icon("https://example.com/a b.png").is_err());
        assert!(validate_workspace_icon("https://example.com/a\nb.png").is_err());
    }

    #[test]
    fn workspace_icon_rejects_oversized() {
        let long_url = format!("https://example.com/{}.png", "a".repeat(2048));
        assert!(validate_workspace_icon(&long_url).is_err());
        let long_data = format!("data:image/png;base64,{}", "A".repeat(98_304));
        assert!(validate_workspace_icon(&long_data).is_err());
    }

    // ─── Call-site integration: the 9033 gate wired to real config + DB ────
    //
    // The unit tests above pin `may_set_workspace_profile`'s truth table, but
    // not its wiring: mutation-testing showed that inverting
    // `state.config.require_relay_membership` at the call site — an exact
    // inversion of the security contract — survives the default suite. These
    // tests drive `handle_relay_admin_event` with a real `AppState` against
    // Postgres, on both relay modes, so the wiring itself is pinned. Selected
    // explicitly in CI's Backend Integration job; requires local Postgres
    // (and hard-fails rather than skipping when it is unreachable).

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1

    /// Build a real `AppState` + tenant for a fresh community on `host`, with
    /// `require_relay_membership` set as given. Mirrors
    /// `api::invites::tests::invite_test_state`.
    async fn workspace_profile_test_state(
        host: &str,
        require_relay_membership: bool,
    ) -> (Arc<AppState>, TenantContext) {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_string());
        config.database_url = database_url.clone();
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.relay_url = format!("wss://{host}");
        config.require_relay_membership = require_relay_membership;

        let pool = sqlx::PgPool::connect(&database_url)
            .await
            .expect("requires reachable Postgres");
        let db = buzz_db::Db::from_pool(pool.clone());
        let record = db
            .ensure_configured_community(Scope::Fleet, host)
            .await
            .expect("ensure community");
        let tenant = TenantContext::resolved(record.id, host);

        let redis_pool =
            buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool config");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new(config.auth.clone());
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        (Arc::new(state), tenant)
    }

    /// Sign a fresh kind:9033 with `icon` and run it through the real
    /// admission + command path.
    async fn submit_9033(
        state: &Arc<AppState>,
        tenant: &TenantContext,
        keys: &Keys,
        icon: &str,
    ) -> Result<(), RelayAdminError> {
        let event = EventBuilder::new(Kind::Custom(9033), "")
            .tags(vec![Tag::parse(["icon", icon]).expect("icon tag")])
            .sign_with_keys(keys)
            .expect("sign 9033");
        handle_relay_admin_event(tenant, state, &event).await
    }

    async fn stored_icon(state: &Arc<AppState>, tenant: &TenantContext) -> Option<String> {
        state
            .db
            .get_community_icon(Scope::Home(tenant.community()))
            .await
            .expect("read icon")
    }

    /// Open relay (`require_relay_membership = false`): a rosterless
    /// community admits any authenticated sender, but the moment a steward
    /// (admin/owner row) exists the gate reverts to steward-only.
    ///
    /// Discriminating: fails if the call site inverts or drops
    /// `require_relay_membership`, or stops consulting `has_admin_or_owner`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn open_relay_9033_admits_roleless_only_until_a_steward_exists() {
        let host = format!("icon-gate-open-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, false).await;
        let roleless = Keys::generate();
        let owner = Keys::generate();

        // Rosterless: the roleless sender may set the icon.
        submit_9033(&state, &tenant, &roleless, "https://example.com/open.png")
            .await
            .expect("rosterless open relay must admit an authenticated sender");
        assert_eq!(
            stored_icon(&state, &tenant).await.as_deref(),
            Some("https://example.com/open.png"),
            "icon must actually be stored"
        );

        // Seed a steward — the same roleless sender must now be refused, and
        // the previously stored icon must survive the refused attempt.
        state
            .db
            .add_relay_member(
                Scope::Home(tenant.community()),
                &owner.public_key().to_hex(),
                "owner",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("seed owner");
        let refused = submit_9033(&state, &tenant, &roleless, "https://evil.example/pwn.png").await;
        assert_eq!(
            refused,
            Err(RelayAdminError::Rejected(
                "actor not authorized: must be admin or owner".to_string()
            )),
            "an open relay with a steward must refuse a roleless sender"
        );
        assert_eq!(
            stored_icon(&state, &tenant).await.as_deref(),
            Some("https://example.com/open.png"),
            "refused attempt must not mutate the icon"
        );

        // The steward still can.
        submit_9033(&state, &tenant, &owner, "https://example.com/owner.png")
            .await
            .expect("the steward must retain icon control");
        assert_eq!(
            stored_icon(&state, &tenant).await.as_deref(),
            Some("https://example.com/owner.png")
        );
    }

    /// Closed relay (`require_relay_membership = true`): admin/owner only —
    /// a plain member and a roleless key are refused even though the
    /// community also *looks* rosterless-then-stewarded to the open-relay
    /// branch. Together with the open-relay test this kills the inverted-flag
    /// mutant: no assignment of the flag satisfies both.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn closed_relay_9033_still_requires_admin_or_owner() {
        let host = format!("icon-gate-closed-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, true).await;
        let roleless = Keys::generate();
        let member = Keys::generate();
        let admin = Keys::generate();
        state
            .db
            .add_relay_member(
                Scope::Home(tenant.community()),
                &member.public_key().to_hex(),
                "member",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("seed member");
        state
            .db
            .add_relay_member(
                Scope::Home(tenant.community()),
                &admin.public_key().to_hex(),
                "admin",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("seed admin");

        for (keys, label) in [(&roleless, "roleless"), (&member, "member")] {
            let refused = submit_9033(&state, &tenant, keys, "https://evil.example/pwn.png").await;
            assert_eq!(
                refused,
                Err(RelayAdminError::Rejected(
                    "actor not authorized: must be admin or owner".to_string()
                )),
                "closed relay must refuse a {label} sender"
            );
        }
        assert_eq!(
            stored_icon(&state, &tenant).await,
            None,
            "refused attempts must not set an icon"
        );

        submit_9033(&state, &tenant, &admin, "https://example.com/closed.png")
            .await
            .expect("closed-relay admin must set the icon");
        assert_eq!(
            stored_icon(&state, &tenant).await.as_deref(),
            Some("https://example.com/closed.png")
        );
    }

    /// Member removal (kind 9031) ends the removed member's live sessions,
    /// and no one else's.
    /// Mutation: drop the `revoke_live_access` call from the 9031 arm → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn removing_a_member_closes_their_live_connections() {
        use crate::state::CommunityConnectionControl;
        use tokio_util::sync::CancellationToken;

        let host = format!("remove-revoke-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, true).await;
        let (owner, member, bystander) = (Keys::generate(), Keys::generate(), Keys::generate());
        for (keys, role) in [
            (&owner, "owner"),
            (&member, "member"),
            (&bystander, "member"),
        ] {
            state
                .db
                .add_relay_member(
                    Scope::Home(tenant.community()),
                    &keys.public_key().to_hex(),
                    role,
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("seed member");
        }
        let bound = |keys: &Keys| {
            let control = CommunityConnectionControl::new(CancellationToken::new());
            control.bind_pubkey(keys.public_key().to_bytes());
            let guard = state.community_connections.register(
                uuid::Uuid::new_v4(),
                tenant.community(),
                control.clone(),
            );
            (control, guard)
        };
        let (member_socket, _g1) = bound(&member);
        let (bystander_socket, _g2) = bound(&bystander);

        let removal = EventBuilder::new(Kind::Custom(RELAY_ADMIN_REMOVE_MEMBER as u16), "")
            .tags(vec![Tag::public_key(member.public_key())])
            .sign_with_keys(&owner)
            .expect("sign 9031");
        handle_relay_admin_event(&tenant, &state, &removal)
            .await
            .expect("owner removes member");

        assert!(member_socket.cancellation_token().is_cancelled());
        assert!(!bystander_socket.cancellation_token().is_cancelled());
    }

    /// An admin's kind 9031 removal of a member also removes the member's
    /// recorded agent, even an admin-role one, and closes its socket. Directly
    /// targeting an unrelated admin is still refused.
    /// Mutation: drop the owned-agent delete from
    /// `delete_member_with_acceptances` → the agent stays a member → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn admin_removal_takes_the_members_admin_agent() {
        use crate::state::CommunityConnectionControl;
        use tokio_util::sync::CancellationToken;

        let host = format!("remove-agent-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, true).await;
        let (owner, admin, member, agent, other_admin) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        for (keys, role) in [
            (&owner, "owner"),
            (&admin, "admin"),
            (&member, "member"),
            (&agent, "admin"),
            (&other_admin, "admin"),
        ] {
            state
                .db
                .add_relay_member(
                    Scope::Home(tenant.community()),
                    &keys.public_key().to_hex(),
                    role,
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("seed member");
        }
        for keys in [&member, &agent] {
            state
                .db
                .ensure_user(
                    Scope::Home(tenant.community()),
                    keys.public_key().as_bytes(),
                )
                .await
                .expect("ensure user");
        }
        assert!(state
            .db
            .set_agent_owner(
                Scope::Home(tenant.community()),
                agent.public_key().as_bytes(),
                member.public_key().as_bytes(),
            )
            .await
            .expect("link agent"));
        let control = CommunityConnectionControl::new(CancellationToken::new());
        control.bind_pubkey(agent.public_key().to_bytes());
        let _guard = state.community_connections.register(
            uuid::Uuid::new_v4(),
            tenant.community(),
            control.clone(),
        );
        let removal = |target: &Keys| {
            EventBuilder::new(Kind::Custom(RELAY_ADMIN_REMOVE_MEMBER as u16), "")
                .tags(vec![Tag::public_key(target.public_key())])
                .sign_with_keys(&admin)
                .expect("sign 9031")
        };
        let is_member = |keys: &Keys| {
            let (state, community, hex) = (
                state.clone(),
                tenant.community(),
                keys.public_key().to_hex(),
            );
            async move {
                state
                    .db
                    .get_relay_member(Scope::Home(community), &hex)
                    .await
                    .expect("read member")
                    .is_some()
            }
        };

        assert!(
            handle_relay_admin_event(&tenant, &state, &removal(&other_admin))
                .await
                .is_err(),
            "an admin cannot directly remove another admin"
        );
        assert!(is_member(&other_admin).await);

        handle_relay_admin_event(&tenant, &state, &removal(&member))
            .await
            .expect("admin removes member");
        assert!(!is_member(&member).await);
        assert!(!is_member(&agent).await, "the admin-role agent goes too");
        assert!(control.cancellation_token().is_cancelled());
        assert!(is_member(&other_admin).await);
    }

    /// A kind:9030 add joins the new relay member to the community's
    /// effective default channels, once: the flagged open channel gains them
    /// as a member with one kind:44100; the unflagged channel does not. A
    /// kind:9022 leave followed by a repeat kind:9030 (an idempotent no-op on
    /// the roster) does not re-add them. An added agent's `channel_add_policy`
    /// holds against the adder. Mutations: delete the
    /// `auto_join_default_channels` call → RED; pass no actor, or drop the
    /// policy check → the `nobody` agent is joined (RED); check the policy
    /// against anyone but the adder → the owned `owner_only` agent is not
    /// (RED).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn adding_a_member_auto_joins_default_channels() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, http_auth,
        };
        use crate::handlers::ingest::ingest_event;

        let host = format!("add-auto-join-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, true).await;
        let (owner, target) = (Keys::generate(), Keys::generate());
        state
            .db
            .add_relay_member(
                Scope::Home(tenant.community()),
                &owner.public_key().to_hex(),
                "owner",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("seed owner");
        let flagged = create_channel(&state, &tenant, &owner, &[]).await;
        let control = create_channel(&state, &tenant, &owner, &[]).await;
        edit_channel(&state, &tenant, &owner, flagged, &[&["auto_join", "true"]])
            .await
            .expect("relay owner flags channel");

        let roles = |keys: &Keys| {
            let state = state.clone();
            let community = tenant.community();
            let pubkey = keys.public_key().to_bytes();
            async move {
                let mut roles = Vec::new();
                for channel_id in [flagged, control] {
                    roles.push(
                        state
                            .db
                            .get_member_role(Scope::Channel(community, channel_id), &pubkey)
                            .await
                            .expect("member role"),
                    );
                }
                roles
            }
        };
        let added_notifications = || {
            let state = state.clone();
            let community = tenant.community();
            let target_hex = target.public_key().to_hex();
            async move {
                state
                    .db
                    .count_events(
                        Scope::Home(community),
                        &buzz_db::EventQuery {
                            kinds: Some(vec![
                                buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION as i32,
                            ]),
                            p_tag_hex: Some(target_hex),
                            global_only: true,
                            ..buzz_db::EventQuery::for_community(community)
                        },
                    )
                    .await
                    .expect("count 44100")
            }
        };
        let add = || {
            EventBuilder::new(Kind::Custom(RELAY_ADMIN_ADD_MEMBER as u16), "")
                .tags(vec![Tag::public_key(target.public_key())])
                .sign_with_keys(&owner)
                .expect("sign 9030")
        };

        handle_relay_admin_event(&tenant, &state, &add())
            .await
            .expect("owner adds member");
        assert_eq!(roles(&target).await, [Some("member".to_string()), None]);
        assert_eq!(added_notifications().await, 1);

        let leave = EventBuilder::new(Kind::Custom(9022), "")
            .tags([Tag::parse(["h", &flagged.to_string()]).expect("h tag")])
            .sign_with_keys(&target)
            .expect("sign 9022");
        let left = ingest_event(&state, &tenant, leave, http_auth(&target))
            .await
            .expect("ingest 9022");
        assert!(left.accepted, "{:?}", left.message);
        handle_relay_admin_event(&tenant, &state, &add())
            .await
            .expect("repeat add is a roster no-op");
        assert_eq!(
            roles(&target).await,
            [None, None],
            "a repeat kind:9030 must not resurrect a kind:9022 leave"
        );
        assert_eq!(added_notifications().await, 1);

        // The adder acts for someone else, so the added agent's
        // `channel_add_policy` decides, as for the same actor's kind:9000:
        // `nobody` refuses every default channel; `owner_only` admits only
        // the agent's owner.
        let (refusing, owned) = (Keys::generate(), Keys::generate());
        for keys in [&owner, &refusing, &owned] {
            state
                .db
                .ensure_user(
                    Scope::Home(tenant.community()),
                    &keys.public_key().to_bytes(),
                )
                .await
                .expect("user row");
        }
        for (agent, policy) in [(&refusing, "nobody"), (&owned, "owner_only")] {
            state
                .db
                .set_channel_add_policy(
                    Scope::Home(tenant.community()),
                    &agent.public_key().to_bytes(),
                    policy,
                )
                .await
                .expect("agent policy");
        }
        state
            .db
            .set_agent_owner(
                Scope::Home(tenant.community()),
                &owned.public_key().to_bytes(),
                &owner.public_key().to_bytes(),
            )
            .await
            .expect("agent owner");
        for (agent, expected) in [
            (&refusing, [None, None]),
            (&owned, [Some("member".to_string()), None]),
        ] {
            let add = EventBuilder::new(Kind::Custom(RELAY_ADMIN_ADD_MEMBER as u16), "")
                .tags(vec![Tag::public_key(agent.public_key())])
                .sign_with_keys(&owner)
                .expect("sign 9030");
            handle_relay_admin_event(&tenant, &state, &add)
                .await
                .expect("owner adds agent");
            assert!(
                state
                    .db
                    .get_relay_member(
                        Scope::Home(tenant.community()),
                        &agent.public_key().to_hex()
                    )
                    .await
                    .expect("relay member")
                    .is_some(),
                "the roster add stands either way"
            );
            assert_eq!(roles(agent).await, expected);
        }
    }

    /// A pod-local root socket registered and bound to `keys`, as root AUTH
    /// leaves it.
    fn bound_root_socket(
        state: &crate::state::AppState,
        community: buzz_core::tenant::CommunityId,
        keys: &Keys,
    ) -> tokio_util::sync::CancellationToken {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let (ctrl, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let (terminal, _terminal_rx) = tokio::sync::mpsc::channel(1);
        let cancel = tokio_util::sync::CancellationToken::new();
        let conn_id = uuid::Uuid::new_v4();
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl,
            terminal,
            None,
            cancel.clone(),
            community,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, keys.public_key().to_bytes().to_vec());
        cancel
    }

    /// Live sockets around a NIP-43 self-leave: the member's root and audio
    /// sockets, their owned agent's root and audio sockets, and the member's
    /// root socket in another community.
    struct SelfLeaveFixture {
        state: std::sync::Arc<crate::state::AppState>,
        tenant: buzz_core::tenant::TenantContext,
        member: Keys,
        agent: Keys,
        closing: Vec<(&'static str, tokio_util::sync::CancellationToken)>,
        other_community: tokio_util::sync::CancellationToken,
        _guards: Vec<crate::state::CommunityConnectionGuard>,
    }

    async fn self_leave_fixture() -> SelfLeaveFixture {
        use crate::state::CommunityConnectionControl;
        use tokio_util::sync::CancellationToken;

        let host = format!("self-leave-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, true).await;
        let other_host = format!(
            "self-leave-control-{}.example",
            uuid::Uuid::new_v4().simple()
        );
        let (_, other_tenant) = workspace_profile_test_state(&other_host, true).await;
        let (member, agent) = (Keys::generate(), Keys::generate());
        // The agent joined directly as a member, so leaving must remove its row.
        for keys in [&member, &agent] {
            state
                .db
                .add_relay_member(
                    Scope::Home(tenant.community()),
                    &keys.public_key().to_hex(),
                    "member",
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("seed member");
        }
        for keys in [&member, &agent] {
            state
                .db
                .ensure_user(
                    Scope::Home(tenant.community()),
                    keys.public_key().as_bytes(),
                )
                .await
                .expect("ensure user");
        }
        assert!(state
            .db
            .set_agent_owner(
                Scope::Home(tenant.community()),
                agent.public_key().as_bytes(),
                member.public_key().as_bytes(),
            )
            .await
            .expect("link agent"));

        let mut guards = Vec::new();
        let mut audio = |keys: &Keys| {
            let control = CommunityConnectionControl::new(CancellationToken::new());
            control.bind_pubkey(keys.public_key().to_bytes());
            guards.push(state.community_connections.register(
                uuid::Uuid::new_v4(),
                tenant.community(),
                control.clone(),
            ));
            control.cancellation_token()
        };
        let closing = vec![
            ("member audio", audio(&member)),
            ("agent audio", audio(&agent)),
            (
                "member root",
                bound_root_socket(&state, tenant.community(), &member),
            ),
            (
                "agent root",
                bound_root_socket(&state, tenant.community(), &agent),
            ),
        ];
        let other_community = bound_root_socket(&state, other_tenant.community(), &member);
        SelfLeaveFixture {
            state,
            tenant,
            member,
            agent,
            closing,
            other_community,
            _guards: guards,
        }
    }

    fn signed_leave(keys: &Keys) -> nostr::Event {
        EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_NIP43_LEAVE_REQUEST as u16),
            "",
        )
        .tags([nostr::Tag::parse(["-"]).unwrap()])
        .sign_with_keys(keys)
        .expect("sign leave")
    }

    fn assert_left(f: &SelfLeaveFixture) {
        for (name, socket) in &f.closing {
            assert!(socket.is_cancelled(), "the {name} socket closes");
        }
        assert!(
            !f.other_community.is_cancelled(),
            "the member's socket in another community stays open"
        );
    }

    /// A NIP-43 self-leave ends access now: the member's and their owned
    /// agent's sockets close; the member's socket in another community stays.
    /// Mutation: drop `revoke_live_access` from the leave path → RED.
    #[tokio::test]
    #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
    async fn self_leave_closes_member_audio_and_agent_sockets() {
        let f = self_leave_fixture().await;
        let auth = crate::handlers::ingest::IngestAuth::Http {
            pubkey: f.member.public_key(),
            scopes: vec![buzz_auth::Scope::ChannelsRead],
            auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
            issuer: None,
        };
        crate::handlers::ingest::ingest_event(&f.state, &f.tenant, signed_leave(&f.member), auth)
            .await
            .expect("member leaves");
        assert_left(&f);
    }

    /// A leave sent as `EVENT` over an authenticated WebSocket removes the
    /// membership and closes the same sockets. Kind 28936 is in the ephemeral
    /// range, so it must be routed to ingest, not the ephemeral fan-out.
    /// Mutation: drop the leave exclusion from `handle_event`'s ephemeral
    /// branch → `OK true`, membership kept, sockets open → RED.
    #[tokio::test]
    #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
    async fn websocket_self_leave_removes_membership_and_closes_sockets() {
        let f = self_leave_fixture().await;
        let auth = crate::connection::AuthState::Authenticated(buzz_auth::AuthContext {
            pubkey: f.member.public_key(),
            scopes: buzz_auth::Scope::all_known(),
            channel_ids: None,
            auth_method: buzz_auth::AuthMethod::Nip42,
            agent_owner_pubkey: None,
        });
        let (mut conn, mut sent) = crate::connection::tests::test_conn_with_auth(auth);
        std::sync::Arc::get_mut(&mut conn).unwrap().tenant = f.tenant.clone();
        let leave = signed_leave(&f.member);
        crate::handlers::event::handle_event(leave.clone(), conn, f.state.clone()).await;

        let axum::extract::ws::Message::Text(ack) = sent.try_recv().expect("OK frame") else {
            panic!("expected an OK frame");
        };
        let ack: serde_json::Value = serde_json::from_str(&ack).unwrap();
        assert_eq!(ack[1], leave.id.to_hex());
        assert_eq!(ack[2], true, "the leave is accepted: {ack}");
        assert!(
            !f.state
                .db
                .is_relay_member_writer(
                    Scope::Home(f.tenant.community()),
                    &f.member.public_key().to_hex()
                )
                .await
                .expect("membership read"),
            "the membership row is gone"
        );
        assert!(
            f.state
                .db
                .get_relay_member(
                    Scope::Home(f.tenant.community()),
                    &f.agent.public_key().to_hex()
                )
                .await
                .expect("agent membership read")
                .is_none(),
            "the directly joined agent's membership row is gone"
        );
        assert_left(&f);
    }

    /// A direct ban (kind 9040) whose audit insert fails still closes the
    /// banned member's socket, and the command still reports the failure.
    /// A bystander stays connected.
    /// Mutation: move `revoke_live_access` back after `insert_audit(...)?`
    /// in `handle_ban` → the socket stays open → RED.
    #[tokio::test]
    #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
    async fn ban_closes_socket_even_when_audit_insert_fails() {
        let host = format!("ban-audit-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, true).await;
        let (owner, target, bystander) = (Keys::generate(), Keys::generate(), Keys::generate());
        for (keys, role) in [
            (&owner, "owner"),
            (&target, "member"),
            (&bystander, "member"),
        ] {
            state
                .db
                .add_relay_member(
                    Scope::Home(tenant.community()),
                    &keys.public_key().to_hex(),
                    role,
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("seed member");
        }
        let target_socket = bound_root_socket(&state, tenant.community(), &target);
        let bystander_socket = bound_root_socket(&state, tenant.community(), &bystander);

        // Audit inserts fail for this community only.
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let community = *tenant.community().as_uuid();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION fail_audit_{suffix}() RETURNS trigger AS $$ BEGIN \
               IF NEW.community_id = '{community}' THEN RAISE EXCEPTION 'audit unavailable'; END IF; \
               RETURN NEW; END $$ LANGUAGE plpgsql; \
             CREATE TRIGGER fail_audit_{suffix} BEFORE INSERT ON moderation_actions \
               FOR EACH ROW EXECUTE FUNCTION fail_audit_{suffix}();"
        )))
        .execute(state.db.pool())
        .await
        .expect("install audit-failure trigger");

        let ban = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_MODERATION_BAN as u16),
            "",
        )
        .tags([Tag::public_key(target.public_key())])
        .sign_with_keys(&owner)
        .expect("sign 9040");
        let result =
            crate::handlers::moderation_commands::handle_moderation_command(&tenant, &state, &ban)
                .await;

        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TRIGGER fail_audit_{suffix} ON moderation_actions; \
             DROP FUNCTION fail_audit_{suffix}();"
        )))
        .execute(state.db.pool())
        .await;

        let error = result.expect_err("the audit failure is reported");
        assert!(
            matches!(&error, crate::handlers::ingest::IngestError::Rejected(m) if m.contains("audit")),
            "reports the audit failure: {error:?}"
        );
        assert!(
            state
                .db
                .moderation_restriction_state(
                    Scope::Home(tenant.community()),
                    target.public_key().as_bytes()
                )
                .await
                .expect("restriction read")
                .banned,
            "the ban committed"
        );
        assert!(target_socket.is_cancelled(), "the banned socket closes");
        assert!(!bystander_socket.is_cancelled(), "the bystander stays");
    }

    /// Each of the ban, unban, timeout and untimeout commands drops the
    /// target's cached restriction row, so HTTP gates, typing and observer
    /// frames see the change at once instead of after the cache's max age.
    /// Mutation: remove `invalidate_restrictions` from any of them → RED.
    #[tokio::test]
    #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
    async fn restriction_commands_drop_the_cached_restriction_row() {
        let host = format!("timeout-cache-{}.example", uuid::Uuid::new_v4().simple());
        let (state, tenant) = workspace_profile_test_state(&host, true).await;
        let (owner, target) = (Keys::generate(), Keys::generate());
        for (keys, role) in [(&owner, "owner"), (&target, "member")] {
            state
                .db
                .add_relay_member(
                    Scope::Home(tenant.community()),
                    &keys.public_key().to_hex(),
                    role,
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("seed member");
        }
        let key = (tenant.community(), target.public_key().to_bytes().to_vec());
        let until = (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp();
        let command = |kind: u32, tags: Vec<Tag>| {
            EventBuilder::new(Kind::Custom(kind as u16), "")
                .tags(tags)
                .sign_with_keys(&owner)
                .expect("sign moderation command")
        };

        for event in [
            command(
                buzz_core::kind::KIND_MODERATION_TIMEOUT,
                vec![
                    Tag::public_key(target.public_key()),
                    Tag::parse(["expiration", &until.to_string()]).expect("expiration tag"),
                ],
            ),
            command(
                buzz_core::kind::KIND_MODERATION_UNTIMEOUT,
                vec![Tag::public_key(target.public_key())],
            ),
            command(
                buzz_core::kind::KIND_MODERATION_BAN,
                vec![Tag::public_key(target.public_key())],
            ),
            command(
                buzz_core::kind::KIND_MODERATION_UNBAN,
                vec![Tag::public_key(target.public_key())],
            ),
        ] {
            state.seed_restriction(
                key.clone(),
                buzz_db::moderation::RestrictionState::default(),
            );
            crate::handlers::moderation_commands::handle_moderation_command(
                &tenant, &state, &event,
            )
            .await
            .unwrap_or_else(|e| panic!("kind {} must apply: {e:?}", event.kind.as_u16()));
            assert_eq!(
                state.restriction_cache.entry(&key).map(|(state, _)| state),
                None,
                "kind {} must drop the cached row",
                event.kind.as_u16()
            );
        }
    }
}
