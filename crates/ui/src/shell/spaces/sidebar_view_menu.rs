//! The rail's flat View options menu (02-outline): what a row shows, the
//! search sort, and what the rail lists. Row height and label mode follow
//! the Layout setting, so they are not here.

use super::*;

impl Shell {
    pub(in crate::shell) fn close_sidebar_view_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_view_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.sidebar_view_menu);
            cx.notify();
        }
    }

    pub(super) fn open_sidebar_view_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_spaces_menu(cx);
        let focus = cx.focus_handle();
        self.sidebar_view_menu.open(SidebarViewMenu {
            active: None,
            focus: focus.clone(),
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Previews: View options open (`MAST_PREVIEW_VIEW_MENU`).
    #[cfg(feature = "snapshot")]
    pub(in crate::shell) fn show_snapshot_sidebar_view_menu(&mut self, cx: &mut Context<Self>) {
        self.sidebar_view_menu.open(SidebarViewMenu {
            active: None,
            focus: cx.focus_handle(),
        });
        cx.notify();
    }

    fn sidebar_view_row_selected(&self, row: SidebarViewRow) -> bool {
        let settings = &self.settings;
        match row {
            SidebarViewRow::ShowHarness => settings.sidebar_show_harness,
            SidebarViewRow::ShowBranch => settings.sidebar_show_branch,
            SidebarViewRow::ShowPullRequest => settings.sidebar_show_pull_request,
            SidebarViewRow::ShowProjectLabel => settings.sidebar_show_project_label,
            SidebarViewRow::LastUpdated => settings.sidebar_sort == SidebarSort::LastUpdated,
            SidebarViewRow::Created => settings.sidebar_sort == SidebarSort::Created,
            SidebarViewRow::PinnedAlwaysVisible => settings.pinned_always_visible,
            SidebarViewRow::ShowScheduled => settings.show_scheduled_tasks_in_overview,
        }
    }

    /// Toggle (or pick, for the sort) one row. The menu stays open so
    /// several options can change at once; every change saves, and takes
    /// the same path as its Settings › Appearance control.
    pub(super) fn activate_sidebar_view_row(&mut self, row: SidebarViewRow, cx: &mut Context<Self>) {
        self.cancel_sidebar_session_transfer(cx);
        self.cancel_pinned_session_drag(cx);
        match row {
            SidebarViewRow::ShowProjectLabel => {
                self.settings.sidebar_show_project_label = !self.settings.sidebar_show_project_label
            }
            SidebarViewRow::LastUpdated => self.settings.sidebar_sort = SidebarSort::LastUpdated,
            SidebarViewRow::Created => self.settings.sidebar_sort = SidebarSort::Created,
            SidebarViewRow::ShowBranch => {
                self.settings.sidebar_show_branch = !self.settings.sidebar_show_branch
            }
            SidebarViewRow::ShowPullRequest => {
                self.settings.sidebar_show_pull_request = !self.settings.sidebar_show_pull_request;
                let visible = self.settings.sidebar_show_pull_request;
                self.state.update(cx, |state, cx| {
                    state.set_change_requests_visible(visible, cx)
                });
            }
            SidebarViewRow::ShowHarness => {
                self.settings.sidebar_show_harness = !self.settings.sidebar_show_harness
            }
            SidebarViewRow::PinnedAlwaysVisible => {
                let value = !self.settings.pinned_always_visible;
                self.settings.pinned_always_visible = value;
                if let Some(overview) = &self.overview_page {
                    overview.update(cx, |overview, cx| {
                        overview.set_pinned_always_visible(value, cx)
                    });
                }
            }
            SidebarViewRow::ShowScheduled => {
                self.settings.show_scheduled_tasks_in_overview =
                    !self.settings.show_scheduled_tasks_in_overview
            }
        }
        self.schedule_save(cx);
        cx.notify();
    }

    pub(super) fn sidebar_view_menu_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        secondary_surfaces: bool,
        cx: &mut Context<Self>,
    ) {
        let rows = SidebarViewRow::visible(secondary_surfaces);
        let Some(menu) = self.sidebar_view_menu.open_mut() else {
            return;
        };
        let key = match popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        ) {
            popover::MenuKey::Up => "up",
            popover::MenuKey::Down => "down",
            _ => event.keystroke.key.as_str(),
        };
        match key {
            "escape" => self.close_sidebar_view_menu(cx),
            "up" | "down" => {
                let delta = if key == "up" { -1 } else { 1 };
                menu.active = popover::menu_step(menu.active, rows.len(), delta);
                cx.notify();
            }
            "enter" | "space" => {
                if let Some(row) = menu.active.and_then(|ix| rows.get(ix).copied()) {
                    self.activate_sidebar_view_row(row, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn render_sidebar_view_menu(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let secondary_surfaces = theme.ui_style.behavior.secondary_surfaces;
        let theme = &theme.for_popup();
        let Some(menu_state) = self.sidebar_view_menu.get() else {
            return div().into_any_element();
        };
        let active = menu_state.active;
        let focus = menu_state.focus.clone();
        let rows = SidebarViewRow::visible(secondary_surfaces);
        let icon_size = theme.ui_style.tokens.control_icon_size - 1.0;
        let mut children: Vec<AnyElement> = Vec::new();
        let mut section = None;
        for (ix, row) in rows.iter().copied().enumerate() {
            if section.is_some_and(|section| section != row.section()) {
                children.push(popover::menu_separator(theme).into_any_element());
            }
            if section != Some(row.section()) && row.section() == 1 {
                children.push(popover::menu_heading(theme, "Sort search results").into_any_element());
            }
            section = Some(row.section());
            let selected = self.sidebar_view_row_selected(row);
            children.push(
                popover::menu_row_nav(
                    theme,
                    selected,
                    active == Some(ix),
                    format!("sidebar-view-row-{}", row.slug()),
                )
                .id(SharedString::from(format!("sidebar-view-row-{}", row.slug())))
                .debug_selector(move || format!("sidebar-view-row-{}", row.slug()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.activate_sidebar_view_row(row, cx);
                    cx.stop_propagation();
                }))
                .child(
                    icon(row.icon())
                        .size(px(icon_size))
                        .flex_none()
                        .text_color(theme.text_muted),
                )
                .child(div().flex_1().child(row.label()))
                .child(div().w(px(icon_size)).flex_none().when(selected, |el| {
                    el.child(
                        icon(icons::CHECK)
                            .size(px(icon_size))
                            .text_color(theme.text_muted),
                    )
                }))
                .into_any_element(),
            );
        }
        popover::popover_card(theme)
            .w(px(self.settings.rail_width() - 2.0 * Theme::SPACE_SM))
            .track_focus(&focus)
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                this.sidebar_view_menu_key(event, secondary_surfaces, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                this.close_sidebar_view_menu(cx);
            }))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(children)
            .into_any_element()
    }
}
