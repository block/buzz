use super::*;
use buzz_conformance::nip_fi::{FiAccess, FiUse};
use buzz_conformance::ActorLabel;
use std::process::Command;
use std::sync::{Arc, Mutex};

const CHILD_MODE_ENV: &str = "BUZZ_NIP_FI_BREAKPOINT_CHILD_MODE";

fn community_id(s: &str) -> OpaqueId {
    OpaqueId(s.to_owned())
}

fn actor(s: &str) -> ActorLabel {
    ActorLabel(s.to_owned())
}

fn collector() -> (BreakpointFiTracer, Arc<Mutex<Vec<(usize, String)>>>) {
    let hits: Arc<Mutex<Vec<(usize, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hits_clone = Arc::clone(&hits);
    let tracer = BreakpointFiTracer::with_handler(move |err, idx, _step| {
        hits_clone
            .lock()
            .expect("hits")
            .push((idx, err.to_string()));
    });
    (tracer, hits)
}

fn admit_step(
    session: &str,
    transport: FiTransport,
    community: &str,
    aud: &str,
    signer: &str,
    evidence: FiEvidence,
    verdict: FiVerdict,
) -> FiStep {
    FiStep::new(FiAction::Admit {
        session: community_id(session),
        transport,
        community: community_id(community),
        aud: community_id(aud),
        signer: actor(signer),
        owner: None,
        evidence,
        deadline: 1_000,
        verdict,
    })
}

/// Valid traces — including concurrent in-flight `Verified` sessions
/// awaiting their terminal `Admit`, refused edits, removals, and disables —
/// must never trigger the runtime breakpoint.
#[test]
fn valid_trace_with_inflight_verified_does_not_trigger_breakpoint() {
    let (tracer, hits) = collector();
    let a = "https://alpha.example.org";

    tracer.record(FiStep::new(FiAction::Enable {
        community: community_id(a),
        operator: true,
        verdict: FiVerdict::Allow,
    }));
    tracer.record(FiStep::new(FiAction::Grant {
        community: community_id(a),
        principal: actor("alice"),
        role: FiRole::Member,
        command: community_id("cmd-denied"),
        verdict: FiVerdict::Deny,
    }));
    tracer.record(FiStep::new(FiAction::Grant {
        community: community_id(a),
        principal: actor("alice"),
        role: FiRole::Owner,
        command: community_id("cmd-1"),
        verdict: FiVerdict::Allow,
    }));
    // WS session s1 verified and awaiting NIP-42 AUTH (in-flight).
    tracer.record(FiStep::new(FiAction::Verified {
        session: community_id("s1"),
        transport: FiTransport::Ws,
        community: community_id(a),
    }));
    // Concurrent HTTP session s2 completes while s1 is still in-flight.
    tracer.record(FiStep::new(FiAction::Verified {
        session: community_id("s2"),
        transport: FiTransport::Http,
        community: community_id(a),
    }));
    tracer.record(admit_step(
        "s2",
        FiTransport::Http,
        a,
        a,
        "alice",
        FiEvidence::Valid,
        FiVerdict::Allow,
    ));
    // Now s1 finishes AUTH and admits.
    tracer.record(admit_step(
        "s1",
        FiTransport::Ws,
        a,
        a,
        "alice",
        FiEvidence::Valid,
        FiVerdict::Allow,
    ));
    tracer.record(FiStep::new(FiAction::Remove {
        community: community_id(a),
        principal: actor("alice"),
        role: FiRole::Admin,
        command: community_id("cmd-2"),
        verdict: FiVerdict::Allow,
    }));
    tracer.record(FiStep::new(FiAction::Verified {
        session: community_id("s3"),
        transport: FiTransport::Audio,
        community: community_id(a),
    }));
    tracer.record(admit_step(
        "s3",
        FiTransport::Audio,
        a,
        a,
        "alice",
        FiEvidence::Valid,
        FiVerdict::Deny,
    ));
    tracer.record(FiStep::new(FiAction::Disable {
        community: community_id(a),
        operator: true,
        verdict: FiVerdict::Allow,
    }));

    assert!(
        hits.lock().expect("hits").is_empty(),
        "valid trace must never trip breakpoint: {:?}",
        hits.lock().expect("hits")
    );
    assert_eq!(tracer.steps().len(), 11);
    assert!(!tracer.is_saturated());
}

/// Illegal transitions — including Wren's `decided`-session rule rejecting
/// a second terminal decision after a denial — must trip immediately.
#[test]
fn illegal_transitions_trigger_breakpoint_immediately() {
    let a = "https://alpha.example.org";
    let b = "https://beta.example.org";

    let (tracer, hits) = collector();
    tracer.record(admit_step(
        "s-off",
        FiTransport::Http,
        a,
        a,
        "alice",
        FiEvidence::Valid,
        FiVerdict::Allow,
    ));
    let recorded = hits.lock().expect("hits").clone();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].1.contains("CommunityBound"), "{recorded:?}");

    let (tracer, hits) = collector();
    tracer.record(FiStep::new(FiAction::Enable {
        community: community_id(a),
        operator: true,
        verdict: FiVerdict::Allow,
    }));
    tracer.record(FiStep::new(FiAction::Grant {
        community: community_id(a),
        principal: actor("alice"),
        role: FiRole::Owner,
        command: community_id("cmd-1"),
        verdict: FiVerdict::Allow,
    }));
    tracer.record(FiStep::new(FiAction::Verified {
        session: community_id("inflight"),
        transport: FiTransport::Ws,
        community: community_id(a),
    }));
    tracer.record(admit_step(
        "s-denied-once",
        FiTransport::Http,
        a,
        a,
        "alice",
        FiEvidence::Valid,
        FiVerdict::Deny,
    ));
    assert!(hits.lock().expect("hits").is_empty());

    for (bad_step, expected) in [
        (
            FiStep::new(FiAction::Grant {
                community: community_id(a),
                principal: actor("bob"),
                role: FiRole::Member,
                command: community_id("cmd-member"),
                verdict: FiVerdict::Allow,
            }),
            "AuthoritySeparated",
        ),
        (
            FiStep::new(FiAction::Grant {
                community: community_id(a),
                principal: actor("bob"),
                role: FiRole::Owner,
                command: community_id("cmd-1"),
                verdict: FiVerdict::Allow,
            }),
            "consumed command",
        ),
        (
            admit_step(
                "s-unlisted",
                FiTransport::Http,
                a,
                a,
                "unlisted",
                FiEvidence::Valid,
                FiVerdict::Allow,
            ),
            "SelfTrusted",
        ),
        (
            admit_step(
                "s-aud",
                FiTransport::Http,
                a,
                b,
                "alice",
                FiEvidence::Valid,
                FiVerdict::Allow,
            ),
            "CommunityBound",
        ),
        (
            admit_step(
                "s-invalid",
                FiTransport::Http,
                a,
                a,
                "alice",
                FiEvidence::Invalid,
                FiVerdict::Allow,
            ),
            "Invalid",
        ),
        (
            admit_step(
                "s-denied-once",
                FiTransport::Http,
                a,
                a,
                "alice",
                FiEvidence::Valid,
                FiVerdict::Allow,
            ),
            "session decided twice",
        ),
    ] {
        hits.lock().expect("hits").clear();
        tracer.record(bad_step);
        let recorded = hits.lock().expect("hits").clone();
        assert_eq!(recorded.len(), 1, "expected trip for {expected}");
        assert!(
            recorded[0].1.contains(expected),
            "expected {expected} in {recorded:?}"
        );
    }
}

/// `StateMismatch` (past-deadline live use and post-`OwnerLink` self live
/// use) and `ImplBug` must trip immediately.
#[test]
fn state_mismatch_and_impl_bug_trigger_breakpoint_immediately() {
    let a = "https://alpha.example.org";
    let (tracer, hits) = collector();
    tracer.record(FiStep::new(FiAction::Enable {
        community: community_id(a),
        operator: true,
        verdict: FiVerdict::Allow,
    }));
    tracer.record(FiStep::new(FiAction::Grant {
        community: community_id(a),
        principal: actor("alice"),
        role: FiRole::Owner,
        command: community_id("cmd-1"),
        verdict: FiVerdict::Allow,
    }));
    tracer.record(admit_step(
        "s1",
        FiTransport::Ws,
        a,
        a,
        "alice",
        FiEvidence::Valid,
        FiVerdict::Allow,
    ));
    assert!(hits.lock().expect("hits").is_empty());

    // Past deadline -> StateMismatch.
    tracer.record(FiStep::new(FiAction::Use {
        session: community_id("s1"),
        kind: FiUse::Live,
        work: None,
        at: 1_000,
        access: FiAccess::Allowed,
        verdict: FiVerdict::Allow,
    }));
    let recorded = hits.lock().expect("hits").clone();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].1.contains("LiveTrustCurrent"), "{recorded:?}");

    // OwnerLink ends self live use -> StateMismatch.
    hits.lock().expect("hits").clear();
    tracer.record(FiStep::new(FiAction::OwnerLink {
        community: community_id(a),
        agent: actor("alice"),
        owner: actor("boss"),
    }));
    assert!(hits.lock().expect("hits").is_empty());
    tracer.record(FiStep::new(FiAction::Use {
        session: community_id("s1"),
        kind: FiUse::Live,
        work: None,
        at: 500,
        access: FiAccess::Allowed,
        verdict: FiVerdict::Allow,
    }));
    let recorded = hits.lock().expect("hits").clone();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].1.contains("self trust ended"), "{recorded:?}");

    // ImplBug -> CoverageBreach that MUST trip.
    hits.lock().expect("hits").clear();
    tracer.record(FiStep::new(FiAction::ImplBug {
        seam: "synthetic_seam".to_owned(),
    }));
    let recorded = hits.lock().expect("hits").clone();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].1.contains("synthetic_seam"), "{recorded:?}");
}

/// The trace buffer stops growing at `max_steps` without dropping prefix
/// history or false-tripping valid traffic.
#[test]
fn trace_is_bounded_without_false_halting_on_saturation() {
    let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hits_clone = Arc::clone(&hits);
    let tracer = BreakpointFiTracer::with_handler_and_limit(4, None, move |err, _, _| {
        hits_clone.lock().expect("hits").push(err.to_string());
    });
    let a = "https://alpha.example.org";
    tracer.record(FiStep::new(FiAction::Enable {
        community: community_id(a),
        operator: true,
        verdict: FiVerdict::Allow,
    }));
    tracer.record(FiStep::new(FiAction::Grant {
        community: community_id(a),
        principal: actor("alice"),
        role: FiRole::Owner,
        command: community_id("cmd-1"),
        verdict: FiVerdict::Allow,
    }));
    for i in 0..8 {
        tracer.record(admit_step(
            &format!("s-{i}"),
            FiTransport::Http,
            a,
            a,
            "alice",
            FiEvidence::Valid,
            FiVerdict::Allow,
        ));
    }
    assert_eq!(tracer.steps().len(), 4);
    assert!(tracer.is_saturated());
    assert!(
        hits.lock().expect("hits").is_empty(),
        "saturation must not drop prefix history or false-trip: {:?}",
        hits.lock().expect("hits")
    );
}

/// Synthetic fault parsing and one-shot injection through the normal
/// `record()` seam.
#[test]
fn synthetic_fault_parses_and_fires_once() {
    assert_eq!(
        SyntheticFault::parse("admit_disabled").unwrap(),
        SyntheticFault::AdmitDisabled
    );
    assert_eq!(
        SyntheticFault::parse("impl_bug").unwrap(),
        SyntheticFault::ImplBug
    );
    assert!(SyntheticFault::parse("unknown").is_err());

    for (fault, expected) in [
        (SyntheticFault::AdmitDisabled, "CommunityBound"),
        (SyntheticFault::ImplBug, "synthetic_conformance_fault"),
    ] {
        let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let hits_clone = Arc::clone(&hits);
        let tracer = BreakpointFiTracer::with_handler_and_limit(
            MAX_BREAKPOINT_TRACE_STEPS,
            Some(fault),
            move |err, _, _| {
                hits_clone.lock().expect("hits").push(err.to_string());
            },
        );
        tracer.record(FiStep::new(FiAction::Enable {
            community: community_id("https://alpha.example.org"),
            operator: true,
            verdict: FiVerdict::Allow,
        }));
        let recorded = hits.lock().expect("hits").clone();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].contains(expected), "{recorded:?}");
    }
}

fn run_child(mode: &str) -> std::process::Output {
    let exe = std::env::current_exe().expect("current test binary");
    Command::new(exe)
        .arg("--exact")
        .arg("conformance::nip_fi::tests::child_breakpoint_driver")
        .arg("--nocapture")
        .env(CHILD_MODE_ENV, mode)
        .output()
        .expect("spawn child test process")
}

#[tokio::test]
async fn child_breakpoint_driver() {
    let Ok(mode) = std::env::var(CHILD_MODE_ENV) else {
        return;
    };
    let a = community_id("https://alpha.example.org");
    match mode.as_str() {
        "tokio-panic" => {
            let err = tokio::spawn(async {
                panic!("synthetic handler panic");
            })
            .await
            .expect_err("tokio catches panics at task boundary");
            assert!(err.is_panic());
        }
        "valid-trace" => {
            let tracer = BreakpointFiTracer::halting(None);
            tokio::spawn(async move {
                tracer.record(FiStep::new(FiAction::Enable {
                    community: a.clone(),
                    operator: true,
                    verdict: FiVerdict::Allow,
                }));
                tracer.record(FiStep::new(FiAction::Verified {
                    session: community_id("ws-inflight"),
                    transport: FiTransport::Ws,
                    community: a,
                }));
            })
            .await
            .expect("valid trace finishes cleanly");
        }
        "admit-disabled" => {
            let tracer = BreakpointFiTracer::halting(Some(SyntheticFault::AdmitDisabled));
            let _ = tokio::spawn(async move {
                tracer.record(FiStep::new(FiAction::Enable {
                    community: a,
                    operator: true,
                    verdict: FiVerdict::Allow,
                }));
            })
            .await;
        }
        "impl-bug" => {
            let tracer = BreakpointFiTracer::halting(Some(SyntheticFault::ImplBug));
            let _ = tokio::spawn(async move {
                tracer.record(FiStep::new(FiAction::Enable {
                    community: a,
                    operator: true,
                    verdict: FiVerdict::Allow,
                }));
            })
            .await;
        }
        other => panic!("unknown child mode: {other}"),
    }
}

/// Process-level Tokio task proof: a `panic!` inside a spawned Tokio task
/// is caught and leaves the process running (exit `0`), a valid trace with
/// an in-flight `Verified` session exits `0`, and both synthetic faults
/// halt the process immediately with [`NIP_FI_BREAKPOINT_EXIT_CODE`] (`86`).
#[test]
fn tokio_handler_panic_does_not_stop_process_but_halting_breakpoint_does() {
    let out = run_child("tokio-panic");
    assert!(
        out.status.success(),
        "tokio panic must not stop process: {:?}",
        out.status
    );

    let out = run_child("valid-trace");
    assert!(
        out.status.success(),
        "valid trace must not trip halting breakpoint: {:?}
{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    for (mode, expected) in [
        ("admit-disabled", "CommunityBound"),
        ("impl-bug", "synthetic_conformance_fault"),
    ] {
        let out = run_child(mode);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(NIP_FI_BREAKPOINT_EXIT_CODE),
            "{mode} must halt with exit code {NIP_FI_BREAKPOINT_EXIT_CODE}, got {:?}
{stderr}",
            out.status
        );
        assert!(
            stderr.contains("nip-fi conformance breakpoint triggered"),
            "missing banner for {mode}: {stderr}"
        );
        assert!(
            stderr.contains(expected),
            "missing {expected} for {mode}: {stderr}"
        );
    }
}
