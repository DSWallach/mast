use std::sync::Arc;

use gpui::AppContext;
use mast_proto::{StandingRole, StandingRoleKind, StandingRoleState};

use super::*;
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};

fn role(kind: StandingRoleKind, scope: &str, chat: Option<&str>) -> StandingRole {
    StandingRole {
        id: mast_proto::standing_role_id(kind, scope),
        role: kind,
        scope_item_id: scope.into(),
        current_chat_id: chat.map(str::to_owned),
        chain: chat.map(str::to_owned).into_iter().collect(),
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    }
}

#[test]
fn the_tab_orders_its_sections_as_the_plan_does() {
    assert_eq!(
        TAB_SECTION_ORDER,
        ["title-status", "required-actions", "artifacts", "description", "instructions", "children", "references", "coordination"]
    );
}

#[test]
fn the_role_tree_nests_project_then_item_then_sub_roles() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![
        role(StandingRoleKind::Lead, API_AUTH, Some("c2")),
        role(StandingRoleKind::Manager, API, Some("c1")),
    ];
    let rows = super::super::swarm_section::role_tree_rows(&snapshot, API, &[]);
    let shape: Vec<_> = rows.iter().map(|row| (row.depth, row.kind)).collect();
    assert_eq!(shape, [(0, StandingRoleKind::Manager), (1, StandingRoleKind::Lead)]);
    assert_eq!(rows[1].chat_id.as_deref(), Some("c2"));
}

#[test]
fn an_item_under_a_project_role_lists_the_ancestor_role_first() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![
        role(StandingRoleKind::Manager, API, Some("c1")),
        role(StandingRoleKind::Lead, API_AUTH, Some("c2")),
    ];
    let rows = super::super::swarm_section::role_tree_rows(&snapshot, API_AUTH, &[]);
    let shape: Vec<_> = rows.iter().map(|row| (row.depth, row.kind)).collect();
    assert_eq!(shape, [(0, StandingRoleKind::Manager), (1, StandingRoleKind::Lead)]);
}

#[test]
fn only_a_lead_carries_a_digest() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![
        role(StandingRoleKind::Manager, API, Some("c1")),
        role(StandingRoleKind::Lead, API, Some("c2")),
    ];
    let digest = mast_proto::LeadDigest::from_report(API, "c2", "Done: the parser.");
    let rows = super::super::swarm_section::role_tree_rows(&snapshot, API, &[digest]);
    assert_eq!(rows[0].kind, StandingRoleKind::Manager);
    assert!(rows[0].summary.is_empty(), "a Manager has no digest");
    assert!(!rows[1].summary.is_empty(), "the Lead's digest shows");
}

#[test]
fn no_roles_means_no_tree() {
    let snapshot = fixture_snapshot("s");
    assert!(super::super::swarm_section::role_tree_rows(&snapshot, API, &[]).is_empty());
}

fn surface(
    state: &gpui::Entity<AppState>,
    embedded: bool,
    cx: &mut gpui::TestAppContext,
) -> gpui::Entity<WorkItemDetails> {
    let state = state.clone();
    cx.new(|cx| {
        let mut details = if embedded {
            WorkItemDetails::new_embedded(state, gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), "chat-1".into(), cx)
        } else {
            WorkItemDetails::new(state, gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), cx)
        };
        details.set_data(Some(Arc::new(fixture_snapshot("space-1"))), Arc::default());
        details
    })
}

#[gpui::test]
fn an_instruction_draft_typed_in_the_tab_shows_in_the_overview_page(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    let tab = surface(&state, true, cx);
    let page = surface(&state, false, cx);
    tab.update(cx, |tab, cx| {
        tab.instruction_draft = Some(InstructionDraft { instruction_id: None, original: String::new(), op: Default::default() });
        tab.set_instruction_text("ship it", cx);
        tab.sync_shared_draft(cx);
    });
    page.update(cx, |page, cx| {
        assert!(page.instruction_draft.is_none());
        page.sync_shared_draft(cx);
        assert!(page.instruction_draft.is_some(), "the page adopts the tab's draft");
        assert_eq!(page.editor("instruction").0.read(cx).text(), "ship it");
        assert!(page.instruction_draft_dirty(cx));
        page.set_instruction_text("ship it now", cx);
        page.sync_shared_draft(cx);
    });
    tab.update(cx, |tab, cx| {
        tab.sync_shared_draft(cx);
        assert_eq!(tab.editor("instruction").0.read(cx).text(), "ship it now");
    });
}

#[gpui::test]
fn cancelling_the_draft_in_one_surface_ends_it_in_both(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    let tab = surface(&state, true, cx);
    let page = surface(&state, false, cx);
    tab.update(cx, |tab, cx| {
        tab.instruction_draft = Some(InstructionDraft { instruction_id: None, original: String::new(), op: Default::default() });
        tab.set_instruction_text("draft", cx);
        tab.sync_shared_draft(cx);
    });
    page.update(cx, |page, cx| page.sync_shared_draft(cx));
    page.update(cx, |page, cx| page.cancel_instruction(cx));
    assert!(state.read_with(cx, |state, _| state.instruction_draft("space-1", LAUNCH).is_none()));
    tab.update(cx, |tab, cx| {
        tab.sync_shared_draft(cx);
        assert!(tab.instruction_draft.is_none(), "the tab follows the page's cancel");
    });
}

#[gpui::test]
fn leaving_with_a_dirty_shared_draft_asks_once(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    let tab = surface(&state, true, cx);
    tab.update(cx, |tab, cx| {
        tab.instruction_draft = Some(InstructionDraft { instruction_id: None, original: String::new(), op: Default::default() });
        tab.set_instruction_text("unsaved", cx);
        tab.sync_shared_draft(cx);
        tab.confirm_discard(cx, |_| {});
        let request = tab.captured_confirm.take().expect("a dirty draft asks before leaving");
        assert_eq!((request.cancel_label.to_string(), request.confirm_label.to_string()), ("Keep Editing".to_string(), "Discard".to_string()));
        assert!(tab.captured_confirm.is_none(), "it asks exactly once");
        assert!(tab.instruction_draft.is_some(), "asking leaves the draft alone");
    });
}

/// The header strip uses the Role colours entry of the item's role, so it
/// repaints with the Outline row when a preset changes.
#[test]
fn the_header_strip_takes_the_items_role_colour() {
    use mast_theme::RoleColorKey;
    let mut snapshot = fixture_snapshot("s");
    snapshot.items.iter_mut().find(|item| item.id == API).unwrap().is_project = true;
    let key = |snapshot: &WorkOutlineSnapshot, id: &str| header_strip_key(snapshot, snapshot.item(id).unwrap(), None);
    assert_eq!(key(&snapshot, API_AUTH), None);
    snapshot.standing_roles = vec![role(StandingRoleKind::Manager, API, Some("c1"))];
    assert_eq!(key(&snapshot, API), Some(RoleColorKey::ProjectManager));
    snapshot.standing_roles.push(role(StandingRoleKind::Lead, API_AUTH, Some("c2")));
    assert_eq!(key(&snapshot, API_AUTH), Some(RoleColorKey::Lead));
    snapshot.standing_roles.pop();
    snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API_AUTH, Some("c3")));
    assert_eq!(key(&snapshot, API_AUTH), Some(RoleColorKey::Coordinator));

    // A project in Coordinator mode can hold a Manager and a Coordinator: the
    // strip takes the role of the chat the tab sits beside.
    snapshot.standing_roles.push(role(StandingRoleKind::Coordinator, API, Some("c4")));
    let api = snapshot.item(API).unwrap();
    assert_eq!(header_strip_key(&snapshot, api, Some("c4")), Some(RoleColorKey::Coordinator));
    assert_eq!(header_strip_key(&snapshot, api, Some("c1")), Some(RoleColorKey::ProjectManager));
}

fn surface_on(state: &gpui::Entity<AppState>, item: &str, cx: &mut gpui::TestAppContext) -> gpui::Entity<WorkItemDetails> {
    let (state, item) = (state.clone(), item.to_owned());
    cx.new(|cx| {
        let mut details =
            WorkItemDetails::new_embedded(state, gpui::WeakEntity::new_invalid(), "space-1".into(), item, "chat-1".into(), cx);
        details.set_data(Some(Arc::new(fixture_snapshot("space-1"))), Arc::default());
        details
    })
}

fn state_in(dir: &std::path::Path, cx: &mut gpui::TestAppContext) -> gpui::Entity<AppState> {
    let state = cx.new(|_| AppState::new());
    let dir = dir.to_path_buf();
    state.update(cx, |state, _| state.data_dir = Some(dir));
    state
}

/// Details C: what needs attention opens (open Required Actions, a blocked or
/// failing role, a due review, a child waiting on the user); the rest folds
/// to its one-line summary.
#[gpui::test]
fn details_accordion_opens_sections_needing_attention(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let tab = surface_on(&state, LAUNCH, cx);
    tab.update(cx, |tab, cx| {
        assert!(tab.tab_section_open("required-actions", true, cx), "open Required Actions open the section");
        assert!(!tab.tab_section_open("required-actions", false, cx), "none open: it folds");
        assert!(!tab.tab_section_open("description", false, cx), "a calm section folds");
        assert!(!tab.tab_section_open("coordination", false, cx));
        tab.tab_attention.insert("coordination");
        assert!(tab.tab_section_open("coordination", false, cx), "a blocked role opens Coordination");
        assert!(tab.tab_section_open("instructions", true, cx), "a draft holds Instructions open");
        tab.toggle_tab_section("instructions", true, cx);
        assert!(tab.tab_section_open("instructions", true, cx), "a draft cannot be folded away");
    });

    // The rules behind `tab_attention`.
    use super::super::role_tree_section::{RoleTreeNode, TreeRole};
    let mut snapshot = fixture_snapshot("space-1");
    let node = |role, state| RoleTreeNode {
        depth: 0,
        role,
        title: "t".into(),
        chat_id: None,
        state,
        summary: String::new(),
        blockers: 0,
        is_self: false,
    };
    // Start calm: no child waits on the user.
    for item in &mut snapshot.items {
        item.rollup.unresolved_user_action_count = 0;
        item.effective_status = mast_proto::WorkItemEffectiveStatus::Active;
    }
    let launch = snapshot.item(LAUNCH).unwrap().clone();
    assert!(tab_attention(&launch, &snapshot, &[node(TreeRole::Lead, "in progress")]).is_empty());
    assert!(tab_attention(&launch, &snapshot, &[node(TreeRole::Lead, "blocked")]).contains("coordination"));
    assert!(tab_attention(&launch, &snapshot, &[node(TreeRole::Coordinator, "failing")]).contains("coordination"));
    assert!(tab_attention(&launch, &snapshot, &[node(TreeRole::Reviewer, "working")]).contains("coordination"), "a review is due");
    assert!(tab_attention(&launch, &snapshot, &[node(TreeRole::Reviewer, "done")]).is_empty());
    let child = launch.child_ids.first().cloned().expect("the fixture project has children");
    snapshot.items.iter_mut().find(|item| item.id == child).unwrap().effective_status =
        mast_proto::WorkItemEffectiveStatus::UserActionRequired;
    assert!(tab_attention(&launch, &snapshot, &[]).contains("items"), "a child waiting on the user opens Items");
}

/// A fold or unfold sticks to the item: a fresh tab on the same item shows
/// it, another item keeps its own state, and folding a section while it
/// needs attention does not hide the next time it needs attention.
#[gpui::test]
fn details_accordion_toggle_persists_per_item(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let tab = surface_on(&state, LAUNCH, cx);
    tab.update(cx, |tab, cx| {
        tab.toggle_tab_section("description", false, cx);
        assert!(tab.tab_section_open("description", false, cx));
        tab.toggle_tab_section("required-actions", true, cx);
        assert!(!tab.tab_section_open("required-actions", true, cx), "the user can fold open requests");
    });

    let again = surface_on(&state, LAUNCH, cx);
    again.update(cx, |tab, cx| {
        assert!(tab.tab_section_open("description", false, cx), "the unfold survives a new tab");
        assert!(!tab.tab_section_open("required-actions", true, cx), "so does the fold");
        assert!(!tab.tab_section_open("required-actions", false, cx), "a fold made while calm is kept apart");
    });

    let other = surface_on(&state, API, cx);
    other.update(cx, |tab, cx| {
        assert!(!tab.tab_section_open("description", false, cx), "another item keeps its own state");
        assert!(tab.tab_section_open("required-actions", true, cx));
    });

    // A fold made during attention belongs to that episode: a later blocker
    // opens the section again.
    let tab = surface_on(&state, LAUNCH, cx);
    tab.update(cx, |tab, cx| {
        tab.tab_attention.insert("coordination");
        tab.tab_episode.insert("coordination", 1);
        tab.toggle_tab_section("coordination", false, cx);
        assert!(!tab.tab_section_open("coordination", false, cx), "the fold holds while the episode lasts");
        tab.tab_episode.insert("coordination", 2);
        assert!(tab.tab_section_open("coordination", false, cx), "a later blocker opens again");
    });

    // The overview page's own section state is untouched.
    let page = surface(&state, false, cx);
    page.update(cx, |page, cx| {
        let kind = page.detail_kind();
        assert_eq!(page.sections.choice(kind, "description"), None);
        let _ = cx;
    });
}

/// REQ-88: folding a section while it needs attention does not outlast that
/// attention, even when it ends while the tab shows another item or the app
/// restarts; the episode is the set of roles that need attention and why.
#[gpui::test]
fn a_fold_during_attention_does_not_outlast_it(cx: &mut gpui::TestAppContext) {
    use super::super::role_tree_section::{RoleTreeNode, TreeRole};
    let node = |chat: &str, state: &'static str| RoleTreeNode {
        depth: 1,
        role: TreeRole::Lead,
        title: "Lead".into(),
        chat_id: Some(chat.into()),
        state,
        summary: String::new(),
        blockers: 0,
        is_self: false,
    };
    let snapshot = fixture_snapshot("s");
    let launch = snapshot.item(LAUNCH).unwrap().clone();
    let first = tab_episodes(&launch, &snapshot, &[node("c-a", "blocked")])["coordination"];
    assert_eq!(first, tab_episodes(&launch, &snapshot, &[node("c-a", "blocked")])["coordination"], "stable across frames");
    assert_ne!(first, tab_episodes(&launch, &snapshot, &[node("c-b", "blocked")])["coordination"], "another role is a new episode");
    assert_ne!(first, tab_episodes(&launch, &snapshot, &[node("c-a", "failing")])["coordination"], "a new reason is too");
    assert_ne!(first, tab_episodes(&launch, &snapshot, &[node("c-a", "idle")])["coordination"], "calm is not the episode");

    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let tab = surface_on(&state, LAUNCH, cx);
    tab.update(cx, |tab, cx| {
        tab.tab_attention.insert("coordination");
        tab.tab_episode.insert("coordination", first);
        tab.toggle_tab_section("coordination", false, cx);
        assert!(!tab.tab_section_open("coordination", false, cx));
    });
    // The episode ends and a new one starts while nothing renders this item.
    let again = surface_on(&state, LAUNCH, cx);
    again.update(cx, |tab, cx| {
        tab.tab_attention.insert("coordination");
        tab.tab_episode.insert("coordination", first);
        assert!(!tab.tab_section_open("coordination", false, cx), "the same episode stays folded in a new tab");
        let next = tab_episodes(&launch, &snapshot, &[node("c-b", "blocked")])["coordination"];
        tab.tab_episode.insert("coordination", next);
        assert!(tab.tab_section_open("coordination", false, cx), "the next blocker opens");
        tab.tab_attention.clear();
        assert!(!tab.tab_section_open("coordination", false, cx), "calm, it keeps its own fold");
    });
}

/// Expand all and Collapse all on the tab set the tab's own sections and
/// leave the Overview page's folds alone, and the page's buttons leave the
/// tab alone; a reveal opens a tab section for the session only.
#[gpui::test]
fn tab_expand_collapse_and_reveal_use_the_tabs_own_keys(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let page = |cx: &mut gpui::TestAppContext| {
        let state = state.clone();
        cx.new(|cx| {
            let mut details = WorkItemDetails::new(state, gpui::WeakEntity::new_invalid(), "space-1".into(), API.into(), cx);
            details.set_data(Some(Arc::new(fixture_snapshot("space-1"))), Arc::default());
            details
        })
    };
    let tab = surface_on(&state, API, cx);
    tab.update(cx, |tab, cx| {
        tab.set_all_sections_for_test(true, cx);
        for id in ["coordination", "description", "references"] {
            assert!(tab.tab_section_open(id, false, cx), "Expand all opens {id}");
        }
        tab.set_all_sections_for_test(false, cx);
        for id in ["coordination", "description", "references"] {
            assert!(!tab.tab_section_open(id, false, cx), "Collapse all folds {id}");
        }
        tab.reveal_section_for_test("description", cx);
        assert!(tab.tab_section_open("description", false, cx), "a reveal opens the tab section");
    });

    let overview = page(cx);
    overview.update(cx, |page, cx| {
        page.section_open("description", false, cx); // loads the section file
        let kind = page.detail_kind();
        for spec in crate::work_outline::section_state::registry(kind) {
            assert_eq!(page.sections.choice(kind, spec.id), None, "the tab left the page's {} alone", spec.id);
        }
        page.set_all_sections_for_test(true, cx);
    });

    let again = surface_on(&state, API, cx);
    again.update(cx, |tab, cx| {
        assert!(!tab.tab_section_open("description", false, cx), "the reveal was for the session; the page's Expand all is not the tab's");
        assert!(!tab.tab_section_open("references", false, cx));
    });
}

/// A section's folds from past attention episodes are dropped from the
/// section file once its inputs have loaded; a calm or still-loading section
/// is never pruned, so its fold survives until the data arrives.
#[gpui::test]
fn past_attention_episodes_are_pruned(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let snapshot = fixture_snapshot("space-1");
    let launch = snapshot.item(LAUNCH).unwrap().clone();
    let mut loading = launch.clone();
    loading.child_ids.push("not-loaded-yet".into());
    let tab = surface_on(&state, LAUNCH, cx);
    let key = |episode| tab_section_key(LAUNCH, "items", Some(episode));
    tab.update(cx, |tab, cx| {
        tab.tab_attention.insert("items");
        for episode in 1..=3 {
            tab.tab_episode.insert("items", episode);
            tab.toggle_tab_section("items", false, cx);
        }
        tab.toggle_tab_section("description", false, cx);
        tab.prune_tab_episodes(&loading, &snapshot, cx);
        assert_eq!(tab.sections.choice(DetailKind::Item, &key(1)), Some(false), "a child still loading: no prune");
        tab.prune_tab_episodes(&launch, &snapshot, cx);
    });
    let fresh = surface_on(&state, LAUNCH, cx);
    fresh.update(cx, |tab, cx| {
        assert!(tab.tab_section_open("description", false, cx), "loads the file; the calm unfold stays");
        assert_eq!(tab.sections.choice(DetailKind::Item, &key(1)), None, "a past episode is pruned");
        assert_eq!(tab.sections.choice(DetailKind::Item, &key(2)), None);
        assert_eq!(tab.sections.choice(DetailKind::Item, &key(3)), Some(false), "the current one stays");
        // Calm, but a child is still loading: the inputs are unknown.
        tab.prune_tab_episodes(&loading, &snapshot, cx);
        assert_eq!(tab.sections.choice(DetailKind::Item, &key(3)), Some(false), "never pruned against an unknown list");
        // Calm with every input loaded: the episode is over.
        tab.prune_tab_episodes(&launch, &snapshot, cx);
        assert_eq!(tab.sections.choice(DetailKind::Item, &key(3)), None, "calm again: its episode goes too");
    });
    let after = surface_on(&state, LAUNCH, cx);
    after.update(cx, |tab, cx| {
        assert!(tab.tab_section_open("description", false, cx));
        assert_eq!(tab.sections.choice(DetailKind::Item, &key(3)), None, "and the file forgets it");
    });
}

/// Blocked, folded, unblocked, then blocked again with the same episode
/// hash: the second block is a new episode, so the section opens again.
#[gpui::test]
fn a_section_blocked_again_with_the_same_hash_opens(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let snapshot = fixture_snapshot("space-1");
    let launch = snapshot.item(LAUNCH).unwrap().clone();
    let tab = surface_on(&state, LAUNCH, cx);
    tab.update(cx, |tab, cx| {
        let block = |tab: &mut WorkItemDetails| {
            tab.tab_attention.insert("items");
            tab.tab_episode.insert("items", 7);
        };
        block(tab);
        assert!(tab.tab_section_open("items", false, cx), "blocked: it opens");
        tab.toggle_tab_section("items", false, cx);
        assert!(!tab.tab_section_open("items", false, cx), "folded by hand");
        tab.prune_tab_episodes(&launch, &snapshot, cx);
        assert!(!tab.tab_section_open("items", false, cx), "the fold holds while the block lasts");

        tab.tab_attention.remove("items");
        tab.tab_episode.insert("items", 0);
        tab.prune_tab_episodes(&launch, &snapshot, cx);

        block(tab);
        assert!(tab.tab_section_open("items", false, cx), "blocked again with the same hash: it opens");
    });
}

/// A fold made while a request is open survives reopening the tab, and a
/// restart where the requests arrive after the first render.
#[gpui::test]
fn a_required_actions_fold_survives_a_fresh_tab(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let mut snapshot = fixture_snapshot("space-1");
    snapshot.user_action_requests =
        vec![crate::work_outline::required_actions::fixture::request("req-1", "space-1", LAUNCH, "", "Approve the plan?")];
    let snapshot = Arc::new(snapshot);
    let open_tab = |cx: &mut gpui::TestAppContext| {
        let (state, snapshot) = (state.clone(), snapshot.clone());
        cx.new(|cx| {
            let mut details =
                WorkItemDetails::new_embedded(state, gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), "chat-1".into(), cx);
            details.set_data(Some(snapshot), Arc::default());
            details
        })
    };
    let launch = snapshot.item(LAUNCH).unwrap().clone();

    let tab = open_tab(cx);
    tab.update(cx, |tab, cx| {
        tab.prepare_tab_attention(&launch, &snapshot, cx);
        assert_eq!(tab.required_actions.read(cx).rows().open.len(), 1, "the request is open");
        tab.toggle_tab_section("required-actions", true, cx);
        assert!(!tab.tab_section_open("required-actions", true, cx));
    });
    // Reopening the tab: a first render before any section draws.
    let fresh = open_tab(cx);
    fresh.update(cx, |tab, cx| {
        tab.prepare_tab_attention(&launch, &snapshot, cx);
        assert!(!tab.tab_section_open("required-actions", true, cx), "the fold holds while the request is open");
    });

    // A restart: the first render comes before the requests arrive, so the
    // Required Actions list is empty and nothing may be pruned against it.
    let early = Arc::new(fixture_snapshot("space-1"));
    let restarted = cx.new(|cx| {
        let mut details =
            WorkItemDetails::new_embedded(state.clone(), gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), "chat-1".into(), cx);
        details.set_data(Some(early.clone()), Arc::default());
        details
    });
    restarted.update(cx, |tab, cx| {
        tab.prepare_tab_attention(&launch, &early, cx);
        assert!(tab.required_actions.read(cx).rows().open.is_empty(), "the requests have not arrived");
        tab.set_data(Some(snapshot.clone()), Arc::default());
        tab.prepare_tab_attention(&launch, &snapshot, cx);
        assert_eq!(tab.required_actions.read(cx).rows().open.len(), 1, "now they have");
        assert!(!tab.tab_section_open("required-actions", true, cx), "the fold survives the late data");
    });
}

/// Required Actions is the tab's first section and Coordination its last;
/// at the bottom, a role in trouble still opens Coordination by default.
#[gpui::test]
fn coordination_at_the_bottom_still_opens_when_a_role_is_in_trouble(cx: &mut gpui::TestAppContext) {
    assert_eq!(TAB_SECTION_ORDER[1], "required-actions", "first under the header");
    assert_eq!(TAB_SECTION_ORDER.last(), Some(&"coordination"));
    assert_eq!(TAB_ACCORDION.first(), Some(&"required-actions"));
    assert_eq!(TAB_ACCORDION.last(), Some(&"coordination"));

    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let mut snapshot = fixture_snapshot("space-1");
    snapshot.standing_roles.retain(|role| role.scope_item_id != LAUNCH);
    snapshot.standing_roles.push(role(StandingRoleKind::Lead, LAUNCH, Some("chat-lead")));
    let snapshot = Arc::new(snapshot);
    let chats = Arc::new(vec![crate::work_outline::model::OutlineChat {
        id: "chat-lead".into(),
        space_id: Some("space-1".into()),
        parent_chat_id: None,
        title: "Lead".into(),
        status: mast_proto::ChatIndicator::Errored,
        archived: false,
        stale: false,
        branch: None,
        harness: None,
        pr_number: None,
        visible: true,
        activity: 0,
        tool_failures: None,
        launch_role: None,
    }]);
    let tab = cx.new(|cx| {
        let mut details =
            WorkItemDetails::new_embedded(state.clone(), gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), "chat-1".into(), cx);
        details.set_data(Some(snapshot.clone()), chats.clone());
        details
    });
    let launch = snapshot.item(LAUNCH).unwrap().clone();
    tab.update(cx, |tab, cx| {
        let nodes = tab.prepare_tab_attention(&launch, &snapshot, cx);
        assert!(nodes.iter().any(|node| node.state == "failing"), "the Lead's chat errored");
        assert!(tab.tab_section_open("coordination", false, cx), "Coordination opens by default");
        assert!(!tab.tab_section_open("description", false, cx), "a calm section still folds");
    });
}

/// The Space Manager's chat shows the Space root as its Details tab: the
/// role's header, Required Actions first, its built-in instructions (folded,
/// read-only) above the Space-root ones, every watched project counted as
/// Space settings counts them, and last (D-52) Coordination: the connector
/// tree with the Space Manager at its root and each project's role beneath.
#[gpui::test]
fn the_space_manager_tab_ends_with_its_role_tree(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_base::init(cx);
        cx.set_global(crate::theme::Theme::default());
    });
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path(), cx);
    let mut snapshot = fixture_snapshot("space-1");
    for item in &mut snapshot.items {
        item.is_project = item.id == API || item.id == LAUNCH;
    }
    snapshot.standing_roles.push(role(StandingRoleKind::SpaceManager, "space-1", Some("chat-sm")));
    snapshot.standing_roles.push(role(StandingRoleKind::Manager, LAUNCH, Some("chat-launch-manager")));
    let watching = crate::settings::space_manager::summary(&snapshot).watching;
    assert_eq!(watching, 2);
    let (tab, vcx) = cx.add_window_view({
        let state = state.clone();
        move |_, cx| {
            WorkItemDetails::new_embedded(
                state,
                gpui::WeakEntity::new_invalid(),
                "space-1".into(),
                SPACE_ROOT_ITEM_ID.into(),
                "chat-sm".into(),
                cx,
            )
        }
    });
    vcx.simulate_resize(gpui::size(gpui::px(420.0), gpui::px(4000.0)));
    tab.update(vcx, |tab, cx| {
        tab.set_data(Some(Arc::new(snapshot)), Arc::default());
        cx.notify();
    });
    let draw = |vcx: &mut gpui::VisualTestContext| {
        vcx.update(|window, cx| window.draw(cx).clear());
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear());
    };
    draw(vcx);
    let top = |vcx: &mut gpui::VisualTestContext, selector: &'static str| {
        vcx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn")).top()
    };
    assert!(vcx.debug_bounds("space-root-details").is_none(), "not the Space settings page");
    assert!(
        vcx.debug_bounds("resolve-merged-handoffs").is_none(),
        "the read-only Details leave the Space's handoff setting to Space settings"
    );
    let header = top(vcx, "space-manager-details-header");
    let built_in = top(vcx, "detail-section-space-manager-instructions-toggle");
    let instructions = top(vcx, "detail-section-instructions-toggle");
    let projects = top(vcx, "detail-section-space-manager-projects-toggle");
    let coordination = top(vcx, "detail-section-coordination-toggle");
    assert!(
        header < built_in && built_in < instructions && instructions < projects && projects < coordination,
        "header, built-in then Space-root instructions, projects, and Coordination last"
    );
    if let Some(actions) = vcx.debug_bounds("detail-section-required-actions-toggle") {
        assert!(header < actions.top() && actions.top() < built_in, "Required Actions first");
    }
    assert!(vcx.debug_bounds("space-manager-instructions-text").is_none(), "built-in instructions start folded");
    let at = vcx.debug_bounds("detail-section-space-manager-instructions-toggle").unwrap().center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    draw(vcx);
    assert!(vcx.debug_bounds("space-manager-instructions-text").is_some(), "they open read-only");
    let at = vcx.debug_bounds("detail-section-coordination-toggle").unwrap().center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    draw(vcx);
    let root = vcx.debug_bounds("details-role-node-space-manager-0").expect("the Space Manager is the root");
    let manager = vcx.debug_bounds("details-role-node-manager-1").expect("the project's Manager is beneath it");
    assert!(root.top() < manager.top() && root.left() < manager.left());
    assert!(vcx.debug_bounds("details-role-elbow-d1-1").is_some(), "a connector joins them");
    let summary = vcx.debug_bounds("detail-section-space-manager-projects-summary");
    assert!(summary.is_some(), "the folded section shows its count");
    let at = vcx.debug_bounds("detail-section-space-manager-projects-toggle").unwrap().center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    draw(vcx);
    assert!(vcx.debug_bounds(format!("space-manager-project-{API}").leak()).is_some());
    assert!(vcx.debug_bounds(format!("space-manager-project-{LAUNCH}").leak()).is_some());
}
