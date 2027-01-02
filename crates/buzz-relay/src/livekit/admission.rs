//! Shared huddle membership admission.

use crate::state::AppState;
use buzz_core::TenantContext;
use buzz_db::Scope;
use uuid::Uuid;

/// Outcome of [`check_membership_for_admission`].
///
/// `Existing` means the caller is already a member; no write is needed at join
/// time. `AutoAddRequired` means a membership write is still needed; it is
/// deferred into the caller-owned admission transaction.
#[derive(Debug, Clone)]
pub(crate) enum MembershipAdmission {
    /// Caller is already a member of the huddle channel.
    Existing { parent_channel_id: Uuid },
    /// Caller is a member of the parent channel and needs auto-add to the
    /// huddle channel. The write is deferred into the admission transaction.
    AutoAddRequired {
        parent_channel_id: Uuid,
        channel_created_by: Vec<u8>,
    },
}

/// Why [`check_membership_for_admission`] refused: the caller lacks the
/// authority, or a dependency that decides it could not be read.
#[derive(Debug)]
pub(crate) enum AdmissionRefusal {
    Denied(&'static str),
    Dependency(buzz_db::DbError),
}

impl std::fmt::Display for AdmissionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(reason) => f.write_str(reason),
            Self::Dependency(e) => write!(f, "db error: {e}"),
        }
    }
}

/// Validate membership for huddle admission — **no durable write**.
///
/// Loads the channel, checks archival status, resolves the parent-channel
/// linkage for ephemeral channels, and checks existing membership and parent
/// membership. Returns [`MembershipAdmission`] describing what still needs
/// to happen at commit time.
///
/// Performs zero DB writes. Any needed auto-add write is deferred into the
/// caller-owned admission transaction.
pub(crate) async fn check_membership_for_admission(
    state: &AppState,
    tenant: &TenantContext,
    channel_id: Uuid,
    pubkey_bytes: &[u8],
    parent_channel_id: Option<Uuid>,
) -> Result<MembershipAdmission, AdmissionRefusal> {
    // Load channel first — reject archived channels before any membership check.
    let channel = state
        .db
        .get_channel(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|e| match e {
            buzz_db::DbError::ChannelNotFound(_) => AdmissionRefusal::Denied("channel not found"),
            e => AdmissionRefusal::Dependency(e),
        })?;

    if channel.archived_at.is_some() {
        return Err(AdmissionRefusal::Denied("channel is archived"));
    }

    // Lifecycle events for an ephemeral huddle belong in its parent channel.
    let lifecycle_parent_id = if channel.ttl_seconds.is_some() {
        let parent_id = parent_channel_id.ok_or(AdmissionRefusal::Denied(
            "ephemeral channel requires parent linkage",
        ))?;
        let linked = state
            .db
            .huddle_started_link_exists(
                Scope::Channel(tenant.community(), parent_id),
                channel_id,
                &channel.created_by,
            )
            .await
            .map_err(AdmissionRefusal::Dependency)?;
        if !linked {
            return Err(AdmissionRefusal::Denied(
                "ephemeral channel is not linked to claimed parent",
            ));
        }
        parent_id
    } else {
        channel_id
    };

    // Joining a huddle is a write (the role table): a guest cannot, and in an
    // announce channel (`join_role = guest`) neither can a non-member. This
    // holds in the channel itself and in an ephemeral huddle under it. A
    // non-member of a private scope keeps the membership rules below.
    let parent_record;
    let write_scope = if lifecycle_parent_id == channel_id {
        &channel
    } else {
        parent_record = state
            .db
            .get_channel(Scope::Channel(tenant.community(), lifecycle_parent_id))
            .await
            .map_err(|e| match e {
                buzz_db::DbError::ChannelNotFound(_) => {
                    AdmissionRefusal::Denied("parent channel not found")
                }
                e => AdmissionRefusal::Dependency(e),
            })?;
        &parent_record
    };
    // A group takes no posts. This is the channel itself, or the parent that
    // an ephemeral huddle's lifecycle events go to (a group never has a ttl).
    // A channel's type never changes, so no commit-time recheck is needed.
    if crate::handlers::groups::is_group(&write_scope.channel_type) {
        return Err(AdmissionRefusal::Denied(
            crate::handlers::groups::GROUP_TAKES_NO_POSTS,
        ));
    }
    let scope_member = state
        .is_member_cached(tenant.community(), lifecycle_parent_id, pubkey_bytes)
        .await
        .map_err(AdmissionRefusal::Dependency)?;
    if (scope_member || write_scope.visibility == "open")
        && !crate::handlers::ingest::may_post(
            state,
            tenant.community(),
            lifecycle_parent_id,
            pubkey_bytes,
            write_scope,
            scope_member,
            crate::handlers::ingest::ChannelWrite::Post,
        )
        .await
        .map_err(AdmissionRefusal::Dependency)?
    {
        return Err(AdmissionRefusal::Denied(
            "only members can join huddles in this channel",
        ));
    }

    // Fast path: already a member.
    let is_member = state
        .is_member_cached(tenant.community(), channel_id, pubkey_bytes)
        .await
        .map_err(AdmissionRefusal::Dependency)?;

    // An ephemeral huddle is its own channel with its own roles: a guest of
    // the huddle cannot join it either, even when they may write in the
    // parent. A non-member of a private huddle is auto-added as `member` on
    // the parent's authority, checked above.
    if channel_id != lifecycle_parent_id
        && (is_member || channel.visibility == "open")
        && !crate::handlers::ingest::may_post(
            state,
            tenant.community(),
            channel_id,
            pubkey_bytes,
            &channel,
            is_member,
            crate::handlers::ingest::ChannelWrite::Post,
        )
        .await
        .map_err(AdmissionRefusal::Dependency)?
    {
        return Err(AdmissionRefusal::Denied(
            "only members can join huddles in this channel",
        ));
    }

    if is_member {
        return Ok(MembershipAdmission::Existing {
            parent_channel_id: lifecycle_parent_id,
        });
    }

    if channel.visibility == "open" {
        return Ok(MembershipAdmission::Existing {
            parent_channel_id: lifecycle_parent_id,
        });
    }

    // Auto-add path: private ephemeral channel + caller is member of parent.
    // With `admin_adds` on, only the huddle's owners and admins add anyone,
    // so nobody is auto-added on the parent's authority.
    if channel.ttl_seconds.is_some() && !channel.admin_adds {
        let parent_member = state
            .is_member_cached(tenant.community(), lifecycle_parent_id, pubkey_bytes)
            .await
            .map_err(AdmissionRefusal::Dependency)?;

        if parent_member {
            return Ok(MembershipAdmission::AutoAddRequired {
                parent_channel_id: lifecycle_parent_id,
                channel_created_by: channel.created_by.clone(),
            });
        }
    }

    Err(AdmissionRefusal::Denied("not a member"))
}
