//! Headless tests for the sidebar footer's Settings entry and the account
//! menu row that shares its handler.
use gpui::{Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, div, px};

use super::*;

struct Footer {
    shell: Entity<Shell>,
    /// Render the whole sidebar and, where the layout has one, the status
    /// bar's account controls, as the shell composes them.
    chrome: bool,
    _dir: tempfile::TempDir,
}

impl Render for Footer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::default();
        if self.chrome {
            let (sidebar, status) = self.shell.update(cx, |shell, cx| {
                let status = shell
                    .status_bar_model(cx)
                    .map(|_| shell.render_status_bar_account(&theme, cx));
                (shell.render_chat_sidebar(&theme, cx), status)
            });
            return div()
                .w(px(900.0))
                .h(px(600.0))
                .flex()
                .flex_col()
                .child(div().w(px(280.0)).flex_1().min_h_0().child(sidebar))
                .children(status);
        }
        let (settings, menu) = self.shell.update(cx, |shell, cx| {
            (
                shell.render_sidebar_settings_entry(&theme, cx),
                shell.render_user_menu(
                    "Local only".into(),
                    "Stored on this device".into(),
                    &theme,
                    cx,
                ),
            )
        });
        div().w(px(900.0)).h(px(600.0)).child(
            div()
                .w(px(280.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(settings)
                .child(menu),
        )
    }
}

fn mount(cx: &mut TestAppContext) -> (Entity<Shell>, &mut VisualTestContext) {
    mount_with(cx, None)
}

/// `layout`: render the sidebar and status bar in that layout instead of the
/// footer's two parts.
fn mount_with(
    cx: &mut TestAppContext,
    layout: Option<crate::ui_style::UiLayout>,
) -> (Entity<Shell>, &mut VisualTestContext) {
    let dir = tempfile::tempdir().unwrap();
    cx.update(|cx| {
        gpui_base::init(cx);
        cx.set_global(Theme::default());
        crate::app_menus::init(cx);
        crate::history::init(
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            cx,
        );
        crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
        if let Some(layout) = layout {
            crate::ui_style::set_layout_in_memory(layout, cx);
        }
    });
    let (footer, vcx) = cx.add_window_view(move |_, cx| {
        let shell = cx.new(|cx| {
            let state = cx.new(|_| AppState::new());
            Shell::new(
                state,
                EngineBootConfig {
                    data_dir: dir.path().into(),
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
        Footer {
            shell,
            chrome: layout.is_some(),
            _dir: dir,
        }
    });
    let shell = footer.read_with(vcx, |footer, _| footer.shell.clone());
    draw(vcx);
    (shell, vcx)
}

fn draw(vcx: &mut VisualTestContext) {
    vcx.update(|window, cx| window.draw(cx).clear());
    vcx.run_until_parked();
    vcx.update(|window, cx| window.draw(cx).clear());
}

fn route(shell: &Entity<Shell>, vcx: &mut VisualTestContext) -> Route {
    shell.read_with(vcx, |shell, _| shell.route)
}

fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let at = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} renders"))
        .center();
    vcx.simulate_click(at, gpui::Modifiers::default());
    vcx.run_until_parked();
    draw(vcx);
}

#[gpui::test]
fn the_settings_entry_calls_the_account_menus_handler_and_the_menu_row_stays(
    cx: &mut TestAppContext,
) {
    let (shell, vcx) = mount(cx);
    assert!(vcx.debug_bounds("sidebar-settings").is_some());
    assert!(vcx.debug_bounds("user-menu").is_some());
    assert!(vcx.debug_bounds("user-menu-settings").is_none());

    click(vcx, "sidebar-settings");
    assert_eq!(
        route(&shell, vcx),
        Route::Settings(SettingsSection::Devices)
    );

    shell.update(vcx, |shell, cx| shell.close_settings(cx));
    draw(vcx);
    assert_eq!(route(&shell, vcx), Route::Chat);

    // A menu that has begun closing stays mounted until its exit animation is
    // reaped on real time, and swallows presses outside it meanwhile, so the
    // menu row is exercised last.
    shell.update(vcx, |shell, cx| {
        shell.user_menu.open(());
        cx.notify();
    });
    draw(vcx);
    assert!(vcx.debug_bounds("sidebar-settings").is_some());
    assert!(
        vcx.debug_bounds("user-menu-settings").is_some(),
        "the account menu keeps its Settings row"
    );

    click(vcx, "user-menu-settings");
    assert_eq!(
        route(&shell, vcx),
        Route::Settings(SettingsSection::Devices)
    );
}

/// The layouts whose behaviour has (or lacks) the status bar.
fn layouts_with_status_bar(on: bool) -> Vec<crate::ui_style::UiLayout> {
    crate::ui_style::UiLayout::ALL
        .iter()
        .copied()
        .filter(|layout| {
            crate::ui_style::UiStyle::resolve(crate::ui_style::UiStyleId::Default, *layout)
                .behavior
                .status_bar
                == on
        })
        .collect()
}

#[gpui::test]
fn the_status_bar_carries_settings_and_the_account_menu(cx: &mut TestAppContext) {
    let layouts = layouts_with_status_bar(true);
    assert!(!layouts.is_empty(), "Compact has a status bar");
    for layout in layouts {
        let (shell, vcx) = mount_with(cx, Some(layout));
        assert!(
            vcx.debug_bounds("sidebar-settings").is_none(),
            "{layout:?}: the status bar replaces the sidebar footer"
        );
        assert!(
            vcx.debug_bounds("status-bar-settings").is_some(),
            "{layout:?}"
        );
        assert!(vcx.debug_bounds("user-menu").is_some(), "{layout:?}");

        click(vcx, "status-bar-settings");
        assert_eq!(
            route(&shell, vcx),
            Route::Settings(SettingsSection::Devices)
        );
    }
}

#[gpui::test]
fn layouts_without_a_status_bar_keep_the_sidebar_footer(cx: &mut TestAppContext) {
    let layouts = layouts_with_status_bar(false);
    assert_eq!(layouts.len(), 2, "Minimal and Guided");
    for layout in layouts {
        let (_shell, vcx) = mount_with(cx, Some(layout));
        assert!(vcx.debug_bounds("sidebar-settings").is_some(), "{layout:?}");
        assert!(vcx.debug_bounds("user-menu").is_some(), "{layout:?}");
        assert!(
            vcx.debug_bounds("status-bar-settings").is_none(),
            "{layout:?}"
        );
    }
}

/// T6b: the View options menu is one flat list (02-outline). Its toggles
/// change the same settings as Settings › Appearance, and it stays open so
/// several can change at once. Compact drops Project label and Show
/// Scheduled, which its rail does not draw.
#[gpui::test]
fn the_view_options_menu_is_flat_and_toggles_rail_settings(cx: &mut TestAppContext) {
    let layout = crate::ui_style::UiLayout::ALL
        .iter()
        .copied()
        .find(|layout| layout.label().eq_ignore_ascii_case("minimal"))
        .expect("minimal");
    let (shell, vcx) = mount_with(cx, Some(layout));
    click(vcx, "sidebar-view-options");
    for slug in [
        "harness",
        "branch",
        "pull-request",
        "project-label",
        "last-updated",
        "created",
        "pinned-always-visible",
        "show-scheduled",
    ] {
        let selector: &'static str = format!("sidebar-view-row-{slug}").leak();
        assert!(vcx.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(vcx.debug_bounds("sidebar-view-group-0").is_none(), "no submenus");
    let (pinned, scheduled) = shell.read_with(vcx, |shell, _| {
        (
            shell.settings.pinned_always_visible,
            shell.settings.show_scheduled_tasks_in_overview,
        )
    });
    click(vcx, "sidebar-view-row-pinned-always-visible");
    click(vcx, "sidebar-view-row-show-scheduled");
    shell.read_with(vcx, |shell, _| {
        assert_eq!(shell.settings.pinned_always_visible, !pinned);
        assert_eq!(shell.settings.show_scheduled_tasks_in_overview, !scheduled);
        assert!(shell.sidebar_view_menu.is_open(), "the menu stays open");
    });
    click(vcx, "sidebar-view-row-created");
    shell.read_with(vcx, |shell, _| {
        assert_eq!(shell.settings.sidebar_sort, SidebarSort::Created);
    });
}

#[test]
fn compact_view_options_drop_the_rows_its_rail_does_not_draw() {
    let full = spaces::SidebarViewRow::visible(true);
    let compact = spaces::SidebarViewRow::visible(false);
    assert_eq!(full.len(), 8);
    assert_eq!(
        full.into_iter().filter(|row| !compact.contains(row)).collect::<Vec<_>>(),
        [
            spaces::SidebarViewRow::ShowProjectLabel,
            spaces::SidebarViewRow::ShowScheduled
        ]
    );
}
