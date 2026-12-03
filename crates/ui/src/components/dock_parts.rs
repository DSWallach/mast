//! Compact's pane dock (R7, D-70) and status bar (R8).

use crate::status_bar::StatusBar;
use crate::theme::Theme;
use gpui::{Div, Hsla, SharedString, div, prelude::*, px};

/// The status bar's height (mockup `.sbar`).
pub(crate) const STATUS_BAR_HEIGHT: f32 = 24.0;
/// The dock header's height (mockup `.main.dock .topbar`).
pub(crate) const DOCK_HEADER_HEIGHT: f32 = 28.0;

/// A key cap, e.g. `⌘J` or `esc`.
pub(crate) fn key_cap(theme: &Theme, key: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px(px(4.0))
        .h(px(16.0))
        .flex()
        .items_center()
        .rounded(px(4.0))
        .border_1()
        .border_color(theme.border_strong)
        .text_size(crate::typography::ui_rems(10.0))
        .text_color(theme.text_muted)
        .child(key.into())
}

fn dot(color: Hsla, hollow: bool) -> Div {
    let dot = div().flex_none().size(px(7.0)).rounded_full();
    if hollow {
        dot.border_2().border_color(color)
    } else {
        dot.bg(color)
    }
}

fn status_item(dot: Div, label: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.0))
        .child(dot)
        .child(label.into())
}

/// One line along the window's bottom edge: running, needs you and the
/// active build on the left; branch and quota on the right.
pub(crate) fn status_bar(theme: &Theme, bar: &StatusBar) -> gpui::Stateful<Div> {
    let running_color = if bar.running > 0 {
        theme.accent
    } else {
        theme.text_faint
    };
    div()
        .id("status-bar")
        .debug_selector(|| "status-bar".into())
        .w_full()
        .h(px(STATUS_BAR_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(14.0))
        .px(px(10.0))
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.bg)
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.text_muted)
        .child(status_item(dot(running_color, false), bar.running_label()))
        .when_some(bar.needs_you_label(), |el, label| {
            el.child(status_item(dot(theme.warning, false), label))
        })
        .when_some(bar.build.as_ref(), |el, build| {
            el.child(status_item(
                dot(theme.accent, !build.building),
                build.label.clone(),
            ))
        })
        .child(div().flex_1())
        .when_some(bar.branch.clone(), |el, branch| {
            el.child(div().flex_none().truncate().child(branch))
        })
        .when_some(bar.quota.as_ref(), |el, quota| {
            el.child(
                div()
                    .flex_none()
                    .flex()
                    .gap(px(4.0))
                    .child(quota.name.clone())
                    .child(
                        div()
                            .font_family(theme.font_mono.clone())
                            .when(quota.warn, |el| el.text_color(theme.warning))
                            .child(format!("{}%", quota.percent)),
                    ),
            )
        })
}

/// The dock's `▴ Chat ⌘J` control (`key` is ⌘J's current binding); clicking it does what ⌘J does.
pub(crate) fn dock_expand_control(
    theme: &Theme,
    label: &'static str,
    key: SharedString,
    expanded: bool,
) -> gpui::Stateful<Div> {
    div()
        .id("dock-expand")
        .debug_selector(|| "dock-expand".into())
        .flex_none()
        .h(px(20.0))
        .px(px(6.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(5.0)))
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .hover(|s| s.bg(crate::theme::wash(0.06)))
        .role(gpui::Role::Button)
        .aria_label(if expanded {
            "Collapse the dock"
        } else {
            "Expand the dock"
        })
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.text_muted)
        .child(if expanded { "\u{25be}" } else { "\u{25b4}" })
        .child(label)
        .child(key_cap(theme, key))
}

/// The dock's header: the expand control, then the docked page's title.
pub(crate) fn dock_header(
    theme: &Theme,
    control: impl IntoElement,
    title: SharedString,
) -> gpui::Stateful<Div> {
    div()
        .id("dock-header")
        .debug_selector(|| "dock-header".into())
        .w_full()
        .h(px(DOCK_HEADER_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .border_t_1()
        .border_color(theme.border_strong)
        .bg(theme.bg)
        .child(control)
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text)
                .child(title),
        )
}

/// The pane's Close control in the docked layout: shuts the pane, like esc.
pub(crate) fn pane_close(theme: &Theme) -> gpui::Stateful<Div> {
    div()
        .id("pane-close")
        .debug_selector(|| "pane-close".into())
        .flex_none()
        .h(px(24.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(5.0)))
        .cursor_pointer()
        .hover(|s| s.bg(crate::theme::wash(0.06)))
        .role(gpui::Role::Button)
        .aria_label("Close the pane")
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.text_muted)
        .child("Close")
        .child(key_cap(theme, "esc"))
}
