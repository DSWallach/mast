// Compact single-chat Outline rows: one row for an item with exactly one live
// Chat. Included from `overview.rs`'s test module so it shares its Overview
// fixtures.
use super::*;

use crate::work_outline::outline_view::OutlineView;
use crate::work_outline::outline_view::context_menu::MenuAction;

type Events = std::sync::Arc<std::sync::Mutex<Vec<OutlineEvent>>>;

/// A focused Outline over `snapshot` (compact rows on, as in the app) that
/// records the events it emits.
fn compact_overview<'a>(
    cx: &'a mut gpui::TestAppContext,
    dir: &std::path::Path,
    snapshot: WorkOutlineSnapshot,
) -> (
    Entity<Overview>,
    Entity<OutlineView>,
    OutlineCalls,
    Events,
    &'a mut gpui::VisualTestContext,
) {
    let (overview, calls, vcx) = instruction_overview(cx, dir, snapshot, reply_ok);
    vcx.update(|_, cx| cx.bind_keys(crate::work_outline::outline_view::key_bindings()));
    let outline = overview.read_with(vcx, |o, _| o.outline.clone());
    let events: Events = Default::default();
    let sink = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&outline, move |_, event: &OutlineEvent, _| {
            sink.lock().unwrap().push(event.clone())
        })
        .detach()
    });
    vcx.update(|window, cx| {
        let handle = gpui::Focusable::focus_handle(outline.read(cx), cx);
        window.focus(&handle, cx);
    });
    draw(vcx);
    (overview, outline, calls, events, vcx)
}

fn item_key(id: &str) -> String {
    row_key::item("s1", id)
}

fn selected_key(
    outline: &Entity<OutlineView>,
    vcx: &mut gpui::VisualTestContext,
) -> Option<String> {
    outline.read_with(vcx, |outline, _| outline.selected_key().map(str::to_owned))
}

fn select_key(outline: &Entity<OutlineView>, vcx: &mut gpui::VisualTestContext, key: &str) {
    outline.update(vcx, |outline, cx| outline.select(key, cx));
    draw(vcx);
}

fn press_keys(vcx: &mut gpui::VisualTestContext, keys: &str) {
    vcx.simulate_keystrokes(&crate::settings::test_keystrokes(keys));
    vcx.run_until_parked();
}

fn deliver_frame(
    overview: &Entity<Overview>,
    vcx: &mut gpui::VisualTestContext,
    snapshot: WorkOutlineSnapshot,
) {
    overview.update(vcx, |o, cx| {
        o.set_outline_loads(fixture_loads(Some(snapshot)), cx)
    });
    draw(vcx);
}

fn shown(vcx: &mut gpui::VisualTestContext, key: &str) -> bool {
    row_bounds(vcx, format!("outline-row-{key}")).is_some()
}

#[gpui::test]
fn sidebar_quiet_tree_keeps_titles_above_metadata_and_chats_separate(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, _events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    let original_height = row_bounds(vcx, format!("outline-row-{}", item_key(API_AUTH)))
        .unwrap()
        .size
        .height;
    outline.update(vcx, |outline, cx| {
        outline.set_sidebar(true, cx);
        cx.notify();
    });
    draw(vcx);
    for key in [item_key(API_AUTH), row_key::chat(CHAT_AUTH)] {
        let row = row_bounds(vcx, format!("outline-row-{key}")).expect("separate row");
        let title = row_bounds(vcx, format!("outline-title-{key}")).expect("title line");
        let metadata = row_bounds(vcx, format!("outline-metadata-{key}")).expect("metadata line");
        assert!(title.bottom() <= metadata.top());
        assert!(title.left() >= row.left() && metadata.right() <= row.right());
        assert!(metadata.bottom() <= row.bottom());
        assert_eq!(row.size.height, original_height * 2.0);
    }
    outline.read_with(vcx, |outline, _| {
        let item = outline
            .model()
            .rows
            .iter()
            .find(|row| row.key == item_key(API_AUTH))
            .unwrap();
        assert!(item.item().unwrap().compact_chat.is_none());
        let chat = outline
            .model()
            .rows
            .iter()
            .find(|row| row.key == row_key::chat(CHAT_AUTH))
            .unwrap();
        assert_eq!(chat.depth, item.depth + 1);
    });
    outline.update(vcx, |outline, cx| outline.set_sidebar(false, cx));
    draw(vcx);
    let row = row_bounds(vcx, format!("outline-row-{}", item_key(API_AUTH))).unwrap();
    assert_eq!(row.size.height, original_height);
    assert!(!shown(vcx, &row_key::chat(CHAT_AUTH)));
}

#[gpui::test]
fn sidebar_quiet_tree_fits_narrow_columns_and_large_fonts_in_each_style(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = crate::work_outline::instructions::fixture::snapshot("s1");
    snapshot.external_references.push(serde_json::from_value(serde_json::json!({
        "id": "long-reference", "spaceId": "s1", "workItemId": API_AUTH,
        "provider": "github", "referenceType": "pullRequest", "externalId": "#123",
        "url": "https://example.test/pull/123", "cachedTitle": "A deliberately long reference title that must not widen a narrow sidebar"
    })).unwrap());
    let (overview, outline, _calls, _events, vcx) = compact_overview(cx, dir.path(), snapshot);
    overview.update(vcx, |overview, cx| overview.state.update(cx, |state, cx| {
        let chat = state.chats.iter_mut().find(|chat| chat.id == CHAT_AUTH).unwrap();
        chat.title = Some("A long session title that must leave its metadata on the second line".into());
        chat.branch = Some("david/a-very-long-branch-name-that-must-truncate-before-the-model".into());
        state.sessions.retain(|session| session.chat_id != CHAT_AUTH);
        state.sessions.push(serde_json::from_value(serde_json::json!({
            "chatId": CHAT_AUTH, "deviceId": "local", "status": "idle",
            "updatedAt": chrono::Utc::now(), "lastTurnToolFailures": {"count": 1, "tools": ["read_file"]}
        })).unwrap());
        cx.notify();
    }));
    outline.update(vcx, |outline, cx| outline.set_sidebar(true, cx));
    vcx.simulate_resize(gpui::size(gpui::px(320.0), gpui::px(1200.0)));
    for style in crate::ui_style::UiStyleId::ALL {
        vcx.update(|window, cx| {
            crate::ui_style::set_style(*style, window, cx);
            crate::typography::set_font_size(
                *crate::typography::UiFontSize::ALL.last().unwrap(),
                window,
                cx,
            );
        });
        outline.update(vcx, |outline, cx| outline.set_sidebar(false, cx));
        draw(vcx);
        let base_height = row_bounds(vcx, format!("outline-row-{}", item_key(API_AUTH)))
            .unwrap()
            .size
            .height;
        let scale = vcx.update(|_, cx| crate::typography::effective_rem_px(cx) / 16.0);
        outline.update(vcx, |outline, cx| outline.set_sidebar(true, cx));
        draw(vcx);
        assert!(row_bounds(vcx, format!("outline-drift-{}", row_key::chat(CHAT_API))).is_some());
        for key in [
            item_key(API_AUTH),
            row_key::chat(CHAT_AUTH),
            row_key::chat(CHAT_GHOST),
        ] {
            let row = row_bounds(vcx, format!("outline-row-{key}")).unwrap();
            let title = row_bounds(vcx, format!("outline-title-{key}")).unwrap();
            let meta = row_bounds(vcx, format!("outline-metadata-{key}")).unwrap();
            assert_eq!(
                row.size.height,
                base_height * 2.0 * scale.max(1.0),
                "{style:?}: {key}"
            );
            assert!(title.bottom() <= meta.top(), "{style:?}: {key}");
            assert!(meta.bottom() <= row.bottom(), "{style:?}: {key}");
            assert!(meta.right() <= row.right(), "{style:?}: {key}");
        }
    }
}

#[gpui::test]
fn sidebar_quiet_tree_metadata_and_title_open_the_same_chat(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::instructions::fixture::snapshot("s1"),
    );
    outline.update(vcx, |outline, cx| {
        outline.set_sidebar(true, cx);
        cx.notify();
    });
    draw(vcx);
    for selector in ["outline-title-", "outline-metadata-"] {
        events.lock().unwrap().clear();
        let bounds = row_bounds(vcx, format!("{selector}{}", row_key::chat(CHAT_AUTH))).unwrap();
        vcx.simulate_click(bounds.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(events.lock().unwrap().iter().any(|event| match event {
            OutlineEvent::OpenChatFromClick(id) => id == CHAT_AUTH,
            _ => false,
        }));
        assert!(details_events(&events).is_empty());
    }
    events.lock().unwrap().clear();
    let metadata = row_bounds(vcx, format!("outline-metadata-{}", item_key(API_AUTH))).unwrap();
    vcx.simulate_click(metadata.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(details_events(&events), [API_AUTH]);
}

#[gpui::test]
fn sidebar_quiet_tree_disclosure_collapses_without_opening(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    outline.update(vcx, |outline, cx| {
        outline.set_sidebar(true, cx);
        cx.notify();
    });
    draw(vcx);
    events.lock().unwrap().clear();
    let arrow = row_bounds(vcx, format!("outline-disclosure-{}", item_key(API_AUTH))).unwrap();
    vcx.simulate_click(arrow.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    outline.read_with(vcx, |outline, _| {
        assert!(
            outline
                .model()
                .position(&row_key::chat(CHAT_AUTH))
                .is_none()
        );
    });
    assert!(!events.lock().unwrap().iter().any(|event| matches!(
        event,
        OutlineEvent::OpenChat(_)
            | OutlineEvent::OpenChatFromClick(_)
            | OutlineEvent::OpenDetails { .. }
    )));
}

#[gpui::test]
fn sidebar_quiet_tree_double_click_opens_once(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    outline.update(vcx, |outline, cx| outline.set_sidebar(true, cx));
    draw(vcx);
    events.lock().unwrap().clear();
    let at = row_bounds(vcx, format!("outline-title-{}", row_key::chat(CHAT_AUTH)))
        .unwrap()
        .center();
    for click_count in [1, 2] {
        vcx.simulate_event(gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position: at,
            click_count,
            ..Default::default()
        });
        vcx.simulate_event(gpui::MouseUpEvent {
            button: gpui::MouseButton::Left,
            position: at,
            click_count,
            ..Default::default()
        });
    }
    vcx.run_until_parked();
    let events = events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, OutlineEvent::OpenChatFromClick(id) if id == CHAT_AUTH))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, OutlineEvent::OpenChat(_)))
    );
    drop(events);
    let target = item_key(API_AUTH);
    let at = row_bounds(vcx, format!("outline-metadata-{target}"))
        .unwrap()
        .center();
    vcx.simulate_click(
        at,
        gpui::Modifiers {
            platform: cfg!(target_os = "macos"),
            control: !cfg!(target_os = "macos"),
            ..Default::default()
        },
    );
    vcx.run_until_parked();
    assert!(outline.read_with(vcx, |outline, _| outline.is_multi_selected(&target)));
}

#[gpui::test]
fn sidebar_quiet_tree_editing_and_keyboard_scroll_keep_row_geometry(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, calls, _events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    outline.update(vcx, |outline, cx| outline.set_sidebar(true, cx));
    select_key(&outline, vcx, &item_key(API_AUTH));
    let height = row_bounds(vcx, format!("outline-row-{}", item_key(API_AUTH)))
        .unwrap()
        .size
        .height;
    press_keys(vcx, "r");
    draw(vcx);
    assert!(outline.read_with(vcx, |outline, _| outline.is_editing()));
    assert_eq!(
        row_bounds(vcx, format!("outline-row-{}", item_key(API_AUTH)))
            .unwrap()
            .size
            .height,
        height
    );
    press_keys(vcx, "escape");
    press_keys(vcx, "shift-n");
    draw(vcx);
    assert_eq!(
        row_bounds(vcx, "outline-row-editor".into())
            .unwrap()
            .size
            .height,
        height
    );
    press_keys(vcx, "escape");
    assert!(calls.lock().unwrap().is_empty());
    press_keys(vcx, "end");
    draw(vcx);
    let selected = selected_key(&outline, vcx).unwrap();
    assert_eq!(
        outline.read_with(vcx, |outline, _| outline
            .model()
            .rows
            .last()
            .unwrap()
            .key
            .clone()),
        selected
    );
    assert!(
        shown(vcx, &selected),
        "keyboard selection scrolls into view"
    );
}

#[gpui::test]
fn sidebar_quiet_tree_space_group_and_warning_rows_keep_two_lines(cx: &mut gpui::TestAppContext) {
    use crate::work_outline::model::tests::{fixture_chats, ready};
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, _events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    outline.update(vcx, |outline, cx| outline.set_sidebar(true, cx));
    draw(vcx);
    outline.update(vcx, |outline, cx| {
        outline.set_inputs(
            OutlineInputs {
                spaces: vec![
                    ready(
                        "s1",
                        "Repo",
                        crate::work_outline::store::fixture_snapshot("s1"),
                    ),
                    crate::work_outline::model::OutlineSpace {
                        id: "s2".into(),
                        label: "Needs an update".into(),
                        load: WorkOutlineLoad::Unsupported,
                        hidden: false,
                    },
                ],
                chats: fixture_chats("s1"),
                options: OutlineOptions {
                    all_spaces: true,
                    ..Default::default()
                },
            },
            cx,
        )
    });
    vcx.simulate_resize(gpui::size(gpui::px(400.0), gpui::px(1600.0)));
    draw(vcx);
    for key in [
        row_key::space("s1"),
        row_key::space("s2"),
        row_key::notice("s2"),
        row_key::unassociated(Some("s1")),
    ] {
        let row = row_bounds(vcx, format!("outline-row-{key}")).unwrap();
        let meta = row_bounds(vcx, format!("outline-metadata-{key}")).unwrap();
        assert!(meta.top() > row.top() && meta.bottom() <= row.bottom());
    }
}

#[gpui::test]
fn a_single_chat_item_renders_one_row_with_the_chat_state(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, _outline, _calls, _events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    // w-ui and w-api-auth each fold their only Chat.
    for (item, chat) in [(UI, CHAT_UI), (API_AUTH, CHAT_AUTH)] {
        assert!(shown(vcx, &item_key(item)), "{item} row");
        assert!(!shown(vcx, &row_key::chat(chat)), "{chat} has no row");
        assert!(
            row_bounds(vcx, format!("outline-chat-dot-{}", item_key(item))).is_some(),
            "{item} shows the Chat's state dot"
        );
        // The row keeps the shared height.
        let bounds = row_bounds(vcx, format!("outline-row-{}", item_key(item))).unwrap();
        assert!(f32::from(bounds.size.height) <= 28.0);
        // No separate chats-count chip: the one Chat is the row.
        assert!(row_bounds(vcx, format!("outline-chats-{}", item_key(item))).is_none());
    }
    // An item with two chats keeps item + Chat rows and no dot of its own.
    assert!(shown(vcx, &row_key::chat(CHAT_API)));
    assert!(row_bounds(vcx, format!("outline-chat-dot-{}", item_key(API))).is_none());
}

#[gpui::test]
fn changing_compact_single_chat_rebuilds_the_outline(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, _outline, _calls, _events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    assert!(!shown(vcx, &row_key::chat(CHAT_UI)));
    overview.update(vcx, |overview, cx| {
        overview.set_compact_single_chat(false, cx)
    });
    draw(vcx);
    assert!(shown(vcx, &row_key::chat(CHAT_UI)));
    overview.update(vcx, |overview, cx| {
        overview.set_compact_single_chat(true, cx)
    });
    draw(vcx);
    assert!(!shown(vcx, &row_key::chat(CHAT_UI)));
}

#[gpui::test]
fn enter_and_double_click_open_the_chat_and_the_menu_reaches_the_item(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    select_key(&outline, vcx, &item_key(UI));
    press_keys(vcx, "enter");
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&OutlineEvent::OpenChat(CHAT_UI.into()))
    );
    // An item with no single chat still opens its details.
    events.lock().unwrap().clear();
    select_key(&outline, vcx, &item_key(LAUNCH));
    press_keys(vcx, "enter");
    assert!(events.lock().unwrap().iter().any(|e| matches!(
        e,
        OutlineEvent::OpenDetails { item_id, .. } if item_id == LAUNCH
    )));

    // A single click selects (and previews the Chat); a double click opens it.
    events.lock().unwrap().clear();
    let at = row_bounds(vcx, format!("outline-row-{}", item_key(API_AUTH)))
        .unwrap()
        .center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(selected_key(&outline, vcx), Some(item_key(API_AUTH)));
    assert!(
        outline
            .read_with(vcx, |o, _| o.selected_open_chat())
            .as_deref()
            == Some(CHAT_AUTH)
    );

    // The item's actions live in the context menu.
    let menu = outline
        .read_with(vcx, |o, cx| o.context_menu(&item_key(UI), cx))
        .unwrap();
    let ids: Vec<_> = menu.entries.iter().map(|entry| entry.id).collect();
    for id in [
        "open-chat",
        "open-details",
        "start-chat",
        "rename",
        "set-status",
        "add-instruction",
        "archive",
        "archive-chat",
    ] {
        assert!(ids.contains(&id), "{id} in {ids:?}");
    }
    let action = |id: &str| {
        menu.entries
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .action
            .clone()
    };
    assert_eq!(
        action("open-details"),
        MenuAction::Outline(crate::shell::work_outline_ui::OutlineNavKey::OpenDetails)
    );
    assert_eq!(
        action("archive-chat"),
        MenuAction::ArchiveChat(CHAT_UI.into())
    );
    assert_eq!(action("archive"), MenuAction::Archive);
    // Expanded items keep the plain item menu.
    let plain = outline
        .read_with(vcx, |o, cx| o.context_menu(&item_key(API), cx))
        .unwrap();
    assert!(plain.entries.iter().all(|e| e.id != "open-chat"));
    assert_eq!(
        plain
            .entries
            .iter()
            .find(|e| e.id == "open-details")
            .unwrap()
            .action,
        MenuAction::Outline(crate::shell::work_outline_ui::OutlineNavKey::OpenDetails)
    );
}

#[gpui::test]
fn item_actions_still_act_on_the_item(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    select_key(&outline, vcx, &item_key(UI));
    vcx.dispatch_action(crate::work_outline::outline_view::StartChatSelected);
    vcx.run_until_parked();
    assert!(events.lock().unwrap().iter().any(|e| matches!(
        e,
        OutlineEvent::StartChat { item_id, .. } if item_id == UI
    )));
    // Rename edits the item's title (the row's text), not the Chat's.
    events.lock().unwrap().clear();
    press_keys(vcx, "f2");
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, OutlineEvent::RenameChat(_)))
    );
    assert!(outline.read_with(vcx, |o, _| o.is_editing()));
}

#[gpui::test]
fn keyboard_navigation_treats_the_compact_row_as_one_row(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, _events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    select_key(&outline, vcx, &item_key(API_AUTH));
    press_keys(vcx, "down");
    // The next row is w-api's Chat, not a Chat row under w-api-auth.
    let after = selected_key(&outline, vcx).unwrap();
    assert!(after.starts_with("chat:"), "{after}");
    assert_ne!(after, row_key::chat(CHAT_AUTH));
    press_keys(vcx, "up");
    assert_eq!(selected_key(&outline, vcx), Some(item_key(API_AUTH)));
    // Right has no child to enter.
    press_keys(vcx, "right");
    assert_eq!(selected_key(&outline, vcx), Some(item_key(API_AUTH)));
}

#[gpui::test]
fn selection_survives_expanding_and_compacting(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let fixture = crate::work_outline::store::fixture_snapshot("s1");
    let (overview, outline, _calls, _events, vcx) =
        compact_overview(cx, dir.path(), fixture.clone());
    select_key(&outline, vcx, &item_key(UI));

    // The item gets a second chat: it expands, the item stays selected.
    let mut two = fixture.clone();
    two.items
        .iter_mut()
        .find(|item| item.id == UI)
        .unwrap()
        .chat_ids
        .push(CHAT_LOOSE_A.into());
    deliver_frame(&overview, vcx, two);
    assert!(shown(vcx, &row_key::chat(CHAT_UI)));
    assert!(shown(vcx, &row_key::chat(CHAT_LOOSE_A)));
    assert_eq!(selected_key(&outline, vcx), Some(item_key(UI)));

    // Select its Chat row, then the other chat goes away: the row compacts
    // and the selection moves to the item rather than vanishing.
    select_key(&outline, vcx, &row_key::chat(CHAT_UI));
    deliver_frame(&overview, vcx, fixture);
    assert!(!shown(vcx, &row_key::chat(CHAT_UI)));
    assert_eq!(selected_key(&outline, vcx), Some(item_key(UI)));
}

#[gpui::test]
fn dragging_a_compact_row_moves_the_item(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, calls, _events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    let start = row_bounds(vcx, format!("outline-row-{}", item_key(UI)))
        .unwrap()
        .center();
    let target = row_bounds(vcx, format!("outline-row-{}", item_key(HOUSEKEEPING))).unwrap();
    let end = target.center();
    let left = Some(gpui::MouseButton::Left);
    vcx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    vcx.simulate_mouse_move(
        start + gpui::point(px(0.0), px(6.0)),
        left,
        gpui::Modifiers::default(),
    );
    vcx.simulate_mouse_move(end, left, gpui::Modifiers::default());
    vcx.simulate_mouse_move(end, left, gpui::Modifiers::default());
    draw(vcx);
    assert_eq!(
        outline.read_with(vcx, |o, _| o.drop_hint().map(|h| h.key.clone())),
        Some(item_key(HOUSEKEEPING))
    );
    vcx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
    vcx.run_until_parked();
    draw(vcx);
    let call = calls.lock().unwrap()[0].clone();
    assert_eq!(call["op"], "moveWorkItem", "{call}");
    assert_eq!(call["workItemId"], UI);
    assert_eq!(call["destinationParentWorkItemId"], HOUSEKEEPING);
}

/// Compact rows add no rebuild storm: streaming frames (no row-relevant
/// field changes) neither rebuild nor repaint the Overview, with the Outline
/// showing compact rows; a row-relevant change (the Chat's title, shown on
/// the folded row's tooltip, or its archived flag) still gets through.
#[gpui::test]
fn streaming_with_compact_rows_does_no_extra_outline_work(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (overview, state, vcx) = outline_overview(cx, dir.path());
    overview.update(vcx, |o, cx| o.set_mode(OverviewMode::Outline, cx));
    draw(vcx);
    assert!(!shown(vcx, &row_key::chat(CHAT_UI)));
    let before = overview.read_with(vcx, |o, _| o.perf);
    for _ in 0..50 {
        state.update(vcx, |state, cx| {
            state.transcript.clear();
            state.queue.clear();
            cx.notify();
        });
        vcx.run_until_parked();
        draw(vcx);
    }
    let after = overview.read_with(vcx, |o, _| o.perf);
    assert_eq!(after.observer_calls - before.observer_calls, 50);
    assert_eq!(
        after.observer_notifies, before.observer_notifies,
        "{after:?}"
    );
    assert_eq!(after.rows_rebuilds, before.rows_rebuilds, "{after:?}");
    assert_eq!(after.fetch_checks, before.fetch_checks, "{after:?}");

    // Archiving the folded Chat changes the fingerprint: the row expands out
    // of compact mode only when archived chats are shown, else it goes.
    state.update(vcx, |state, cx| {
        state
            .chats
            .iter_mut()
            .find(|chat| chat.id == CHAT_UI)
            .unwrap()
            .archived = true;
        cx.notify();
    });
    vcx.run_until_parked();
    draw(vcx);
    let end = overview.read_with(vcx, |o, _| o.perf);
    assert!(end.observer_notifies > after.observer_notifies, "{end:?}");
    assert!(!shown(vcx, &row_key::chat(CHAT_UI)));
    assert!(shown(vcx, &item_key(UI)));
}

fn details_events(events: &Events) -> Vec<String> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            OutlineEvent::OpenDetails { item_id, .. } => Some(item_id.clone()),
            _ => None,
        })
        .collect()
}

#[gpui::test]
fn cmd_i_opens_details_on_compact_and_normal_rows(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    // Compact row: details, not the Chat; selection stays put.
    select_key(&outline, vcx, &item_key(UI));
    press_keys(vcx, "cmd-i");
    assert_eq!(details_events(&events), [UI]);
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, OutlineEvent::OpenChat(_)))
    );
    assert_eq!(selected_key(&outline, vcx), Some(item_key(UI)));
    // A normal item row.
    events.lock().unwrap().clear();
    select_key(&outline, vcx, &item_key(LAUNCH));
    press_keys(vcx, "cmd-i");
    assert_eq!(details_events(&events), [LAUNCH]);
    assert_eq!(selected_key(&outline, vcx), Some(item_key(LAUNCH)));
    // Nothing reached the engine (so nothing is on the undo stack).
    assert!(calls.lock().unwrap().is_empty());
}

#[gpui::test]
fn cmd_i_in_a_text_field_does_nothing_outline_related(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    select_key(&outline, vcx, &item_key(UI));
    press_keys(vcx, "f2");
    assert!(outline.read_with(vcx, |o, _| o.is_editing()));
    events.lock().unwrap().clear();
    press_keys(vcx, "cmd-i");
    assert!(details_events(&events).is_empty());
    assert!(outline.read_with(vcx, |o, _| o.is_editing()));
    assert!(calls.lock().unwrap().is_empty());
}

#[gpui::test]
fn waiting_item_shows_a_row_chip(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot
        .items
        .iter_mut()
        .find(|item| item.id == UI)
        .unwrap()
        .waiting_until = Some(chrono::Utc::now().timestamp_millis() + 86_400_000);
    let (_overview, _outline, _calls, _events, vcx) = compact_overview(cx, dir.path(), snapshot);
    assert!(row_bounds(vcx, "work-item-waiting-chip".into()).is_some());
}

#[gpui::test]
fn status_glyph_click_opens_details_and_the_row_still_opens_the_chat(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::store::fixture_snapshot("s1"),
    );
    select_key(&outline, vcx, &item_key(API_AUTH));
    events.lock().unwrap().clear();
    let glyph = row_bounds(vcx, format!("outline-status-{}", item_key(UI))).expect("status glyph");
    vcx.simulate_click(glyph.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(details_events(&events), [UI]);
    // The click opened no Chat and ran no row click (no preview). Selection
    // follows the details opened, as for Enter or the menu entry.
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, OutlineEvent::OpenChat(_) | OutlineEvent::SelectionMoved))
    );
    // The row body selects the row (a single click) without opening details.
    events.lock().unwrap().clear();
    let row = row_bounds(vcx, format!("outline-row-{}", item_key(UI))).unwrap();
    vcx.simulate_click(
        gpui::point(row.right() - gpui::px(80.0), row.center().y),
        gpui::Modifiers::default(),
    );
    vcx.run_until_parked();
    assert_eq!(selected_key(&outline, vcx), Some(item_key(UI)));
    assert!(details_events(&events).is_empty());
    assert!(calls.lock().unwrap().is_empty());
}

#[gpui::test]
fn a_combined_role_rows_glyph_opens_the_role_chats_details_tab(cx: &mut gpui::TestAppContext) {
    use mast_proto::StandingRoleKind;
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.items.iter_mut().find(|item| item.id == API).unwrap().is_project = true;
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Manager, API),
        role: StandingRoleKind::Manager,
        scope_item_id: API.into(),
        current_chat_id: Some(CHAT_API.into()),
        chain: vec![CHAT_API.into()],
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(cx, dir.path(), snapshot);
    outline.update(vcx, |outline, cx| outline.set_combine_role_with_item(true, cx));
    draw(vcx);
    events.lock().unwrap().clear();
    let glyph = row_bounds(vcx, format!("outline-status-{}", item_key(API))).expect("status glyph");
    vcx.simulate_click(glyph.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(details_events(&events).is_empty(), "no item Details for a role row");
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&OutlineEvent::OpenRoleDetails(CHAT_API.into()))
    );
}

#[gpui::test]
fn the_space_manager_folds_into_the_space_or_is_its_own_row(cx: &mut gpui::TestAppContext) {
    use mast_proto::StandingRoleKind;
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::SpaceManager, "s1"),
        role: StandingRoleKind::SpaceManager,
        scope_item_id: "s1".into(),
        current_chat_id: None,
        chain: Vec::new(),
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, _events, vcx) = compact_overview(cx, dir.path(), snapshot);
    let own_row = format!("outline-row-{}", row_key::space_manager("s1"));
    // Combined (the default): the entry above the Space's rows, no own row.
    outline.update(vcx, |outline, cx| outline.set_combine_role_with_item(true, cx));
    draw(vcx);
    assert!(row_bounds(vcx, "outline-space-manager-row".to_owned()).is_some());
    assert!(row_bounds(vcx, own_row.clone()).is_none());
    // Not combined: its own first row with the rail, sub-line and chip.
    outline.update(vcx, |outline, cx| outline.set_combine_role_with_item(false, cx));
    draw(vcx);
    assert!(row_bounds(vcx, "outline-space-manager-row".to_owned()).is_none());
    let row = row_bounds(vcx, own_row).expect("the Space Manager's own row");
    let first = row_bounds(vcx, format!("outline-row-{}", item_key(LAUNCH))).unwrap();
    assert!(row.top() < first.top(), "first under the Space root");
    // A placeholder Space Manager (no chat yet) is not striped.
    assert!(row_bounds(vcx, "outline-rail-space-manager".to_owned()).is_none());
    assert!(row_bounds(vcx, "outline-space-manager-s1-state".to_owned()).is_some());
    assert!(row_bounds(vcx, "outline-space-manager-s1-chip".to_owned()).is_some());
}

/// SM-C-3's start, held in flight: clicking the placeholder starts the
/// Space Manager once (a second click waits for the first), the row reads
/// "starting" until the reply, then the new chat opens.
#[gpui::test]
fn clicking_the_space_manager_placeholder_starts_it_once_and_opens_the_chat(cx: &mut gpui::TestAppContext) {
    use mast_proto::StandingRoleKind;
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::SpaceManager, "s1"),
        role: StandingRoleKind::SpaceManager,
        scope_item_id: "s1".into(),
        current_chat_id: None,
        chain: Vec::new(),
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    let dir = tempfile::tempdir().unwrap();
    let (overview, state, vcx) = outline_overview(cx, dir.path());
    let starts: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
    let sink = starts.clone();
    let gate = crate::work_outline::actions::ReplyGate::default();
    let executor = vcx.update(|_, cx| cx.background_executor().clone());
    state.update(vcx, |state, _| {
        state.work_outline_actions_override = Some(crate::work_outline::WorkOutlineActions::scripted_gated(
            std::sync::Arc::new(move |method, params| {
                if method == mast_rpc::methods::START_SPACE_MANAGER {
                    sink.lock().unwrap().push(params.clone());
                    return Ok(serde_json::json!({ "chatId": "chat-sm-new", "replayed": false }));
                }
                Ok(serde_json::json!({}))
            }),
            gate.clone(),
            executor,
        ));
    });
    overview.update(vcx, |o, cx| {
        o.set_outline_loads(fixture_loads(Some(snapshot)), cx);
        o.set_mode(OverviewMode::Outline, cx);
    });
    let outline = overview.read_with(vcx, |o, _| o.outline.clone());
    outline.update(vcx, |outline, cx| outline.set_combine_role_with_item(true, cx));
    let events: Events = Default::default();
    let events_sink = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&outline, move |_, event: &OutlineEvent, _| events_sink.lock().unwrap().push(event.clone()))
            .detach()
    });
    draw(vcx);
    while gate.release_one() {
        vcx.run_until_parked();
    }
    draw(vcx);
    let opened = |events: &Events| {
        events.lock().unwrap().iter().any(|event| matches!(event, OutlineEvent::OpenChat(id) if id == "chat-sm-new"))
    };
    let at = row_bounds(vcx, "outline-space-manager-row".to_owned()).expect("the placeholder").center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    draw(vcx);
    assert!(outline.read_with(vcx, |outline, _| outline.space_manager_is_starting("s1")), "reads starting");
    assert!(!opened(&events), "nothing opens before the reply");
    let at = row_bounds(vcx, "outline-space-manager-row".to_owned()).unwrap().center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    draw(vcx);
    {
        let starts = starts.lock().unwrap();
        assert_eq!(starts.len(), 1, "one start per Space at a time");
        assert_eq!(starts[0]["spaceId"], "s1");
    }
    // Other calls may be held too; let everything through, oldest first.
    assert!(gate.held() > 0, "the start is held");
    while gate.release_one() {
        vcx.run_until_parked();
    }
    draw(vcx);
    assert!(!outline.read_with(vcx, |outline, _| outline.space_manager_is_starting("s1")));
    assert!(opened(&events), "the new chat opens");
}

/// F2: a single-Space outline has no Space row, so the Space Manager's
/// entry carries the selection when its chat is open in the chat panel.
#[gpui::test]
fn the_single_space_manager_entry_is_selected_while_its_chat_is_open(cx: &mut gpui::TestAppContext) {
    use mast_proto::StandingRoleKind;
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::SpaceManager, "s1"),
        role: StandingRoleKind::SpaceManager,
        scope_item_id: "s1".into(),
        current_chat_id: Some("chat-sm".into()),
        chain: Vec::new(),
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    let dir = tempfile::tempdir().unwrap();
    let (overview, state, vcx) = outline_overview(cx, dir.path());
    overview.update(vcx, |o, cx| {
        o.set_outline_loads(fixture_loads(Some(snapshot)), cx);
        o.set_mode(OverviewMode::Outline, cx);
    });
    let outline = overview.read_with(vcx, |o, _| o.outline.clone());
    outline.update(vcx, |outline, cx| outline.set_combine_role_with_item(true, cx));
    draw(vcx);
    assert!(row_bounds(vcx, "outline-space-manager-row".to_owned()).is_some(), "the entry shows");
    assert!(row_bounds(vcx, "outline-space-manager-row-selected".to_owned()).is_none(), "not selected yet");
    state.update(vcx, |state, _| state.selected_chat = Some("chat-sm".into()));
    overview.update(vcx, |o, cx| {
        o.chat_panel_open = true;
        cx.notify();
    });
    draw(vcx);
    assert!(row_bounds(vcx, "outline-space-manager-row-selected".to_owned()).is_some(), "selected while open");
    state.update(vcx, |state, _| state.selected_chat = Some("other".into()));
    overview.update(vcx, |o, cx| {
        o.chat_panel_open = true;
        cx.notify();
    });
    draw(vcx);
    assert!(row_bounds(vcx, "outline-space-manager-row-selected".to_owned()).is_none(), "cleared when another chat opens");
}

fn layout_named(label: &str) -> crate::ui_style::UiLayout {
    *crate::ui_style::UiLayout::ALL
        .iter()
        .find(|layout| layout.label().eq_ignore_ascii_case(label))
        .expect("layout")
}

/// T6b: hovering a rail row shows open · pin · archive in Minimal and
/// Guided, never in Compact; the actions act without opening the row, and
/// the D-68 stripe stays where it was.
#[gpui::test]
fn sidebar_rows_show_hover_actions_outside_compact(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::instructions::fixture::snapshot("s1"),
    );
    outline.update(vcx, |outline, cx| {
        outline.set_sidebar(true, cx);
        cx.notify();
    });
    draw(vcx);
    let chat = row_key::chat(CHAT_AUTH);
    let item = item_key(API_AUTH);
    for label in ["minimal", "guided", "compact"] {
        vcx.update(|window, cx| {
            crate::ui_style::set_layout_in_memory(layout_named(label), cx);
            window.refresh();
        });
        draw(vcx);
        let stripe_before = row_bounds(vcx, format!("outline-role-stripe-{chat}"));
        let row = row_bounds(vcx, format!("outline-row-{chat}")).unwrap();
        vcx.simulate_mouse_move(row.center(), None, gpui::Modifiers::default());
        vcx.run_until_parked();
        draw(vcx);
        let shows = label != "compact";
        for action in ["open", "pin", "archive"] {
            assert_eq!(
                row_bounds(vcx, format!("outline-hover-{action}-{chat}")).is_some(),
                shows,
                "{label}: chat row hover {action}"
            );
        }
        assert_eq!(
            row_bounds(vcx, format!("outline-role-stripe-{chat}")),
            stripe_before,
            "{label}: hovering leaves the role stripe as it was"
        );
        if !shows {
            continue;
        }
        // The item row's Open opens its page; the click does not reach the
        // row (no chat opens).
        let item_row = row_bounds(vcx, format!("outline-row-{item}")).unwrap();
        vcx.simulate_mouse_move(item_row.center(), None, gpui::Modifiers::default());
        vcx.run_until_parked();
        draw(vcx);
        assert!(row_bounds(vcx, format!("outline-hover-open-{chat}")).is_none());
        events.lock().unwrap().clear();
        let open = row_bounds(vcx, format!("outline-hover-open-{item}")).unwrap();
        vcx.simulate_mouse_move(open.center(), None, gpui::Modifiers::default());
        vcx.simulate_click(open.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(details_events(&events), [API_AUTH], "{label}");
        assert!(!events.lock().unwrap().iter().any(|event| matches!(
            event,
            OutlineEvent::OpenChat(_) | OutlineEvent::OpenChatFromClick(_)
        )));
    }
}

/// T6b: ⌘-click on a rail chat row does not open it in place (it goes to
/// the right pane through the Shell); a plain click still does.
#[gpui::test]
fn sidebar_secondary_click_on_a_chat_row_does_not_open_it_in_place(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (_overview, outline, _calls, events, vcx) = compact_overview(
        cx,
        dir.path(),
        crate::work_outline::instructions::fixture::snapshot("s1"),
    );
    outline.update(vcx, |outline, cx| {
        outline.set_sidebar(true, cx);
        cx.notify();
    });
    draw(vcx);
    let title = row_bounds(vcx, format!("outline-title-{}", row_key::chat(CHAT_AUTH))).unwrap();
    events.lock().unwrap().clear();
    vcx.simulate_click(title.center(), gpui::Modifiers::secondary_key());
    vcx.run_until_parked();
    assert!(!events.lock().unwrap().iter().any(|event| matches!(
        event,
        OutlineEvent::OpenChat(_) | OutlineEvent::OpenChatFromClick(_)
    )));
    vcx.simulate_click(title.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(events.lock().unwrap().iter().any(|event| matches!(
        event,
        OutlineEvent::OpenChatFromClick(id) if id == CHAT_AUTH
    )));
}
