//! Headless tests for the sticky Item tab: when it applies, where its chip
//! sits, how the glyph opens it, and what leaving it with an unsaved edit does.
use gpui::{Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, div};
use mast_proto::{StandingRole, StandingRoleKind, StandingRoleState};

use super::chat_item_tests::{draw, has, mount};
use super::work_outline_ui::WorkOutlineModal;
use super::*;
use crate::work_outline::store::fixture_ids::*;

fn lead_of_api(snapshot: &mut mast_proto::WorkOutlineSnapshot) {
    snapshot.standing_roles.push(StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Lead, API),
        role: StandingRoleKind::Lead,
        scope_item_id: API.into(),
        current_chat_id: Some(CHAT_API.into()),
        chain: vec![CHAT_API.into()],
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
}

/// The right pane's sticky chips in a row.
struct Strip {
    shell: Entity<Shell>,
}

impl Render for Strip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (item, team) = self.shell.update(cx, |shell, cx| (shell.render_item_tab_chip(cx), shell.render_team_tab_chip(cx)));
        div().flex().flex_row().children(item).children(team)
    }
}

fn is_present(shell: &Entity<Shell>, vcx: &mut VisualTestContext) -> bool {
    shell.update(vcx, |shell, cx| shell.item_tab_present(cx))
}

#[gpui::test]
fn the_tab_is_present_for_a_role_chat_and_a_worker_chat(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    assert!(is_present(&shell, vcx));
    assert_eq!(shell.update(vcx, |shell, cx| shell.resolved_right_active(cx)), RightSurface::Picker);
    // CHAT_UI holds no role but works on w-ui.
    let (shell, vcx) = mount(cx, CHAT_UI, false, lead_of_api);
    assert!(is_present(&shell, vcx));
    assert_eq!(
        shell.update(vcx, |shell, cx| shell.details_tab_target(cx)),
        Some(("s1".to_owned(), UI.to_owned()))
    );
}

#[gpui::test]
fn a_chat_without_an_item_has_no_item_tab(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_LOOSE_A, false, lead_of_api);
    assert!(!is_present(&shell, vcx));
    assert!(shell.update(vcx, |shell, cx| shell.ensure_details_tab(cx)).is_none());
}

/// The combine setting shapes the Outline's rows only: the Item tab stays.
#[gpui::test]
fn the_combine_setting_off_keeps_the_item_tab(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| {
        shell.settings.combine_role_with_item = false;
        cx.notify();
    });
    assert!(is_present(&shell, vcx));
}

#[gpui::test]
fn the_strip_has_only_item_then_tracker(cx: &mut TestAppContext) {
    let (shell, _) = mount(cx, CHAT_API, false, lead_of_api);
    let (_, vcx) = cx.add_window_view(move |_, _| Strip { shell });
    draw(vcx);
    assert!(has(vcx, "right-surface-item-tab"));
    assert!(!has(vcx, "right-surface-details-tab"), "no separate Chat/Details tab");
}

#[gpui::test]
fn the_glyph_opens_the_side_panel_on_the_item_tab(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| shell.open_item_tab(cx));
    shell.update(vcx, |shell, cx| {
        assert_eq!(shell.resolved_right_active(cx), RightSurface::Item);
        let key = shell.panel_key(cx);
        assert!(shell.panels.get(&key).changes_open, "the pane is open");
    });
}

#[gpui::test]
fn a_fresh_pane_opens_on_item(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| shell.set_surfaces_open(true, cx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Item));
}

#[gpui::test]
fn a_stored_item_pick_converges_when_the_tab_goes_away(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_LOOSE_A, false, |_| {});
    // A loose chat has no item: a stored Item pick never renders.
    shell.update(vcx, |shell, cx| {
        shell.set_right_active(RightSurface::Item, cx);
        assert!(!shell.item_tab_present(cx));
        assert_ne!(shell.resolved_right_active(cx), RightSurface::Item, "a hidden surface never renders");
        assert!(shell.ensure_details_tab(cx).is_none());
        assert!(shell.details_tab.is_none(), "the tab's Details entity is dropped");
    });
    assert!(!has(vcx, "details-tab"));
}

/// An unsaved instruction in the tab's Details.
fn dirty_the_draft(shell: &Entity<Shell>, vcx: &mut VisualTestContext) {
    shell.update(vcx, |shell, cx| {
        shell.open_item_tab(cx);
        let details = shell.ensure_details_tab(cx).expect("tab applies");
        details.update(cx, |details, cx| details.start_dirty_instruction("unsaved", cx));
    });
}

fn has_confirm(shell: &Entity<Shell>, vcx: &mut VisualTestContext) -> bool {
    shell.update(vcx, |shell, _| matches!(shell.work_outline_modal, Some(WorkOutlineModal::Confirm(_))))
}

fn answer(shell: &Entity<Shell>, vcx: &mut VisualTestContext, accept: bool) {
    let modal = shell.update(vcx, |shell, _| shell.work_outline_modal.take()).expect("a question is open");
    vcx.update(|window, cx| work_outline_ui::deliver_decision(modal, accept, window, cx));
    vcx.run_until_parked();
}

#[gpui::test]
fn leaving_the_tab_with_an_unsaved_edit_asks_once(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    dirty_the_draft(&shell, vcx);
    let held = shell.update(vcx, |shell, cx| shell.guard_leaving_details(RightSurface::Team, cx));
    assert!(held, "the move waits for the answer");
    vcx.run_until_parked();
    assert!(has_confirm(&shell, vcx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Item));
    // Keep Editing: stays, and nothing else is asked.
    answer(&shell, vcx, false);
    assert!(!has_confirm(&shell, vcx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Item));
    // Try again and Discard: the move goes ahead, the draft is gone.
    shell.update(vcx, |shell, cx| shell.set_right_active(RightSurface::Team, cx));
    vcx.run_until_parked();
    answer(&shell, vcx, true);
    assert!(!has_confirm(&shell, vcx), "one question per attempt");
    shell.update(vcx, |shell, cx| {
        assert_eq!(shell.resolved_right_active(cx), RightSurface::Team);
        let details = shell.ensure_details_tab(cx);
        assert!(details.is_some_and(|d| !d.read(cx).has_unsaved_draft(cx)), "the draft is discarded");
    });
}

#[gpui::test]
fn a_clean_tab_lets_go_without_asking(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| shell.open_item_tab(cx));
    shell.update(vcx, |shell, cx| shell.set_right_active(RightSurface::Team, cx));
    vcx.run_until_parked();
    assert!(!has_confirm(&shell, vcx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Team));
}

#[gpui::test]
fn switching_chats_with_an_unsaved_edit_asks_and_keeps_the_chat_until_discard(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, |snapshot| {
        lead_of_api(snapshot);
    });
    dirty_the_draft(&shell, vcx);
    let state = shell.read_with(vcx, |shell, _| shell.state.clone());
    state.update(vcx, |state, cx| state.select_chat(Some(CHAT_UI.into()), cx));
    vcx.run_until_parked();
    assert!(has_confirm(&shell, vcx), "the switch asks first");
    assert_eq!(state.read_with(vcx, |state, _| state.selected_chat.clone()).as_deref(), Some(CHAT_API), "the draft's chat stays selected");
    answer(&shell, vcx, true);
    assert_eq!(state.read_with(vcx, |state, _| state.selected_chat.clone()).as_deref(), Some(CHAT_UI), "Discard goes ahead with the switch");
}

#[gpui::test]
fn a_programmatic_move_to_nowhere_does_not_ask(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    dirty_the_draft(&shell, vcx);
    for target in ["", "no-such-chat"] {
        let held = shell.update(vcx, |shell, cx| shell.guard_switching_chat(target, cx));
        assert!(!held, "{target:?} is not a chat to switch to");
    }
    vcx.run_until_parked();
    assert!(!has_confirm(&shell, vcx));
}

#[gpui::test]
fn a_draft_cancelled_elsewhere_while_the_tab_is_hidden_does_not_ask(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    dirty_the_draft(&shell, vcx);
    let state = shell.read_with(vcx, |shell, _| shell.state.clone());
    // The Overview page cancels the draft; the hidden tab never redrew.
    state.update(vcx, |state, _| state.clear_instruction_draft("s1", API));
    let held = shell.update(vcx, |shell, cx| shell.guard_leaving_details(RightSurface::Team, cx));
    assert!(!held, "nothing is left to lose");
    vcx.run_until_parked();
    assert!(!has_confirm(&shell, vcx));
}
