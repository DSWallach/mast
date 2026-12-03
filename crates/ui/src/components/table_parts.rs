//! Tables, KPI tiles and segmented filters for the tool pages (R15, R16):
//! the Token usage ledger, the Accounts caps and the Scheduled task table.
//! One row per record on the page background behind a 1 px border; numbers
//! in the monospace face, right-aligned.

use crate::theme::Theme;
use gpui::{Div, Hsla, SharedString, div, prelude::*, px};

fn row_height(theme: &Theme) -> f32 {
    theme.ui_style.tokens.sidebar_row_compact_h.max(24.0) + 4.0
}

fn cell_text(theme: &Theme) -> gpui::Rems {
    crate::typography::ui_rems(12.5 + super::layout_type_adjustment(theme))
}

/// The table's frame: page background, 1 px border, clipped corners.
pub(crate) fn data_table(theme: &Theme) -> Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(8.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.page_bg())
        .overflow_hidden()
        .text_size(cell_text(theme))
}

/// The header row: muted labels over a bottom rule.
pub(crate) fn table_header(theme: &Theme) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(10.0))
        .px(px(10.0))
        .h(px(row_height(theme) - 2.0))
        .border_b_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(11.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text_muted)
}

/// One record. `selected` takes the hover tint and an accent edge.
pub(crate) fn table_row(theme: &Theme, selected: bool) -> Div {
    let hover = theme.element_hover;
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(10.0))
        .px(px(10.0))
        .min_h(px(row_height(theme)))
        .border_b_1()
        .border_color(theme.border)
        .when(selected, |el| el.bg(theme.inset_bg()))
        .hover(move |s| s.bg(hover))
}

/// A text cell: fixed `width`, or the flexible one when `None`.
pub(crate) fn cell(width: Option<f32>) -> Div {
    let cell = div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis();
    match width {
        Some(w) => cell.flex_none().w(px(w)),
        None => cell.flex_1(),
    }
}

/// A numeric cell: monospace, right-aligned.
pub(crate) fn num_cell(theme: &Theme, width: f32) -> Div {
    cell(Some(width))
        .flex()
        .justify_end()
        .font_family(theme.font_mono.clone())
}

/// A coloured dot for a row's state.
pub(crate) fn state_dot(color: Hsla) -> Div {
    div().flex_none().size(px(7.0)).rounded_full().bg(color)
}

/// A small chip: `on` tints it with the accent.
pub(crate) fn chip(theme: &Theme, label: impl Into<SharedString>, color: Option<Hsla>) -> Div {
    let color = color.unwrap_or(theme.text_muted);
    div()
        .flex_none()
        .px(px(6.0))
        .h(px(18.0))
        .flex()
        .items_center()
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(color.opacity(0.4))
        .text_color(color)
        .text_size(crate::typography::ui_rems(10.5))
        .child(label.into())
}

/// A KPI tile: label, value, and an optional muted note under it.
pub(crate) fn kpi_tile(
    theme: &Theme,
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    note: Option<SharedString>,
) -> Div {
    div()
        .flex_1()
        .min_w(px(96.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .p(px(10.0))
        .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(8.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.page_bg())
        .child(
            div()
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.text_muted)
                .child(label.into()),
        )
        .child(
            div()
                .text_size(crate::typography::ui_rems(
                    18.0 + super::layout_type_adjustment(theme),
                ))
                .font_family(theme.font_mono.clone())
                .text_color(theme.text)
                .child(value.into()),
        )
        .when_some(note, |el, note| {
            el.child(
                div()
                    .text_size(crate::typography::ui_rems(10.5))
                    .text_color(theme.text_faint)
                    .child(note),
            )
        })
}

/// The row of KPI tiles.
pub(crate) fn kpi_row() -> Div {
    div().w_full().flex().flex_wrap().gap(px(8.0))
}

/// A segmented control's frame; add [`segment`]s.
pub(crate) fn segmented(theme: &Theme) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .p(px(2.0))
        .gap(px(2.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .bg(theme.inset_bg())
}

/// One choice in a [`segmented`] control.
pub(crate) fn segment(theme: &Theme, label: impl Into<SharedString>, on: bool) -> Div {
    let hover = theme.element_hover;
    div()
        .flex_none()
        .h(px(22.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(5.0)))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(11.5))
        .text_color(if on { theme.text } else { theme.text_muted })
        .when(on, |el| {
            el.bg(theme.page_bg()).border_1().border_color(theme.border)
        })
        .when(!on, move |el| el.hover(move |s| s.bg(hover)))
        .child(label.into())
}

/// A page's top bar: title on the left, controls after it.
pub(crate) fn page_topbar(theme: &Theme) -> Div {
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .text_size(cell_text(theme))
}

/// A collapsible section header in a pane: `▾ Title` and trailing chips.
pub(crate) fn pane_section_header(
    theme: &Theme,
    title: impl Into<SharedString>,
    open: bool,
) -> Div {
    let hover = theme.element_hover;
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(6.0))
        .h(px(26.0))
        .px(px(4.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .font_weight(gpui::FontWeight::MEDIUM)
        .child(
            div()
                .w(px(10.0))
                .text_color(theme.text_faint)
                .child(if open { "▾" } else { "▸" }),
        )
        .child(title.into())
}

/// A side rail's group heading (the Artifacts contents rail): small faint
/// type with room above it to separate groups.
pub(crate) fn rail_label(theme: &Theme) -> Div {
    div()
        .pt(px(10.0))
        .px(px(8.0))
        .pb(px(2.0))
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(theme.text_faint)
}

/// A side rail's footnote line, in the heading's small faint type.
pub(crate) fn rail_note(theme: &Theme) -> Div {
    div()
        .px(px(8.0))
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(theme.text_faint)
}
