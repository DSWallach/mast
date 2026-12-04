//! The overhaul's dialog kit (R14, page 05): a card in three bands (header,
//! body, footer), labelled fields with Guided hints, one-line radio options,
//! checkboxes, segmented choices and footer key chips. Start Chat, New item
//! and Hand off use it.
//!
//! Layout differences come from `StyleBehavior`: `detail_columns` (Guided)
//! shows hints, paths and keys; `secondary_columns` (Minimal and Guided)
//! keeps optional rows and paths that Compact drops; `labels` picks the long
//! or short wording.

use crate::theme::Theme;
use crate::ui_style::LabelMode;
use gpui::{div, prelude::*, px, AnyElement, Div, ElementId, Hsla, SharedString, Stateful};

/// Which width a dialog takes: Start Chat is wide, the others small.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogWidth {
    Wide,
    Small,
}

/// The mockup's widths: 640 and 520, or 560 and 460 in Compact.
pub fn dialog_width(theme: &Theme, width: DialogWidth) -> f32 {
    let full = theme.ui_style.behavior.secondary_columns;
    match (width, full) {
        (DialogWidth::Wide, true) => 640.0,
        (DialogWidth::Wide, false) => 560.0,
        (DialogWidth::Small, true) => 520.0,
        (DialogWidth::Small, false) => 460.0,
    }
}

/// Whether the layout shows a Guided-only detail (hint, path, key).
pub fn shows_detail(theme: &Theme) -> bool {
    theme.ui_style.behavior.detail_columns
}

/// Whether the layout keeps an optional row Compact drops.
pub fn shows_optional(theme: &Theme) -> bool {
    theme.ui_style.behavior.secondary_columns
}

/// The long label in Guided, the short one elsewhere.
pub fn label_for(theme: &Theme, long: &'static str, short: &'static str) -> &'static str {
    if theme.ui_style.behavior.labels == LabelMode::All {
        long
    } else {
        short
    }
}

fn pad_x(theme: &Theme) -> f32 {
    if shows_optional(theme) {
        18.0
    } else {
        14.0
    }
}

/// The card, with no padding of its own: its bands pad themselves.
pub fn dialog_frame(theme: &Theme, width: DialogWidth, viewport_width: f32) -> Div {
    crate::popover::dialog_card(theme)
        .p_0()
        .rounded(px(14.0))
        .overflow_hidden()
        .w(px(
            dialog_width(theme, width).min((viewport_width - 32.0).max(0.0))
        ))
}

/// The header band: the title, then whatever the caller adds (chips, a
/// spacer and a trailing path).
pub fn dialog_header(theme: &Theme, title: impl Into<SharedString>) -> Div {
    let compact = !shows_optional(theme);
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(10.0))
        .min_w_0()
        .px(px(pad_x(theme)))
        .pt(px(if compact { 10.0 } else { 14.0 }))
        .pb(px(if compact { 6.0 } else { 10.0 }))
        .child(
            div()
                .flex_none()
                .text_size(crate::typography::ui_rems(
                    theme.ui_style.tokens.title_size.unwrap_or(15.0),
                ))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(title.into()),
        )
}

/// A chip in the header: the item a chat starts in, or the role handing off.
pub fn dialog_header_chip(theme: &Theme, text: impl Into<SharedString>, accent: bool) -> Div {
    div()
        .flex_none()
        .max_w(px(260.0))
        .truncate()
        .px(px(8.0))
        .py(px(1.0))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(999.0)))
        .border_1()
        .border_color(if accent {
            theme.accent.opacity(0.5)
        } else {
            theme.border
        })
        .when(accent, |el| el.bg(theme.accent.opacity(0.10)))
        .text_size(crate::typography::ui_rems(12.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text)
        .child(text.into())
}

/// A small status chip (`chip warn tiny`, `chip ok tiny`).
pub fn dialog_tag(theme: &Theme, text: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .flex_none()
        .px(px(6.0))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(999.0)))
        .bg(color.opacity(0.14))
        .text_size(crate::typography::ui_rems(10.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(color)
        .child(text.into())
}

/// Faint trailing text in the header (the item's path).
pub fn dialog_header_path(theme: &Theme, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(crate::typography::ui_rems(11.5))
        .text_color(theme.text_faint)
        .child(text.into())
}

/// The body band. The caller makes it scroll.
pub fn dialog_body_band(theme: &Theme, id: &'static str) -> Stateful<Div> {
    let compact = !shows_optional(theme);
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .px(px(pad_x(theme)))
        .pt(px(if compact { 2.0 } else { 4.0 }))
        .pb(px(if compact { 10.0 } else { 14.0 }))
}

/// The footer band: a rule above, meta on the left, buttons on the right.
pub fn dialog_footer(theme: &Theme) -> Div {
    let compact = !shows_optional(theme);
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(8.0))
        .border_t_1()
        .border_color(theme.border)
        .px(px(pad_x(theme)))
        .pt(px(if compact { 8.0 } else { 10.0 }))
        .pb(px(if compact { 10.0 } else { 14.0 }))
}

/// Muted meta text in the footer.
pub fn dialog_footer_meta(theme: &Theme, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(crate::typography::ui_rems(11.5))
        .text_color(theme.text_muted)
        .child(text.into())
}

/// A footer button's key chip, shown only in Guided.
pub fn dialog_key(theme: &Theme, combo: &str) -> Option<Div> {
    shows_detail(theme).then(|| crate::work_outline::hints::kbd_chip(theme, combo).ml(px(6.0)))
}

/// A field: label above its control, spaced by the layout.
pub fn dialog_field_block(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .min_w_0()
        .mb(px(if shows_optional(theme) { 10.0 } else { 7.0 }))
}

/// A field label (`.field label`), with an optional faint suffix.
pub fn dialog_label(
    theme: &Theme,
    text: impl Into<SharedString>,
    suffix: Option<SharedString>,
) -> Div {
    div()
        .flex()
        .items_baseline()
        .gap(px(6.0))
        .text_size(crate::typography::ui_rems(12.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_muted)
        .child(text.into())
        .children(suffix.map(|suffix| {
            div()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_faint)
                .child(suffix)
        }))
}

/// A hint under a field (`.hint`).
pub fn dialog_hint(theme: &Theme, selector: &'static str, text: impl Into<SharedString>) -> Div {
    div()
        .debug_selector(move || selector.into())
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.text_faint)
        .child(text.into())
}

/// Two or three equal columns (`.grid2`, `.grid3`).
pub fn dialog_grid(children: Vec<AnyElement>) -> Div {
    div().flex().gap(px(14.0)).children(
        children
            .into_iter()
            .map(|child| div().flex_1().min_w_0().child(child)),
    )
}

/// The segmented control's track (`.seg`); add [`dialog_segment`]s to it.
pub fn dialog_segments(theme: &Theme) -> Div {
    div()
        .flex()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.inset_bg())
}

/// One segment; the caller adds the click.
pub fn dialog_segment(
    theme: &Theme,
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    on: bool,
) -> Stateful<Div> {
    let compact = !shows_optional(theme);
    let text: SharedString = text.into();
    div()
        .id(id)
        .role(gpui::Role::RadioButton)
        .aria_label(text.clone())
        .aria_toggled(toggled(on))
        .flex_1()
        .flex()
        .justify_center()
        .px(px(if compact { 7.0 } else { 9.0 }))
        .h(px(if compact { 18.0 } else { 22.0 }))
        .items_center()
        .rounded(px(4.0))
        .cursor_pointer()
        .whitespace_nowrap()
        .text_size(crate::typography::ui_rems(if compact {
            11.0
        } else {
            12.0
        }))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(if on { theme.text } else { theme.text_muted })
        .when(on, |el| el.bg(theme.surface_raised).shadow_sm())
        .when(!on, |el| el.hover(|el| el.text_color(theme.text)))
        .child(text)
}

/// The accessible checked state of a radio, checkbox or segment.
fn toggled(on: bool) -> gpui::Toggled {
    if on {
        gpui::Toggled::True
    } else {
        gpui::Toggled::False
    }
}

/// A dropdown-looking button (`.dd`); the caller adds the click.
pub fn dialog_dropdown(
    theme: &Theme,
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .h(px(theme.ui_style.tokens.control_size))
        .px(px(8.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.input_bg)
        .cursor_pointer()
        .hover(|el| el.border_color(theme.border_strong))
        .text_size(crate::typography::ui_rems(12.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text)
        .child(div().flex_1().min_w_0().truncate().child(text.into()))
        .child(
            crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                .flex_none()
                .size(px(10.0))
                .text_color(theme.text_muted),
        )
}

/// A text input's frame (`.input`), accent-ringed when it has focus.
pub fn dialog_input(theme: &Theme, input: AnyElement, focused: bool) -> Div {
    div()
        .w_full()
        .min_h(px(theme.ui_style.tokens.control_size))
        .flex()
        .items_center()
        .px(px(9.0))
        .py(px(3.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(if focused { theme.accent } else { theme.border })
        .bg(theme.input_bg)
        .text_size(crate::typography::ui_rems(13.0))
        .child(div().flex_1().min_w_0().child(input))
}

/// A multi-line text area's frame (`.ta`).
pub fn dialog_textarea(theme: &Theme, input: AnyElement, min_height: f32) -> Div {
    let compact = !shows_optional(theme);
    div()
        .w_full()
        .min_h(px(if compact {
            min_height * 0.75
        } else {
            min_height
        }))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.input_bg)
        .text_size(crate::typography::ui_rems(12.5))
        .child(input)
}

/// One radio option on one line (`.radio .o`): the dot, the label, and a
/// muted detail pushed right that truncates first. The caller adds the click
/// and any trailing chip.
pub fn dialog_radio(
    theme: &Theme,
    id: impl Into<ElementId>,
    on: bool,
    label: impl Into<SharedString>,
    detail: Option<SharedString>,
) -> Stateful<Div> {
    let compact = !shows_optional(theme);
    let label: SharedString = label.into();
    div()
        .id(id)
        .role(gpui::Role::RadioButton)
        .aria_label(label.clone())
        .aria_toggled(toggled(on))
        .flex()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .px(px(if compact { 7.0 } else { 9.0 }))
        .py(px(if compact { 3.0 } else { 6.0 }))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(if on { theme.accent } else { theme.border })
        .when(on, |el| el.bg(theme.accent.opacity(0.08)))
        .cursor_pointer()
        .whitespace_nowrap()
        .text_size(crate::typography::ui_rems(if compact {
            12.0
        } else {
            12.5
        }))
        .text_color(theme.text)
        .child(
            div()
                .flex_none()
                .size(px(12.0))
                .rounded_full()
                .when(on, |el| el.border_4())
                .when(!on, |el| el.border_1())
                .border_color(if on {
                    theme.accent
                } else {
                    theme.border_strong
                }),
        )
        // The label truncates instead of overflowing a narrow (Compact) column.
        .child(div().min_w_0().truncate().child(label))
        .children(detail.map(|detail| {
            div()
                .ml_auto()
                .min_w_0()
                .truncate()
                .font_family(theme.font_mono.clone())
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.text_muted)
                .child(detail)
        }))
}

/// A checkbox row (`.chk`); the caller adds the click.
pub fn dialog_check(
    theme: &Theme,
    id: impl Into<ElementId>,
    on: bool,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    let label: SharedString = label.into();
    div()
        .id(id)
        .role(gpui::Role::CheckBox)
        .aria_label(label.clone())
        .aria_toggled(toggled(on))
        .flex()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(theme.text)
        .child(
            div()
                .flex_none()
                .size(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(3.0))
                .border_1()
                .border_color(if on {
                    theme.accent
                } else {
                    theme.border_strong
                })
                .when(on, |el| {
                    el.bg(theme.accent).child(
                        crate::icons::icon(crate::icons::CHECK)
                            .size(px(10.0))
                            .text_color(theme.on_solid),
                    )
                }),
        )
        .child(label)
}

/// A tinted note band (`.callout acc`), for the directive changes on Hand off.
pub fn dialog_callout(theme: &Theme) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(10.0))
        .px(px(11.0))
        .py(px(9.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .bg(theme.accent.opacity(0.10))
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(theme.text)
        .child(
            crate::icons::icon(crate::icons::INFO_CIRCLE)
                .flex_none()
                .mt(px(2.0))
                .size(px(14.0))
                .text_color(theme.accent),
        )
}

/// A worker row on Hand off (`.wk`): a status dot, the title and a tag.
pub fn dialog_worker_row(
    theme: &Theme,
    index: usize,
    dot: Hsla,
    title: impl Into<SharedString>,
    tag: Option<Div>,
) -> Div {
    div()
        .debug_selector(move || format!("hand-off-worker-{index}"))
        .flex()
        .items_center()
        .gap(px(8.0))
        .min_h(px(26.0))
        .min_w_0()
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(theme.text)
        .child(div().flex_none().size(px(7.0)).rounded_full().bg(dot))
        .child(div().min_w_0().truncate().child(title.into()))
        .children(tag)
}
