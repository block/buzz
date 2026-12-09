//! Commit-time channel authority. No media or lifecycle event is created here.
use super::admission::MembershipAdmission;
use crate::{api::buzz_v1::auth::Error, state::AppState};
use axum::http::StatusCode;
use buzz_core::TenantContext;
use buzz_db::{Scope, WriteScope};
use uuid::Uuid;

pub(super) fn denied() -> Error {
    Error::new(StatusCode::FORBIDDEN, "denied")
}

/// Recheck both scopes under the membership/TTL/row lock order shared by
/// channel writers. The caller keeps this transaction through its FI fence.
pub(super) async fn prepare(
    state: &AppState,
    tenant: &TenantContext,
    huddle: Uuid,
    actor: &[u8],
    owner: Option<&[u8]>,
    admission: &MembershipAdmission,
) -> Result<buzz_db::CommunityTx, Error> {
    let parent = match admission {
        MembershipAdmission::Existing { parent_channel_id }
        | MembershipAdmission::AutoAddRequired {
            parent_channel_id, ..
        } => *parent_channel_id,
    };
    let mut scopes = vec![huddle, parent];
    scopes.sort_unstable();
    scopes.dedup();
    let channel = state
        .db
        .get_channel_for_event_write(Scope::Channel(tenant.community(), huddle))
        .await
        .map_err(|error| match error {
            buzz_db::DbError::ChannelNotFound(_) => denied(),
            _ => Error::unavailable(),
        })?;
    if (channel.ttl_seconds.is_some() && parent == huddle)
        || (channel.ttl_seconds.is_none() && parent != huddle)
    {
        return Err(denied());
    }
    let mut tx = state
        .db
        .begin_event_write_transaction(WriteScope::Community(tenant.community()))
        .await
        .map_err(|_| Error::unavailable())?;
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_membership_lock(tenant.community()).await;
    let mut membership =
        buzz_db::channel_members::lock_channel_memberships_in_transaction(&mut tx, &scopes)
            .await
            .map_err(|_| Error::unavailable())?;
    // Acquire all TTL locks before any row lock, in canonical order.
    for scope in &scopes {
        buzz_db::channel_members::lock_channel_ttl_shared_in_transaction(membership.tx(), *scope)
            .await
            .map_err(|_| Error::unavailable())?;
    }
    let mut created_by = Vec::new();
    for scope in &scopes {
        let (archived, creator) =
            buzz_db::channel_members::lock_channel_row_in_transaction(membership.tx(), *scope)
                .await
                .map_err(|error| match error {
                    buzz_db::DbError::ChannelNotFound(_) => denied(),
                    _ => Error::unavailable(),
                })?;
        if *scope == huddle {
            created_by = creator;
        }
        let live = buzz_db::channel_members::channel_write_settings_in_transaction(
            membership.tx(),
            *scope,
        )
        .await
        .map_err(|_| Error::unavailable())?;
        if archived.is_some() || live.is_none() {
            return Err(denied());
        }
    }
    if parent != huddle
        && !buzz_db::event::huddle_started_link_exists_in_transaction(
            membership.tx(),
            parent,
            huddle,
            &created_by,
        )
        .await
        .map_err(|_| Error::unavailable())?
    {
        return Err(denied());
    }
    if let MembershipAdmission::AutoAddRequired {
        channel_created_by, ..
    } = admission
    {
        let member =
            buzz_db::channel_members::is_member_in_transaction(membership.tx(), parent, actor)
                .await
                .map_err(|_| Error::unavailable())?;
        // The link was checked above for the locked creator.
        if !member || *channel_created_by != created_by {
            return Err(denied());
        }
        if !buzz_db::channel_members::is_member_in_transaction(membership.tx(), huddle, actor)
            .await
            .map_err(|_| Error::unavailable())?
        {
            // `admin_adds` turned on since the pre-check: no auto-add.
            if buzz_db::channel_members::channel_write_settings_in_transaction(
                membership.tx(),
                huddle,
            )
            .await
            .map_err(|_| Error::unavailable())?
            .is_none_or(|settings| settings.admin_adds)
            {
                return Err(denied());
            }
            membership
                .insert_auto_membership(huddle, actor, channel_created_by)
                .await
                .map_err(|_| Error::unavailable())?;
        }
    }
    for key in std::iter::once(actor).chain(owner) {
        for scope in &scopes {
            let role =
                buzz_db::channel_members::active_role_in_transaction(membership.tx(), *scope, key)
                    .await
                    .map_err(|_| Error::unavailable())?;
            let allowed = match role.as_deref() {
                Some(role) => crate::handlers::ingest::role_may_post(Some(role)),
                None => buzz_db::channel_members::channel_write_settings_in_transaction(
                    membership.tx(),
                    *scope,
                )
                .await
                .map_err(|_| Error::unavailable())?
                .is_some_and(|settings| {
                    crate::handlers::ingest::non_member_may_post(
                        &settings.visibility,
                        &settings.join_role,
                        settings.admin_adds,
                    )
                }),
            };
            if !allowed {
                return Err(denied());
            }
        }
    }
    drop(membership);
    Ok(tx)
}
