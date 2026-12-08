use super::*;

pub(crate) const FIXTURE: &[u8] = include_bytes!("../../fixtures/schema-v1.json");

#[test]
fn accepts_the_published_redacted_shapes_and_preserves_wire_names() {
    let batch = Batch::parse(FIXTURE).unwrap();
    assert_eq!(batch.records.len(), 7);
    let value = serde_json::to_value(batch).unwrap();
    assert_eq!(value["records"][0]["outcome"], "http_5xx");
    assert!(value["records"][6].get("session_id").is_none());
    assert_eq!(value["records"][6]["navigation_session"], true);
}

#[test]
fn rejects_unknown_nested_fields_raw_text_ids_at_counts_level_and_invalid_bounds() {
    let original: serde_json::Value = serde_json::from_slice(FIXTURE).unwrap();
    for (record, key, value) in [
        (0, "queryText", serde_json::json!("must never be retained")),
        (0, "signer_pubkey", serde_json::json!("a".repeat(64))),
        (0, "level", serde_json::json!(2)),
        (1, "duration_ms", serde_json::json!(3_600_001)),
        (
            1,
            "community",
            serde_json::json!("https://user@relay.example.org"),
        ),
        (
            1,
            "traceparent",
            serde_json::json!("00-00000000000000000000000000000000-2222222222222222-00"),
        ),
        (3, "query_id", serde_json::json!("raw words")),
        (3, "operators", serde_json::json!(["from", "from"])),
        (4, "id", serde_json::json!("invalid message")),
        (
            6,
            "session_id",
            serde_json::json!("11111111-1111-4111-8111-111111111111"),
        ),
    ] {
        let mut batch = original.clone();
        batch["records"][record][key] = value;
        assert!(
            Batch::parse(&serde_json::to_vec(&batch).unwrap()).is_err(),
            "record {record} field {key}"
        );
    }
    let mut batch = original;
    batch["records"][5]["opens"][0]["queryText"] = "hidden text".into();
    assert!(Batch::parse(&serde_json::to_vec(&batch).unwrap()).is_err());
    for bytes in [
        br#"{"schema":1,"records":[],"queryText":"raw"}"#.as_slice(),
        br#"{"schema":1,"records":[]}"#.as_slice(),
        br#"{"schema":2,"records":[]}"#.as_slice(),
        br#"{"schema":1,"records":[{"type":"request_count","schema":1,"level":1,"app_version":"1","operation":"search","operation":"other","outcome":"ok","count":1}]}"#.as_slice(),
    ] { assert!(Batch::parse(bytes).is_err()); }
}
