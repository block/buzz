//! Replay recorded discussion traces through the independent checker.
//!
//! `BUZZ_DISCUSSION_TRACES` names a directory of `*.jsonl` traces recorded
//! by an instrumented relay, one scenario per file. Each must pass with
//! every required seam present. Unset, the test checks nothing and says so;
//! CI's live-lap job sets it.

use std::fs;

use buzz_conformance::discussion::{check_discussion_trace, Coverage, DiscussionStep};

#[test]
fn recorded_traces_pass() {
    let Ok(dir) = std::env::var("BUZZ_DISCUSSION_TRACES") else {
        eprintln!("BUZZ_DISCUSSION_TRACES unset: no recorded traces replayed");
        return;
    };
    let mut paths: Vec<_> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {dir}: {e}"))
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "{dir} holds no *.jsonl traces");
    let seams: Vec<String> = std::env::var("BUZZ_DISCUSSION_SEAMS")
        .map(|s| s.split(',').map(str::to_string).collect())
        .unwrap_or_default();
    let seams: Vec<&str> = seams.iter().map(String::as_str).collect();
    let mut seen = std::collections::BTreeSet::new();
    for path in &paths {
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let trace: Vec<DiscussionStep> = text
            .lines()
            .enumerate()
            .map(|(i, l)| {
                serde_json::from_str(l)
                    .unwrap_or_else(|e| panic!("{} line {}: {e}", path.display(), i + 1))
            })
            .collect();
        check_discussion_trace(&trace, Coverage::default())
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for step in &trace {
            if let buzz_conformance::discussion::DiscussionAction::Pass { seam, .. } = &step.action
            {
                seen.insert(seam.clone());
            }
        }
        eprintln!("{}: {} steps pass", path.display(), trace.len());
    }
    // Across the run, every named entry point must have been exercised.
    for seam in seams {
        assert!(seen.contains(seam), "no recorded trace exercised {seam}");
    }
}
