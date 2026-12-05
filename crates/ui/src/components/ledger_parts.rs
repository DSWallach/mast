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
    /// The Owner column, and the Class and Watch columns unless the table
    /// is narrowed ([`Self::fit_width`]) (not Compact).
    pub detail_columns: bool,
    /// The Class column (not Compact; the last dropped for width).
    pub class_column: bool,
    /// The Watch column (not Compact; dropped for width after Since).
    pub watch_column: bool,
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
            fixed.push(OWNER);
        }
        if self.class_column {
            fixed.push(CLASS);
        }
        if self.watch_column {
            fixed.push(WATCH);
        }
        if self.since_column {
            fixed.push(SINCE);
        }
        let gaps = GAP * fixed.len() as f32;
        fixed.iter().sum::<f32>() + gaps + PADDING + NAME_MIN
    }
}

impl LedgerLayout {
    /// The columns for a table `width` wide (the frame's width last frame;
    /// 0 before the first): below the minimum width it drops Since, then
    /// Watch, then Class, as each still leaves the table too wide.
    pub fn fit_width(mut self, width: f32) -> Self {
        if width <= 0.0 {
            return self;
        }
        for drop in [
            |l: &mut Self| l.since_column = false,
            |l: &mut Self| l.watch_column = false,
            |l: &mut Self| l.class_column = false,
        ] {
            if self.table_min_width() <= width {
                break;
            }
            drop(&mut self);
        }
        self
    }
}

/// Which edges of a sideways-scrolled table fade: the left once it has
/// scrolled, the right while columns remain past the frame. `offset_x` is
/// the scroll offset (0 or negative), `max_offset_x` how far it can go.
pub fn ledger_edge_fades(offset_x: f32, max_offset_x: f32) -> (bool, bool) {
    let left = offset_x < -0.5;
    let right = max_offset_x > 0.5 && offset_x > -(max_offset_x - 0.5);
    (left, right)
}

pub fn ledger_layout(theme: &Theme) -> LedgerLayout {
    let layout = theme.ui_style.layout;
    let guided = layout == UiLayout::Guided;
    let compact = layout == UiLayout::Compact;
    LedgerLayout {
        since_column: guided,
        detail_columns: !compact,
        class_column: !compact,
        watch_column: !compact,
        pending_filter: !compact,
        long_labels: guided,
        register_form_open: guided,
        history_open: !compact,
        hints: guided,
        detail_width: if compact { 300.0 } else { 340.0 },
    }
}

/// The table's frame: it asks for the table's full width and shrinks to the
/// space it gets, scrolling the table sideways on `handle`. GPUI draws no
/// horizontal scrollbar, so edge fades in `fill` show that columns lie past
/// the left or right edge.
pub fn ledger_table_scroll(
    min_width: f32,
    handle: &gpui::ScrollHandle,
    table: impl gpui::IntoElement,
    fill: gpui::Hsla,
) -> Div {
    let mut scroll = div()
        .id("living-docs-table-scroll")
        .debug_selector(|| "living-docs-table-scroll".into())
        .w_full()
        .overflow_x_scroll()
        .track_scroll(handle)
        .child(table);
    // GPUI otherwise maps a vertical wheel over an x-only scroller to X, so
    // the page would stop scrolling while the pointer is over the table.
    scroll.style().restrict_scroll_to_axis = Some(true);
    let (left, right) = ledger_edge_fades(f32::from(handle.offset().x), f32::from(handle.max_offset().x));
    let fade = |angle: f32, selector: &'static str| {
        div()
            .debug_selector(move || selector.into())
            .absolute()
            .top_0()
            .bottom_0()
            .w(px(LEDGER_FADE))
            .bg(gpui::linear_gradient(
                angle,
                gpui::linear_color_stop(fill.opacity(0.0), 0.0),
                gpui::linear_color_stop(fill, 1.0),
            ))
    };
    div()
        .relative()
        .flex_basis(px(min_width))
        .flex_grow_1()
        .flex_shrink_1()
        .min_w_0()
        .child(scroll)
        .when(left, |el| el.child(fade(270.0, "living-docs-fade-left").left_0()))
        .when(right, |el| el.child(fade(90.0, "living-docs-fade-right").right_0()))
}

/// Width of the table's edge fades.
const LEDGER_FADE: f32 = 28.0;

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
    fn a_narrow_frame_drops_since_then_watch_then_class() {
        let guided = layout(UiLayout::Guided);
        assert_eq!(guided.fit_width(0.0), guided, "unmeasured: every column");
        assert_eq!(guided.fit_width(900.0), guided);
        let one = guided.fit_width(800.0);
        assert!(!one.since_column && one.watch_column && one.class_column);
        let two = guided.fit_width(700.0);
        assert!(!two.since_column && !two.watch_column && two.class_column);
        let three = guided.fit_width(400.0);
        assert!(!three.since_column && !three.watch_column && !three.class_column);
        assert!(three.detail_columns, "Owner stays");
        let compact = layout(UiLayout::Compact);
        assert_eq!(compact.fit_width(200.0), compact, "Compact has none of the three");
    }

    #[test]
    fn edge_fades_follow_the_scroll() {
        assert_eq!(ledger_edge_fades(0.0, 0.0), (false, false), "the table fits");
        assert_eq!(ledger_edge_fades(0.0, 120.0), (false, true), "columns past the right edge");
        assert_eq!(ledger_edge_fades(-60.0, 120.0), (true, true), "scrolled part way");
        assert_eq!(ledger_edge_fades(-120.0, 120.0), (true, false), "scrolled to the end");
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
