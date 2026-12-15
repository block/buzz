//! NIP-FI allowlist emitters: the relay's management decisions as
//! [`FiStep`]s for `buzz_conformance::nip_fi::check_fi_trace`.
//!
//! A community is labelled by its canonical audience (`https://<host>`), the
//! same label an admission's `aud` carries. Each emitter records a decision
//! the store already returned, so an `allow` is only ever recorded after the
//! write committed.

use buzz_conformance::nip_fi::{FiAction, FiRole, FiStep, FiTracer, FiVerdict};
use buzz_conformance::OpaqueId;
use buzz_db::nip_fi_virtual::{NipFiAllowlistMutation, NipFiAllowlistRole};
use nostr::PublicKey;

fn community(audience: &str) -> OpaqueId {
    OpaqueId(audience.to_owned())
}

fn role(role: NipFiAllowlistRole) -> FiRole {
    match role {
        NipFiAllowlistRole::Owner => FiRole::Owner,
        NipFiAllowlistRole::Admin => FiRole::Admin,
        NipFiAllowlistRole::Member => FiRole::Member,
        NipFiAllowlistRole::Nonmember => FiRole::Nonmember,
    }
}

/// Record a signed grant or removal with the role and outcome the mutation
/// transaction returned. Only [`NipFiAllowlistMutation::Applied`] is
/// returned after commit; every other outcome changed nothing.
pub(crate) fn edit(
    tracer: &dyn FiTracer,
    audience: &str,
    principal: &PublicKey,
    command: &[u8],
    add: bool,
    editor: NipFiAllowlistRole,
    outcome: &NipFiAllowlistMutation,
) {
    if !tracer.enabled() {
        return;
    }
    let (community, principal, role, command) = (
        community(audience),
        super::actor_label(principal),
        role(editor),
        super::msg_id_label(command),
    );
    let verdict = match outcome {
        NipFiAllowlistMutation::Applied { .. } => FiVerdict::Allow,
        _ => FiVerdict::Deny,
    };
    tracer.record(FiStep::new(if add {
        FiAction::Grant {
            community,
            principal,
            role,
            command,
            verdict,
        }
    } else {
        FiAction::Remove {
            community,
            principal,
            role,
            command,
            verdict,
        }
    }));
}

/// Record an authenticated operator switch the store answered. `committed`
/// is whether it returned a committed switch for the exact community and
/// host. A store error records nothing: whether it committed is unknown.
pub(crate) fn switch(tracer: &dyn FiTracer, host: &str, enabled: bool, committed: bool) {
    if !tracer.enabled() {
        return;
    }
    let community = community(&format!("https://{host}"));
    let verdict = if committed {
        FiVerdict::Allow
    } else {
        FiVerdict::Deny
    };
    tracer.record(FiStep::new(if enabled {
        FiAction::Enable {
            community,
            operator: true,
            verdict,
        }
    } else {
        FiAction::Disable {
            community,
            operator: true,
            verdict,
        }
    }));
}
