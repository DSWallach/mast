use super::*;
use serde_json::json;

const STATUS: &str = include_str!("../../../tests/fixtures/directives/manager-status.md");
const PM_007: &str = "One job per slot a/b/c, cap 3 total. Slot a is integration and the only slot with incremental.";
const SPACE_ROOT_SLOTS: &str = "Desktop slots a\u{2013}f; heavy cap 2 in a\u{2013}d, 1 in e/f.";

fn view(id: &str, label: &str, text: &str, source: DirectiveSource, status: serde_json::Value) -> DirectiveView {
    let mut view: DirectiveView = serde_json::from_value(json!({ "id": id, "label": label, "text": text, "status": status })).unwrap();
    view.source = source;
    view
}

fn instruction(id: &str, text: &str) -> WorkItemInstructionView {
    serde_json::from_value(json!({ "id": id, "text": text })).unwrap()
}

fn existing(sources: &[Source], epoch: u32) -> Vec<DirectiveView> {
    sources
        .iter()
        .map(|s| {
            let id = derive_id(&operation_id(s, epoch), roles::DIRECTIVE);
            view(&id, "D-1", &s.text, s.source.clone(), json!({"state": "proposed"}))
        })
        .collect()
}

#[test]
fn todays_manager_status_gives_nine_decisions_and_preferences() {
    let sources = parse_status("proj", STATUS);
    assert_eq!(sources.len(), 9);
    // Ledger v2: decisions and standing preferences both import as decisions.
    assert_eq!(sources.iter().filter(|s| s.kind == DirectiveKind::Decision).count(), 9);
    for text in ["Split W5-T12b", "there are 24 follow up task", "Ship v0.3.0", "W5-T11"] {
        assert!(sources.iter().all(|s| !s.text.contains(text)), "{text} is a fact, not a rule");
    }
    let (writes, unchanged) = plan(&sources, &[]);
    assert_eq!((writes.len(), unchanged), (9, 0));
    // Every row is a proposal from an import source in the project's scope.
    for source in &sources {
        assert!(matches!(source.source, DirectiveSource::Import { .. }));
        assert_eq!(source.scope, DirectiveScope::work_item("proj"));
    }
}

#[test]
fn importing_again_adds_nothing_and_a_partial_run_finishes_the_rest() {
    let sources = parse_status("proj", STATUS);
    let all = existing(&sources, 0);
    assert_eq!(plan(&sources, &all), (vec![], 9));
    let (writes, unchanged) = plan(&sources, &all[..4]);
    assert_eq!((writes.len(), unchanged), (5, 4));
    assert_eq!(writes.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![4, 5, 6, 7, 8]);
}

#[test]
fn ids_are_stable_for_a_source_and_change_with_its_content_or_epoch() {
    let sources = parse_status("proj", STATUS);
    let again = parse_status("proj", STATUS);
    assert_eq!(operation_id(&sources[0], 0), operation_id(&again[0], 0));
    assert_ne!(operation_id(&sources[0], 0), operation_id(&sources[1], 0));
    assert_ne!(operation_id(&sources[0], 0), operation_id(&sources[0], 1));
    let mut edited = sources[0].clone();
    edited.text.push_str(" Changed.");
    assert_ne!(operation_id(&sources[0], 0), operation_id(&edited, 0));
}

#[test]
fn a_row_that_expired_unreviewed_is_imported_again_but_a_rejected_one_is_not() {
    let sources = parse_status("proj", STATUS);
    let one = &sources[..1];
    let mut expired = existing(one, 0);
    expired[0].status = DirectiveStatus::Rejected { reason: Some(UNREVIEWED_REASON.to_owned()) };
    assert_eq!(plan(one, &expired), (vec![(0, 1)], 0), "epoch one");

    let mut both = expired.clone();
    both.extend(existing(one, 1));
    both[1].status = DirectiveStatus::Rejected { reason: Some(UNREVIEWED_REASON.to_owned()) };
    assert_eq!(plan(one, &both), (vec![(0, 2)], 0), "and again");

    let mut rejected = existing(one, 0);
    rejected[0].status = DirectiveStatus::Rejected { reason: Some("no".to_owned()) };
    rejected[0].rejection = Some(
        serde_json::from_value(json!({"by": {"kind": "user"}, "at": 1, "reason": "no"})).unwrap(),
    );
    assert_eq!(plan(one, &rejected), (vec![], 1), "the user said no");
}

#[test]
fn pm_007_and_the_space_root_slot_rule_are_flagged_as_a_pair_from_the_rows() {
    let pm = view(
        "d-pm",
        "D-1",
        PM_007,
        DirectiveSource::Import { locator: "projectMemory:PM-007".into() },
        json!({"state": "proposed"}),
    );
    let pairs = conflict_pairs(&[pm], &[instruction("root", SPACE_ROOT_SLOTS)]);
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    let pair = &pairs[0];
    assert_eq!(pair.left.directive_id.as_deref(), Some("d-pm"));
    assert_eq!(pair.left.locator.as_deref(), Some("projectMemory:PM-007"));
    assert_eq!(pair.left.text, PM_007);
    assert_eq!(pair.right.directive_id, None);
    assert_eq!(pair.right.locator.as_deref(), Some("instruction:root"));
    assert_eq!(pair.right.text, SPACE_ROOT_SLOTS);
}

#[test]
fn two_proposals_that_conflict_make_one_pair_not_two() {
    let a = view("d-a", "D-1", PM_007, DirectiveSource::Import { locator: "a".into() }, json!({"state": "proposed"}));
    let b = view("d-b", "D-2", SPACE_ROOT_SLOTS, DirectiveSource::Import { locator: "b".into() }, json!({"state": "proposed"}));
    assert_eq!(conflict_pairs(&[a, b], &[]).len(), 1);
}

#[test]
fn instructions_import_as_proposals_with_their_own_scope() {
    let mut item = instruction("i1", "Use Haiku 5.5.");
    item.work_item_id = Some("proj".into());
    let mut archived = instruction("i2", "Old rule.");
    archived.archived_at = Some(1);
    let sources = instruction_sources(&[instruction("i0", "Root rule."), item, archived]);
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].scope, DirectiveScope::space_root());
    assert_eq!(sources[1].scope, DirectiveScope::work_item("proj"));
    assert!(matches!(&sources[0].source, DirectiveSource::Instruction { instruction_id } if instruction_id == "i0"));
}

#[test]
fn memory_notes_import_with_a_copy_link_and_skip_retired_ones() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("work").join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let memory = home.path().join(".claude").join("projects").join(memory::project_key(&project)).join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(
        memory.join("feedback_a.md"),
        "---\nname: a\ndescription: Never merge without review\nmetadata:\n  type: feedback\n---\n\nbody\n",
    )
    .unwrap();
    std::fs::write(memory.join("project_b.md"), "---\nname: b\nmetadata:\n  type: project\n---\n\nSlots are a–f now.\n").unwrap();
    std::fs::write(memory.join("user_c.md"), "---\nname: c\nmetadata:\n  type: user\n---\n\nwho the user is\n").unwrap();
    std::fs::write(memory.join("MEMORY.md"), "- [a](feedback_a.md)\n").unwrap();
    let retired = memory::apply_marker(
        "---\nname: d\nmetadata:\n  type: feedback\n---\n\nold\n",
        &memory::Wanted::superseded("x", &["D-3".to_owned()], false, "new", "2026-11-30"),
        "",
    )
    .unwrap();
    std::fs::write(memory.join("feedback_d.md"), retired).unwrap();
    let roots = MemoryRoots::new(home.path(), &[project], &[]).unwrap();
    let sources = memory_sources(&roots, &DirectiveScope::space_root());
    assert_eq!(sources.len(), 2, "{sources:?}");
    assert_eq!(sources[0].kind, DirectiveKind::Decision);
    assert_eq!(sources[0].text, "Never merge without review");
    assert_eq!(sources[1].kind, DirectiveKind::Decision);
    assert_eq!(sources[1].text, "Slots are a–f now.");
    assert!(matches!(&sources[0].copy, Some((DirectiveCopyKind::ClaudeMemory, path)) if path.ends_with("feedback_a.md")));
}

#[test]
fn long_text_is_clipped_to_the_directive_limit() {
    let long = format!("- {}", "word ".repeat(200));
    let sources = parse_status("proj", &format!("## Decisions\n{long}\n"));
    assert_eq!(sources[0].text.chars().count(), limits::MAX_TEXT_CHARS);
    assert!(sources[0].text.ends_with('…'));
}

#[test]
fn an_instruction_imported_as_a_row_is_not_paired_with_itself() {
    let text = "Always run the formatter before committing.";
    let row = view(
        "d-i",
        "D-1",
        text,
        DirectiveSource::Instruction { instruction_id: "i-1".into() },
        json!({"state": "proposed"}),
    );
    assert!(conflict_pairs(std::slice::from_ref(&row), &[instruction("i-1", text)]).is_empty(), "the cited instruction is excluded");
    // A different live instruction that says the same is still reported.
    assert_eq!(conflict_pairs(&[row], &[instruction("i-2", text)]).len(), 1);
}

#[test]
fn a_v2_row_is_imported_again_only_after_lapsing_by_time_unapproved() {
    let sources = parse_status("proj", STATUS);
    let one = &sources[..1];
    let lapsed = |reason: &str| {
        let mut rows = existing(one, 0);
        rows[0].ledger_version = LEDGER_VERSION_2;
        rows[0].status = DirectiveStatus::Expired { reason: reason.to_owned() };
        rows
    };
    assert_eq!(plan(one, &lapsed(EXPIRY_TIME_REASON)), (vec![(0, 1)], 0), "lapsed by time");
    assert_eq!(plan(one, &lapsed("work item proj completed")), (vec![], 1), "item completion is final");

    // A retire (an explicit expiry mark) is final, whatever its reason says.
    let mut retired = lapsed(EXPIRY_TIME_REASON);
    retired[0].expiry =
        Some(serde_json::from_value(json!({"by": {"kind": "user"}, "at": 1, "reason": EXPIRY_TIME_REASON})).unwrap());
    assert_eq!(plan(one, &retired), (vec![], 1), "retired by the user");

    // Approved, then lapsed: the user already reviewed it.
    let mut approved = lapsed(EXPIRY_TIME_REASON);
    approved[0].approved = true;
    assert_eq!(plan(one, &approved), (vec![], 1));
}
