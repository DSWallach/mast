use super::*;
use mast_proto::work_outline::limits::MAX_OP_UTF16_UNITS;

const KIND: &str = KIND_BRIEFING_EDITION;

fn assert_ops_fit(doc: &RegistryDoc) {
    for op in doc.pending_ops() {
        let units = op_utf16_units(op);
        assert!(units <= MAX_OP_UTF16_UNITS, "{}/{} is {units} units", op.kind, op.id);
    }
}

fn no_index() -> BTreeMap<String, Value> {
    BTreeMap::new()
}

#[test]
fn escaped_len_matches_serde_json() {
    for text in ["plain", "quote \" and \\ slash", "lines\n\r\t\u{8}\u{c}", "\u{1}\u{1f}", "émoji 🙂", ""] {
        let encoded = serde_json::to_string(text).unwrap();
        assert_eq!(escaped_len(text) + 2, encoded.encode_utf16().count(), "{text:?}");
    }
}

#[test]
fn a_small_value_is_one_inline_row() {
    let mut doc = RegistryDoc::new("dev");
    let value = json!({"a": 1});
    assert!(doc.put_briefing_row(KIND, "global/2026-12-03", fields([("date", json!("2026-12-03"))]), &value).unwrap());
    assert_eq!(doc.pending_ops().count(), 1);
    assert_eq!(doc.briefing_row::<Value>(KIND, "global/2026-12-03"), Ok(Some(value.clone())));
    assert!(!doc.put_briefing_row(KIND, "global/2026-12-03", fields([("date", json!("2026-12-03"))]), &value).unwrap());
    assert_eq!(doc.pending_ops().count(), 1, "unchanged: nothing written");
    let ids = doc.briefing_row_ids(KIND, |f| f.get("date") == Some(&json!("2026-12-03")));
    assert_eq!(ids, vec!["global/2026-12-03".to_owned()]);
}

/// The worst cases at the size caps: a 64 KB edition-sized payload of
/// characters that escape to 6 units, quotes (2 units), astral characters
/// (2 units, 4 bytes), and the longest accepted id.
#[test]
fn every_op_fits_the_edge_cap_at_maximum_sizes() {
    let long_id = "x".repeat(MAX_ROW_ID_CHARS);
    let cases: Vec<String> = vec![
        "\u{1}".repeat(mast_proto::briefing::limits::MAX_EDITION_BYTES),
        "\"".repeat(mast_proto::briefing::limits::MAX_EDITION_BYTES),
        "🙂".repeat(mast_proto::briefing::limits::MAX_EDITION_BYTES / 4),
        "a".repeat(mast_proto::briefing::limits::MAX_EDITION_BYTES * 2),
    ];
    for (n, text) in cases.iter().enumerate() {
        let mut doc = RegistryDoc::new("dev");
        let index = fields([("briefing", json!("space:".to_owned() + &"s".repeat(300)))]);
        let written = doc.put_briefing_row(KIND, &long_id, index, text);
        // The 6× case needs more parts than allowed and is refused whole.
        match written {
            Ok(true) => {
                assert_ops_fit(&doc);
                assert_eq!(doc.pending_len(), 1, "case {n}: one batch");
                assert_eq!(doc.briefing_row::<String>(KIND, &long_id).unwrap().as_deref(), Some(text.as_str()));
            }
            Ok(false) => panic!("case {n}: first write reported unchanged"),
            Err(error) => {
                assert!(error.to_string().contains("part limit"), "case {n}: {error}");
                assert_eq!(doc.pending_ops().count(), 0, "case {n}: nothing written");
            }
        }
    }
    // A JSON-serialised edition at the cap escapes at most its quotes and
    // backslashes, so 64 KB of mixed text always fits.
    let mut doc = RegistryDoc::new("dev");
    let mixed = "a\"b\\c\nd 🙂 ".repeat(mast_proto::briefing::limits::MAX_EDITION_BYTES / 14);
    assert!(doc.put_briefing_row(KIND, &long_id, no_index(), &mixed).unwrap());
    assert_ops_fit(&doc);
}

#[test]
fn shrinking_deletes_surplus_parts_and_growing_revives_them() {
    let mut doc = RegistryDoc::new("dev");
    let big = "b".repeat(CHUNK_UNITS * 3);
    doc.put_briefing_row(KIND, "row", no_index(), &big).unwrap();
    assert_eq!(doc.row_state(KIND, "row#2"), RowState::Live);
    doc.put_briefing_row(KIND, "row", no_index(), &"small").unwrap();
    for i in 0..4 {
        assert_ne!(doc.row_state(KIND, &format!("row#{i}")), RowState::Live, "part {i}");
    }
    assert_eq!(doc.briefing_row::<String>(KIND, "row").unwrap().as_deref(), Some("small"));
    doc.put_briefing_row(KIND, "row", no_index(), &big).unwrap();
    assert_eq!(doc.briefing_row::<String>(KIND, "row").unwrap(), Some(big));
    assert_eq!(doc.briefing_row_ids(KIND, |_| true), vec!["row".to_owned()], "parts are not listed");
    assert_ops_fit(&doc);
}

#[test]
fn a_torn_row_is_an_error_not_a_shorter_value() {
    let mut doc = RegistryDoc::new("dev");
    doc.put_briefing_row(KIND, "row", no_index(), &"c".repeat(CHUNK_UNITS * 2)).unwrap();
    // A part from another write.
    doc.write(KIND, "row#1", OpKind::Upsert, fields([("partOf", json!("row")), ("index", json!(1)), ("hash", json!("other")), ("chunk", json!("zz"))]));
    let error = doc.briefing_row::<String>(KIND, "row").unwrap_err();
    assert!(error.contains("torn"), "{error}");
    let listed = doc.briefing_rows::<String>(KIND, |_| true);
    assert_eq!(listed.len(), 1);
    assert!(listed[0].1.as_ref().unwrap_err().contains("torn"));
    // A rewrite repairs it.
    doc.put_briefing_row(KIND, "row", no_index(), &"fresh").unwrap();
    assert_eq!(doc.briefing_row::<String>(KIND, "row").unwrap().as_deref(), Some("fresh"));
}

#[test]
fn delete_removes_head_and_parts() {
    let mut doc = RegistryDoc::new("dev");
    doc.put_briefing_row(KIND, "row", no_index(), &"d".repeat(CHUNK_UNITS * 2)).unwrap();
    assert!(doc.delete_briefing_row(KIND, "row"));
    for id in ["row", "row#0", "row#1"] {
        assert_eq!(doc.row_state(KIND, id), RowState::Tombstoned, "{id}");
    }
    assert_eq!(doc.briefing_row::<String>(KIND, "row"), Ok(None));
    assert!(!doc.delete_briefing_row(KIND, "row"));
    // A later write revives the row.
    doc.put_briefing_row(KIND, "row", no_index(), &"again").unwrap();
    assert_eq!(doc.briefing_row::<String>(KIND, "row").unwrap().as_deref(), Some("again"));
}

#[test]
fn bad_ids_and_index_fields_are_refused() {
    let mut doc = RegistryDoc::new("dev");
    assert!(doc.put_briefing_row(KIND, "", no_index(), &1).is_err());
    assert!(doc.put_briefing_row(KIND, "a#1", no_index(), &1).is_err());
    assert!(doc.put_briefing_row(KIND, &"x".repeat(MAX_ROW_ID_CHARS + 1), no_index(), &1).is_err());
    assert!(doc.put_briefing_row(KIND, "a", fields([("payload", json!(1))]), &1).is_err());
    assert!(doc.put_briefing_row(KIND, "a", fields([("big", json!("y".repeat(2_000)))]), &1).is_err());
    assert_eq!(doc.pending_ops().count(), 0);
}

#[test]
fn rows_survive_a_reload() {
    let mut doc = RegistryDoc::new("dev");
    let big = "r".repeat(CHUNK_UNITS * 2 + 7);
    doc.put_briefing_row(KIND, "row", no_index(), &big).unwrap();
    let reopened = RegistryDoc::from_bytes(&doc.to_bytes().unwrap(), "dev").unwrap();
    assert_eq!(reopened.briefing_row::<String>(KIND, "row").unwrap(), Some(big));
}

#[test]
fn deleting_a_space_removes_its_settings_editions_and_parts() {
    let mut doc = RegistryDoc::new("dev");
    let index = |key: &str| BTreeMap::from([(INDEX_BRIEFING.to_owned(), Value::from(key))]);
    doc.put_briefing_row(KIND_BRIEFING_SETTINGS, "space:sp", no_index(), &"settings").unwrap();
    doc.put_briefing_row(KIND_BRIEFING_SETTINGS, "space:other", no_index(), &"settings").unwrap();
    doc.put_briefing_row(KIND, "space:sp/2026-12-03", index("space:sp"), &"e".repeat(CHUNK_UNITS * 2)).unwrap();
    doc.put_briefing_row(KIND, "space:other/2026-12-03", index("space:other"), &"o".repeat(CHUNK_UNITS * 2)).unwrap();
    doc.delete_space("sp").unwrap();
    for id in ["space:sp/2026-12-03", "space:sp/2026-12-03#0", "space:sp/2026-12-03#1"] {
        assert_eq!(doc.row_state(KIND, id), RowState::Tombstoned, "{id}");
    }
    assert_eq!(doc.row_state(KIND_BRIEFING_SETTINGS, "space:sp"), RowState::Tombstoned);
    assert_eq!(doc.row_state(KIND_BRIEFING_SETTINGS, "space:other"), RowState::Live);
    for id in ["space:other/2026-12-03", "space:other/2026-12-03#0", "space:other/2026-12-03#1"] {
        assert_eq!(doc.row_state(KIND, id), RowState::Live, "{id}");
    }
    assert_ops_fit(&doc);
}
