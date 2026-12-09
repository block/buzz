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
use buzz_conformance::{ActorLabel, OpaqueId};

const ALL: &[&str] = &["read", "governed", "receipt"];

fn id(s: &str) -> OpaqueId {
    OpaqueId(s.to_string())
}

fn governed() -> ReadStep {
    ReadStep::new(ReadAction::Governed { repo: id("r1") })
}

fn served(actor: &str, door: ReadDoor, filter: Option<&str>) -> ReadStep {
    ReadStep::new(ReadAction::Read {
        repo: id("r1"),
        actor: ActorLabel(actor.to_string()),
        door,
        filter: filter.map(str::to_string),
        outcome: ReadOutcome::Served,
        manifest: Some(id("m1")),
    })
}

fn refused(actor: &str, door: ReadDoor) -> ReadStep {
    ReadStep::new(ReadAction::Read {
        repo: id("r1"),
        actor: ActorLabel(actor.to_string()),
        door,
        filter: None,
        outcome: ReadOutcome::Refused,
        manifest: None,
    })
}

fn receipt(actor: &str, manifest: &str) -> ReadStep {
    ReadStep::new(ReadAction::Receipt {
        repo: id("r1"),
        actor: ActorLabel(actor.to_string()),
        manifest: id(manifest),
    })
}

/// The reads of one governed repository, before storage is read back: a v2
/// full clone by member `a` (advertisement, `ls-refs`, `fetch`), a
/// `blob:none` clone by `a` and its deferred blob fetch, and a non-member
/// `x` refused at both doors.
fn reads() -> Vec<ReadStep> {
    use ReadDoor::{InfoRefs, UploadPack};
    vec![
        governed(),
        served("a", InfoRefs, None),
        served("a", UploadPack, None),
        served("a", UploadPack, None),
        served("a", InfoRefs, None),
        served("a", UploadPack, None),
        served("a", UploadPack, Some("blob:none")),
        served("a", UploadPack, None),
        refused("x", InfoRefs),
        refused("x", UploadPack),
    ]
}

/// Every served read, recorded once, read back from storage.
fn honest() -> Vec<ReadStep> {
    let mut t = reads();
    t.extend((0..7).map(|_| receipt("a", "m1")));
    t
}

/// The deferred blob fetch after a filtered clone was served and never
/// recorded: one receipt short.
fn lazy_fetch_unrecorded() -> Vec<ReadStep> {
    let mut t = reads();
    t.extend((0..6).map(|_| receipt("a", "m1")));
    t
}

/// The refused non-member was recorded as a reader.
fn refused_recorded() -> Vec<ReadStep> {
    let mut t = honest();
    t.push(receipt("x", "m1"));
    t
}

/// A read was recorded under a manifest other than the one it was shown.
fn wrong_manifest() -> Vec<ReadStep> {
    let mut t = reads();
    t.extend((0..6).map(|_| receipt("a", "m1")));
    t.push(receipt("a", "m0"));
    t
}

/// A request reached a read door and recorded no step at all.
fn silent_door() -> Vec<ReadStep> {
    let mut t = honest();
    t.insert(
        8,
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

#[test]
fn honest_reads_pass() {
    check_read_trace(&committed("git_read_honest.jsonl", &honest()), ALL).unwrap();
}

#[test]
fn an_unrecorded_lazy_fetch_fails() {
    match check_read_trace(
        &committed(
            "git_read_bad_lazy_fetch_unrecorded.jsonl",
            &lazy_fetch_unrecorded(),
        ),
        ALL,
    ) {
        Err(TransitionError::CoverageBreach { detail }) => {
            assert!(detail.contains("has no receipt"), "{detail}")
        }
        other => panic!("expected a missing receipt, got {other:?}"),
    }
}

#[test]
fn a_recorded_refusal_fails() {
    match check_read_trace(
        &committed("git_read_bad_refused_recorded.jsonl", &refused_recorded()),
        ALL,
    ) {
        Err(TransitionError::IllegalTransition { step_index, detail }) => {
            assert_eq!(step_index, 17, "{detail}");
            assert!(detail.contains("no served read"), "{detail}");
        }
        other => panic!("expected a receipt with no read, got {other:?}"),
    }
}

#[test]
fn a_receipt_for_another_manifest_fails() {
    match check_read_trace(
        &committed("git_read_bad_wrong_manifest.jsonl", &wrong_manifest()),
        ALL,
    ) {
        Err(TransitionError::StateMismatch { step_index, detail }) => {
            assert_eq!(step_index, 16, "{detail}");
            assert!(detail.contains("not shown"), "{detail}");
        }
        other => panic!("expected a manifest mismatch, got {other:?}"),
    }
}

#[test]
fn a_silent_door_fails() {
    match check_read_trace(
        &committed("git_read_bad_silent_door.jsonl", &silent_door()),
        ALL,
    ) {
        Err(TransitionError::CoverageBreach { detail }) => {
            assert!(detail.contains("git_upload_pack exited"), "{detail}")
        }
        other => panic!("expected a silent door, got {other:?}"),
    }
}

/// Reads of an ungoverned repository owe nothing, and a receipt for one is
/// a recording the door must not make.
#[test]
fn ungoverned_reads_owe_no_receipt() {
    let t = &honest()[1..10];
    check_read_trace(t, &["read"]).unwrap();
    let mut t = t.to_vec();
    t.push(receipt("a", "m1"));
    assert!(matches!(
        check_read_trace(&t, &["read"]),
        Err(TransitionError::IllegalTransition { .. })
    ));
}

/// An emitter that leaves out the filter or the manifest must not read as
/// "unfiltered" or "nothing shown".
#[test]
fn a_read_without_filter_or_manifest_does_not_parse() {
    let line = to_jsonl(&honest()[6..7]);
    let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert!(
        serde_json::from_value::<ReadStep>(v.clone()).is_ok(),
        "control must parse"
    );
    for field in ["filter", "manifest"] {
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
    {
        let (_guard, tracer) = ReadGuard::arm(sink.clone(), "git_upload_pack");
        tracer.record(served("a", ReadDoor::UploadPack, None));
    }
    let steps = sink.0.lock().unwrap();
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(matches!(&steps[0].action, ReadAction::ImplBug { seam } if seam == "git_info_refs"));
    assert!(matches!(steps[1].action, ReadAction::Read { .. }));
}
