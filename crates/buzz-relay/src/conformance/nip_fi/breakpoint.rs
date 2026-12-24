use std::io::Write as _;
use std::sync::{Arc, Mutex};

use buzz_conformance::nip_fi::{
    check_fi_trace, FiAction, FiEvidence, FiStep, FiTracer, FiTransport, FiVerdict,
};
use buzz_conformance::transitions::TransitionError;
use buzz_conformance::{ActorLabel, OpaqueId};

/// Process exit code emitted when [`BreakpointFiTracer::halting`] stops the
/// relay on a NIP-FI conformance model violation.
///
/// Distinct from `1` (startup/config refusal) and signal exits so
/// process-level conformance harnesses can distinguish a model halt from a
/// startup guard refusal.
pub const NIP_FI_BREAKPOINT_EXIT_CODE: i32 = 86;

/// Upper bound on steps retained in memory by [`BreakpointFiTracer`].
///
/// Once reached, the tracer logs once and stops recording rather than
/// growing without bound or dropping prefix history (which would cause
/// false-positive `CommunityBound`/`SelfTrusted` violations).
pub const MAX_BREAKPOINT_TRACE_STEPS: usize = 4_096;

/// Controlled synthetic invalid step injected only in conformance-only
/// builds (`--features nip-fi-conformance-breakpoint`) to prove the armed
/// relay process halts on a real model breach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntheticFault {
    /// Inject an allowed admission for a community whose allowlist was
    /// never enabled (`CommunityBound`).
    AdmitDisabled,
    /// Inject a silent-seam coverage breach (`FiAction::ImplBug`).
    ImplBug,
}

impl SyntheticFault {
    /// Parse `BUZZ_NIP_FI_CONFORMANCE_SYNTHETIC_FAULT`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "admit_disabled" => Ok(Self::AdmitDisabled),
            "impl_bug" => Ok(Self::ImplBug),
            other => Err(format!(
                r#"unsupported BUZZ_NIP_FI_CONFORMANCE_SYNTHETIC_FAULT value {other:?}; expected "admit_disabled" or "impl_bug""#
            )),
        }
    }

    fn into_step(self) -> FiStep {
        match self {
            Self::AdmitDisabled => {
                let community = OpaqueId("https://synthetic-disabled.example.org".to_owned());
                FiStep::new(FiAction::Admit {
                    session: OpaqueId("synthetic-fault-admit-disabled".to_owned()),
                    transport: FiTransport::Http,
                    community: community.clone(),
                    aud: community,
                    signer: ActorLabel("0000000000000000".to_owned()),
                    owner: None,
                    evidence: FiEvidence::Valid,
                    deadline: 1_000,
                    verdict: FiVerdict::Allow,
                })
            }
            Self::ImplBug => FiStep::new(FiAction::ImplBug {
                seam: "synthetic_conformance_fault".to_owned(),
            }),
        }
    }
}

type ViolationHandler = dyn Fn(&TransitionError, usize, &FiStep) + Send + Sync;

struct TraceBuffer {
    steps: Vec<FiStep>,
    saturated: bool,
}

/// Live runtime conformance breakpoint for closed single-pod NIP-FI
/// verification runs (`--features nip-fi-conformance-breakpoint`).
///
/// Each recorded [`FiStep`] is validated immediately against
/// [`check_fi_trace`]:
/// - [`TransitionError::IllegalTransition`],
///   [`TransitionError::StateMismatch`],
///   [`TransitionError::NonInterference`], and [`FiAction::ImplBug`]
///   trigger the violation handler immediately.
/// - In-flight [`FiAction::Verified`] sessions awaiting their terminal
///   [`FiAction::Admit`] (such as an upgraded WebSocket awaiting NIP-42
///   `AUTH`) are legally pending while the relay is running and do **not**
///   trip the breakpoint.
/// - Memory is bounded to `max_steps` (default
///   [`MAX_BREAKPOINT_TRACE_STEPS`]).
pub struct BreakpointFiTracer {
    buffer: Mutex<TraceBuffer>,
    max_steps: usize,
    synthetic_fault: Mutex<Option<SyntheticFault>>,
    on_violation: Arc<ViolationHandler>,
}

impl BreakpointFiTracer {
    /// Construct a breakpoint that logs the failing invariant, flushes
    /// stderr, and immediately terminates the relay process with
    /// [`NIP_FI_BREAKPOINT_EXIT_CODE`].
    ///
    /// Terminating the process directly (rather than panicking inside an
    /// async request handler, which Tokio catches at the task boundary)
    /// guarantees that a model violation actually stops the relay.
    pub fn halting(synthetic_fault: Option<SyntheticFault>) -> Self {
        Self::with_handler_and_limit(
            MAX_BREAKPOINT_TRACE_STEPS,
            synthetic_fault,
            |err, step_index, step| {
                let step_json = serde_json::to_string(step).unwrap_or_else(|_| format!("{step:?}"));
                tracing::error!(
                    step_index,
                    error = %err,
                    step = %step_json,
                    exit_code = NIP_FI_BREAKPOINT_EXIT_CODE,
                    "nip-fi conformance breakpoint triggered: halting relay"
                );
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(
                    stderr,
                    "nip-fi conformance breakpoint triggered at step {step_index}: {err} | step={step_json}"
                );
                let _ = stderr.flush();
                std::process::exit(NIP_FI_BREAKPOINT_EXIT_CODE);
            },
        )
    }

    /// Construct a breakpoint with a custom violation callback (for unit
    /// tests that assert firing without terminating the test runner).
    #[cfg(test)]
    pub fn with_handler(
        on_violation: impl Fn(&TransitionError, usize, &FiStep) + Send + Sync + 'static,
    ) -> Self {
        Self::with_handler_and_limit(MAX_BREAKPOINT_TRACE_STEPS, None, on_violation)
    }

    /// Construct a breakpoint with an explicit trace step bound, optional
    /// one-shot synthetic fault, and custom violation callback.
    pub fn with_handler_and_limit(
        max_steps: usize,
        synthetic_fault: Option<SyntheticFault>,
        on_violation: impl Fn(&TransitionError, usize, &FiStep) + Send + Sync + 'static,
    ) -> Self {
        Self {
            buffer: Mutex::new(TraceBuffer {
                steps: Vec::new(),
                saturated: false,
            }),
            max_steps: max_steps.max(1),
            synthetic_fault: Mutex::new(synthetic_fault),
            on_violation: Arc::new(on_violation),
        }
    }

    /// Snapshot of all valid steps recorded so far.
    #[cfg(test)]
    pub fn steps(&self) -> Vec<FiStep> {
        self.buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .steps
            .clone()
    }

    /// Whether the trace buffer reached its configured `max_steps` bound.
    #[cfg(test)]
    pub fn is_saturated(&self) -> bool {
        self.buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .saturated
    }

    fn record_one(&self, step: FiStep) {
        let violation = {
            let mut buf = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
            if buf.steps.len() >= self.max_steps {
                if !buf.saturated {
                    buf.saturated = true;
                    tracing::warn!(
                        max_steps = self.max_steps,
                        "nip-fi conformance breakpoint trace reached bound; stopping capture"
                    );
                }
                return;
            }
            let step_index = buf.steps.len();
            let is_impl_bug = matches!(step.action, FiAction::ImplBug { .. });
            buf.steps.push(step);
            match check_fi_trace(&buf.steps, &[]) {
                Ok(()) => None,
                Err(err) => {
                    let trips = match &err {
                        TransitionError::IllegalTransition { .. }
                        | TransitionError::StateMismatch { .. }
                        | TransitionError::NonInterference { .. } => true,
                        // `check_fi_trace` with `required = &[]` on a
                        // non-empty trace returns `CoverageBreach` only
                        // for `ImplBug` or an in-flight `Verified` session
                        // still awaiting its terminal `Admit`.
                        TransitionError::CoverageBreach { .. } => is_impl_bug,
                    };
                    if trips {
                        buf.steps.pop().map(|s| (err, step_index, s))
                    } else {
                        None
                    }
                }
            }
        };

        if let Some((err, step_index, offending)) = violation {
            (self.on_violation)(&err, step_index, &offending);
        }
    }
}

impl FiTracer for BreakpointFiTracer {
    fn record(&self, step: FiStep) {
        let fault = self
            .synthetic_fault
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(fault) = fault {
            self.record_one(fault.into_step());
        }
        self.record_one(step);
    }
}
