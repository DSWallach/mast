//! The deterministic routing hint (T16 R4): links and short ids first, then
//! a topic used by exactly one sub-project.

use mast_proto::directives::{DirectiveKind, DirectiveScope, DirectiveSource, DirectiveStatus, DirectiveView};

use super::*;

const UI: &str = "aaaaaaaa11111111aaaaaaaa11111111";
const UI_TASK: &str = "aaaaaaaa22222222aaaaaaaa22222222";
const IM: &str = "bbbbbbbb11111111bbbbbbbb11111111";
const LOOSE: &str = "cccccccc11111111cccccccc11111111";

fn item(id: &str, title: &str, is_project: bool, project: Option<&str>) -> SubtreeItem {
    SubtreeItem {
        id: id.into(),
        title: title.into(),
        is_project,
        project_item_id: project.map(str::to_owned),
        completed: false,
    }
}

/// Two sub-projects (one with a task) and a plain item, below the Manager.
fn subtree() -> Vec<SubtreeItem> {
    vec![
        item(UI, "UI Overhaul", true, Some(UI)),
        item(UI_TASK, "Header strip", false, Some(UI)),
        item(IM, "Instruction management", true, Some(IM)),
        item(LOOSE, "Loose item", false, None),
    ]
}

fn view(id: &str, topic: &str, project: Option<&str>, status: DirectiveStatus) -> DirectiveView {
    DirectiveView {
        id: id.into(),
        label: format!("D-{id}"),
        space_id: "sp".into(),
        project_item_id: project.map(str::to_owned),
        scope: project.map_or_else(DirectiveScope::space_root, DirectiveScope::work_item),
        kind: DirectiveKind::Decision,
        topic: topic.into(),
        text: "text".into(),
        proposed_text: None,
        source: DirectiveSource::Agent { chat_id: "c".into() },
        status,
        provisional: false,
        approved: true,
        weight: Default::default(),
        undoable: false,
        migration_choice: false,
        overrides: None,
        offered_supersedes: Vec::new(),
        ledger_version: 0,
        supersedes: Vec::new(),
        expires_when: None,
        lapse_basis: None,
        routed_by: Vec::new(),
        routing_reason: None,
        route_proposal: None,
        copies: Vec::new(),
        review: None,
        auto_confirmed_at: None,
        expiry: None,
        rejection: None,
        rationale: None,
        created_by: None,
        created_at: 0,
        updated_at: 0,
    }
}

#[test]
fn item_references_finds_links_short_and_full_ids() {
    let text = format!("See mast://work-item/{UI_TASK}, also bbbbbbbb and {LOOSE}. Not deadbeefcafe or 1234.");
    assert_eq!(item_references(&text), vec![UI_TASK.to_owned(), "bbbbbbbb".to_owned(), LOOSE.to_owned()]);
}

#[test]
fn item_references_ignores_words_and_repeats() {
    assert!(item_references("the faded cabbage was added").is_empty());
    assert_eq!(item_references("AAAAAAAA and aaaaaaaa"), vec!["aaaaaaaa".to_owned()]);
}

#[test]
fn resolve_in_takes_exact_ids_and_unique_prefixes() {
    let subtree = subtree();
    assert_eq!(resolve_in(&subtree, IM).map(|i| i.id.as_str()), Some(IM));
    assert_eq!(resolve_in(&subtree, &format!("{ITEM_LINK_PREFIX}{LOOSE}")).map(|i| i.id.as_str()), Some(LOOSE));
    assert_eq!(resolve_in(&subtree, "bbbbbbbb").map(|i| i.id.as_str()), Some(IM));
    // Two items share the prefix: ambiguous.
    assert_eq!(resolve_in(&subtree, "aaaaaaaa"), None);
    // Too short, or outside the subtree.
    assert_eq!(resolve_in(&subtree, "bbbb"), None);
    assert_eq!(resolve_in(&subtree, "dddddddd"), None);
}

#[test]
fn a_link_to_a_task_hints_its_sub_project() {
    let text = format!("Fix the strip in {ITEM_LINK_PREFIX}{UI_TASK} first");
    let hint = hint(&subtree(), &[], &[&text], "").expect("hint");
    assert_eq!(hint.work_item_id, UI);
    assert_eq!(hint.source, HintSource::Link);
    assert_eq!(hint.link(), format!("{ITEM_LINK_PREFIX}{UI}"));
    assert!(hint.reason.contains("UI Overhaul"), "{}", hint.reason);
}

#[test]
fn a_plain_item_outside_sub_projects_is_its_own_target() {
    let hint = hint(&subtree(), &[], &["cccccccc needs a rerun"], "").expect("hint");
    assert_eq!(hint.work_item_id, LOOSE);
}

#[test]
fn the_cited_message_is_read_after_the_text() {
    let hint = hint(&subtree(), &[], &["no reference here", "as said in bbbbbbbb"], "").expect("hint");
    assert_eq!(hint.work_item_id, IM);
}

#[test]
fn a_topic_used_by_one_sub_project_hints_it() {
    let views = vec![
        view("1", "ui-overhaul.colours", Some(UI), DirectiveStatus::Active),
        view("2", "release.target", None, DirectiveStatus::Active),
    ];
    let hint = hint(&subtree(), &views, &["no links"], "ui-overhaul.spacing").expect("hint");
    assert_eq!(hint.work_item_id, UI);
    assert_eq!(hint.source, HintSource::Topic);
}

#[test]
fn a_topic_shared_by_two_sub_projects_or_out_of_force_gives_no_hint() {
    let shared = vec![
        view("1", "release.a", Some(UI), DirectiveStatus::Active),
        view("2", "release.b", Some(IM), DirectiveStatus::Active),
    ];
    assert_eq!(hint(&subtree(), &shared, &["x"], "release.c"), None);
    let retired = vec![view("1", "ui-overhaul.colours", Some(UI), DirectiveStatus::Rejected { reason: None })];
    assert_eq!(hint(&subtree(), &retired, &["x"], "ui-overhaul.spacing"), None);
    assert_eq!(hint(&subtree(), &[], &["x"], ""), None);
}
