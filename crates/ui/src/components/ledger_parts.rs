//! Parts of the living-docs ledger (R23): table cells, status chips, delta
//! rows and the per-layout choices the mockup makes
//! (`docs/design/overhaul/11-directives-swarm-docs`, section C).
use super::*;
use crate::ui_style::UiLayout;

/// What each layout shows of the ledger. Guided is fully labelled, Minimal
/// has less text, Compact drops columns for a 14-inch screen; every action
/// stays reachable in all three.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LedgerLayout {
    /// The Since column (Guided).
    pub since_column: bool,
    /// The Class, Owner and Watch columns (not Compact).
    pub detail_columns: bool,
    /// The Pending filter chip and the owner-device chip (not Compact).
    pub pending_filter: bool,
    /// Extra words on labels: "Register doc…", "Owed · 1 update" (Guided).
    pub long_labels: bool,
    /// The Register form is always open below the detail pane (Guided);
    /// elsewhere the Register button opens it.
    pub register_form_open: bool,
    /// History shows open (not Compact, where a button opens it).
    pub history_open: bool,
    /// Field hints under the Register and Exempt inputs (Guided).
    pub hints: bool,
    pub detail_width: f32,
}

/// Column widths of the ledger table, shared by its header, its rows and
/// [`LedgerLayout::table_min_width`].
pub mod ledger_col {
    pub const DOT: f32 = 8.0;
    pub const CLASS: f32 = 64.0;
    pub const OWNER: f32 = 110.0;
    pub const REQS: f32 = 120.0;
    pub const STATUS: f32 = 100.0;
    pub const STATUS_LONG: f32 = 150.0;
    pub const SINCE: f32 = 96.0;
    pub const WATCH: f32 = 40.0;
    pub const OPEN: f32 = 44.0;
    /// Room kept for the document name, which takes the rest of the row.
    pub const NAME_MIN: f32 = 100.0;
    /// Gap between cells and the row's horizontal padding (both sides).
    pub const GAP: f32 = 8.0;
    pub const PADDING: f32 = 12.0;
}

impl LedgerLayout {
    pub fn status_width(&self) -> f32 {
        if self.long_labels {
            ledger_col::STATUS_LONG
        } else {
            ledger_col::STATUS
        }
    }

    /// The narrowest the table gets: its fixed columns, their gaps and
    /// padding, and room for the document name. A wider space puts the
    /// detail pane beside it; a narrower one (the right pane's Item tab)
    /// scrolls the table sideways instead of cutting columns off.
    pub fn table_min_width(&self) -> f32 {
        use ledger_col::*;
        let mut fixed = vec![DOT, REQS, self.status_width(), OPEN];
        if self.detail_columns {
            fixed.extend([CLASS, OWNER, WATCH]);
        }
        if self.since_column {
            fixed.push(SINCE);
        }
        let gaps = GAP * fixed.len() as f32;
        fixed.iter().sum::<f32>() + gaps + PADDING + NAME_MIN
    }
}

pub fn ledger_layout(theme: &Theme) -> LedgerLayout {
    let layout = theme.ui_style.layout;
    let guided = layout == UiLayout::Guided;
    let compact = layout == UiLayout::Compact;
    LedgerLayout {
        since_column: guided,
        detail_columns: !compact,
        pending_filter: !compact,
        long_labels: guided,
        register_form_open: guided,
        history_open: !compact,
        hints: guided,
        detail_width: if compact { 300.0 } else { 340.0 },
    }
}

/// The table's frame: it asks for the table's full width and shrinks to the
/// space it gets, scrolling sideways when that is narrower, so no column is
/// cut off. The table inside keeps `min_width`.
pub fn ledger_table_scroll(min_width: f32) -> Stateful<Div> {
    let mut scroll = div()
        .id("living-docs-table-scroll")
        .debug_selector(|| "living-docs-table-scroll".into())
        .flex_basis(px(min_width))
        .flex_grow_1()
        .flex_shrink_1()
        .min_w_0()
        .overflow_x_scroll();
    // GPUI otherwise maps a vertical wheel over an x-only scroller to X, so
    // the page would stop scrolling while the pointer is over the table.
    scroll.style().restrict_scroll_to_axis = Some(true);
    scroll
}

/// The colour family of a ledger status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerTone {
    Bad,
    Warn,
    Ok,
    Neutral,
}

fn tone_colour(tone: LedgerTone, theme: &Theme) -> gpui::Hsla {
    match tone {
        LedgerTone::Bad => theme.danger,
        LedgerTone::Warn => theme.warning,
        LedgerTone::Ok => theme.success,
        LedgerTone::Neutral => theme.text_muted,
    }
}

fn ledger_text_size(theme: &Theme, size: f32) -> gpui::Rems {
    crate::typography::ui_rems(size + layout_type_adjustment(theme))
}

/// A small outlined chip: status, class, REQ.
pub fn ledger_chip(label: impl Into<SharedString>, tone: LedgerTone, theme: &Theme) -> Div {
    let colour = tone_colour(tone, theme);
    div()
        .flex_none()
        .px(px(5.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(if tone == LedgerTone::Neutral {
            theme.border
        } else {
            colour.opacity(0.5)
        })
        .text_size(ledger_text_size(theme, 10.0))
        .text_color(colour)
        .child(label.into())
}

/// The status dot at the start of a row.
pub fn ledger_dot(tone: LedgerTone, theme: &Theme) -> Div {
    div()
        .flex_none()
        .size(px(7.0))
        .rounded_full()
        .bg(tone_colour(tone, theme))
}

/// A table cell of fixed width; `None` fills the rest of the row.
pub fn ledger_cell(width: Option<f32>) -> Div {
    let cell = div().flex().items_center().gap(px(4.0)).overflow_hidden();
    match width {
        Some(width) => cell.flex_none().w(px(width)),
        None => cell.flex_1().min_w_0(),
    }
}

/// The table's header row.
pub fn ledger_header_row(theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(6.0))
        .py(px(3.0))
        .border_b_1()
        .border_color(theme.border)
        .text_size(ledger_text_size(theme, 10.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_muted)
}

/// One table row: selected rows take the hover colour, drifted rows a
/// danger wash. `label` names the row for screen readers ("docs/a.md, Owed").
pub fn ledger_row(
    id: SharedString,
    label: SharedString,
    selected: bool,
    drifted: bool,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Row)
        .aria_label(label)
        .aria_selected(selected)
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(6.0))
        .py(px(3.0))
        .border_b_1()
        .border_color(theme.border.opacity(0.5))
        .text_size(ledger_text_size(theme, 11.5))
        .text_color(theme.text)
        .cursor_pointer()
        .when(drifted && !selected, |el| el.bg(theme.danger.opacity(0.06)))
        .when(selected, |el| el.bg(theme.element_active))
        .hover(|el| el.bg(theme.element_hover))
}

/// A path or commit in the monospace face, truncated.
pub fn ledger_mono(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .min_w_0()
        .truncate()
        .font_family(theme.font_mono.clone())
        .text_size(ledger_text_size(theme, 11.0))
        .child(text.into())
}

/// Muted small text: a since, a note, a hint.
pub fn ledger_note(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .min_w_0()
        .text_size(ledger_text_size(theme, 10.0))
        .text_color(theme.text_faint)
        .child(text.into())
}

/// A group heading in the detail pane, with an optional count.
pub fn ledger_group_heading(
    label: &'static str,
    count: Option<(usize, LedgerTone)>,
    theme: &Theme,
) -> Div {
    div()
        .mt(px(6.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(ledger_text_size(theme, 10.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_muted)
        .child(label)
        .when_some(count, |el, (count, tone)| {
            el.child(ledger_chip(count.to_string(), tone, theme))
        })
}

/// An owed update or a finding: its key, its text and its actions.
pub fn ledger_delta(key: impl Into<SharedString>, tone: LedgerTone, theme: &Theme) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(6.0))
        .p(px(6.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(tone_colour(tone, theme).opacity(0.35))
        .text_size(ledger_text_size(theme, 11.0))
        .text_color(theme.text)
        .child(
            div()
                .flex_none()
                .font_family(theme.font_mono.clone())
                .text_color(tone_colour(tone, theme))
                .child(key.into()),
        )
}

/// The detail pane beside the table.
pub fn ledger_pane(width: f32, theme: &Theme) -> Div {
    div()
        .debug_selector(|| "living-docs-detail".into())
        .flex_none()
        .w(px(width))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(px(8.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(theme.border)
}

/// A filter chip with its count.
pub fn ledger_filter(
    id: &'static str,
    label: &'static str,
    count: usize,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(format!("{label} {count}")))
        .aria_toggled(if on {
            gpui::Toggled::True
        } else {
            gpui::Toggled::False
        })
        .flex()
        .items_center()
        .gap(px(4.0))
        .px(px(7.0))
        .py(px(1.0))
        .rounded(px(9.0))
        .border_1()
        .border_color(if on { theme.accent } else { theme.border })
        .when(on, |el| el.bg(theme.accent_wash))
        .text_size(ledger_text_size(theme, 10.5))
        .text_color(if on { theme.text } else { theme.text_muted })
        .cursor_pointer()
        .child(label)
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(count.to_string()),
        )
}

/// A labelled field of the Register or Exempt form.
pub fn ledger_field(
    label: &'static str,
    hint: Option<&'static str>,
    input: AnyElement,
    theme: &Theme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(ledger_text_size(theme, 10.5))
                .text_color(theme.text_muted)
                .child(label),
        )
        .child(input)
        .when_some(hint, |el, hint| el.child(ledger_note(hint, theme)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(layout: UiLayout) -> LedgerLayout {
        let mut theme = Theme::default();
        theme.ui_style.layout = layout;
        ledger_layout(&theme)
    }

    #[test]
    fn table_min_width_follows_each_layouts_columns() {
        // Guided adds Since and the long Status column; Compact drops Class,
        // Owner and Watch. Each keeps 100 px for the document name.
        assert_eq!(layout(UiLayout::Guided).table_min_width(), 808.0);
        assert_eq!(layout(UiLayout::Minimal).table_min_width(), 654.0);
        assert_eq!(layout(UiLayout::Compact).table_min_width(), 416.0);
    }
}
