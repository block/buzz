//! NIP-FI allowlist emitters: the relay's management decisions as
//! [`FiStep`]s for `buzz_conformance::nip_fi::check_fi_trace`.
//!
//! A community is labelled by its canonical audience (`https://<host>`), the
//! same label an admission's `aud` carries. Each emitter records a decision
//! the store already returned, so an `allow` is only ever recorded after the
//! write committed.

use buzz_conformance::nip_fi::{
    FiAction, FiEvidence, FiRole, FiStep, FiTracer, FiTransport, FiVerdict,
};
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

/// One virtual-issuer admission's trace: [`FiAction::Verified`] when the
/// event verifier accepted the carrier, then exactly one terminal
/// [`FiAction::Admit`]. [`AdmitTrace::admit`] records the allow; dropping the
/// trace on any other path records the deny, so no exit after verification
/// leaves verifier success unanswered.
pub(crate) struct AdmitTrace {
    tracer: std::sync::Arc<dyn FiTracer>,
    admit: Option<FiAction>,
}

impl AdmitTrace {
    /// Record `assertion`'s verification on `transport` in the community
    /// served at `audience`. `None`, recording nothing, for a JWT assertion
    /// or a disabled tracer.
    pub(crate) fn verified(
        tracer: &std::sync::Arc<dyn FiTracer>,
        transport: FiTransport,
        audience: &str,
        assertion: &buzz_auth::VerifiedAssertion,
    ) -> Option<Self> {
        if !tracer.enabled() || !assertion.is_virtual_issuer() {
            return None;
        }
        let aud = buzz_auth::virtual_issuer_audience(assertion.identity().issuer())?;
        let signer = assertion.asserted_key()?;
        let session = OpaqueId(uuid::Uuid::new_v4().simple().to_string());
        let community = community(audience);
        tracer.record(FiStep::new(FiAction::Verified {
            session: session.clone(),
            transport,
            community: community.clone(),
        }));
        let deadline = assertion.upstream_authority_deadline().timestamp_millis();
        Some(Self {
            tracer: std::sync::Arc::clone(tracer),
            admit: Some(FiAction::Admit {
                session,
                transport,
                community,
                aud: OpaqueId(aud.to_owned()),
                signer: super::actor_label(&signer),
                owner: assertion.owner().as_ref().map(super::actor_label),
                evidence: FiEvidence::Valid,
                deadline: u64::try_from(deadline).unwrap_or_default(),
                verdict: FiVerdict::Deny,
            }),
        })
    }

    /// The proven key is not the event's signer: the denial this trace
    /// records reports the pairing failure as invalid evidence.
    pub(crate) fn mispaired(&mut self) {
        if let Some(FiAction::Admit { evidence, .. }) = &mut self.admit {
            *evidence = FiEvidence::Invalid;
        }
    }

    /// The terminal allow, after every admission check passed.
    pub(crate) fn admit(mut self) {
        if let Some(FiAction::Admit { verdict, .. }) = &mut self.admit {
            *verdict = FiVerdict::Allow;
        }
    }
}

impl Drop for AdmitTrace {
    fn drop(&mut self) {
        if let Some(action) = self.admit.take() {
            self.tracer.record(FiStep::new(action));
        }
    }
}

/// The trace of a WebSocket upgrade's verified `assertion`, in the community
/// served at `raw_host`, as its binding normalizes it.
pub(crate) fn upgrade_trace(
    state: &crate::state::AppState,
    transport: FiTransport,
    raw_host: &str,
    assertion: Option<&buzz_auth::VerifiedAssertion>,
) -> Option<AdmitTrace> {
    let audience = format!("https://{}", buzz_core::tenant::normalize_host(raw_host));
    AdmitTrace::verified(&state.fi_tracer, transport, &audience, assertion?)
}

/// A recording tracer for tests that replay the relay's own trace.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct VecFiTracer(pub(crate) std::sync::Mutex<Vec<FiStep>>);

#[cfg(test)]
impl FiTracer for VecFiTracer {
    fn record(&self, step: FiStep) {
        self.0.lock().expect("trace").push(step);
    }
}

#[cfg(any(test, feature = "nip-fi-conformance-breakpoint"))]
mod breakpoint;

#[cfg(any(test, feature = "nip-fi-conformance-breakpoint"))]
pub use breakpoint::{
    BreakpointFiTracer, SyntheticFault, MAX_BREAKPOINT_TRACE_STEPS, NIP_FI_BREAKPOINT_EXIT_CODE,
};

#[cfg(test)]
mod tests;
