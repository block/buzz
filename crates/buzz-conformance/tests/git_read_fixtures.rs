//! Read-record fixtures for the Git read seam.
//!
//! `ReadsAreGovernedAndRecorded` (docs/spec/GitGovernance.tla) holds per
//! request, so partial clone must not open a door that shows a governed
//! repository unrecorded. These traces are the runtime shape of that rule:
//! one honest trace (a v2 full clone, a `blob:none` clone and its deferred
//! blob fetch, a refused non-member) that must pass, and one trace per way
//! the record can go wrong that must fail for the reason named for it.
//!
//! The traces are built here and compared byte for byte with the committed
//! JSONL under `tests/fixtures/`, so a schema change is a deliberate
//! re-commit (`BUZZ_CONFORMANCE_UPDATE=1`), never a silent break.

use std::fs;
use std::path::{Path, PathBuf};

use buzz_conformance::git_read::{check_read_trace, ReadAction, ReadDoor, ReadOutcome, ReadStep};
use buzz_conformance::transitions::TransitionError;
use buzz_conformance::{ActorLabel, CommunityLabel, OpaqueId};

const A: CommunityLabel = CommunityLabel::from_uuid(uuid::Uuid::from_u128(1));
const B: CommunityLabel = CommunityLabel::from_uuid(uuid::Uuid::from_u128(2));
const ALL: &[&str] = &["read", "governed", "receipt"];

fn id(s: &str) -> OpaqueId {
    OpaqueId(s.to_string())
}

fn governed() -> ReadStep {
    ReadStep::new(ReadAction::Governed {
        community: A,
        repo: id("r1"),
    })
}

fn served(actor: &str, door: ReadDoor, filter: Option<&str>, record: Option<u64>) -> ReadStep {
    ReadStep::new(ReadAction::Read {
        community: A,
        repo: id("r1"),
        actor: ActorLabel(actor.to_string()),
        door,
        filter: filter.map(str::to_string),
        outcome: ReadOutcome::Served,
        manifest: Some(id("m1")),
        record,
    })
}

fn refused(actor: &str, door: ReadDoor) -> ReadStep {
    ReadStep::new(ReadAction::Read {
        community: A,
        repo: id("r1"),
        actor: ActorLabel(actor.to_string()),
        door,
        filter: None,
        outcome: ReadOutcome::Refused,
        manifest: None,
        record: None,
    })
}

fn receipt(seq: u64, actor: &str, manifest: &str) -> ReadStep {
    ReadStep::new(ReadAction::Receipt {
        community: A,
        seq,
        repo: id("r1"),
        actor: ActorLabel(actor.to_string()),
        manifest: id(manifest),
    })
}

/// The reads of one governed repository, with the audit rows each says it
/// wrote: a full clone by member `a` (advertisement, then fetch), a
/// `blob:none` clone by `a` and its deferred blob fetch, and a non-member
/// `x` refused at both doors. `lazy` is the record the deferred fetch names.
fn reads(lazy: Option<u64>) -> Vec<ReadStep> {
    use ReadDoor::{InfoRefs, UploadPack};
    vec![
        governed(),
        served("a", InfoRefs, None, Some(11)),
        served("a", UploadPack, None, Some(12)),
        served("a", InfoRefs, None, Some(13)),
        served("a", UploadPack, Some("blob:none"), Some(14)),
        served("a", UploadPack, None, lazy),
        refused("x", InfoRefs),
        refused("x", UploadPack),
    ]
}

/// The committed rows of the reads above, read back from storage.
fn rows() -> Vec<ReadStep> {
    (11..=15).map(|seq| receipt(seq, "a", "m1")).collect()
}

/// Every served read, recorded once, read back from storage.
fn honest() -> Vec<ReadStep> {
    let mut t = reads(Some(15));
    t.extend(rows());
    t
}

/// The deferred blob fetch after a filtered clone was served with no
/// record written.
fn lazy_fetch_unrecorded() -> Vec<ReadStep> {
    let mut t = reads(None);
    t.extend(rows().into_iter().take(4));
    t
}

/// The deferred fetch wrote its record, but the record never committed.
fn record_not_committed() -> Vec<ReadStep> {
    let mut t = reads(Some(15));
    t.extend(rows().into_iter().take(4));
    t
}

/// Two reads name one row: one of them was served on another's record.
fn record_shared() -> Vec<ReadStep> {
    let mut t = reads(Some(14));
    t.extend(rows().into_iter().take(4));
    t
}

/// A row's receipt comes before a later read names it again: one read was
/// served on another's record, interleaved so the first is already settled.
fn record_reused_after_receipt() -> Vec<ReadStep> {
    use ReadDoor::UploadPack;
    vec![
        governed(),
        served("a", UploadPack, None, Some(7)),
        receipt(7, "a", "m1"),
        served("a", UploadPack, None, Some(7)),
        receipt(7, "a", "m1"),
    ]
}

/// A row records the refused non-member as a reader.
fn refused_recorded() -> Vec<ReadStep> {
    let mut t = honest();
    t.push(receipt(16, "x", "m1"));
    t
}

/// A row records another manifest than the read was shown.
fn wrong_manifest() -> Vec<ReadStep> {
    let mut t = reads(Some(15));
    t.extend(rows().into_iter().take(4));
    t.push(receipt(15, "a", "m0"));
    t
}

/// A request reached a read door and recorded no step at all.
fn silent_door() -> Vec<ReadStep> {
    let mut t = honest();
    t.insert(
        6,
        ReadStep::new(ReadAction::ImplBug {
            seam: "git_upload_pack".to_string(),
        }),
    );
    t
}

// ---- Fixture round-trip ------------------------------------------------

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn to_jsonl(trace: &[ReadStep]) -> String {
    trace
        .iter()
        .map(|s| serde_json::to_string(s).expect("step serializes") + "\n")
        .collect()
}

/// The committed fixture, parsed, after checking it is byte for byte the
/// trace built above.
fn committed(name: &str, trace: &[ReadStep]) -> Vec<ReadStep> {
    let path = fixture_path(name);
    let expected = to_jsonl(trace);
    if std::env::var("BUZZ_CONFORMANCE_UPDATE").is_ok() {
        fs::write(&path, &expected).expect("write fixture");
    }
    let text = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "read {}: {e}; regenerate with BUZZ_CONFORMANCE_UPDATE=1",
            path.display()
        )
    });
    assert_eq!(
        text, expected,
        "{name} drifted from the trace that defines it"
    );
    text.lines()
        .enumerate()
        .map(|(i, l)| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("{name} line {}: {e}", i + 1))
        })
        .collect()
}

fn fails(name: &str, trace: &[ReadStep], kind: &str, at: Option<usize>, reason: &str) {
    let got = check_read_trace(&committed(name, trace), ALL);
    let (k, step, detail) = match &got {
        Err(TransitionError::IllegalTransition { step_index, detail }) => {
            ("illegal", Some(*step_index), detail)
        }
        Err(TransitionError::StateMismatch { step_index, detail }) => {
            ("mismatch", Some(*step_index), detail)
        }
        Err(TransitionError::CoverageBreach { detail }) => ("breach", None, detail),
        other => panic!("{name}: expected the failure named for it, got {other:?}"),
    };
    assert_eq!((k, step), (kind, at), "{name}: {detail}");
    assert!(
        detail.contains(reason),
        "{name} failed for another reason: {detail}"
    );
}

#[test]
fn honest_reads_pass() {
    check_read_trace(&committed("git_read_honest.jsonl", &honest()), ALL).unwrap();
}

#[test]
fn an_unrecorded_lazy_fetch_fails() {
    fails(
        "git_read_bad_lazy_fetch_unrecorded.jsonl",
        &lazy_fetch_unrecorded(),
        "breach",
        None,
        "at step 5 served unrecorded",
    );
}

#[test]
fn a_record_that_never_committed_fails() {
    fails(
        "git_read_bad_record_not_committed.jsonl",
        &record_not_committed(),
        "breach",
        None,
        "row 15, which never committed",
    );
}

#[test]
fn a_shared_record_fails() {
    fails(
        "git_read_bad_record_shared.jsonl",
        &record_shared(),
        "illegal",
        Some(5),
        "two reads name audit row 14",
    );
}

#[test]
fn a_record_reused_after_its_receipt_fails() {
    fails(
        "git_read_bad_record_reused.jsonl",
        &record_reused_after_receipt(),
        "illegal",
        Some(3),
        "two reads name audit row 7",
    );
}

#[test]
fn a_recorded_refusal_fails() {
    fails(
        "git_read_bad_refused_recorded.jsonl",
        &refused_recorded(),
        "illegal",
        Some(13),
        "row 16 records no served read",
    );
}

#[test]
fn a_receipt_for_another_manifest_fails() {
    fails(
        "git_read_bad_wrong_manifest.jsonl",
        &wrong_manifest(),
        "mismatch",
        Some(12),
        "another read than was shown",
    );
}

#[test]
fn a_silent_door_fails() {
    fails(
        "git_read_bad_silent_door.jsonl",
        &silent_door(),
        "breach",
        None,
        "git_upload_pack exited",
    );
}

fn in_b(mut step: ReadStep) -> ReadStep {
    match &mut step.action {
        ReadAction::Read { community, .. }
        | ReadAction::Governed { community, .. }
        | ReadAction::Receipt { community, .. } => *community = B,
        ReadAction::ImplBug { .. } => unreachable!("a silent door has no community"),
    }
    step
}

#[test]
fn a_receipt_from_another_community_cannot_settle_a_read() {
    let trace = [
        governed(),
        served("a", ReadDoor::UploadPack, None, Some(7)),
        in_b(receipt(7, "a", "m1")),
    ];
    assert!(matches!(
        check_read_trace(&trace, ALL),
        Err(TransitionError::IllegalTransition { step_index: 2, .. })
    ));
}

#[test]
fn communities_can_share_an_audit_sequence_number() {
    let trace = [
        governed(),
        in_b(governed()),
        served("a", ReadDoor::UploadPack, None, Some(7)),
        in_b(served("b", ReadDoor::UploadPack, None, Some(7))),
        in_b(receipt(7, "b", "m1")),
        receipt(7, "a", "m1"),
    ];
    check_read_trace(&trace, ALL).unwrap();
}

#[test]
fn governance_is_local_to_the_community() {
    let trace = [
        governed(),
        in_b(served("a", ReadDoor::InfoRefs, None, None)),
    ];
    check_read_trace(&trace, &["governed", "read"]).unwrap();
}

/// Reads of an ungoverned repository owe nothing, and a receipt for one is
/// a recording the door must not make.
#[test]
fn ungoverned_reads_owe_no_receipt() {
    let mut t = reads(None);
    t.remove(0);
    for step in &mut t {
        if let ReadAction::Read { record, .. } = &mut step.action {
            *record = None;
        }
    }
    check_read_trace(&t, &["read"]).unwrap();
    t[0] = served("a", ReadDoor::InfoRefs, None, Some(11));
    assert!(matches!(
        check_read_trace(&t, &["read"]),
        Err(TransitionError::IllegalTransition { step_index: 0, .. })
    ));
}

/// A filter belongs to the fetch request, never the advertisement.
#[test]
fn an_advertisement_with_a_filter_fails() {
    let mut t = honest();
    t[1] = served("a", ReadDoor::InfoRefs, Some("blob:none"), Some(11));
    match check_read_trace(&t, ALL) {
        Err(TransitionError::IllegalTransition {
            step_index: 1,
            detail,
        }) => {
            assert!(detail.contains("carries a filter"), "{detail}")
        }
        other => panic!("expected a filtered advertisement, got {other:?}"),
    }
}

/// An emitter that leaves out the filter, the manifest or the record must
/// not read as "unfiltered", "nothing shown" or "nothing recorded".
#[test]
fn a_read_without_filter_or_manifest_does_not_parse() {
    let line = to_jsonl(&honest()[4..5]);
    let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert!(
        serde_json::from_value::<ReadStep>(v.clone()).is_ok(),
        "control must parse"
    );
    for field in ["filter", "manifest", "record"] {
        let mut v = v.clone();
        v["action"].as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<ReadStep>(v).is_err(), "{field}");
    }
}

/// The guard records `impl_bug` for a door that recorded nothing, and
/// nothing for one that did.
#[test]
fn the_guard_catches_a_silent_door() {
    use buzz_conformance::git_read::{ReadGuard, ReadTracer};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Vec_(Mutex<Vec<ReadStep>>);
    impl ReadTracer for Vec_ {
        fn record(&self, step: ReadStep) {
            self.0.lock().unwrap().push(step);
        }
    }
    let sink = Arc::new(Vec_::default());
    drop(ReadGuard::arm(sink.clone(), "git_info_refs"));
    // A disabled tracer is sent no step, so its guard owes none.
    struct Off(Arc<Vec_>);
    impl ReadTracer for Off {
        fn record(&self, step: ReadStep) {
            self.0.record(step);
        }
        fn enabled(&self) -> bool {
            false
        }
    }
    drop(ReadGuard::arm(Arc::new(Off(sink.clone())), "git_off"));
    {
        let (_guard, tracer) = ReadGuard::arm(sink.clone(), "git_upload_pack");
        tracer.record(served("a", ReadDoor::UploadPack, None, Some(1)));
    }
    let steps = sink.0.lock().unwrap();
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(matches!(&steps[0].action, ReadAction::ImplBug { seam } if seam == "git_info_refs"));
    assert!(matches!(steps[1].action, ReadAction::Read { .. }));
}
