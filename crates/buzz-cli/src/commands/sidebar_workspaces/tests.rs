use super::*;

const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";

fn ws(id: &str, name: &str, order: f64) -> Workspace {
    Workspace {
        id: id.into(),
        name: name.into(),
        icon: None,
        order,
    }
}

fn legacy(sections: Vec<Workspace>, assignments: &[(&str, &str)]) -> Legacy {
    Legacy {
        sections,
        assignments: assignments
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
    }
}

fn legacy_with_filings(count: usize, id_length: usize) -> Legacy {
    let sections: Vec<Workspace> = (0..20)
        .map(|order| {
            ws(
                &format!("00000000-0000-0000-0000-{order:012}"),
                &format!("Workspace {order}"),
                order as f64,
            )
        })
        .collect();
    let assignments = (0..count)
        .map(|i| {
            (
                format!("{i:x>id_length$}"),
                sections[i % sections.len()].id.clone(),
            )
        })
        .collect();
    Legacy {
        sections,
        assignments,
    }
}

fn wire(record: &Record, legacy: Option<&Legacy>, previous: &Record) -> Value {
    let value = payload_for_signing(record, legacy, previous).unwrap();
    serde_json::from_str(&serde_json::to_string(&value).unwrap()).unwrap()
}

fn id64(index: usize) -> String {
    format!("{index:064x}")
}

#[test]
fn packed_ids_round_trip_and_reject_noncanonical_forms() {
    let hex = id64(0xdeadbeef);
    let packed = pack_id(&hex);
    assert_eq!(packed.len(), 44);
    assert!(packed.starts_with('~'));
    assert_eq!(unpack_id(&packed).unwrap(), hex);

    assert_eq!(pack_id("~odd"), "~~odd");
    assert_eq!(unpack_id("~~odd").unwrap(), "~odd");
    assert_eq!(pack_id(CHANNEL), CHANNEL);
    assert_eq!(unpack_id(CHANNEL).unwrap(), CHANNEL);

    let bare_hex = unpack_id(&hex);
    assert!(bare_hex.is_err(), "a bare 64-hex id is not compact");
    assert!(unpack_id("~short").is_err());
    assert!(
        unpack_id(&format!("~{}", "B".repeat(43))).is_err(),
        "noncanonical"
    );
    assert!(unpack_id(&format!("~{}=", "A".repeat(42))).is_err());
}

#[test]
fn compact_records_round_trip_through_expand() {
    let source = legacy_with_filings(800, 141);
    let record = base_record(&source);
    let plain = record.compact_json();
    assert!(plain.get("filings").is_some(), "{}", plain);
    assert!(plain.get("assignments").is_none());
    assert!(fits(&plain));
    assert_eq!(Record::from_json(&plain).unwrap(), record);

    let small = base_record(&legacy_with_filings(3, 5));
    let plain = small.compact_json();
    assert!(plain.get("assignments").is_some());
    assert_eq!(Record::from_json(&plain).unwrap(), small);
}

#[test]
fn expand_rejects_malformed_compact_records() {
    let base = |extra: Value| {
        let mut record = json!({
            "version": 1,
            "sections": [{"id": "w", "name": "W", "order": 0}],
            "sectionOrder": [],
        });
        for (key, value) in extra.as_object().unwrap() {
            record[key] = value.clone();
        }
        Record::from_json(&record)
    };
    assert!(base(json!({"filings": {"w": [CHANNEL]}})).is_ok());
    assert!(base(json!({"filings": {"w": []}})).is_err());
    assert!(base(json!({"filings": {"other": [CHANNEL]}})).is_err());
    assert!(base(json!({"filings": {"w": [CHANNEL, CHANNEL]}})).is_err());
    assert!(base(json!({"filings": {"w": [CHANNEL]}, "assignments": {}})).is_err());
    assert!(base(json!({"assignments": {}, "packedUnfiled": []})).is_err());
    assert!(base(json!({"filings": {}, "packedUnfiled": ["~~x"], "unfiled": ["y"]})).is_err());
    assert!(base(json!({"filings": {}, "packedUnfiled": ["~~x"]})).is_ok());
    assert!(base(json!({"filings": {}, "packedUnfiled": ["~~x", "~~x"]})).is_err());
    assert!(base(json!({"filings": {}, "packedUnfiled": ["__proto__"]})).is_err());
    assert!(base(json!({"filings": {}, "packedUnfiled": [], "legacyImportClosed": true})).is_err());
    assert!(base(json!({"assignments": {}, "extra": 1})).is_err());
    assert!(base(json!({"assignments": {}, "legacyTemplates": {"w": "bad template"}})).is_err());
    assert!(base(json!({"assignments": {}, "unifiedOnly": "A"})).is_err());
}

#[test]
fn edits_near_the_byte_limit_match_desktop() {
    let source = legacy_with_filings(700, 141);
    let record = base_record(&source);
    let original = source.sections[0].id.clone();
    let target = source.sections[1].id.clone();
    let mut keys = source.assignments.keys().cloned();
    let (first, second) = (keys.next().unwrap(), keys.next().unwrap());
    let edit =
        |next: &Record, previous: &Record| record_for_write(next, Some(&source), previous).unwrap();

    let renamed = update_section(&record, &original, Some("Notes"), None).unwrap();
    let renamed_saved = edit(&renamed, &record);
    assert_eq!(renamed_saved.sections[0].name, "Notes");

    let moved = assign(&renamed_saved, std::slice::from_ref(&first), Some(&target)).unwrap();
    let moved_saved = edit(&moved, &renamed_saved);
    assert_eq!(moved_saved.assignments[&first], target);

    let unfiled = assign(&moved_saved, std::slice::from_ref(&second), None).unwrap();
    let unfiled_saved = edit(&unfiled, &moved_saved);
    assert!(!unfiled_saved.assignments.contains_key(&second));

    let deleted = remove_section(&unfiled_saved, &original);
    let deleted_saved = edit(&deleted, &unfiled_saved);
    assert_eq!(deleted_saved.sections.len(), 19);
    assert_eq!(
        deleted_saved.removed_sections,
        std::slice::from_ref(&original)
    );
    assert!(deleted_saved.unfiled.contains(&second));
    let reread = Record::from_json(&wire(&deleted, Some(&source), &unfiled_saved)).unwrap();
    assert_eq!(import_fallback(reread.clone(), Some(&source)), reread);
}

#[test]
fn an_oversized_legacy_projection_is_never_truncated_to_save() {
    let source = legacy_with_filings(700, 190);
    let record = base_record(&source);
    assert_eq!(record.assignments.len(), 700);
    let err = payload_for_signing(&record, Some(&source), &Record::default()).unwrap_err();
    assert!(err.contains("storage limit"), "{err}");

    let reduced = remove_section(&record, &source.sections[0].id);
    let signed = payload_for_signing(&reduced, Some(&source), &Record::default()).unwrap();
    assert_eq!(signed["sections"].as_array().unwrap().len(), 19);
}

#[test]
fn legacy_import_defers_when_the_layout_is_full() {
    let sections: Vec<Workspace> = (0..200)
        .map(|i| {
            ws(
                &format!("workspace-{i}"),
                &format!("Workspace {i}"),
                i as f64,
            )
        })
        .collect();
    let assignments: Vec<(String, String)> = (0..2000)
        .map(|i| {
            (
                format!("chat-{i}"),
                if i == 0 {
                    "workspace-199"
                } else {
                    "workspace-0"
                }
                .to_string(),
            )
        })
        .collect();
    let current = base_record(&Legacy {
        sections: sections.clone(),
        assignments: assignments.into_iter().collect(),
    });
    let older = legacy(
        vec![ws("legacy", "Older client", 0.0)],
        &[("legacy-chat", "legacy"), ("legacy-other", "workspace-0")],
    );
    assert_eq!(import_fallback(current.clone(), Some(&older)), current);

    let room = remove_section(&current, "workspace-199");
    let merged = import_fallback(room, Some(&older));
    assert_eq!(merged.sections.len(), 200);
    let added = merged.sections.last().unwrap();
    assert_eq!((added.id.as_str(), added.order), ("legacy", 199.0));
    assert_eq!(
        merged.assignments.get("legacy-chat").map(String::as_str),
        Some("legacy")
    );
    assert!(!merged.assignments.contains_key("legacy-other"));
}

#[test]
fn explicit_unfile_and_removal_survive_an_absent_legacy_entry() {
    let groups = legacy(vec![ws("work", "Work", 0.0)], &[(CHANNEL, "work")]);
    let current = base_record(&groups);
    let empty = legacy(groups.sections.clone(), &[]);

    let unfiled = record_for_write(
        &assign(&current, &[CHANNEL.into()], None).unwrap(),
        Some(&empty),
        &current,
    )
    .unwrap();
    assert_eq!(unfiled.unfiled, [CHANNEL]);
    assert_eq!(import_fallback(unfiled.clone(), Some(&groups)), unfiled);

    let removed = record_for_write(
        &remove_section(&current, "work"),
        Some(&Legacy::default()),
        &current,
    )
    .unwrap();
    assert_eq!(removed.removed_sections, ["work"]);
    assert!(removed.unfiled.is_empty());
    assert_eq!(import_fallback(removed.clone(), Some(&groups)), removed);
}

#[test]
fn a_prior_unfile_outlives_old_clients_removing_and_restoring_the_filing() {
    let groups = legacy(vec![ws("work", "Work", 0.0)], &[(CHANNEL, "work")]);
    let source = base_record(&groups);
    let unfiled = record_for_write(
        &assign(&source, &[CHANNEL.into()], None).unwrap(),
        Some(&groups),
        &source,
    )
    .unwrap();
    let renamed = record_for_write(
        &update_section(&unfiled, "work", Some("Renamed"), None).unwrap(),
        Some(&legacy(groups.sections.clone(), &[])),
        &unfiled,
    )
    .unwrap();
    assert_eq!(renamed.unfiled, [CHANNEL]);
    assert_eq!(import_fallback(renamed.clone(), Some(&groups)), renamed);
}

#[test]
fn a_filing_a_legacy_client_used_is_retained_and_provenance_clears() {
    let sections = vec![ws("work", "Work", 0.0)];
    let empty = legacy(sections.clone(), &[]);
    let seen = legacy(sections, &[(CHANNEL, "work")]);
    let first = base_record(&empty);
    let filed = record_for_write(
        &assign(&first, &[CHANNEL.into()], Some("work")).unwrap(),
        Some(&empty),
        &first,
    )
    .unwrap();
    assert!(filed.unified_only.is_some());
    assert!(filed.origins().unwrap().assignments.contains(CHANNEL));

    let observed = import_fallback(filed, Some(&seen));
    assert!(observed.unified_only.is_none());
    let renamed = record_for_write(
        &update_section(&observed, "work", Some("Renamed"), None).unwrap(),
        Some(&seen),
        &observed,
    )
    .unwrap();
    let unfiled = record_for_write(
        &assign(&renamed, &[CHANNEL.into()], None).unwrap(),
        Some(&empty),
        &renamed,
    )
    .unwrap();
    assert_eq!(unfiled.unfiled, [CHANNEL]);
    assert_eq!(import_fallback(unfiled.clone(), Some(&seen)), unfiled);
}

#[test]
fn unified_only_filing_churn_leaves_no_markers() {
    let sections = vec![ws("work", "Work", 0.0)];
    let none = legacy(sections.clone(), &[]);
    let mut previous = record_for_write(
        &base_record(&Legacy {
            sections,
            assignments: (0..1000).map(|i| (id64(i), "work".to_string())).collect(),
        }),
        Some(&none),
        &Record::default(),
    )
    .unwrap();
    for index in 1000..1030 {
        for target in [Some("work"), None] {
            let next = assign(&previous, &[id64(index)], target).unwrap();
            previous = record_for_write(&next, Some(&none), &previous).unwrap();
        }
    }
    assert!(previous.unfiled.is_empty());
    assert_eq!(previous.assignments.len(), 1000);
}

#[test]
fn a_closed_import_imports_nothing_and_keeps_closed() {
    let groups = legacy(vec![ws("old", "Old", 0.0)], &[(CHANNEL, "old")]);
    let closed = Record {
        section_order: vec![],
        legacy_import_closed: true,
        ..Record::default()
    };
    assert_eq!(import_fallback(closed.clone(), Some(&groups)), closed);

    let edited = create_section(&closed, "new", "New", None);
    let saved = record_for_write(&edited, Some(&groups), &closed).unwrap();
    assert!(saved.legacy_import_closed);
    assert!(saved.removed_sections.is_empty() && saved.unfiled.is_empty());
    assert!(saved.unified_only.is_none());
    let json = payload_for_signing(&edited, Some(&groups), &closed).unwrap();
    assert_eq!(json["legacyImportClosed"], json!(true));
    assert!(Record::from_json(&json).unwrap().legacy_import_closed);

    for extra in [
        json!({"removedSections": []}),
        json!({"unfiled": []}),
        json!({"unifiedOnly": ""}),
        json!({"legacyImportClosed": false}),
    ] {
        let mut value = json!({"version": 1, "sections": [], "assignments": {}, "sectionOrder": [], "legacyImportClosed": true});
        for (k, v) in extra.as_object().unwrap() {
            value[k] = v.clone();
        }
        assert!(Record::from_json(&value).is_err(), "{value}");
    }
}

#[test]
fn deleting_a_section_unfiles_its_channels_and_moves_see_the_same_record() {
    let groups = legacy(
        vec![ws("a", "A", 0.0), ws("b", "B", 1.0)],
        &[(CHANNEL, "a"), ("other", "b")],
    );
    let record = base_record(&groups);
    let deleted = remove_section(&record, "a");
    assert_eq!(deleted.sections.len(), 1);
    assert_eq!(deleted.sections[0].order, 0.0);
    assert_eq!(deleted.removed_sections, ["a"]);
    assert_eq!(deleted.assignments.len(), 1);
    assert!(remove_section(&deleted, "a") == deleted);

    let saved = record_for_write(&deleted, Some(&groups), &record).unwrap();
    assert_eq!(saved.removed_sections, ["a"]);
    assert!(saved.unfiled.is_empty());
    assert!(saved.unified_only.is_none());
}

#[test]
fn reorder_follows_the_saved_default_and_requested_order() {
    let groups = legacy(
        vec![ws("notes", "Notes", 0.0), ws("release", "Release", 1.0)],
        &[],
    );
    let record = base_record(&groups);
    let (_, order) = record.projection();
    assert_eq!(
        order,
        [
            "pages",
            "solo",
            "starred",
            "group:notes",
            "group:release",
            "channels",
            "dms"
        ]
    );
    assert_eq!(reorder(&record, &order).unwrap(), record);

    let keys: Vec<String> = ["starred", "group:release", "group:notes", "solo"]
        .map(String::from)
        .to_vec();
    let reordered = reorder(&record, &keys).unwrap();
    assert_eq!(
        reordered.section_order,
        [
            "starred",
            "group:release",
            "group:notes",
            "solo",
            "pages",
            "channels",
            "dms"
        ]
    );
    let signed = payload_for_signing(&reordered, None, &record).unwrap();
    assert_eq!(signed["sectionOrder"], json!(reordered.section_order));
    assert!(reorder(&record, &["group:x".into(), "group:x".into()]).is_err());
    assert!(reorder(&record, &["nonsense".into()]).is_err());

    let created = create_section(&reordered, "late", "Late", None);
    let (_, order) = created.projection();
    assert!(order.contains(&"group:late".to_string()));
}

#[test]
fn update_changes_only_supplied_fields() {
    let mut record = base_record(&legacy(vec![ws("w", "W", 0.0)], &[]));
    record.sections[0].icon = Some("x".into());
    let renamed = update_section(&record, "w", Some(" New "), None).unwrap();
    assert_eq!(renamed.sections[0].name, "New");
    assert_eq!(renamed.sections[0].icon.as_deref(), Some("x"));
    let cleared = update_section(&record, "w", None, Some(None)).unwrap();
    assert_eq!(cleared.sections[0].icon, None);
    assert_eq!(
        update_section(&record, "w", Some("W"), Some(Some("x"))).unwrap(),
        record
    );
    assert!(update_section(&record, "gone", Some("n"), None).is_err());
}
