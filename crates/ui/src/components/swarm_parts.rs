//! Parts of the project Swarm section (R21, R22): the Leads and matrix
//! tables, their chips, the REQ progress bar and the quota meters.
use crate::theme::Theme;
use gpui::{div, prelude::*, px, Div, ElementId, Hsla, SharedString, Stateful};

fn table_text(theme: &Theme) -> gpui::Rems {
    crate::typography::ui_rems(12.0 + super::layout_type_adjustment(theme))
}

fn small_text(theme: &Theme) -> gpui::Rems {
    crate::typography::ui_rems(10.5 + super::layout_type_adjustment(theme))
}

/// A sub-block of the section ("Active Leads", "Verification matrix"): a
/// bordered card on the page background.
pub(crate) fn swarm_block(selector: &'static str, theme: &Theme) -> Div {
    div()
        .debug_selector(move || selector.into())
        .flex()
        .flex_col()
        .min_w_0()
        .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
}

/// The block's header line: title, then summary text and chips.
pub(crate) fn swarm_block_header(title: SharedString, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(6.0 * super::layout_spacing(theme)))
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme.border)
        .text_size(table_text(theme))
        .child(
            div()
                .text_color(theme.text)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(title),
        )
}

/// A strip inside a block (filters, notes), padded like the header.
pub(crate) fn swarm_block_strip(theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(6.0 * super::layout_spacing(theme)))
        .px(px(10.0))
        .py(px(6.0))
        .text_size(small_text(theme))
        .text_color(theme.text_muted)
}

/// The column header row of a table.
pub(crate) fn swarm_table_head(theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(4.0))
        .border_b_1()
        .border_color(theme.border)
        .text_size(small_text(theme))
        .text_color(theme.text_faint)
}

/// One table row at the layout's row height. `wash` tints a row that needs
/// attention; the caller attaches the click.
pub(crate) fn swarm_table_row(
    id: impl Into<ElementId>,
    wash: Option<Hsla>,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.element_hover;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .min_h(px(theme.ui_style.tokens.sidebar_row_compact_h))
        .border_b_1()
        .border_color(theme.border)
        .text_size(table_text(theme))
        .text_color(theme.text)
        .when_some(wash, |row, wash| row.bg(wash))
        .hover(move |row| row.bg(hover))
}

/// A fixed-width cell.
pub(crate) fn swarm_cell(width: f32) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(px(4.0))
}

/// The cell that takes the remaining width.
pub(crate) fn swarm_grow_cell() -> Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(px(4.0))
}

/// A small status chip: `color` text on its own faint wash, or an outline
/// chip when `outline`.
pub(crate) fn swarm_chip(
    label: impl Into<SharedString>,
    color: Hsla,
    outline: bool,
    theme: &Theme,
) -> Div {
    div()
        .flex_none()
        .px(px(5.0))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(4.0)))
        .text_size(small_text(theme))
        .whitespace_nowrap()
        .text_color(color)
        .when(outline, |chip| {
            chip.border_1().border_color(theme.border_strong)
        })
        .when(!outline, |chip| chip.bg(color.opacity(0.14)))
        .child(label.into())
}

/// A matrix filter chip with its count; the caller attaches the click.
pub(crate) fn swarm_filter_chip(
    selector: &'static str,
    label: &'static str,
    count: usize,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(selector)
        .debug_selector(move || selector.into())
        .flex()
        .items_center()
        .gap(px(4.0))
        .px(px(7.0))
        .py(px(1.0))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(10.0)))
        .cursor_pointer()
        .border_1()
        .text_size(small_text(theme))
        .when(on, |chip| {
            chip.border_color(theme.accent)
                .bg(theme.accent_wash)
                .text_color(theme.text)
        })
        .when(!on, |chip| {
            chip.border_color(theme.border)
                .text_color(theme.text_muted)
                .hover(|c| c.text_color(theme.text))
        })
        .child(label)
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(count.to_string()),
        )
}

/// The REQ progress bar: one segment per state, sized by its row count.
pub(crate) fn swarm_segment_bar(
    segments: &[(usize, Hsla)],
    tooltip: SharedString,
    theme: &Theme,
) -> Stateful<Div> {
    let total: usize = segments.iter().map(|(n, _)| n).sum();
    let radius = theme.ui_style.tokens.control_radius.unwrap_or(3.0);
    div()
        .id("swarm-req-bar")
        .debug_selector(|| "swarm-req-bar".into())
        .flex()
        .flex_none()
        .w(px(140.0))
        .h(px(6.0))
        .rounded(px(radius))
        .overflow_hidden()
        .bg(crate::theme::wash(0.12))
        .tooltip(move |_, cx| {
            cx.new(|_| crate::work_outline::chips::TextTooltip(tooltip.clone()))
                .into()
        })
        .children(segments.iter().filter(|(n, _)| *n > 0).map(|(n, color)| {
            div()
                .h_full()
                .bg(*color)
                .w(gpui::relative(*n as f32 / total.max(1) as f32))
        }))
}

/// A quota meter, filled to `fraction` in `color`.
pub(crate) fn swarm_meter(fraction: f32, color: Hsla, theme: &Theme) -> Div {
    let radius = theme.ui_style.tokens.control_radius.unwrap_or(2.0);
    div()
        .flex_1()
        .min_w(px(40.0))
        .h(px(5.0))
        .rounded(px(radius))
        .bg(crate::theme::wash(0.12))
        .child(
            div()
                .h_full()
                .rounded(px(radius))
                .bg(color)
                .w(gpui::relative(fraction.clamp(0.0, 1.0))),
        )
}

/// The provider's one-letter badge on a quota line.
pub(crate) fn swarm_provider_badge(letter: &'static str, theme: &Theme) -> Div {
    div()
        .flex_none()
        .size(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(4.0)))
        .bg(theme.element_hover)
        .text_size(small_text(theme))
        .text_color(theme.text_muted)
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(letter)
}

/// Monospace text for REQ ids and commands.
pub(crate) fn swarm_mono(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .font_family(theme.font_mono.clone())
        .text_size(small_text(theme))
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(text.into())
}

/// A line of secondary text inside a block.
pub(crate) fn swarm_note(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .px(px(10.0))
        .py(px(4.0))
        .text_size(small_text(theme))
        .text_color(theme.text_muted)
        .child(text.into())
}

/// A block's padded body at table type size, for the quota and docs lines.
pub(crate) fn swarm_block_body(gap: f32, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(gap))
        .px(px(10.0))
        .py(px(6.0))
        .text_size(table_text(theme))
        .text_color(theme.text)
}
