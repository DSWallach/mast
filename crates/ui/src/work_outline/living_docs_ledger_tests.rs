use super::*;
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};

const NOW: i64 = 1_800_000_000_000;

fn rows() -> Vec<LedgerRow> {
    let snapshot = fixture_snapshot("s");
    ledger_rows(&sample_reply(LAUNCH, API, NOW), Some(&snapshot), NOW)
}

#[test]
fn rows_keep_the_reply_order_and_name_their_owner_and_status() {
    let rows = rows();
    let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "docs/guide/keyboard.md",
            "docs/plans/v031.md",
            "artifact a7c31e",
            "docs/mcp.md",
            "docs/guide/work-outline.md",
            "CHANGELOG.md"
        ]
    );
    assert!(rows[2].artifact && !rows[0].artifact);
    assert_eq!(rows[0].owner, "API", "the owner is the item's title");
    assert_eq!(rows[0].status, LivingDocLedgerStatus::Drifted);
    assert_eq!(rows[0].status_note, " \u{b7} 2 findings");
    assert_eq!(rows[1].status_note, " \u{b7} 1 update");
    assert_eq!(rows[3].status, LivingDocLedgerStatus::PendingReview);
    assert_eq!(rows[0].class, "arch");
    assert_eq!(rows[0].watch, 3);
}

#[test]
fn a_stale_req_is_marked_and_a_current_one_is_not() {
    let rows = rows();
    assert_eq!(
        rows[0].reqs,
        [("REQ-3".to_owned(), true), ("REQ-7".to_owned(), false)]
    );
}

#[test]
fn since_names_the_commit_or_directive_and_its_age() {
    let rows = rows();
    assert_eq!(rows[0].since, "a683ce9 \u{b7} 1h");
    assert_eq!(rows[1].since, "D-35 \u{b7} 2h");
    assert_eq!(rows[2].since, "3fe12a0 \u{b7} 40m");
    assert_eq!(rows[4].since, "verified 9f1e2c0");
    assert_eq!(
        rows[3].since, "",
        "no since and nothing verified: left empty, not guessed"
    );
}

#[test]
fn filters_count_their_rows() {
    assert_eq!(filter_counts(&rows()), [6, 2, 1, 1]);
    assert!(LedgerFilter::Pending.matches(LivingDocLedgerStatus::PendingReview));
    assert!(!LedgerFilter::Owed.matches(LivingDocLedgerStatus::Drifted));
}

#[test]
fn the_selection_falls_back_to_the_first_row_needing_attention_under_the_filter() {
    let rows = rows();
    let pick = |filter, chosen: Option<&str>| {
        selected_row(&rows, filter, chosen).map(|row| row.name.clone())
    };
    assert_eq!(
        pick(LedgerFilter::All, None).as_deref(),
        Some("docs/guide/keyboard.md")
    );
    assert_eq!(
        pick(LedgerFilter::All, Some("repo:CHANGELOG.md")).as_deref(),
        Some("CHANGELOG.md")
    );
    assert_eq!(
        pick(LedgerFilter::Owed, Some("repo:CHANGELOG.md")).as_deref(),
        Some("docs/plans/v031.md"),
        "a chosen row the filter hides is not shown"
    );
    let fresh_only: Vec<LedgerRow> = rows
        .iter()
        .filter(|row| row.status == LivingDocLedgerStatus::Fresh)
        .cloned()
        .collect();
    assert_eq!(
        selected_row(&fresh_only, LedgerFilter::All, None).map(|row| row.name.as_str()),
        Some("docs/guide/work-outline.md")
    );
    assert!(selected_row(&fresh_only, LedgerFilter::Drifted, None).is_none());
}

#[test]
fn owed_lines_carry_the_dismiss_key_and_the_line_note() {
    let reply = sample_reply(LAUNCH, API, NOW);
    let snapshot = fixture_snapshot("s");
    let lines = owed_lines(
        find_row(&reply, "repo:docs/plans/v031.md").unwrap(),
        Some(&snapshot),
    );
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].label, "D-35");
    assert_eq!(lines[0].key.as_deref(), Some("directive:D-35"));
    assert_eq!(
        lines[0].note,
        "Found at line 42 \u{b7} clears itself once the wording is gone"
    );

    let mut row = find_row(&reply, "repo:docs/plans/v031.md").unwrap().clone();
    row.pending_deltas[0].key.clear();
    row.pending_deltas[0].line = None;
    let lines = owed_lines(&row, Some(&snapshot));
    assert_eq!(
        lines[0].key, None,
        "a land's owed update has no key, so no Dismiss"
    );
    assert_eq!(
        lines[0].label, "Launch v2",
        "it is labelled with its work item"
    );
    assert_eq!(lines[0].note, "");
}

#[test]
fn findings_and_history_read_as_sentences() {
    let finding = LivingDocFinding {
        kind: "missingFile".into(),
        symbol: "a.md".into(),
        line: 7,
    };
    assert_eq!(
        finding_text(&finding),
        (
            "L7".to_owned(),
            "Link a.md names a file that is gone.".to_owned()
        )
    );
    let reply = sample_reply(LAUNCH, API, NOW);
    let history = history_lines(find_detail(&reply, "repo:docs/plans/v031.md").unwrap());
    let texts: Vec<&str> = history.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "Owed: D-31 replaced by D-35",
            "Verified fresh at 9f1e2c0",
            "Registered"
        ],
        "newest first"
    );
    assert!(!history[0].0.is_empty());
}

#[test]
fn exempt_checks_the_commit_and_the_reason_like_the_engine() {
    assert_eq!(exempt_error("", "why"), Some("Enter a commit sha."));
    assert_eq!(
        exempt_error("abc12", "why"),
        Some("A commit sha is 7 to 64 hex digits.")
    );
    assert_eq!(
        exempt_error("not-a-sha", "why"),
        Some("A commit sha is 7 to 64 hex digits.")
    );
    assert_eq!(
        exempt_error("abc1234", "  "),
        Some("Say why this commit needs no update.")
    );
    assert_eq!(exempt_error(" abc1234 ", "typo fix"), None);
    let params = exempt_params("s", "p", "repo:a.md", " abc1234 ", " typo ");
    assert_eq!(
        (params.commit.as_str(), params.reason.as_str()),
        ("abc1234", "typo")
    );
}

#[test]
fn register_changes_touch_only_what_they_name() {
    let add = register_params(
        "s",
        "p",
        RegisterChange::AddWatchGlobs {
            doc_id: "repo:a.md".into(),
            globs: split_list("src/**, docs/**  a/b.md"),
        },
        "op".into(),
    );
    // Several typed globs stay separate entries, never one joined glob.
    assert_eq!(
        (
            add.op.as_str(),
            add.watch_globs.as_slice(),
            add.linked_req_ids.as_ref()
        ),
        (
            "register",
            &[
                "src/**".to_owned(),
                "docs/**".to_owned(),
                "a/b.md".to_owned()
            ][..],
            None
        )
    );
    let links = register_params(
        "s",
        "p",
        RegisterChange::SetReqs {
            doc_id: "repo:a.md".into(),
            reqs: vec!["REQ-1".into()],
        },
        "op".into(),
    );
    assert_eq!(links.linked_req_ids, Some(vec!["REQ-1".to_owned()]));
    assert!(links.watch_globs.is_empty());
    let gone = register_params(
        "s",
        "p",
        RegisterChange::Unregister {
            doc_id: "repo:a.md".into(),
        },
        "op".into(),
    );
    assert_eq!(gone.op, "unregister");
    assert!(
        gone.owner_scope_item_id.is_empty() && gone.linked_req_ids.is_none(),
        "unregister takes only the doc"
    );
    let new = register_params(
        "s",
        "p",
        RegisterChange::Register {
            doc_id: "docs/a.md".into(),
            owner: "w".into(),
            watch_globs: Vec::new(),
            reqs: Vec::new(),
        },
        "op".into(),
    );
    assert_eq!(
        new.linked_req_ids, None,
        "no links typed leaves the links alone"
    );
    assert_eq!(
        split_list("REQ-3, REQ-4  REQ-5,"),
        ["REQ-3", "REQ-4", "REQ-5"]
    );
}

#[test]
fn the_update_prompt_lists_what_is_owed_and_drifted() {
    let reply = sample_reply(LAUNCH, API, NOW);
    let snapshot = fixture_snapshot("s");
    let rows = ledger_rows(&reply, Some(&snapshot), NOW);
    let owed = owed_lines(
        find_row(&reply, "repo:docs/plans/v031.md").unwrap(),
        Some(&snapshot),
    );
    let prompt = update_prompt(&rows[1], &owed, &[]);
    assert!(prompt.starts_with("Update the living doc docs/plans/v031.md"));
    assert!(prompt.contains("\n- D-35: D-31 is replaced by D-35"));
    let findings = &find_detail(&reply, "repo:docs/guide/keyboard.md")
        .unwrap()
        .findings;
    assert!(update_prompt(&rows[0], &[], findings)
        .contains("\n- L131: dense_rows is not a known tool."));
}

#[test]
fn file_targets_open_repo_docs_at_a_line_and_never_artifacts() {
    assert_eq!(
        file_target("repo:docs/a.md", Some(42)).as_deref(),
        Some("docs/a.md:42")
    );
    assert_eq!(
        file_target("repo:docs/a.md", None).as_deref(),
        Some("docs/a.md")
    );
    assert_eq!(file_target("artifact:x", None), None);
    assert_eq!(artifact_id("artifact:x"), Some("x"));
}

#[test]
fn small_texts() {
    assert_eq!(age(NOW - 30_000, NOW), "now");
    assert_eq!(age(NOW - 3 * 86_400_000, NOW), "3d");
    assert_eq!(age(NOW + 1000, NOW), "");
    assert_eq!(delta_label("directive:D-9"), "D-9");
    assert_eq!(short_commit("abc"), "abc");
    assert_eq!(
        drift_check_text("a683ce9f00", 0),
        "Checked a683ce9: no changes."
    );
    assert_eq!(
        drift_check_text("a683ce9f00", 2),
        "Checked a683ce9: 2 docs changed."
    );
    assert_eq!(
        exemption_text(&LivingDocExemption {
            commit: "1b2c3d4e5f".into(),
            reason: "x".into()
        }),
        "1b2c3d4 \u{2014} x"
    );
}
