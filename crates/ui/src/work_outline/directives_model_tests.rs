use super::*;
use mast_proto::directives::{ConflictSide, DirectiveDecisionAction as Action};
use serde_json::json;

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;
const USER_MESSAGE: fn() -> serde_json::Value =
    || json!({"kind": "userMessage", "chatId": "c", "messageId": "m", "excerpt": "x", "contentHash": "h"});
const AGENT: fn() -> serde_json::Value = || json!({"kind": "agent", "chatId": "c1"});

/// A directive view: an in-force approved row unless `extra` overrides it.
fn view(id: &str, label: &str, extra: serde_json::Value) -> DirectiveView {
    let mut value = json!({
        "id": id, "label": label, "text": format!("rule {label}"), "createdAt": 0,
        "status": {"state": "active"}, "review": {"at": 1},
    });
    for (key, entry) in extra.as_object().unwrap() {
        value[key.as_str()] = entry.clone();
    }
    serde_json::from_value(value).unwrap()
}

fn approved(id: &str) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({}))
}

fn provisional(id: &str, created_at: i64) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({"provisional": true, "review": null, "source": USER_MESSAGE(), "createdAt": created_at}))
}

fn proposed(id: &str, created_at: i64) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({"status": {"state": "proposed"}, "review": null, "source": AGENT(), "createdAt": created_at}))
}

fn confirmed_by_clock(id: &str) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({"review": null, "source": USER_MESSAGE(), "autoConfirmedAt": DAY}))
}

fn lapsed(id: &str) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({"status": {"state": "rejected", "reason": "unreviewed"}, "review": null, "source": AGENT()}))
}

fn superseded(id: &str, by: &[&str]) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({"status": {"state": "superseded", "by": by, "at": 5}}))
}

fn ids(list: &[&DirectiveView]) -> Vec<String> {
    list.iter().map(|view| view.id.clone()).collect()
}

fn buttons(actions: &RowActions) -> Vec<(RowAction, &'static str)> {
    actions.buttons.iter().map(|button| (button.action, button.label)).collect()
}

#[test]
fn partition_splits_in_force_provisional_proposed_retired() {
    let views = vec![
        approved("a"),
        provisional("b", 0),
        proposed("c", 0),
        superseded("d", &["a"]),
        lapsed("e"),
        view("f", "D-f", json!({"status": {"state": "expired", "reason": "done"}})),
        confirmed_by_clock("g"),
    ];
    let parts = partition(&views);
    assert_eq!(ids(&parts.in_force), ["a", "g"], "approved and confirmed by the clock are in force");
    assert_eq!(ids(&parts.provisional), ["b"]);
    assert_eq!(ids(&parts.proposed), ["c"]);
    assert_eq!(ids(&parts.retired), ["d", "e", "f"], "superseded, lapsed and expired are retired");
    assert_eq!(parts.pending_count(), 2);
}

#[test]
fn pending_ids_for_accept_all_and_user_only() {
    let mut other = proposed("z", 0);
    other.project_item_id = Some("other-project".into());
    other.scope = mast_proto::directives::DirectiveScope::work_item("other-project");
    let mut mine = proposed("p", 0);
    mine.project_item_id = Some("proj".into());
    mine.scope = mast_proto::directives::DirectiveScope::work_item("proj");
    let mut root = provisional("r", 0);
    root.scope = mast_proto::directives::DirectiveScope::space_root();
    let views = vec![approved("a"), root, mine, other, lapsed("e")];
    assert_eq!(pending_ids(&views, Some("proj")), ["r", "p"], "the Space root rows plus the project's own, never another project's");
    assert_eq!(user_only_ids(&views, Some("proj")), ["r"], "David's only is the provisional rows");
    assert_eq!(pending_ids(&views, None), ["r"], "the Space-level set holds the Space-root rows only");
    assert!(pending_ids(&[approved("a"), lapsed("e")], Some("proj")).is_empty());
}

#[test]
fn accept_ids_chunk_by_64_with_ids_derived_from_the_chunk() {
    let all: Vec<String> = (0..130).map(|n| format!("id-{n:03}")).collect();
    let chunks = accept_chunks(&all);
    assert_eq!(chunks.iter().map(|chunk| chunk.decisions.len()).collect::<Vec<_>>(), [64, 64, 2]);
    assert!(chunks.iter().all(|chunk| chunk.decisions.iter().all(|d| d.action == Action::Approve && d.text.is_none())));
    assert_eq!(chunks, accept_chunks(&all), "a retry sends the same chunks with the same ids");
    let operation_ids: BTreeSet<&str> = chunks.iter().map(|chunk| chunk.operation_id.as_str()).collect();
    assert_eq!(operation_ids.len(), 3, "a different chunk is a different write");
    let mut reversed = all[..64].to_vec();
    reversed.reverse();
    assert_eq!(chunk_operation_id("approve", &reversed), chunks[0].operation_id, "the order of the ids does not matter");
    assert_ne!(chunk_operation_id("reject", &all[..64]), chunks[0].operation_id, "another kind of review is another write");
    assert!(accept_chunks(&[]).is_empty());
}

#[test]
fn the_approved_base_operation_changes_when_the_set_or_the_base_changes() {
    let base = |id: &str| ApprovedBase { revision_id: id.into(), generation: 1, approved_at: 5 };
    let first = approved_base_op_id(Some("p"), "H", None);
    let second = approved_base_op_id(Some("p"), "H2", Some(&base("r1")));
    let third = approved_base_op_id(Some("p"), "H", Some(&base("r2")));
    assert_ne!(first, second);
    assert_ne!(first, third, "the set going H, H2, H writes a new revision the second time H comes");
    assert_eq!(first, approved_base_op_id(Some("p"), "H", None), "a retry replays");
    assert_ne!(first, approved_base_op_id(Some("q"), "H", None));
    assert_ne!(first, approved_base_op_id(None, "H", None));
}

#[test]
fn timer_chips_at_each_boundary() {
    let utc = chrono::Utc;
    let chip = |view: &DirectiveView, now: i64| timer_in(view, now, &utc).map(|chip| chip.text);
    let user = provisional("a", 0);
    assert_eq!(chip(&user, DAY - (5 * HOUR + 12 * MINUTE_MS)).as_deref(), Some("provisional \u{00b7} confirms in 5h 12m"));
    assert_eq!(chip(&user, DAY - HOUR).as_deref(), Some("provisional \u{00b7} confirms in 1h 0m"));
    assert_eq!(chip(&user, DAY - 59 * MINUTE_MS - 59_000).as_deref(), Some("provisional \u{00b7} confirms in 59m"));
    assert_eq!(chip(&user, DAY - 30_000).as_deref(), Some("provisional \u{00b7} confirms in under a minute"));
    assert_eq!(chip(&user, DAY).as_deref(), Some("provisional \u{00b7} confirms in under a minute"), "at the instant, before the reload");

    let confirmed = confirmed_by_clock("b");
    assert_eq!(chip(&confirmed, DAY + HOUR).as_deref(), Some("confirmed automatically \u{00b7} Jan 2, 12:00 AM"));

    let agent = proposed("c", 0);
    assert_eq!(chip(&agent, 21 * HOUR).as_deref(), Some("not in force \u{00b7} expires in 6d 3h"));
    assert_eq!(chip(&agent, 7 * DAY - 90 * MINUTE_MS).as_deref(), Some("not in force \u{00b7} expires in 1h 30m"));

    let gone = lapsed("d");
    assert_eq!(chip(&gone, 8 * DAY).as_deref(), Some("lapsed unreviewed \u{00b7} Jan 8, 12:00 AM"));

    let mut expiring = approved("e");
    expiring.expires_when = Some(DirectiveExpiry::At { at: 2 * DAY });
    assert_eq!(chip(&expiring, 0).as_deref(), Some("expires Jan 3, 12:00 AM"));
    expiring.expires_when = Some(DirectiveExpiry::ItemCompleted { work_item_id: "w".into() });
    assert_eq!(chip(&expiring, 0).as_deref(), Some("until item completes"));
    let title = |id: &str| (id == "w").then(|| "Ship it".to_owned());
    assert_eq!(expiry_text(&expiring, &utc, &title).as_deref(), Some("until Ship it completes"));

    assert!(chip(&approved("f"), 0).is_none(), "an approved row has no timer");
    assert!(chip(&superseded("g", &["a"]), 0).is_none());
    let kinds: Vec<TimerKind> = [&user, &confirmed, &agent, &gone, &expiring]
        .iter()
        .map(|view| timer_in(view, 0, &utc).unwrap().kind)
        .collect();
    assert_eq!(
        kinds,
        [TimerKind::Provisional, TimerKind::Confirmed, TimerKind::Proposed, TimerKind::Lapsed, TimerKind::Expires]
    );
}

#[test]
fn countdown_reads_minutes_hours_and_days() {
    assert_eq!(countdown(-5), "under a minute");
    assert_eq!(countdown(59_999), "under a minute");
    assert_eq!(countdown(MINUTE_MS), "1m");
    assert_eq!(countdown(HOUR - 1), "59m");
    assert_eq!(countdown(HOUR), "1h 0m");
    assert_eq!(countdown(DAY - MINUTE_MS), "23h 59m");
    assert_eq!(countdown(DAY), "1d 0h");
    assert_eq!(countdown(6 * DAY + 3 * HOUR + 40 * MINUTE_MS), "6d 3h");
}

#[test]
fn next_deadline() {
    let user = provisional("a", 1_000);
    let agent = proposed("b", 0);
    let mut dated = approved("c");
    dated.expires_when = Some(DirectiveExpiry::At { at: 3 * HOUR });
    let views = vec![user.clone(), agent.clone(), dated, approved("d"), lapsed("e")];
    assert_eq!(super::next_deadline(&views, 0), Some(3 * HOUR), "the nearest of confirm, lapse and an At expiry");
    assert_eq!(super::next_deadline(&views, 3 * HOUR), Some(1_000 + DAY), "an instant that has passed does not count");
    assert_eq!(super::next_deadline(&views, 1_000 + DAY), Some(7 * DAY));
    assert_eq!(super::next_deadline(&views, 7 * DAY), None);
    assert_eq!(super::next_deadline(&[approved("a"), lapsed("b")], 0), None);
    assert_eq!(super::next_deadline(&[], 0), None);
}

#[test]
fn the_refresh_ticks_a_minute_near_a_deadline_and_ten_minutes_otherwise() {
    let user = provisional("a", 0);
    let far = vec![user.clone()];
    assert_eq!(next_refresh(&far, 0), Some(Duration::from_secs(10 * 60)), "ten minutes while nothing is within the hour");
    assert_eq!(next_refresh(&far, DAY - 2 * HOUR), Some(Duration::from_secs(10 * 60)));
    assert_eq!(next_refresh(&far, DAY - 30 * MINUTE_MS), Some(Duration::from_secs(60)), "a minute while a countdown is under an hour");
    assert_eq!(
        next_refresh(&far, DAY - 10_000),
        Some(Duration::from_secs(11)),
        "never past the transition plus a second"
    );
    assert_eq!(next_refresh(&[approved("a")], 0), None, "nothing counts down");
    assert_eq!(
        next_refresh(&far, DAY + 5 * MINUTE_MS),
        Some(Duration::from_secs(30)),
        "the engine still reads it as pending after our clock says it is due: ask again soon"
    );
}

#[test]
fn row_actions_follow_the_state_table() {
    let none: Vec<DirectiveView> = Vec::new();
    assert_eq!(
        buttons(&row_actions(&provisional("a", 0), &none)),
        [(RowAction::Approve, "Confirm"), (RowAction::Edit, "Edit"), (RowAction::Reject, "Undo")]
    );
    assert_eq!(
        buttons(&row_actions(&proposed("b", 0), &none)),
        [(RowAction::Approve, "Accept"), (RowAction::Edit, "Edit"), (RowAction::Reject, "Reject")]
    );
    assert_eq!(
        buttons(&row_actions(&approved("c"), &none)),
        [(RowAction::Edit, "Edit"), (RowAction::Retire, "Retire")],
        "an approved row is retired, never rejected"
    );
    assert_eq!(buttons(&row_actions(&confirmed_by_clock("d"), &none)), [(RowAction::Reject, "Undo")]);
    assert_eq!(buttons(&row_actions(&lapsed("e"), &none)), [(RowAction::AcceptAnyway, "Accept anyway")]);
    let by_person = view("f", "D-f", json!({"status": {"state": "rejected", "reason": "no"}, "rejection": {"at": 3, "reason": "no"}}));
    assert!(row_actions(&by_person, &none).buttons.is_empty(), "rejected by a person offers nothing");
    let expired = view("g", "D-g", json!({"status": {"state": "expired", "reason": "done"}}));
    assert!(row_actions(&expired, &none).buttons.is_empty());
    let instruction = view("h", "D-h", json!({"source": {"kind": "instruction", "instructionId": "i"}}));
    assert!(row_actions(&instruction, &none).already_instruction);
    assert!(!row_actions(&approved("c"), &none).already_instruction);
}

#[test]
fn a_dropped_row_acts_on_its_pending_replacers() {
    let old = superseded("old", &["new"]);
    let with = |replacer: DirectiveView| {
        let views = vec![old.clone(), replacer];
        row_actions(&views[0], &views)
    };
    let actions = with(provisional("new", 0));
    assert_eq!(buttons(&actions), [(RowAction::Approve, "Confirm"), (RowAction::UndoReplacement, "Undo replacement")]);
    assert_eq!(actions.button(RowAction::Approve).unwrap().targets, ["new"], "Confirm approves the replacer");
    assert_eq!(actions.button(RowAction::UndoReplacement).unwrap().targets, ["new"], "Undo rejects the replacer");

    let clock = with(confirmed_by_clock("new"));
    assert_eq!(buttons(&clock), [(RowAction::UndoReplacement, "Undo replacement")], "a confirmed replacer can still be undone");

    assert!(with(approved("new")).buttons.is_empty(), "an approved replacer keeps its targets retired: no honest undo");
    assert!(row_actions(&old, std::slice::from_ref(&old)).buttons.is_empty(), "a missing replacer offers nothing");

    let two = vec![
        superseded("old", &["n1", "n2"]),
        provisional("n1", 0),
        provisional("n2", 0),
    ];
    let both = row_actions(&two[0], &two);
    assert_eq!(both.button(RowAction::UndoReplacement).unwrap().targets, ["n1", "n2"], "Undo rejects every pending replacer in one call");
    let decisions = decisions_for(RowAction::UndoReplacement, &["n1".to_owned(), "n2".to_owned()], None);
    assert_eq!(decisions.len(), 2);
    assert!(decisions.iter().all(|d| d.action == Action::Reject));
}

#[test]
fn confirmed_row_keeps_undo() {
    let none: Vec<DirectiveView> = Vec::new();
    let user = provisional("a", 0);
    assert!(row_actions(&user, &none).has(RowAction::Approve));
    let confirmed = confirmed_by_clock("a");
    let actions = row_actions(&confirmed, &none);
    assert!(!actions.has(RowAction::Approve), "the confirm button disappears when the clock confirms");
    assert!(actions.has(RowAction::Reject), "undo stays, and the engine accepts the reject");
    assert_eq!(state_slug(&confirmed), "active");
    assert_eq!(timer_in(&confirmed, 0, &chrono::Utc).unwrap().kind, TimerKind::Confirmed);
}

#[test]
fn decisions_carry_the_action_and_an_edit_keeps_the_links() {
    let one = ["x".to_owned()];
    let action_of = |action| decisions_for(action, &one, Some("new words"))[0].clone();
    assert_eq!(action_of(RowAction::Approve).action, Action::Approve);
    assert_eq!(action_of(RowAction::AcceptAnyway).action, Action::Approve);
    assert_eq!(action_of(RowAction::Reject).action, Action::Reject);
    assert_eq!(action_of(RowAction::Retire).action, Action::Retire);
    let edit = action_of(RowAction::Edit);
    assert_eq!((edit.action, edit.text.as_deref(), edit.supersedes), (Action::Edit, Some("new words"), None));
}

#[test]
fn state_markers_name_each_state() {
    assert_eq!(state_slug(&provisional("a", 0)), "provisional");
    assert_eq!(state_slug(&approved("a")), "active");
    assert_eq!(state_slug(&proposed("a", 0)), "proposed");
    assert_eq!(state_slug(&superseded("a", &["b"])), "superseded");
    assert_eq!(state_slug(&lapsed("a")), "lapsed");
    let rejected = view("a", "D-a", json!({"status": {"state": "rejected", "reason": "no"}, "rejection": {"at": 1}}));
    assert_eq!(state_slug(&rejected), "rejected");
    assert_eq!(state_label(&proposed("a", 0)), "proposed \u{00b7} not in force");
    assert_eq!(state_label(&provisional("a", 0)), "in force \u{00b7} provisional");
}

fn side(id: Option<&str>, label: &str, text: &str) -> ConflictSide {
    ConflictSide {
        directive_id: id.map(str::to_owned),
        label: label.into(),
        text: text.into(),
        locator: None,
    }
}

#[test]
fn conflict_choice_maps_to_decisions() {
    let views = vec![approved("a"), proposed("b", 0), provisional("c", 0)];
    // Both sides are rows: approve the chosen one, superseding the other.
    let pair = ConflictPair { left: side(Some("b"), "D-b", "use tabs"), right: side(Some("a"), "D-a", "use spaces"), may_replace_percent: None };
    let ConflictChoice::Decisions(decisions) = conflict_choice(&pair, Side::Left, &views) else { panic!("rows decide") };
    assert_eq!(decisions.len(), 1);
    assert_eq!((decisions[0].directive_id.as_str(), decisions[0].action), ("b", Action::Approve));
    assert_eq!(decisions[0].supersedes.as_deref(), Some(&["a".to_owned()][..]));
    let ConflictChoice::Decisions(right) = conflict_choice(&pair, Side::Right, &views) else { panic!() };
    assert_eq!(right[0].directive_id, "a");
    assert_eq!(right[0].supersedes.as_deref(), Some(&["b".to_owned()][..]));

    // The chosen side is a live instruction: a pending row on the other side is rejected.
    let instruction = ConflictPair { left: side(None, "instruction", "use spaces"), right: side(Some("b"), "D-b", "use tabs"), may_replace_percent: None };
    let ConflictChoice::Decisions(reject) = conflict_choice(&instruction, Side::Left, &views) else { panic!() };
    assert_eq!((reject[0].directive_id.as_str(), reject[0].action), ("b", Action::Reject));
    assert!(reject[0].supersedes.is_none());

    // Nothing pending to reject: it is edited in Instructions and nothing is written.
    let settled = ConflictPair { left: side(None, "instruction", "use spaces"), right: side(Some("a"), "D-a", "use tabs"), may_replace_percent: None };
    assert_eq!(conflict_choice(&settled, Side::Left, &views), ConflictChoice::EditInInstructions);
    let two_files = ConflictPair { left: side(None, "file", "x"), right: side(None, "file", "y"), may_replace_percent: None };
    assert_eq!(conflict_choice(&two_files, Side::Right, &views), ConflictChoice::EditInInstructions);
    // A row that was chosen keeps the links it already had.
    let mut linked = approved("l");
    linked.supersedes = vec!["old".into()];
    let pair = ConflictPair { left: side(Some("l"), "D-l", "x"), right: side(Some("a"), "D-a", "y"), may_replace_percent: None };
    let ConflictChoice::Decisions(kept) = conflict_choice(&pair, Side::Left, &[linked, approved("a")]) else { panic!() };
    assert_eq!(kept[0].supersedes.as_deref(), Some(&["old".to_owned(), "a".to_owned()][..]));
    assert_ne!(conflict_key(&pair), conflict_key(&instruction));
}

#[test]
fn the_successor_note_is_computed_from_the_set() {
    let mut old = view("o", "D-7", json!({"status": {"state": "superseded", "by": ["a"], "at": 5}, "text": "use the old slot"}));
    old.source = serde_json::from_value(USER_MESSAGE()).unwrap();
    let views = vec![approved("a"), provisional("b", 0), proposed("c", 0), old];
    assert_eq!(
        successor_note(&views),
        "D-a, D-b are in force. D-c is proposed, not in force. Retired: 'use the old slot'. Ignore that wording wherever it appears."
    );
    assert_eq!(successor_note(&[approved("a")]), "D-a is in force.");
    assert_eq!(successor_note(&[]), "No directives are in force.");
    let many: Vec<DirectiveView> = (0..14)
        .map(|n| {
            let mut v = view(&format!("r{n}"), &format!("D-{n}"), json!({"status": {"state": "expired", "reason": "x"}, "text": format!("old {n}")}));
            v.source = serde_json::from_value(USER_MESSAGE()).unwrap();
            v
        })
        .collect();
    let note = successor_note(&many);
    assert_eq!(note.matches("'old ").count(), RETIRED_WORDINGS, "at most ten retired wordings");
    let agent_only = view("x", "D-x", json!({"status": {"state": "expired", "reason": "x"}, "review": null, "source": AGENT()}));
    assert!(!successor_note(&[agent_only]).contains("Retired"), "a proposal that never applied is not retired wording");
}

fn copy(id: &str, kind: &str, state: &str, extra: serde_json::Value) -> DirectiveCopy {
    let mut value = json!({
        "id": id, "directiveId": "d", "kind": kind, "locator": format!("loc-{id}"),
        "deviceId": "dev-2", "state": {"kind": state, "deviceId": "dev-2"}, "recordedAt": 1,
    });
    for (key, entry) in extra.as_object().unwrap() {
        value[key.as_str()] = entry.clone();
    }
    serde_json::from_value(value).unwrap()
}

fn chips(copies: Vec<DirectiveCopy>, capable: bool) -> Vec<CopyChip> {
    let mut view = superseded("d", &["n"]);
    view.copies = copies;
    let name = |id: &str| format!("device {id}");
    let retire = move |_: &str| capable;
    copy_chips(&view, &name, &retire)
}

#[test]
fn copy_chips_read_each_state_and_dismiss_where_it_makes_sense() {
    let one = |kind: &str, state: &str| chips(vec![copy("c1", kind, state, json!({}))], true).remove(0);
    assert_eq!(one("repoDoc", "retired").label, "retired");
    assert_eq!(one("repoDoc", "pending").label, "pending on device dev-2");
    let owed = one("repoDoc", "owed");
    assert_eq!((owed.label.as_str(), owed.dismiss), ("doc owes an update", Some(CopyDismiss::OwedUpdate)));
    let refused = chips(vec![copy("c1", "repoDoc", "refused", json!({"retirement": {"outcome": "refused", "reason": "read only"}}))], true);
    assert_eq!(refused[0].label, "refused: read only");
    assert_eq!(one("repoDoc", "missing").label, "missing");
    assert_eq!(one("repoDoc", "unrelated").label, "unrelated");
    assert_eq!(one("repoDoc", "changedDuringWrite").label, "changed while writing, will retry");
    assert_eq!(one("repoDoc", "editedSinceRetire").label, "edited since");
    let orphan = one("repoDoc", "orphanedDevice");
    assert_eq!((orphan.label.as_str(), orphan.dismiss), ("device not paired", Some(CopyDismiss::Copy)));
    assert_eq!(one("repoDoc", "dismissed").label, "dismissed");
    assert_eq!(one("chatPacket", "unsupportedKind").label, "unsupported kind");
    assert!(chips(vec![copy("c1", "repoDoc", "active", json!({}))], true).is_empty(), "an applying directive has nothing to retire");

    let instruction = one("instruction", "pending");
    assert_eq!(instruction.label, "proposal pending in Proposed instructions");
    assert_eq!(instruction.dismiss, Some(CopyDismiss::Copy), "the user may leave an instruction copy");

    let old_peer = chips(vec![copy("c1", "repoDoc", "pending", json!({}))], false);
    assert_eq!(old_peer[0].label, "peer cannot retire");

    let over: Vec<DirectiveCopy> = (0..3).map(|n| copy(&format!("o{n}"), "repoDoc", "overCap", json!({}))).collect();
    let collapsed = chips(over, true);
    assert_eq!(collapsed.len(), 1, "overCap copies read as one chip");
    assert_eq!(collapsed[0].label, "3 more not processed");
    assert_eq!(collapsed[0].copy_ids, ["o0", "o1", "o2"]);
    assert_eq!(collapsed[0].dismiss, Some(CopyDismiss::Copy));
}

#[test]
fn an_owed_update_targets_the_device_that_hosts_the_document() {
    let view = approved("d");
    let file = copy("c1", "repoDoc", "owed", json!({"locator": "file:dev-9:/notes/a.md", "deviceId": "dev-2"}));
    let owed = owed_update_for(&view, &file).expect("a file document");
    assert_eq!(owed.doc_id, "file:dev-9:/notes/a.md");
    assert_eq!(owed.key, "directive:d");
    assert_eq!(owed.device_id.as_deref(), Some("dev-9"), "the device the file id names");
    let repo = copy("c2", "repoDoc", "owed", json!({"locator": "docs/a.md", "deviceId": "dev-2"}));
    let owed = owed_update_for(&view, &repo).unwrap();
    assert_eq!((owed.doc_id.as_str(), owed.device_id.as_deref()), ("repo:docs/a.md", Some("dev-2")), "else the copy's owner");
    let unplaced = copy("c3", "repoDoc", "owed", json!({"locator": "docs/a.md", "deviceId": null}));
    assert_eq!(owed_update_for(&view, &unplaced).unwrap().device_id, None, "else the project's own host");
    let nothing = copy("c4", "chatPacket", "owed", json!({"locator": "x"}));
    assert!(owed_update_for(&view, &nothing).is_none());
}

#[test]
fn errors_map_to_the_lines_the_page_lists() {
    let error = |code, message: &str| WorkOutlineError::new(code, message);
    let kind = |code| classify(&error(code, ""));
    assert_eq!(kind(WorkOutlineErrorCode::Invalid), FailureKind::Changed);
    assert_eq!(kind(WorkOutlineErrorCode::NotFound), FailureKind::Gone);
    assert_eq!(kind(WorkOutlineErrorCode::CrossSpace), FailureKind::Gone);
    assert_eq!(kind(WorkOutlineErrorCode::Unsupported), FailureKind::OldHost);
    assert_eq!(kind(WorkOutlineErrorCode::WritesDisabled), FailureKind::WritesDisabled);
    assert_eq!(kind(WorkOutlineErrorCode::Unauthorized), FailureKind::Unauthorized);
    assert_eq!(kind(WorkOutlineErrorCode::LimitExceeded), FailureKind::TooLong);
    let transport = error(WorkOutlineErrorCode::Unsupported, "Couldn't reach the host: reset");
    assert_eq!(classify(&transport), FailureKind::Network, "a transport failure is not an old host");
    assert_eq!(failure_text(FailureKind::Network, &transport, None), "Couldn't reach the host: reset");
    let hosted = error(WorkOutlineErrorCode::Invalid, "directives/notHostedHere: this device does not host that document's ledger");
    assert_eq!(classify(&hosted), FailureKind::NotHosted);
    assert_eq!(failure_text(FailureKind::NotHosted, &hosted, None), "Not hosted here");

    let none = error(WorkOutlineErrorCode::Invalid, "");
    assert_eq!(failure_text(FailureKind::Changed, &none, None), "This row changed. Showing its current state.");
    assert_eq!(failure_text(FailureKind::Changed, &none, Some(5)), "5 rows changed. Review again.");
    assert_eq!(failure_text(FailureKind::Changed, &none, Some(1)), "1 row changed. Review again.");
    assert_eq!(failure_text(FailureKind::Gone, &none, None), "This project no longer exists");
    assert_eq!(failure_text(FailureKind::OldHost, &none, None), "Update Mast on that device");
    assert_eq!(failure_text(FailureKind::TooLong, &none, None), "Directives are limited to 400 characters");
    assert_eq!(failure_text(FailureKind::Other, &none, None), "invalid", "an empty message falls back to the code");
}

#[test]
fn import_reports_what_it_found_or_that_nothing_changed() {
    assert_eq!(import_text(3, 0), "Found 3");
    assert_eq!(import_text(0, 4), "unchanged 4");
    assert_eq!(import_text(2, 1), "Found 2, unchanged 1");
    assert_eq!(import_text(0, 0), "Found 0");
    assert_eq!(import_text_on(3, 0, Some("MacBook")), "Found 3 on MacBook");
    assert_eq!(import_text_on(0, 2, Some("Desktop")), "unchanged 2 on Desktop");
    assert_eq!(import_text_on(3, 0, None), "Found 3", "an unnamed device adds nothing");
    assert_eq!(import_text_on(3, 0, Some("")), "Found 3");
}

#[test]
fn the_card_request_is_found_by_its_key_and_signs_its_content() {
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    let request = |id: &str, key: &str, state: &str, text: &str| -> UserActionRequestView {
        serde_json::from_value(json!({
            "id": id, "spaceId": "s1", "workItemId": "proj", "dedupeKey": key,
            "text": text, "state": state, "facts": [{"label": "New", "value": "2"}],
        }))
        .unwrap()
    };
    snapshot.user_action_requests = vec![
        request("old", "directives:proj", "resolved", "Hand-off contents: p"),
        request("other", "directives:elsewhere", "open", "Hand-off contents: q"),
        request("card", "directives:proj", "open", "Hand-off contents: p"),
    ];
    let card = card_request(&snapshot, "proj").expect("the open card");
    assert_eq!(card.id, "card");
    assert!(card_request(&snapshot, "none").is_none());
    let signature = card_signature(card);
    assert!(signature.contains("card") && signature.contains("New=2"));
    snapshot.user_action_requests[2].text = "Import 3 directives: p".into();
    assert_ne!(card_signature(snapshot.user_action_request("card").unwrap()), signature, "a changed card changes the signature");
}

fn v2_undoable(id: &str) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({"review": null, "source": USER_MESSAGE(), "ledgerVersion": 2,
        "approved": true, "undoable": true, "weight": "approved"}))
}

fn v2_unapproved(id: &str) -> DirectiveView {
    view(id, &format!("D-{id}"), json!({"review": null, "source": AGENT(), "ledgerVersion": 2,
        "approved": false, "weight": "unapproved"}))
}

#[test]
fn ledger_v2_rows_are_pending_with_accept_and_undo_and_their_own_slugs() {
    let mut views = vec![approved("a"), v2_undoable("u"), v2_unapproved("n"), provisional("p", 0), proposed("q", 0)];
    for view in &mut views {
        view.scope = mast_proto::directives::DirectiveScope::space_root();
    }
    let parts = partition(&views);
    assert_eq!(ids(&parts.in_force), ["a"]);
    assert_eq!(ids(&parts.provisional), ["u", "p"]);
    assert_eq!(ids(&parts.proposed), ["n", "q"]);
    assert_eq!(parts.pending_count(), 4);

    // Accept all clears both v2 kinds; Accept David's only clears the undoable one.
    assert_eq!(pending_ids(&views, None), ["u", "n", "p", "q"]);
    assert_eq!(user_only_ids(&views, None), ["u", "p"]);

    assert_eq!(
        buttons(&row_actions(&views[1], &views)),
        [(RowAction::Approve, "Accept"), (RowAction::Edit, "Edit"), (RowAction::Reject, "Undo")]
    );
    assert_eq!(
        buttons(&row_actions(&views[2], &views)),
        [(RowAction::Approve, "Accept"), (RowAction::Edit, "Edit"), (RowAction::Reject, "Reject")]
    );
    assert_eq!(state_slug(&views[1]), "undoable");
    assert_eq!(state_slug(&views[2]), "unapproved");
    assert_eq!(state_slug(&views[0]), "active");

    // An accepted v2 row (approval written, no longer undoable) is just in force.
    let mut accepted = view("x", "D-x", json!({"source": USER_MESSAGE(), "ledgerVersion": 2, "approved": true, "weight": "approved"}));
    accepted.scope = mast_proto::directives::DirectiveScope::space_root();
    assert_eq!(state_slug(&accepted), "active");
    assert!(pending_ids(std::slice::from_ref(&accepted), None).is_empty());
    // v2 rows never auto-confirm.
    assert_eq!(earliest_confirm(&[v2_undoable("u")]), None);
}

#[test]
fn accept_all_leaves_a_legacy_rule_waiting_for_its_migration_choice() {
    let choice = |id: &str, extra: serde_json::Value| {
        let mut value = json!({"kind": "rule", "ledgerVersion": 2, "migrationChoice": true, "review": null, "source": AGENT()});
        for (key, entry) in extra.as_object().unwrap() {
            value[key.as_str()] = entry.clone();
        }
        view(id, &format!("D-{id}"), value)
    };
    let mut views = vec![
        v2_unapproved("n"),
        choice("w", json!({"approved": false, "weight": "unapproved"})),
        choice("k", json!({"approved": true, "weight": "approved", "source": USER_MESSAGE()})),
        proposed("q", 0),
    ];
    for view in &mut views {
        view.scope = mast_proto::directives::DirectiveScope::space_root();
    }
    assert_eq!(pending_ids(&views, None), ["n", "q"], "the waiting legacy rules are not Accept all's to answer");
    assert_eq!(user_only_ids(&views, None), Vec::<String>::new());
    // The chunk Accept all sends carries the rest and never an Approve for a
    // waiting legacy rule, so the engine applies it.
    let chunks = accept_chunks(&pending_ids(&views, None));
    assert_eq!(chunks.len(), 1);
    let sent: Vec<&str> = chunks[0].decisions.iter().map(|d| d.directive_id.as_str()).collect();
    assert_eq!(sent, ["n", "q"]);
    assert!(chunks[0].decisions.iter().all(|d| d.action == Action::Approve));
}
