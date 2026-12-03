//! Headless tests for the sticky Details tab: when it applies, where its chip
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

/// The right pane's three sticky chips in a row.
struct Strip {
    shell: Entity<Shell>,
}

impl Render for Strip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (details, item, team) = self.shell.update(cx, |shell, cx| {
            (shell.render_details_tab_chip(cx), shell.render_item_tab_chip(cx), shell.render_team_tab_chip(cx))
        });
        div().flex().flex_row().children(details).child(item).children(team)
    }
}

fn is_present(shell: &Entity<Shell>, vcx: &mut VisualTestContext) -> bool {
    shell.update(vcx, |shell, cx| shell.details_tab_present(cx))
}

#[gpui::test]
fn the_tab_is_present_for_a_role_chat_only(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    assert!(is_present(&shell, vcx));
    assert_eq!(shell.update(vcx, |shell, cx| shell.resolved_right_active(cx)), RightSurface::Picker);
}

#[gpui::test]
fn a_chat_that_holds_no_role_has_no_details_tab(cx: &mut TestAppContext) {
    // The role belongs to CHAT_API; the open chat holds none.
    let (shell, vcx) = mount(cx, CHAT_LOOSE_A, false, lead_of_api);
    assert!(!is_present(&shell, vcx));
    assert!(shell.update(vcx, |shell, cx| shell.ensure_details_tab(cx)).is_none());
    let combined = shell.update(vcx, |shell, cx| details_tab_ui::combine_role_with_item(shell.state.read(cx), CHAT_LOOSE_A, true));
    assert!(!combined, "a chat with no role is never combined");
}

/// A3's "Combine role chats with their item" setting drives the tab: with it
/// off the role chat keeps its own row, so it has no Details tab.
#[gpui::test]
fn the_combine_setting_off_removes_the_details_tab(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    assert!(is_present(&shell, vcx));
    shell.update(vcx, |shell, cx| {
        shell.settings.combine_role_with_item = false;
        cx.notify();
    });
    assert!(!is_present(&shell, vcx));
    assert!(shell.update(vcx, |shell, cx| shell.ensure_details_tab(cx)).is_none());
}

#[gpui::test]
fn the_strip_reads_details_chat_team_in_that_order(cx: &mut TestAppContext) {
    let (shell, _) = mount(cx, CHAT_API, false, lead_of_api);
    assert_eq!(chat_item_ui::item_tab_label(true), "Chat");
    assert_eq!(chat_item_ui::item_tab_label(false), "Item");
    let (_, vcx) = cx.add_window_view(move |_, _| Strip { shell });
    draw(vcx);
    let x = |vcx: &mut VisualTestContext, selector: &'static str| vcx.debug_bounds(selector).map(|b| b.origin.x);
    let (details, item) = (x(vcx, "right-surface-details-tab"), x(vcx, "right-surface-item-tab"));
    assert!(details.is_some() && item.is_some(), "both chips are drawn");
    assert!(details < item, "Details leads, then Chat");
}

#[gpui::test]
fn the_glyph_opens_the_side_panel_on_the_details_tab(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| shell.open_details_tab(cx));
    shell.update(vcx, |shell, cx| {
        assert_eq!(shell.resolved_right_active(cx), RightSurface::Details);
        let key = shell.panel_key(cx);
        assert!(shell.panels.get(&key).changes_open, "the pane is open");
    });
}

#[gpui::test]
fn a_fresh_pane_opens_on_details(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| shell.set_surfaces_open(true, cx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Details));
}

#[gpui::test]
fn a_stored_details_pick_converges_when_the_tab_goes_away(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| shell.open_details_tab(cx));
    assert!(shell.update(vcx, |shell, cx| shell.ensure_details_tab(cx)).is_some());
    // The role goes away; the stored pick stays Details.
    shell.update(vcx, |shell, cx| {
        let state = shell.state.clone();
        state.update(cx, |state, _| state.set_work_outline_for_test(crate::work_outline::store::fixture_snapshot("s1")));
    });
    shell.update(vcx, |shell, cx| {
        assert!(!shell.details_tab_present(cx));
        assert_ne!(shell.resolved_right_active(cx), RightSurface::Details, "a hidden surface never renders");
        assert!(shell.ensure_details_tab(cx).is_none());
        assert!(shell.details_tab.is_none(), "the tab's Details entity is dropped");
    });
    assert!(!has(vcx, "details-tab"));
}

/// An unsaved instruction in the tab's Details.
fn dirty_the_draft(shell: &Entity<Shell>, vcx: &mut VisualTestContext) {
    shell.update(vcx, |shell, cx| {
        shell.open_details_tab(cx);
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
    let held = shell.update(vcx, |shell, cx| shell.guard_leaving_details(RightSurface::Item, cx));
    assert!(held, "the move waits for the answer");
    vcx.run_until_parked();
    assert!(has_confirm(&shell, vcx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Details));
    // Keep Editing: stays, and nothing else is asked.
    answer(&shell, vcx, false);
    assert!(!has_confirm(&shell, vcx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Details));
    // Try again and Discard: the move goes ahead, the draft is gone.
    shell.update(vcx, |shell, cx| shell.set_right_active(RightSurface::Item, cx));
    vcx.run_until_parked();
    answer(&shell, vcx, true);
    assert!(!has_confirm(&shell, vcx), "one question per attempt");
    shell.update(vcx, |shell, cx| {
        assert_eq!(shell.resolved_right_active(cx), RightSurface::Item);
        let details = shell.ensure_details_tab(cx);
        assert!(details.is_some_and(|d| !d.read(cx).has_unsaved_draft(cx)), "the draft is discarded");
    });
}

#[gpui::test]
fn a_clean_tab_lets_go_without_asking(cx: &mut TestAppContext) {
    let (shell, vcx) = mount(cx, CHAT_API, false, lead_of_api);
    shell.update(vcx, |shell, cx| shell.open_details_tab(cx));
    shell.update(vcx, |shell, cx| shell.set_right_active(RightSurface::Item, cx));
    vcx.run_until_parked();
    assert!(!has_confirm(&shell, vcx));
    shell.update(vcx, |shell, cx| assert_eq!(shell.resolved_right_active(cx), RightSurface::Item));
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
    let held = shell.update(vcx, |shell, cx| shell.guard_leaving_details(RightSurface::Item, cx));
    assert!(!held, "nothing is left to lose");
    vcx.run_until_parked();
    assert!(!has_confirm(&shell, vcx));
}
