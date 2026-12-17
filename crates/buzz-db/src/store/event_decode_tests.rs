//! Unit tests and benchmarks for direct DB-row-to-`nostr::Event` reconstruction.

use std::time::Instant;

use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};

use super::event::reconstruct_event;

fn legacy_reconstruct_event(
    id_bytes: &[u8],
    pubkey_bytes: &[u8],
    created_at_secs: i64,
    kind_u16: u16,
    tags_json_bytes: &[u8],
    content: String,
    sig_bytes: &[u8],
) -> Option<Event> {
    let tags_json: serde_json::Value = serde_json::from_slice(tags_json_bytes).ok()?;
    let event_json = serde_json::json!({
        "id": hex::encode(id_bytes),
        "pubkey": hex::encode(pubkey_bytes),
        "created_at": created_at_secs,
        "kind": kind_u16,
        "tags": tags_json,
        "content": content,
        "sig": hex::encode(sig_bytes),
    });
    serde_json::from_value(event_json).ok()
}

fn direct_reconstruct_from_wire(
    id_bytes: &[u8],
    pubkey_bytes: &[u8],
    created_at_secs: i64,
    kind_u16: u16,
    tags_json_bytes: &[u8],
    content: String,
    sig_bytes: &[u8],
) -> Option<Event> {
    let tags: Vec<Tag> = serde_json::from_slice(tags_json_bytes).ok()?;
    reconstruct_event(
        id_bytes,
        pubkey_bytes,
        created_at_secs,
        kind_u16,
        tags,
        content,
        sig_bytes,
    )
}

#[test]
fn direct_reconstruct_event_matches_legacy_json_roundtrip() {
    let keys = Keys::generate();
    let other = Keys::generate();
    let samples = [
        EventBuilder::new(Kind::TextNote, "hello world\nwith \"quotes\" and emojis 🎉")
            .tags([
                Tag::identifier("slot-1"),
                Tag::public_key(other.public_key()),
                Tag::hashtag("perf"),
                Tag::parse(["h", "channel-uuid-123"]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(1_700_000_001))
            .sign_with_keys(&keys)
            .unwrap(),
        EventBuilder::new(Kind::Custom(30078), r#"{"cursor":42,"unread":0}"#)
            .tags([Tag::identifier("read-state:general")])
            .custom_created_at(Timestamp::from(1_789_090_000))
            .sign_with_keys(&keys)
            .unwrap(),
        EventBuilder::new(Kind::Custom(9), "")
            .custom_created_at(Timestamp::from(0))
            .sign_with_keys(&keys)
            .unwrap(),
    ];

    for original in samples {
        let tags_bytes = serde_json::to_vec(&original.tags).unwrap();
        let id = original.id.as_bytes();
        let pubkey = original.pubkey.to_bytes();
        let sig = original.sig.as_ref();
        let created_at = original.created_at.as_secs() as i64;
        let kind = original.kind.as_u16();

        let legacy = legacy_reconstruct_event(
            id,
            &pubkey,
            created_at,
            kind,
            &tags_bytes,
            original.content.clone(),
            sig,
        )
        .expect("legacy reconstruction");

        let direct = direct_reconstruct_from_wire(
            id,
            &pubkey,
            created_at,
            kind,
            &tags_bytes,
            original.content.clone(),
            sig,
        )
        .expect("direct reconstruction");

        assert_eq!(direct, original);
        assert_eq!(direct, legacy);
        assert_eq!(
            serde_json::to_string(&direct).unwrap(),
            serde_json::to_string(&legacy).unwrap()
        );
    }
}

#[test]
fn direct_reconstruct_event_rejects_malformed_fields() {
    let keys = Keys::generate();
    let event = EventBuilder::new(Kind::Custom(30078), "payload")
        .tags([Tag::identifier("slot")])
        .sign_with_keys(&keys)
        .unwrap();
    let id = event.id.as_bytes();
    let pubkey = event.pubkey.to_bytes();
    let sig = event.sig.as_ref();
    let tags_bytes = serde_json::to_vec(&event.tags).unwrap();
    let ts = event.created_at.as_secs() as i64;
    let kind = event.kind.as_u16();

    // Truncated / oversized id
    assert!(direct_reconstruct_from_wire(
        &id[..16],
        &pubkey,
        ts,
        kind,
        &tags_bytes,
        "x".into(),
        sig
    )
    .is_none());
    assert!(direct_reconstruct_from_wire(
        &[0u8; 33],
        &pubkey,
        ts,
        kind,
        &tags_bytes,
        "x".into(),
        sig
    )
    .is_none());

    // Empty, truncated, and oversized pubkey
    assert!(
        direct_reconstruct_from_wire(id, &[], ts, kind, &tags_bytes, "x".into(), sig).is_none()
    );
    assert!(direct_reconstruct_from_wire(
        id,
        &pubkey[..16],
        ts,
        kind,
        &tags_bytes,
        "x".into(),
        sig
    )
    .is_none());
    assert!(
        direct_reconstruct_from_wire(id, &[0xff; 33], ts, kind, &tags_bytes, "x".into(), sig)
            .is_none()
    );

    // Truncated signature (32 bytes instead of 64)
    assert!(direct_reconstruct_from_wire(
        id,
        &pubkey,
        ts,
        kind,
        &tags_bytes,
        "x".into(),
        &sig[..32]
    )
    .is_none());

    // Negative created_at timestamp
    assert!(
        direct_reconstruct_from_wire(id, &pubkey, -1, kind, &tags_bytes, "x".into(), sig).is_none()
    );

    // Malformed tags JSON (matches legacy rejection on non-array / empty tag / non-string)
    for bad_tags in [
        b"42".as_slice(),
        b"{}".as_slice(),
        b"[[]]".as_slice(),
        b"[[123]]".as_slice(),
    ] {
        assert!(
            direct_reconstruct_from_wire(id, &pubkey, ts, kind, bad_tags, "x".into(), sig)
                .is_none(),
            "expected None for tags {}",
            String::from_utf8_lossy(bad_tags)
        );
    }
}

#[test]
#[ignore = "benchmark: run in --release with -- --ignored --nocapture"]
fn bench_reconstruct_4096_events_before_vs_after() {
    const COUNT: usize = 4096;
    const ITERS: usize = 10;

    let keys = Keys::generate();
    let other = Keys::generate();
    struct RawRow {
        id: Vec<u8>,
        pubkey: Vec<u8>,
        created_at: i64,
        kind: u16,
        tags_bytes: Vec<u8>,
        content: String,
        sig: Vec<u8>,
    }

    let rows: Vec<RawRow> = (0..COUNT)
        .map(|i| {
            let ev = EventBuilder::new(
                Kind::Custom(30078),
                format!(
                    r#"{{"channel":"chan-{i:04}","last_read_ts":{},"unread":0,"mentions":[]}}"#,
                    1_789_090_000 + i
                ),
            )
            .tags([
                Tag::identifier(format!("read-state:chan-{i:04}")),
                Tag::hashtag("read-state"),
                Tag::public_key(other.public_key()),
            ])
            .custom_created_at(Timestamp::from(1_789_090_000 + i as u64))
            .sign_with_keys(&keys)
            .unwrap();
            RawRow {
                id: ev.id.as_bytes().to_vec(),
                pubkey: ev.pubkey.to_bytes().to_vec(),
                created_at: ev.created_at.as_secs() as i64,
                kind: ev.kind.as_u16(),
                tags_bytes: serde_json::to_vec(&ev.tags).unwrap(),
                content: ev.content,
                sig: ev.sig.as_ref().to_vec(),
            }
        })
        .collect();

    let start_old = Instant::now();
    let mut old_ok = 0usize;
    for _ in 0..ITERS {
        for r in &rows {
            let ev = legacy_reconstruct_event(
                &r.id,
                &r.pubkey,
                r.created_at,
                r.kind,
                &r.tags_bytes,
                r.content.clone(),
                &r.sig,
            )
            .unwrap();
            old_ok += usize::from(ev.kind.as_u16() == 30078);
        }
    }
    let old_elapsed = start_old.elapsed();

    let start_new = Instant::now();
    let mut new_ok = 0usize;
    for _ in 0..ITERS {
        for r in &rows {
            let ev = direct_reconstruct_from_wire(
                &r.id,
                &r.pubkey,
                r.created_at,
                r.kind,
                &r.tags_bytes,
                r.content.clone(),
                &r.sig,
            )
            .unwrap();
            new_ok += usize::from(ev.kind.as_u16() == 30078);
        }
    }
    let new_elapsed = start_new.elapsed();

    assert_eq!(old_ok, COUNT * ITERS);
    assert_eq!(new_ok, COUNT * ITERS);

    let old_ms = old_elapsed.as_secs_f64() * 1000.0 / ITERS as f64;
    let new_ms = new_elapsed.as_secs_f64() * 1000.0 / ITERS as f64;
    println!(
        "reconstruct {COUNT} events (avg of {ITERS} runs): BEFORE={old_ms:.2} ms ({:.0} ev/s) | AFTER={new_ms:.2} ms ({:.0} ev/s) | speedup={:.2}x",
        COUNT as f64 / (old_ms / 1000.0),
        COUNT as f64 / (new_ms / 1000.0),
        old_ms / new_ms,
    );
}
