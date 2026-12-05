//! UI overhaul pages 03 and 04 (R12, R13): the tables that replace card lists
//! on the work item page, the header facts, the glance rail, and the Needs you
//! filter strip and origin column. The pages read layout through
//! `StyleBehavior`; sizes and type follow the layout tokens here.
use super::*;

/// One column of a [`details_table`]: its header label, a fixed width (or
/// `None` to take the remaining space) and whether it is right aligned.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableColumn {
    pub label: &'static str,
    pub width: Option<f32>,
    pub numeric: bool,
}

impl TableColumn {
    pub const fn flex(label: &'static str) -> Self {
        Self {
            label,
            width: None,
            numeric: false,
        }
    }

    pub const fn fixed(label: &'static str, width: f32) -> Self {
        Self {
            label,
            width: Some(width),
            numeric: false,
        }
    }

    pub const fn numeric(label: &'static str, width: f32) -> Self {
        Self {
            label,
            width: Some(width),
            numeric: true,
        }
    }
}

fn table_cell_frame(column: &TableColumn, theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    let cell = div()
        .flex()
        .items_center()
        .gap(px(4.0 * scale))
        .min_w_0()
        .overflow_hidden();
    // Text columns give way before the flexible one drops below its floor;
    // numbers, dots and actions keep their width.
    let cell = match column.width {
        Some(width) if !column.numeric && !column.label.is_empty() => cell
            .flex_shrink(1.0)
            .flex_basis(px(width * scale))
            .min_w(px(48.0 * scale)),
        Some(width) => cell.flex_none().w(px(width * scale)),
        None => cell.flex_1().min_w(px(120.0 * scale)),
    };
    if column.numeric {
        cell.justify_end()
    } else {
        cell
    }
}

/// A table body with its header row. Rows come from [`details_table_row`].
pub fn details_table(selector: &'static str, columns: &[TableColumn], theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    let header =
        div()
            .flex()
            .items_center()
            .gap(px(8.0 * scale))
            .h(px(24.0 * scale))
            .px(px(8.0 * scale))
            .border_b_1()
            .border_color(theme.border)
            .text_size(crate::typography::ui_rems(
                10.5 + super::layout_type_adjustment(theme),
            ))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme.text_faint)
            .children(columns.iter().map(|column| {
                table_cell_frame(column, theme).child(SharedString::from(column.label))
            }));
    div()
        .debug_selector(move || selector.into())
        .flex()
        .flex_col()
        .w_full()
        .child(header)
}

/// One table row at the layout's row height.
pub fn details_table_row(id: impl Into<gpui::ElementId>, theme: &Theme) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.0 * scale))
        .h(px(theme.ui_style.tokens.sidebar_row_compact_h.max(24.0)))
        .px(px(8.0 * scale))
        .border_b_1()
        .border_color(theme.border.opacity(0.5))
        .text_size(crate::typography::ui_rems(
            12.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text)
        .hover(|el| el.bg(theme.element_hover))
}

/// A cell sized by its column.
pub fn details_table_cell(column: &TableColumn, theme: &Theme) -> Div {
    table_cell_frame(column, theme)
}

/// Text in a cell, truncated to the cell; `muted` for secondary values.
pub fn details_table_text(text: impl Into<SharedString>, muted: bool, theme: &Theme) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_color(if muted { theme.text_muted } else { theme.text })
        .child(text.into())
}

/// A small status dot for a table row or a glance line.
pub fn fact_dot(color: gpui::Hsla) -> Div {
    div().flex_none().size(px(7.0)).rounded_full().bg(color)
}

/// How a header fact chip reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactTone {
    /// Outlined, muted: a plain fact (branch, waiting, project).
    Line,
    /// Filled neutral: a count (working chats).
    Plain,
    /// Amber: something needs you.
    Warning,
}

/// One header fact on the item page, drawn as a chip, with an optional
/// status dot before the label (Minimal's bare counts).
pub fn item_fact_chip(
    selector: &'static str,
    dot: Option<gpui::Hsla>,
    label: impl Into<SharedString>,
    tone: FactTone,
    theme: &Theme,
) -> Div {
    let (text, border, fill) = match tone {
        FactTone::Line => (theme.text_muted, theme.border, None),
        FactTone::Plain => (theme.text, theme.border, Some(theme.element_hover)),
        FactTone::Warning => (
            theme.warning,
            theme.warning.opacity(0.5),
            Some(theme.warning.opacity(0.12)),
        ),
    };
    div()
        .debug_selector(move || selector.into())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.0))
        .px(px(7.0))
        .py(px(1.0))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(9.0)))
        .border_1()
        .border_color(border)
        .when_some(fill, |el, fill| el.bg(fill))
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(text)
        .when_some(dot, |el, dot| el.child(fact_dot(dot)))
        .child(label.into())
}

/// The chip that names a role chat (the item's Manager): an initial in a
/// disc, then the chat's title. Neutral: D-68 keeps role hues on Overview
/// rail rows only.
pub fn role_chat_chip(
    id: &'static str,
    initial: &'static str,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.0))
        .pl(px(3.0))
        .pr(px(7.0))
        .py(px(1.0))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(9.0)))
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .hover(|el| el.bg(theme.element_hover))
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text)
        .child(
            div()
                .flex_none()
                .size(px(14.0))
                .rounded_full()
                .bg(theme.text_muted)
                .flex()
                .items_center()
                .justify_center()
                .text_size(crate::typography::ui_rems(8.0))
                .text_color(theme.identity_foreground(theme.text_muted))
                .child(initial),
        )
        .child(div().max_w(px(220.0)).truncate().child(label.into()))
}

/// The faint path line above the title (Guided): `Masts › Item · item 4faa6e21`.
pub fn item_path_line(text: String, theme: &Theme) -> Div {
    div()
        .debug_selector(|| "work-item-path-line".into())
        .text_size(crate::typography::ui_rems(
            11.5 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_faint)
        .truncate()
        .child(SharedString::from(text))
}

/// The side column's width.
pub const SIDE_COLUMN_WIDTH: f32 = 300.0;
/// The narrowest the page body may get beside the side column; the sections'
/// tables (Living docs, Chats) need about this much to stay readable.
pub const SIDE_COLUMN_MAIN_MIN: f32 = 420.0;

/// Whether a content area `width` px wide fits the side column beside the
/// sections: the column, the gap between them and `SIDE_COLUMN_MAIN_MIN`.
pub fn side_column_fits(width: f32, theme: &Theme) -> bool {
    width >= SIDE_COLUMN_WIDTH + 14.0 * super::layout_spacing(theme) + SIDE_COLUMN_MAIN_MIN
}

/// The page body (its sections) beside a side column of cards.
pub fn page_with_side_column(
    main: Vec<gpui::AnyElement>,
    rail: Vec<gpui::AnyElement>,
    theme: &Theme,
) -> Div {
    page_with_side_cards(main, rail, true, theme)
}

/// The page body with its side cards: beside the sections when `beside`,
/// else stacked full width below them, so a narrow page keeps every card
/// without squeezing the sections.
pub fn page_with_side_cards(
    main: Vec<gpui::AnyElement>,
    rail: Vec<gpui::AnyElement>,
    beside: bool,
    theme: &Theme,
) -> Div {
    let scale = super::layout_spacing(theme);
    let grid = theme.ui_style.tokens.grid.unwrap_or(12.0);
    div()
        .flex()
        .when(beside, |el| el.items_start())
        .when(!beside, |el| el.flex_col())
        .gap(px(if beside { 14.0 } else { grid } * scale))
        .w_full()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(theme.ui_style.tokens.grid.unwrap_or(12.0) * scale))
                .children(main),
        )
        .child(
            div()
                .debug_selector(move || if beside { "page-side-column" } else { "page-side-stacked" }.into())
                .flex_none()
                .when(beside, |el| el.w(px(SIDE_COLUMN_WIDTH)))
                .when(!beside, |el| el.w_full())
                .flex()
                .flex_col()
                .gap(px(8.0 * scale))
                .children(rail),
        )
}

/// One card in a side column: a title and its lines.
pub fn side_card(selector: &'static str, title: impl Into<SharedString>, theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    div()
        .debug_selector(move || selector.into())
        .flex()
        .flex_col()
        .gap(px(2.0 * scale))
        .p(px(10.0 * scale))
        .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(8.0)))
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .pb(px(4.0 * scale))
                .text_size(crate::typography::ui_rems(
                    11.5 + super::layout_type_adjustment(theme),
                ))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(title.into()),
        )
}

/// A key and its value in a side card. The caller appends the value.
pub fn glance_row(key: impl Into<SharedString>, theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    div()
        .flex()
        .items_center()
        .gap(px(6.0 * scale))
        .min_h(px(22.0 * scale))
        .min_w_0()
        .text_size(crate::typography::ui_rems(
            12.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text)
        .child(
            div()
                .flex_none()
                .w(px(84.0))
                .text_color(theme.text_muted)
                .child(key.into()),
        )
}

/// A value too long for the card, truncated.
pub fn glance_value(text: impl Into<SharedString>, mono: bool, theme: &Theme) -> Div {
    div()
        .min_w_0()
        .flex_1()
        .truncate()
        .when(mono, |el| el.font_family(theme.font_mono.clone()))
        .child(text.into())
}

/// Secondary text in a side card: an empty state or a data gap.
pub fn side_card_note(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_faint)
        .child(text.into())
}

/// A key hint: the key in a keycap and what it does.
pub fn key_hint(key: impl Into<SharedString>, what: &'static str, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted)
        .child(
            div()
                .px(px(4.0))
                .rounded(px(3.0))
                .border_1()
                .border_color(theme.border)
                .font_family(theme.font_mono.clone())
                .child(key.into()),
        )
        .child(what)
}

/// One filter chip on Needs you: the kind and its count.
pub fn needs_filter_chip(
    selector: String,
    label: &'static str,
    count: usize,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.0))
        .px(px(8.0 * scale))
        .h(px(22.0 * scale))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(11.0)))
        .border_1()
        .border_color(if on {
            theme.accent.opacity(0.6)
        } else {
            theme.border
        })
        .when(on, |el| el.bg(theme.accent.opacity(0.10)))
        .cursor_pointer()
        .hover(|el| el.bg(theme.element_hover))
        .text_size(crate::typography::ui_rems(
            11.5 + super::layout_type_adjustment(theme),
        ))
        .text_color(if on { theme.accent } else { theme.text_muted })
        .child(label)
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(SharedString::from(count.to_string())),
        )
}

/// The strip the filter chips sit in.
pub fn needs_filter_strip(theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    div()
        .debug_selector(|| "needs-you-filters".into())
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0 * scale))
        .px(px(6.0))
        .pb(px(4.0 * scale))
}

/// "Choice · P1" above a card's title (Guided).
pub fn needs_kind_label(text: String, theme: &Theme) -> Div {
    div()
        .text_size(crate::typography::ui_rems(
            10.5 + super::layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_faint)
        .child(SharedString::from(crate::popover::tracked_upper(&text)))
}

/// The origin chat's last turns, set apart as a quote in the origin column:
/// each turn's speaker over its text, clamped to a few lines.
pub fn origin_tail(turns: Vec<(&'static str, String)>, theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    let adjust = super::layout_type_adjustment(theme);
    let lines = if theme.ui_style.behavior.secondary_surfaces {
        4
    } else {
        3
    };
    div()
        .debug_selector(|| "needs-you-origin-tail".into())
        .mt(px(4.0 * scale))
        .p(px(8.0 * scale))
        .flex()
        .flex_col()
        .gap(px(6.0 * scale))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .bg(theme.element_hover)
        .children(turns.into_iter().enumerate().map(|(ix, (speaker, text))| {
            div()
                .debug_selector(move || format!("needs-you-origin-turn-{ix}"))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(10.5 + adjust))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_faint)
                        .child(speaker),
                )
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(12.0 + adjust))
                        .text_color(theme.text)
                        .line_clamp(lines)
                        .child(SharedString::from(text)),
                )
        }))
}
