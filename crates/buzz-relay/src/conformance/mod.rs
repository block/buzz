//! Runtime conformance harness — the relay's side of the trace seam.
//!
//! This module hosts the [`Tracer`] re-export and the per-request emit
//! helpers that translate the relay's actual decisions into [`TraceStep`]s
//! from `buzz-conformance`. See `crates/buzz-conformance/src/lib.rs` for
//! the schema and `docs/spec/MultiTenantRelay.tla` for what the schema is
//! grounded in.
//!
//! ## Design rules (from `skill-runtime-formal-compliance`)
//!
//! 1. **Project, don't echo.** The trace carries opaque labels (community
//!    UUID, channel UUID, blake3-truncated actor) — never the event id,
//!    payload, pubkey bytes, signature, or wall-clock timestamps. The
//!    only fields that survive are the ones the spec's `Next` and
//!    `Inv_NonInterference` reason about.
//! 2. **Don't normalize away violations.** The emitter records
//!    `claimed_community` (from the event's `h` tag) SEPARATELY from
//!    `resolved_community` (from `TenantContext::community()`). The
//!    checker's M2 bite depends on seeing both.
//! 3. **Drop guard is load-bearing.** Every entry to a critical seam must
//!    construct an [`EmitGuard`]; if the seam exits without an emit, the
//!    guard's `Drop` records [`TraceAction::ImplBug`] which the checker
//!    treats as a coverage breach.
//!
//! ## Wire points
//!
//! - **ingest.rs:** AuthCheck at `check_channel_membership` call site;
//!   WriteInsert / WriteInsertGlobal / WriteDuplicate at the two
//!   `dispatch_persistent_event` sites; SanitizedError at the outer
//!   wrapper based on the IngestError variant.
//! - **req.rs / event.rs:** (held back as additive patch for Eva to apply
//!   onto Max's req.rs writes — see thread `c882c9b1…`).

use std::sync::Arc;

use buzz_core::tenant::TenantContext;
use nostr::PublicKey;
use uuid::Uuid;

pub use buzz_conformance::{
    AbstractState, ActorLabel, ChannelLabel, CommunityLabel, HostLabel, OpaqueId, SanitizedReason,
    TraceAction, TraceStep, Tracer, Verdict,
};

pub(crate) mod nip_fi;
#[cfg(any(test, feature = "nip-fi-conformance-breakpoint"))]
pub use nip_fi::{
    BreakpointFiTracer, SyntheticFault, MAX_BREAKPOINT_TRACE_STEPS, NIP_FI_BREAKPOINT_EXIT_CODE,
};
mod tracers;
pub use tracers::{open_git_auth_jsonl_sink, GitAuthSink, JsonlTracer, NoopTracer};

/// Build the [`AbstractState`] for a request from its resolved tenant
/// context and authenticated public key.
///
/// `community` and `host` come straight from `TenantContext` — server-
/// resolved, never client input. `actor` is the lower 16 bytes of
/// `blake3(pubkey_bytes)` as a hex string, opaque and stable across the
/// run.
pub fn state_for_request(tenant: &TenantContext, actor: &PublicKey) -> AbstractState {
    AbstractState {
        resolved_community: CommunityLabel::from_uuid(*tenant.community().as_uuid()),
        bound_host: HostLabel(tenant.host().to_string()),
        actor: actor_label(actor),
    }
}

/// Opaque actor label: first 16 hex chars of the pubkey. The pubkey is
/// already a hash from the client's POV (Schnorr X-only) — equality of
/// the prefix is equivalent to equality of the pubkey for tracing
/// purposes, and the relay already prints full pubkey hexes elsewhere,
/// so the prefix discloses nothing the rest of the log doesn't already.
/// Using the pubkey directly also avoids dragging in a hash dep for what
/// is observability code.
fn actor_label(actor: &PublicKey) -> ActorLabel {
    let hex = actor.to_hex();
    let n = hex.len().min(16);
    ActorLabel(hex[..n].to_string())
}

/// Opaque message id label: first 16 hex chars of the event id. Same
/// rationale as actor labels — the id is already a sha256 hash.
pub fn msg_id_label(event_id: &[u8]) -> OpaqueId {
    let mut out = String::with_capacity(16);
    for b in event_id.iter().take(8) {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    OpaqueId(out)
}

/// Map a UUID channel id into a [`ChannelLabel`]. Channels are not secret
/// — they appear in event `h` tags — so this is a direct wrap.
pub fn channel_label(ch: Uuid) -> ChannelLabel {
    ChannelLabel(ch)
}

/// Extract the *client-claimed* community from an event's `h` tag. Used
/// to populate [`TraceAction`]'s `claimed_community` field. The relay
/// does NOT trust this value for resolution — the resolver uses the
/// server-owned channel→community map. Recording it separately is what
/// makes the M2 (claim≠resolved) bite visible to the checker.
///
/// Returns `None` if there is no `h` tag, or the `h` tag does not parse
/// as a UUID.
pub fn claimed_community_from_event(event: &nostr::Event) -> Option<CommunityLabel> {
    for tag in event.tags.iter() {
        // The relay's existing convention: `h` tag carries the community
        // uuid (or channel uuid, ambiguous — but on the WRITE path the h
        // tag's documented use is the community claim).
        let raw = tag.as_slice();
        if raw.first().map(|s| s.as_str()) == Some("h") {
            if let Some(val) = raw.get(1) {
                if let Ok(parsed) = Uuid::parse_str(val) {
                    return Some(CommunityLabel::from_uuid(parsed));
                }
            }
            return None;
        }
    }
    None
}

/// Build a [`TraceStep::new`] with a freshly-computed [`AbstractState`].
/// Convenience wrapper to keep the call sites in ingest.rs short.
pub fn step(action: TraceAction, state: AbstractState) -> TraceStep {
    TraceStep::new(action, state)
}

/// Record one step on the tracer. Equivalent to `tracer.record(step(...))`.
/// Kept inline so the call sites stay tight and self-documenting.
pub fn emit(tracer: &Arc<dyn Tracer>, action: TraceAction, state: AbstractState) {
    tracer.record(TraceStep::new(action, state));
}

/// Record an [`TraceAction::AuthCheck`] step for a REQ-path membership
/// decision. Callers pass the already-computed [`AbstractState`] for the
/// request (built once at entry, see [`state_for_request`]) so the
/// emit stays cheap on the hot path.
///
/// `claimed_community` is unconditionally `None` on the read path: the
/// REQ wire has NO client-asserted community. The `h` filter carries
/// a channel-id, not a community-id; tenant is host-resolved via
/// `TenantContext`. Encoding `None` here (rather than copying the
/// resolved community) is load-bearing — if a future regression ever
/// starts reading a wire-community on REQ, the field would need a real
/// value and that surfaces at code-review time instead of silently
/// projecting away the M2 (claim ≠ resolved) bite.
///
/// The verdict mapping is `member → Allow`, `!member → Deny`, matching
/// the relay's actual access decision at the membership-cache call
/// site.
pub fn record_req_authcheck(
    tracer: &Arc<dyn Tracer>,
    state: &AbstractState,
    channel_id: Uuid,
    member: bool,
) {
    tracer.record(TraceStep::new(
        TraceAction::AuthCheck {
            channel: channel_label(channel_id),
            claimed_community: None,
            verdict: if member {
                Verdict::Allow
            } else {
                Verdict::Deny
            },
        },
        state.clone(),
    ));
}

/// Project a row's true community label, independent of the fetch
/// query's WHERE clause. Encapsulates the (B) projection-strategy
/// guard-rail Eva specified:
///
/// - If the row is **channel-scoped** (`row.channel_id == Some(ch)`):
///   look up `ch` in `channel_communities` (precomputed via
///   [`buzz_db::Buzz::communities_of_channels`]). On a hit, return the
///   looked-up label. On a miss, return `None` — the caller MUST treat
///   this as a coverage breach and fail closed.
/// - If the row is **channel-less** (`row.channel_id == None`):
///   project as the resolved community. Channel-less rows have no
///   independent per-channel community to look up — the projection is
///   honest for those rows, not a tautology (community-global rows are
///   genuinely tenant-scoped).
///
/// The distinction "is this row channel-less?" comes from the row's
/// own `channel_id`, not from the query filter, so a channel-scoped
/// row CANNOT masquerade as channel-less to dodge the lookup.
fn project_row_community(
    row_channel_id: Option<Uuid>,
    resolved: &CommunityLabel,
    channel_communities: &std::collections::HashMap<Uuid, buzz_core::CommunityId>,
) -> Option<CommunityLabel> {
    match row_channel_id {
        None => Some(*resolved),
        Some(ch) => channel_communities
            .get(&ch)
            .map(|cid| CommunityLabel::from_uuid(*cid.as_uuid())),
    }
}

/// Outcome of projecting a row set's community labels for the read
/// seam. Either a clean `Vec<CommunityLabel>` (one per row, same order)
/// OR an [`TraceAction::ImplBug`] coverage breach if any channel-scoped
/// row's channel id was missing from the lookup map.
///
/// Returning a discriminated outcome (rather than silently substituting
/// the resolved community on missing-lookup) is what keeps the gate
/// non-vacuous: a mutation that, say, soft-deletes a channel mid-query
/// would land here and surface as an `ImplBug`, not slip past as a
/// resolved-label projection.
#[derive(Debug)]
pub enum RowCommunityProjection {
    /// One label per input row, in the same order.
    Ok(Vec<CommunityLabel>),
    /// One or more channel-scoped rows had no entry in the lookup map.
    /// Carries the seam-name + the first offending channel id for
    /// debuggability; the checker treats `ImplBug` as a coverage breach.
    MissingLookup {
        /// Short stable tag identifying which seam projected without
        /// a lookup (used as the `ImplBug.kind` value).
        kind: &'static str,
        /// First channel id whose lookup was missing — kept for log
        /// debuggability, not consumed by the trace.
        first_missing_channel: Uuid,
    },
}

/// Project `row_communities` for a row set, applying the (B) strategy
/// guard-rail.
///
/// `rows` is the list of `(channel_id_option)` per row in the result
/// set, in the order the relay will deliver them.
/// `channel_communities` is the result of
/// [`buzz_db::Buzz::communities_of_channels`] over the distinct
/// channel ids in `rows`.
pub fn project_row_communities(
    rows: &[Option<Uuid>],
    resolved: &CommunityLabel,
    channel_communities: &std::collections::HashMap<Uuid, buzz_core::CommunityId>,
) -> RowCommunityProjection {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        match project_row_community(*row, resolved, channel_communities) {
            Some(label) => out.push(label),
            None => {
                // `row` is Some(ch) (channel-less rows always project Some);
                // the unwrap is the offending channel id.
                let ch = row.expect("project_row_community returns None only for Some(ch)");
                return RowCommunityProjection::MissingLookup {
                    kind: "row_community_lookup_missing",
                    first_missing_channel: ch,
                };
            }
        }
    }
    RowCommunityProjection::Ok(out)
}

/// Record a [`TraceAction::ReadMessageRows`] (non-search lane) or fail
/// closed with an `ImplBug` step if the row community projection hit a
/// missing-lookup.
///
/// `filter_channel` is the channel filter the query was scoped to (or
/// `None` for a global query). Rows are presented as the row's own
/// `channel_id` value — independent of the filter — so a channel-scoped
/// row cannot evade the per-channel lookup.
pub fn record_read_message_rows(
    tracer: &Arc<dyn Tracer>,
    state: &AbstractState,
    filter_channel: Option<Uuid>,
    rows: &[Option<Uuid>],
    channel_communities: &std::collections::HashMap<Uuid, buzz_core::CommunityId>,
) {
    let projection = project_row_communities(rows, &state.resolved_community, channel_communities);
    match projection {
        RowCommunityProjection::Ok(row_communities) => {
            tracer.record(TraceStep::new(
                TraceAction::ReadMessageRows {
                    channel: filter_channel.map(channel_label),
                    row_communities,
                },
                state.clone(),
            ));
        }
        RowCommunityProjection::MissingLookup {
            kind,
            first_missing_channel: _,
        } => {
            tracer.record(TraceStep::new(
                TraceAction::ImplBug {
                    kind: kind.to_string(),
                },
                state.clone(),
            ));
        }
    }
}

/// Search-lane companion to [`record_read_message_rows`]. Emits
/// [`TraceAction::ReadByIdRows`] for the per-hit refetch; same
/// projection + missing-lookup guard-rail.
pub fn record_read_by_id_rows(
    tracer: &Arc<dyn Tracer>,
    state: &AbstractState,
    filter_channel: Option<Uuid>,
    rows: &[Option<Uuid>],
    channel_communities: &std::collections::HashMap<Uuid, buzz_core::CommunityId>,
) {
    let projection = project_row_communities(rows, &state.resolved_community, channel_communities);
    match projection {
        RowCommunityProjection::Ok(row_communities) => {
            tracer.record(TraceStep::new(
                TraceAction::ReadByIdRows {
                    channel: filter_channel.map(channel_label),
                    row_communities,
                },
                state.clone(),
            ));
        }
        RowCommunityProjection::MissingLookup {
            kind,
            first_missing_channel: _,
        } => {
            tracer.record(TraceStep::new(
                TraceAction::ImplBug {
                    kind: kind.to_string(),
                },
                state.clone(),
            ));
        }
    }
}

/// RAII coverage-breach guard. Constructed at the top of any critical
/// seam (currently: `ingest_event`); the guard observes a [`Tracer`]
/// wrapper that counts emits. If the seam exits without any emit
/// reaching the underlying tracer, `Drop` records a synthetic
/// [`TraceAction::ImplBug`] step — the checker treats that as a
/// coverage breach.
///
/// The guard wraps the original tracer so production code paths never
/// need to "disarm" or pass anything around — they just call
/// `tracer.record(...)` as before, and the wrapper bumps a counter. If
/// at drop time the counter is zero, the guard emits ImplBug onto the
/// underlying tracer.
pub struct EmitGuard {
    /// The inner tracer, used both for the production emits during the
    /// request AND for the synthetic ImplBug on Drop if the request
    /// emitted nothing.
    inner: Arc<dyn Tracer>,
    state: AbstractState,
    counter: Arc<std::sync::atomic::AtomicUsize>,
    kind: &'static str,
}

/// Wrapper tracer that bumps a counter on every record. Returned by
/// [`EmitGuard::counting_tracer`].
struct CountingTracer {
    inner: Arc<dyn Tracer>,
    counter: Arc<std::sync::atomic::AtomicUsize>,
}

impl std::fmt::Debug for CountingTracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CountingTracer").finish_non_exhaustive()
    }
}

impl Tracer for CountingTracer {
    fn record(&self, step: TraceStep) {
        self.counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.record(step);
    }

    /// Delegate, never inherit the `true` default. This wrapper is
    /// transparent: whether emits are observed is a property of the
    /// tracer underneath it. Returning `true` over a `NoopTracer` would
    /// reintroduce the overhead the gate exists to remove; returning
    /// `false` over a real tracer would suppress the emits whose absence
    /// the `EmitGuard` reports as a coverage breach.
    fn enabled(&self) -> bool {
        self.inner.enabled()
    }
}

impl EmitGuard {
    /// Arm a new guard for the given seam name (e.g.
    /// `"ingest_exited_without_trace"`). Returns the guard along with a
    /// counting wrapper around `tracer` that callers should pass into
    /// the request path instead of the original `tracer`. Every emit
    /// against the wrapper bumps the guard's counter; if the count is
    /// still zero at Drop, the guard records an `ImplBug` on the
    /// original tracer.
    pub fn arm(
        tracer: Arc<dyn Tracer>,
        state: AbstractState,
        kind: &'static str,
    ) -> (Self, Arc<dyn Tracer>) {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting: Arc<dyn Tracer> = Arc::new(CountingTracer {
            inner: tracer.clone(),
            counter: counter.clone(),
        });
        let guard = Self {
            inner: tracer,
            state,
            counter,
            kind,
        };
        (guard, counting)
    }
}

impl Drop for EmitGuard {
    fn drop(&mut self) {
        if self.counter.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            let step = TraceStep::new(
                TraceAction::ImplBug {
                    kind: self.kind.to_string(),
                },
                self.state.clone(),
            );
            self.inner.record(step);
        }
    }
}

/// Map an `IngestError` variant onto the closed `SanitizedReason`
/// alphabet (spec line 778, `Inv_SanitizedErrors`). The alphabet is
/// asserted 1:1 with the relay's error variants — if a fifth variant
/// is ever added to `IngestError` this match goes non-exhaustive and
/// CI catches it.
pub fn sanitized_reason_for(err: &crate::handlers::ingest::IngestError) -> SanitizedReason {
    use crate::handlers::ingest::IngestError as E;
    match err {
        E::Rejected(_) => SanitizedReason::Invalid,
        E::CanvasConflict(_) => SanitizedReason::Invalid,
        E::AuthFailed(_) | E::NipFiDenied(_) => SanitizedReason::Restricted,
        E::Internal(_) | E::Unavailable(_) => SanitizedReason::ServerError,
        E::Migration(crate::admission::migration::Refusal::Unavailable) => {
            SanitizedReason::ServerError
        }
        E::Migration(_) => SanitizedReason::Restricted,
        // A ban refusal is sanitized as the error every transport sees.
        E::Ban { legacy, .. } => sanitized_reason_for(legacy),
    }
}

#[cfg(test)]
mod tests {
    //! Coverage-breach self-test for the [`EmitGuard`].
    //!
    //! The skill's "coverage breach" mode is the one that makes the
    //! whole gate non-decorative: a critical seam exiting without
    //! recording any trace step MUST surface as a failure. This test
    //! proves the mechanism — drop a guard without recording on the
    //! returned counting tracer, observe the synthetic `ImplBug` step
    //! land on the inner tracer.

    use super::*;
    use std::sync::Mutex;

    /// In-memory tracer that collects every step it sees. Used to
    /// observe the `ImplBug` step the `EmitGuard` Drop emits.
    #[derive(Debug, Default)]
    struct VecTracer {
        steps: Mutex<Vec<TraceStep>>,
    }

    impl Tracer for VecTracer {
        fn record(&self, step: TraceStep) {
            self.steps.lock().expect("vec tracer mutex").push(step);
        }
    }

    /// Discarding tracer that reports `enabled() == false`, standing in
    /// for the production `NoopTracer`.
    #[derive(Debug, Default)]
    struct DisabledTracer;

    impl Tracer for DisabledTracer {
        fn record(&self, _step: TraceStep) {}
        fn enabled(&self) -> bool {
            false
        }
    }

    /// `CountingTracer` must forward `enabled()` to the tracer it wraps
    /// rather than inherit the trait's `true` default. Both directions
    /// matter, and getting either wrong is silent:
    ///
    /// - over a disabled tracer, answering `true` would keep the hot-path
    ///   read-seam `channels` lookup running in production — the overhead
    ///   the gate exists to remove;
    /// - over a live tracer, answering `false` would make gated emitters
    ///   skip emits during conformance runs, so the `EmitGuard` would
    ///   report `ImplBug` for seams that are in fact correct (or, worse,
    ///   mask a real breach behind an expected one).
    #[test]
    fn counting_tracer_delegates_enabled_to_inner() {
        let (_guard, counting) = EmitGuard::arm(
            Arc::new(DisabledTracer),
            dummy_state(),
            "delegates_disabled",
        );
        assert!(
            !counting.enabled(),
            "CountingTracer must report disabled when wrapping a discarding tracer"
        );

        let (_guard, counting) = EmitGuard::arm(
            Arc::new(VecTracer::default()),
            dummy_state(),
            "delegates_live",
        );
        assert!(
            counting.enabled(),
            "CountingTracer must report enabled when wrapping an observing tracer"
        );
    }

    fn dummy_state() -> AbstractState {
        AbstractState {
            resolved_community: CommunityLabel::from_uuid(Uuid::from_u128(0xA)),
            bound_host: HostLabel("test.local".to_string()),
            actor: ActorLabel("0123456789abcdef".to_string()),
        }
    }

    #[test]
    fn emit_guard_drop_is_silent_when_an_emit_reached_the_tracer() {
        // Hold a typed handle to the VecTracer alongside the trait-
        // object Arc so we can inspect what was recorded.
        let typed = Arc::new(VecTracer::default());
        let inner: Arc<dyn Tracer> = typed.clone();

        {
            let (guard, counting) = EmitGuard::arm(inner, dummy_state(), "should_not_fire");
            // Record one normal step through the counting wrapper.
            counting.record(TraceStep::new(
                TraceAction::SanitizedError {
                    reason: SanitizedReason::Invalid,
                },
                dummy_state(),
            ));
            drop(guard);
        }

        let steps = typed.steps.lock().expect("vec tracer mutex");
        assert_eq!(
            steps.len(),
            1,
            "exactly one step should be recorded — the SanitizedError, no ImplBug from Drop"
        );
        assert!(
            !matches!(steps[0].action, TraceAction::ImplBug { .. }),
            "Drop must NOT emit ImplBug when an emit reached the tracer"
        );
    }

    #[test]
    fn emit_guard_drop_records_exactly_one_impl_bug_when_no_emit() {
        // Same shape as the first test but using a typed handle that
        // actually lets us inspect the recorded steps.
        let typed = Arc::new(VecTracer::default());
        let inner: Arc<dyn Tracer> = typed.clone();

        {
            let (guard, _counting) =
                EmitGuard::arm(inner, dummy_state(), "ingest_exited_without_trace");
            // No emit on `counting` — guard Drop fires the breach.
            drop(guard);
        }

        let steps = typed.steps.lock().expect("vec tracer mutex");
        assert_eq!(steps.len(), 1, "Drop must record exactly one ImplBug step");
        match &steps[0].action {
            TraceAction::ImplBug { kind } => {
                assert_eq!(
                    kind, "ingest_exited_without_trace",
                    "ImplBug kind must carry the seam name passed to `EmitGuard::arm`"
                );
            }
            other => panic!("expected ImplBug action, got {other:?}"),
        }
    }

    /// Verify `record_req_authcheck` lands exactly one `AuthCheck` step
    /// on the tracer with the expected channel label and `Allow` verdict
    /// when the membership check returned true, and that
    /// `claimed_community` is `None` (load-bearing on the read path —
    /// see the helper's doc comment).
    #[test]
    fn record_req_authcheck_emits_allow_with_none_claim_when_member() {
        let typed = Arc::new(VecTracer::default());
        let inner: Arc<dyn Tracer> = typed.clone();
        let state = dummy_state();
        let ch_id = Uuid::from_u128(0xCAFE_F00D);

        record_req_authcheck(&inner, &state, ch_id, true);

        let steps = typed.steps.lock().expect("vec tracer mutex");
        assert_eq!(steps.len(), 1, "exactly one AuthCheck step");
        match &steps[0].action {
            TraceAction::AuthCheck {
                channel,
                claimed_community,
                verdict,
            } => {
                assert_eq!(
                    channel,
                    &channel_label(ch_id),
                    "channel must come from the helper's `channel_id` arg"
                );
                assert!(
                    claimed_community.is_none(),
                    "REQ path has no wire-community claim — must be None"
                );
                assert!(
                    matches!(verdict, Verdict::Allow),
                    "member=true must map to Allow"
                );
            }
            other => panic!("expected AuthCheck action, got {other:?}"),
        }
        assert_eq!(
            steps[0].state_after, state,
            "state must be the snapshot built at request entry"
        );
    }

    /// Companion to the Allow test: confirms `member=false → Deny`. The
    /// two together pin the full verdict-mapping table — a mutation that
    /// inverts the boolean reds exactly one of them.
    #[test]
    fn record_req_authcheck_emits_deny_when_not_member() {
        let typed = Arc::new(VecTracer::default());
        let inner: Arc<dyn Tracer> = typed.clone();
        let state = dummy_state();
        let ch_id = Uuid::from_u128(0xBADD_BEEF);

        record_req_authcheck(&inner, &state, ch_id, false);

        let steps = typed.steps.lock().expect("vec tracer mutex");
        assert_eq!(steps.len(), 1);
        match &steps[0].action {
            TraceAction::AuthCheck { verdict, .. } => {
                assert!(
                    matches!(verdict, Verdict::Deny),
                    "member=false must map to Deny"
                );
            }
            other => panic!("expected AuthCheck action, got {other:?}"),
        }
    }

    /// Channel-less row projects as the resolved community — honest, not
    /// tautological (community-global rows have no per-channel lookup).
    #[test]
    fn project_row_communities_channelless_uses_resolved() {
        let resolved = CommunityLabel::from_uuid(Uuid::from_u128(0x42));
        let lookup = std::collections::HashMap::new();
        let rows = vec![None, None];

        let projection = project_row_communities(&rows, &resolved, &lookup);
        match projection {
            RowCommunityProjection::Ok(labels) => {
                assert_eq!(labels.len(), 2);
                assert!(
                    labels.iter().all(|l| l == &resolved),
                    "all channel-less rows must project to resolved"
                );
            }
            RowCommunityProjection::MissingLookup { .. } => {
                panic!("channel-less rows must not surface missing-lookup")
            }
        }
    }

    /// Channel-scoped row with a foreign community in the lookup map
    /// projects to the foreign label — independent of the fetch query
    /// (this is the (B) strategy's non-tautological correctness). The
    /// resolved community is NOT substituted.
    #[test]
    fn project_row_communities_channel_scoped_uses_lookup_label() {
        use buzz_core::CommunityId;
        let resolved = CommunityLabel::from_uuid(Uuid::from_u128(0xA));
        let foreign = Uuid::from_u128(0xF0);
        let ch_id = Uuid::from_u128(0xC0);
        let mut lookup = std::collections::HashMap::new();
        lookup.insert(ch_id, CommunityId::from_uuid(foreign));

        let projection = project_row_communities(&[Some(ch_id)], &resolved, &lookup);
        match projection {
            RowCommunityProjection::Ok(labels) => {
                assert_eq!(labels.len(), 1);
                assert_eq!(
                    labels[0],
                    CommunityLabel::from_uuid(foreign),
                    "channel-scoped row must project to its OWN community, not resolved"
                );
                assert_ne!(labels[0], resolved, "must not substitute resolved");
            }
            other => panic!("expected Ok projection, got {other:?}"),
        }
    }

    /// The guard-rail bite: a channel-scoped row whose channel id is
    /// absent from the lookup map MUST surface as `MissingLookup`,
    /// never as a silent substitution to resolved. This is what makes
    /// the negative fixture (channel-scoped foreign-community row
    /// masquerading as channel-less) fail closed.
    #[test]
    fn project_row_communities_channel_scoped_missing_is_breach() {
        let resolved = CommunityLabel::from_uuid(Uuid::from_u128(0xA));
        let ch_id = Uuid::from_u128(0xDEAD);
        let lookup = std::collections::HashMap::new();

        let projection = project_row_communities(&[Some(ch_id)], &resolved, &lookup);
        match projection {
            RowCommunityProjection::MissingLookup {
                kind,
                first_missing_channel,
            } => {
                assert_eq!(kind, "row_community_lookup_missing");
                assert_eq!(first_missing_channel, ch_id);
            }
            RowCommunityProjection::Ok(labels) => {
                panic!("missing lookup must be a breach, got Ok({labels:?})")
            }
        }
    }

    /// `record_read_message_rows` on a missing-lookup row must record
    /// exactly one `ImplBug` step (not a `ReadMessageRows` with the
    /// resolved label substituted). The checker treats `ImplBug` as a
    /// coverage breach.
    #[test]
    fn record_read_message_rows_missing_lookup_emits_impl_bug() {
        let typed = Arc::new(VecTracer::default());
        let inner: Arc<dyn Tracer> = typed.clone();
        let state = dummy_state();
        let ch_id = Uuid::from_u128(0xDEAD);
        let lookup = std::collections::HashMap::new();

        record_read_message_rows(&inner, &state, Some(ch_id), &[Some(ch_id)], &lookup);

        let steps = typed.steps.lock().expect("vec tracer mutex");
        assert_eq!(steps.len(), 1);
        match &steps[0].action {
            TraceAction::ImplBug { kind } => {
                assert_eq!(kind, "row_community_lookup_missing");
            }
            other => panic!("expected ImplBug coverage breach, got {other:?}"),
        }
    }

    /// `record_read_by_id_rows` Happy path: channel-scoped row whose
    /// lookup hits emits one `ReadByIdRows` with the per-row community
    /// label, not the resolved one.
    #[test]
    fn record_read_by_id_rows_ok_emits_read_by_id_rows() {
        use buzz_core::CommunityId;
        let typed = Arc::new(VecTracer::default());
        let inner: Arc<dyn Tracer> = typed.clone();
        let state = dummy_state();
        let foreign = Uuid::from_u128(0xF0);
        let ch_id = Uuid::from_u128(0xC0);
        let mut lookup = std::collections::HashMap::new();
        lookup.insert(ch_id, CommunityId::from_uuid(foreign));

        record_read_by_id_rows(&inner, &state, None, &[Some(ch_id)], &lookup);

        let steps = typed.steps.lock().expect("vec tracer mutex");
        assert_eq!(steps.len(), 1);
        match &steps[0].action {
            TraceAction::ReadByIdRows {
                channel,
                row_communities,
            } => {
                assert!(
                    channel.is_none(),
                    "search lane uses None for filter_channel"
                );
                assert_eq!(row_communities.len(), 1);
                assert_eq!(row_communities[0], CommunityLabel::from_uuid(foreign));
            }
            other => panic!("expected ReadByIdRows, got {other:?}"),
        }
    }
}
