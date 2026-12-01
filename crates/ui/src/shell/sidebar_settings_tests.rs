//! Headless tests for the sidebar footer's Settings entry and the account
//! menu row that shares its handler.
use gpui::{Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, div, px};

use super::*;

struct Footer {
    shell: Entity<Shell>,
    _dir: tempfile::TempDir,
}

impl Render for Footer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::default();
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
        Footer { shell, _dir: dir }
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
