use std::sync::Arc;

use super::*;
use crate::work_outline::WorkOutlineActions;
use crate::work_outline::command::WorkOutlineCommand;
use crate::work_outline::store::WorkOutlineSnapshot;
use crate::work_outline::store::fixture_ids::*;

fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(x), px(y)), gpui::size(px(w), px(h)))
}

#[test]
fn placement_sits_beside_the_row_when_it_fits() {
    let row = bounds(240.0, 300.0, 360.0, 28.0);
    let placement = placement(Some(row), gpui::size(px(1400.0), px(900.0)));
    assert_eq!(
        placement,
        Placement::Beside {
            origin: point(px(612.0), px(286.0)),
            connector: point(px(600.0), px(314.0)),
            upward: false,
        }
    );
    // In the lower half it grows up from the row, keeping the connector on it.
    let row = bounds(240.0, 700.0, 360.0, 28.0);
    assert_eq!(
        super::placement(Some(row), gpui::size(px(1400.0), px(900.0))),
        Placement::Beside {
            origin: point(px(612.0), px(742.0)),
            connector: point(px(600.0), px(714.0)),
            upward: true,
        }
    );
}

#[test]
fn placement_drops_below_a_wide_row_and_floats_without_one() {
    let viewport = gpui::size(px(1000.0), px(800.0));
    let row = bounds(240.0, 300.0, 700.0, 28.0);
    assert_eq!(placement(Some(row), viewport), Placement::Below { origin: point(px(264.0), px(334.0)) });
    // Never past the window's right edge.
    let row = bounds(700.0, 300.0, 290.0, 28.0);
    assert_eq!(placement(Some(row), viewport).origin().x, px(572.0));
    assert_eq!(placement(None, viewport), Placement::Floating { origin: point(px(290.0), px(72.0)) });
}

/// The fixture with Launch v2 as a project run by a live Manager.
fn managed_fixture() -> WorkOutlineSnapshot {
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().is_project = true;
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, LAUNCH),
        role: mast_proto::StandingRoleKind::Manager,
        scope_item_id: LAUNCH.into(),
        current_chat_id: Some(CHAT_API.into()),
        chain: vec![CHAT_API.into()],
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    snapshot
}

fn popover_shell<'a>(
    cx: &'a mut gpui::TestAppContext,
    dir: &std::path::Path,
    snapshot: WorkOutlineSnapshot,
) -> (Entity<Shell>, &'a mut gpui::VisualTestContext) {
    let settings_dir = dir.join("settings");
    cx.update(|cx| {
        gpui_base::init(cx);
        cx.set_global(Theme::default());
        crate::app_menus::init(cx);
        let mut ui_settings = settings::UiSettings::default();
        ui_settings.combine_role_with_item = false;
        settings::init(ui_settings, &settings_dir, cx);
        crate::history::init(Default::default(), Default::default(), Default::default(), Default::default(), cx);
    });
    let data_dir = dir.to_path_buf();
    let (shell, cx) = cx.add_window_view(move |_, cx| {
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, _| {
            state.connection = crate::state::ConnectionStatus::Ready;
            state.workspace_scope = Some(WorkspaceScope::Local);
            state.auth = Some(mast_proto::AuthState::SignedOut);
        });
        Shell::new(
            state,
            EngineBootConfig {
                data_dir: data_dir.clone(),
                ipc_port: 0,
                edge_url: "http://127.0.0.1:1".into(),
                edge_token: None,
                org_id: None,
                workos_client_id: None,
                default_harness: mast_proto::HarnessId::Mock,
            },
            cx,
        )
    });
    let actions = WorkOutlineActions::scripted(Arc::new(|_, _| Ok(serde_json::json!({}))));
    shell.update(cx, |shell, cx| {
        shell.state.update(cx, |state, cx| {
            state.spaces = vec![
                serde_json::from_value(serde_json::json!({
                    "id": "s1", "deviceId": "d", "path": "/work/alpha",
                    "createdAt": "2026-01-01T00:00:00Z"
                }))
                .unwrap(),
            ];
            state.chats = [CHAT_API, CHAT_AUTH, CHAT_UI]
                .iter()
                .map(|id| {
                    serde_json::from_value(serde_json::json!({
                        "id": id, "deviceId": "d", "archived": false,
                        "createdAt": "2026-01-01T00:00:00Z", "spaceId": "s1",
                        "title": format!("Chat {id}"),
                    }))
                    .unwrap()
                })
                .collect();
            state.set_work_outline_visible(vec!["s1".into()]);
            assert!(state.apply_work_outline_frame("s1", snapshot));
            state.work_outline_actions_override = Some(actions);
            cx.notify();
        })
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.run_work_outline_command(WorkOutlineCommand::OpenOutline, window, cx)
    });
    redraw(cx);
    (shell, cx)
}

fn redraw(cx: &mut gpui::VisualTestContext) {
    for _ in 0..2 {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        cx.run_until_parked();
    }
}

fn row_bounds(cx: &mut gpui::VisualTestContext, item_id: &str) -> Bounds<Pixels> {
    let id: &'static str = format!("outline-row-{}", row_key::item("s1", item_id)).leak();
    for _ in 0..10 {
        if let Some(bounds) = cx.debug_bounds(id) {
            return bounds;
        }
        redraw(cx);
    }
    panic!("row {item_id} is shown")
}

fn open(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, item_id: &str, choice: RoleChoice) {
    shell.update(cx, |shell, cx| shell.open_set_role("s1", item_id, choice, cx));
    redraw(cx);
}

fn is_open(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) -> bool {
    shell.read_with(cx, |shell, _| matches!(shell.work_outline_modal, Some(WorkOutlineModal::SetRole(_))))
}

fn click(cx: &mut gpui::VisualTestContext, id: &'static str) {
    let target = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} is shown"));
    cx.simulate_click(target.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    redraw(cx);
}

/// SR-C-1: the popover sits beside the item's row (no scrim), joined to it by
/// the connector, and its top lines up with the row.
#[gpui::test]
fn set_role_popover_anchors_to_row(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (shell, cx) = popover_shell(cx, dir.path(), managed_fixture());
    let row = row_bounds(cx, UI);
    open(&shell, cx, UI, RoleChoice::Lead);
    let popover = cx.debug_bounds("set-role-popover").expect("the popover renders");
    assert!(cx.debug_bounds("set-role-dialog").is_some());
    assert!(
        (popover.left() >= row.right() && popover.top() <= row.top() && popover.bottom() >= row.bottom())
            || popover.top() >= row.bottom(),
        "popover {popover:?} anchors to row {row:?}"
    );
    if popover.left() >= row.right() {
        let connector = cx.debug_bounds("set-role-connector").expect("the connector renders");
        assert!(connector.top() >= row.top() && connector.bottom() <= row.bottom());
        assert!(connector.top() >= popover.top() && connector.bottom() <= popover.bottom(), "the connector meets the card");
    }
    // Both role cards, the chain, the meter; Start is live for a Lead here.
    for id in [
        "set-role-card-lead",
        "set-role-card-coordinator",
        "set-role-card-reviewer",
        "set-role-card-verifier",
        "set-role-chain",
        "set-role-packet",
        "set-role-submit",
    ] {
        assert!(cx.debug_bounds(id).is_some(), "{id} renders");
    }
    assert!(cx.debug_bounds("set-role-refusal").is_none());
}

/// SR-C-1: Esc and a click outside the card dismiss it; a click inside does not.
#[gpui::test]
fn set_role_popover_dismisses_on_escape_and_outside_click(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (shell, cx) = popover_shell(cx, dir.path(), managed_fixture());
    open(&shell, cx, UI, RoleChoice::Lead);
    assert!(is_open(&shell, cx));
    cx.simulate_keystrokes("escape");
    redraw(cx);
    assert!(!is_open(&shell, cx), "Esc dismisses");

    open(&shell, cx, UI, RoleChoice::Lead);
    click(cx, "set-role-card-coordinator");
    assert!(is_open(&shell, cx), "a click inside keeps it open");
    let popover = cx.debug_bounds("set-role-popover").unwrap();
    let outside = point(popover.left() - px(40.0), popover.bottom() + px(40.0));
    cx.simulate_mouse_down(outside, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.run_until_parked();
    redraw(cx);
    assert!(!is_open(&shell, cx), "an outside click dismisses");
}

/// Only Set role drops the scrim: other outline modals still sit on one, so a
/// click on a row behind them neither selects it nor closes the modal.
#[gpui::test]
fn other_outline_modals_keep_the_scrim(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (shell, cx) = popover_shell(cx, dir.path(), managed_fixture());
    let row = row_bounds(cx, UI);
    let selected = |shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext| {
        shell.read_with(cx, |shell, cx| {
            let outline = shell.overview_page.as_ref().unwrap().read(cx).outline_entity();
            outline.read(cx).selected_key().map(str::to_owned)
        })
    };
    let before = selected(&shell, cx);
    assert_ne!(before.as_deref(), Some(row_key::item("s1", UI).as_str()));
    shell.update_in(cx, |shell, window, cx| {
        shell.open_create_work_item(Some("s1".into()), None, window, cx)
    });
    redraw(cx);
    assert!(cx.debug_bounds("create-work-item-dialog").is_some());
    cx.simulate_click(row.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    redraw(cx);
    let still_open =
        shell.read_with(cx, |shell, _| matches!(shell.work_outline_modal, Some(WorkOutlineModal::CreateItem(_))));
    assert!(still_open, "the scrim keeps the Create item modal open");
    assert_eq!(selected(&shell, cx), before, "the scrim swallows the row click");
    // Control: with no modal the same click selects the row.
    shell.update_in(cx, |shell, window, cx| shell.cancel_work_outline_modal(window, cx));
    redraw(cx);
    cx.simulate_click(row.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    redraw(cx);
    assert_eq!(selected(&shell, cx).as_deref(), Some(row_key::item("s1", UI).as_str()));
}

/// Arrow keys move between the role cards; Enter starts the picked role.
#[gpui::test]
fn set_role_popover_keys_switch_roles_and_enter_starts(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (shell, cx) = popover_shell(cx, dir.path(), managed_fixture());
    open(&shell, cx, UI, RoleChoice::Lead);
    let choice = |shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext| {
        shell.read_with(cx, |shell, _| match &shell.work_outline_modal {
            Some(WorkOutlineModal::SetRole(dialog)) => Some(dialog.choice),
            _ => None,
        })
    };
    assert_eq!(choice(&shell, cx), Some(RoleChoice::Lead));
    cx.simulate_keystrokes("right");
    redraw(cx);
    assert_eq!(choice(&shell, cx), Some(RoleChoice::Coordinator));
    cx.simulate_keystrokes("left");
    redraw(cx);
    assert_eq!(choice(&shell, cx), Some(RoleChoice::Lead));
    cx.simulate_keystrokes("enter");
    redraw(cx);
    shell.read_with(cx, |shell, _| {
        let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
            panic!("Enter hands over to Start Chat");
        };
        assert_eq!(dialog.standing_role, Some(mast_proto::StandingRoleKind::Lead));
    });
}

/// SR-C-3: under a Coordinator, a role is refused inline: the reason shows in
/// the popover and Start stays inert.
#[gpui::test]
fn set_role_popover_shows_an_engine_refusal_inline(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = managed_fixture();
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Coordinator, API),
        role: mast_proto::StandingRoleKind::Coordinator,
        scope_item_id: API.into(),
        // A holder among the Space's chats: one that is gone is not live.
        current_chat_id: Some(CHAT_UI.into()),
        chain: vec![CHAT_API.into(), CHAT_UI.into()],
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    // A live child under the Coordinator's item.
    snapshot.items.iter_mut().find(|item| item.id == API_AUTH).unwrap().status = mast_proto::WorkItemStatus::Active;
    let (shell, cx) = popover_shell(cx, dir.path(), snapshot);
    open(&shell, cx, API_AUTH, RoleChoice::Lead);
    assert!(is_open(&shell, cx));
    assert!(cx.debug_bounds("set-role-refusal").is_some(), "the refusal shows inline");
    click(cx, "set-role-submit");
    assert!(is_open(&shell, cx), "Start does nothing while refused");
}

fn check_role(kind: mast_proto::StandingRoleKind, item: &str, chat: &str) -> mast_proto::StandingRole {
    mast_proto::StandingRole {
        id: mast_proto::standing_role_id(kind, item),
        role: kind,
        scope_item_id: item.into(),
        current_chat_id: Some(chat.into()),
        chain: vec![chat.into()],
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    }
}

/// SR-C-4: a Reviewer is set from its card and starts under the item's
/// nearest role.
#[gpui::test]
fn set_role_popover_sets_a_reviewer(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (shell, cx) = popover_shell(cx, dir.path(), managed_fixture());
    open(&shell, cx, UI, RoleChoice::Lead);
    // Down moves a row: from Lead to Reviewer; Right then Verifier.
    cx.simulate_keystrokes("down");
    redraw(cx);
    let choice = |shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext| {
        shell.read_with(cx, |shell, _| match &shell.work_outline_modal {
            Some(WorkOutlineModal::SetRole(dialog)) => Some(dialog.choice),
            _ => None,
        })
    };
    assert_eq!(choice(&shell, cx), Some(RoleChoice::Reviewer));
    cx.simulate_keystrokes("right");
    redraw(cx);
    assert_eq!(choice(&shell, cx), Some(RoleChoice::Verifier));
    click(cx, "set-role-card-reviewer");
    assert!(cx.debug_bounds("set-role-refusal").is_none());
    click(cx, "set-role-submit");
    shell.read_with(cx, |shell, _| {
        let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
            panic!("Start hands over to Start Chat");
        };
        assert_eq!(dialog.standing_role, Some(mast_proto::StandingRoleKind::Reviewer));
    });
}

/// SR-C-4: an item holds one Reviewer; a second is refused inline.
#[gpui::test]
fn set_role_popover_refuses_a_second_reviewer(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = managed_fixture();
    snapshot.standing_roles.push(check_role(mast_proto::StandingRoleKind::Reviewer, UI, CHAT_UI));
    let (shell, cx) = popover_shell(cx, dir.path(), snapshot);
    open(&shell, cx, UI, RoleChoice::Reviewer);
    let choice = |shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext| {
        shell.read_with(cx, |shell, _| match &shell.work_outline_modal {
            Some(WorkOutlineModal::SetRole(dialog)) => Some(dialog.choice),
            _ => None,
        })
    };
    // It opens on the free check role, the Verifier, never on an item role.
    assert_eq!(choice(&shell, cx), Some(RoleChoice::Verifier));
    assert!(cx.debug_bounds("set-role-refusal").is_none(), "a Verifier is still free");
    click(cx, "set-role-card-reviewer");
    assert!(cx.debug_bounds("set-role-refusal").is_some(), "the second Reviewer is refused inline");
    click(cx, "set-role-submit");
    assert!(is_open(&shell, cx), "Start does nothing while refused");
}
