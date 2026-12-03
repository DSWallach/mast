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

impl LedgerLayout {
    /// The narrowest the table may get: its fixed columns, their gaps and
    /// padding, and room for the document name. Below it the detail pane
    /// wraps under the table instead of the columns squeezing out the name.
    pub fn table_min_width(&self) -> f32 {
        let mut fixed = vec![
            8.0,
            120.0,
            if self.long_labels { 150.0 } else { 100.0 },
            44.0,
        ];
        if self.detail_columns {
            fixed.extend([64.0, 110.0, 40.0]);
        }
        if self.since_column {
            fixed.push(96.0);
        }
        let gaps = 8.0 * fixed.len() as f32;
        fixed.iter().sum::<f32>() + gaps + 12.0 + 100.0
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
/// danger wash.
pub fn ledger_row(id: SharedString, selected: bool, drifted: bool, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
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

    fn layout(guided: bool, compact: bool) -> LedgerLayout {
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

    #[test]
    fn table_min_width_leaves_room_for_the_document_name() {
        // Fixed columns + 8 px per gap + 12 px padding + 100 px for the name.
        assert_eq!(layout(false, true).table_min_width(), 272.0 + 32.0 + 112.0);
        assert_eq!(layout(false, false).table_min_width(), 486.0 + 56.0 + 112.0);
        assert_eq!(layout(true, false).table_min_width(), 632.0 + 64.0 + 112.0);
    }
}
