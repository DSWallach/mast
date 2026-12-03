//! Presentation primitives specific to work outlines and item details.

use crate::theme::Theme;
use gpui::{Div, SharedString, Stateful, div, prelude::*, px};

/// The small label shared by Overview's session cards and assistant chooser.
pub fn overview_session_label(theme: &Theme) -> Div {
    div()
        .text_size(crate::typography::ui_rems(10.0))
        .text_color(theme.text_muted)
}

/// Primary text in an Overview session card or assistant chooser.
pub fn overview_session_title() -> Div {
    div().text_size(crate::typography::ui_rems(12.0))
}

/// Secondary status text beneath an Overview session title.
pub fn overview_session_detail() -> Div {
    div().text_size(crate::typography::ui_rems(10.5))
}

pub fn overview_heading(theme: &Theme) -> Div {
    div()
        .text_size(crate::typography::ui_rems(14.0))
        .text_color(theme.text)
}

pub fn overview_caption(theme: &Theme) -> Div {
    div()
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.text_muted)
}

pub fn overview_attention_filter(
    id: &'static str,
    color: gpui::Hsla,
    active: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .border_1()
        .border_color(if active { color } else { color.opacity(0.3) })
        .bg(color.opacity(if active { 0.25 } else { 0.12 }))
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(color)
}

pub fn overview_group_label(theme: &Theme) -> Div {
    div()
        .px(px(5.0))
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(theme.text_muted.opacity(0.7))
}

pub fn overview_pull_requests_button(theme: &Theme) -> Stateful<Div> {
    let text = theme.text;
    let button = div()
        .id("overview-pull-requests")
        .debug_selector(|| "overview-pull-requests".into())
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.text_muted)
        .hover(move |el| el.text_color(text));
    super::toolbar_control(button, theme, false)
}

/// Status badge on Overview session rows.
pub fn overview_status_badge(selector: String, color: gpui::Hsla) -> Stateful<Div> {
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(color.opacity(0.15))
        .text_size(crate::typography::ui_rems(9.5))
        .text_color(color)
}

/// Compact metadata tag used by outline and Overview rows.
pub fn outline_metadata_tag(color: gpui::Hsla, background: gpui::Hsla, padding: f32) -> Div {
    div()
        .px(px(padding))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(background)
        .text_size(crate::typography::ui_rems(9.5))
        .text_color(color)
}

pub fn overview_group_button(id: SharedString, active: bool, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(10.5))
        .when(active, |el| {
            el.bg(theme.element_active).text_color(theme.text)
        })
        .when(!active, |el| el.text_color(theme.text_muted))
}

pub fn overview_group_frame(theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(6.0))
        .bg(theme.element_hover.opacity(0.3))
}

pub fn overview_work_item_filter(theme: &Theme, active: bool) -> Stateful<Div> {
    div()
        .id("overview-work-item-filter")
        .relative()
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(11.0))
        .bg(theme.element_hover.opacity(0.5))
        .when(active, |el| {
            el.bg(theme.element_active).text_color(theme.text)
        })
        .when(!active, |el| el.text_color(theme.text_muted))
        .hover(|el| el.text_color(theme.text))
}

/// A collapsible item-details section heading; the caller attaches its action.
pub fn outline_section_header(
    id: &'static str,
    label: String,
    open: bool,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .group("outline-section")
        .flex()
        .items_center()
        .gap(px(4.0 * super::layout_spacing(theme)))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(
            theme.ui_style.tokens.label_size.unwrap_or(11.0) + super::layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_muted)
        .hover(|el| el.text_color(theme.text))
        .child(
            crate::icons::icon(if open {
                crate::icons::ALT_ARROW_DOWN
            } else {
                crate::icons::ALT_ARROW_RIGHT
            })
            .size(px(10.0))
            .text_color(theme.text_muted),
        )
        .child(SharedString::from(label))
}

/// Animated chat marker using the supplied theme rather than global appearance state.
pub fn outline_chat_indicator(
    status: crate::status_style::Status,
    key: impl Into<SharedString>,
    working_color: gpui::Hsla,
    theme: &Theme,
    view: gpui::EntityId,
    cx: &mut gpui::App,
) -> gpui::AnyElement {
    if status == crate::status_style::Status::Working {
        crate::loaders::mini_mono_spinner(key, 1.5, working_color, view, cx).into_any_element()
    } else {
        crate::status_style::indicator_for_theme(status, theme).into_any_element()
    }
}

pub fn outline_selected_chat_indicator(
    status: crate::status_style::Status,
    key: impl Into<SharedString>,
    color: gpui::Hsla,
    theme: &Theme,
    selected: bool,
    view: gpui::EntityId,
    cx: &mut gpui::App,
) -> gpui::AnyElement {
    let _ = selected;
    outline_chat_indicator(status, key, color, theme, view, cx)
}

/// Work-item glyph that follows the status-indicator variant.
pub fn outline_item_indicator(
    glyph: &'static str,
    color: gpui::Hsla,
    _theme: &Theme,
) -> gpui::AnyElement {
    let _ = color;
    SharedString::from(glyph).into_any_element()
}

/// Status word shown when the layout requests it.
pub fn outline_status_word(label: &'static str, color: gpui::Hsla, theme: &Theme) -> Option<Div> {
    theme.ui_style.behavior.status_words.then(|| {
        div()
            .flex_none()
            .text_size(crate::typography::ui_rems(10.0))
            .text_color(color)
            .child(label)
    })
}

/// First-use outline action; callers add labels, shortcuts, and handlers.
pub fn outline_first_use_button(id: &'static str, primary: bool, theme: &Theme) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.0 * scale))
        .px(px(7.0 * scale))
        .py(px(2.0 * scale))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .text_color(theme.text_muted)
        .when(!(primary && theme.ui_style.layout == crate::ui_style::UiLayout::Guided), |el| {
            el.hover(|el| el.bg(theme.element_hover).text_color(theme.text))
        })
        .when(
            primary && theme.ui_style.layout == crate::ui_style::UiLayout::Guided,
            |el| {
                el.h(px(32.0))
                    .bg(theme.solid)
                    .text_color(theme.on_solid)
                    .hover(|el| el.bg(theme.solid).text_color(theme.on_solid).opacity(0.85))
            },
        )
}

/// Worker count and attention indicator for an outline row.
pub fn outline_worker_chip(id: SharedString, count: usize, needs_you: bool, theme: &Theme) -> Stateful<Div> {
    let selector = id.to_string();
    div().id(id).debug_selector(move || selector.clone())
        .flex_none().flex().items_center().gap(px(4.0)).px(px(5.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0))).bg(theme.element_hover).cursor_pointer()
        .text_size(crate::typography::ui_rems(10.0)).text_color(theme.text_muted)
        .when(needs_you, |el| el.child(div().size(px(5.0)).rounded_full().bg(theme.warning)))
        .child(format!("{count} worker{}", if count == 1 { "" } else { "s" }))
}

/// Start-chat action for an outline row.
pub fn outline_start_chat_button(id: SharedString, theme: &Theme) -> Stateful<Div> {
    let selector = id.to_string();
    let guided = theme.ui_style.layout == crate::ui_style::UiLayout::Guided;
    let scale = super::layout_spacing(theme);
    let button = div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(2.0 * scale))
        .px(px(4.0 * scale))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(3.0)))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(
            10.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted)
        .when(!guided, |el| el.hover(|el| el.bg(theme.element_hover).text_color(theme.text)))
        .when(guided, |el| {
            el.h(px(32.0))
                .px(px(8.0))
                .bg(theme.solid)
                .text_color(theme.on_solid)
                .hover(|el| el.bg(theme.solid).text_color(theme.on_solid).opacity(0.85))
        });
    button
        .child(
            crate::icons::icon(crate::icons::ACTION_PLAY)
                .size(px(10.0))
                .text_color(if guided {
                    theme.on_solid
                } else {
                    theme.text_muted
                }),
        )
        .child("Start Chat")
}

/// Selectable action in the outline toolbar.
pub fn outline_toolbar_button(
    id: &'static str,
    label: String,
    active: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    let button = div()
        .id(id)
        .px(px(8.0 * scale))
        .py(px(3.0 * scale))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .bg(theme.element_hover.opacity(0.5))
        .when(active, |el| {
            el.bg(theme.element_active).text_color(theme.text)
        })
        .when(!active, |el| el.text_color(theme.text_muted))
        .hover(|el| el.text_color(theme.text));
    super::toolbar_control(
        button,
        theme,
        false,
    )
    .child(SharedString::from(label))
}

/// Keyboard shortcut action in the outline toolbar.
pub fn outline_shortcuts_button(theme: &Theme) -> Stateful<Div> {
    outline_toolbar_button("outline-shortcuts", "?".into(), false, theme)
        .debug_selector(|| "outline-shortcuts".into())
        .aria_label("Keyboard shortcuts")
}

/// Container for descendant status totals.
pub fn outline_status_totals(id: SharedString, theme: &Theme) -> Stateful<Div> {
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(3.0))
        .text_size(crate::typography::ui_rems(10.0))
        .text_color(theme.text_faint)
}

/// Frame for an inline item-details editor.
pub fn outline_input_frame(
    input: &gpui::Entity<crate::composer::ComposerInput>,
    theme: &Theme,
) -> Div {
    div()
        .w_full()
        .min_h(px(24.0))
        .px(px(6.0))
        .py(px(3.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(theme.accent)
        .bg(theme.surface)
        .child(input.clone())
}

pub fn outline_date_input_frame(
    input: &gpui::Entity<crate::composer::ComposerInput>,
    theme: &Theme,
    _focused: bool,
) -> Div {
    outline_input_frame(input, theme)
}

/// Bordered raised card for Space settings sub-panels (context profiles, editors).
pub fn outline_card_frame(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(px(8.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(5.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_raised)
}

/// Bordered container for a compact list/table inside item or Space details.
pub fn outline_list_frame(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(5.0)))
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
}

/// Bordered callout box for inline warnings, errors, or diagnostics.
pub fn outline_notice_box(color: gpui::Hsla, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .px(px(8.0))
        .py(px(6.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.08))
}

/// Monospace preview box for compiled slices or file excerpts.
pub fn outline_code_block(text: String, muted: bool, theme: &Theme) -> Div {
    div()
        .w_full()
        .p(px(8.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(theme.border.opacity(0.7))
        .bg(theme.surface)
        .font_family(theme.font_mono.clone())
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(if muted { theme.text_muted } else { theme.text })
        .child(text)
}

/// Close action for item details, including the Guided label.
pub fn outline_details_close(theme: &Theme) -> Stateful<Div> {
    let labels = theme.ui_style.behavior.labels == crate::ui_style::LabelMode::All;
    div()
        .id("work-item-details-close")
        .flex_none()
        .size(px(22.0))
        .when(labels, |el| {
            el.h(px(32.0)).w_auto().px(px(6.0)).gap(px(4.0))
        })
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .cursor_pointer()
        .hover(|el| el.bg(theme.element_hover))
        .when(true, |el| super::toolbar_control(el, theme, false))
        .child(
            crate::icons::icon(crate::icons::CLOSE)
                .size(px(12.0))
                .text_color(theme.text_muted),
        )
        .when(labels, |el| {
            el.child(
                div()
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_muted)
                    .child("Close"),
            )
        })
}

/// Required-action control with a disabled state.
pub fn outline_action_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    enabled: bool,
    primary: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    let button = div()
        .id(id)
        .flex_none()
        .px(px(6.0 * scale))
        .py(px(scale))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .border_1()
        .text_size(crate::typography::ui_rems(
            10.5 + super::layout_type_adjustment(theme),
        ))
        .when(enabled && primary, |el| {
            el.cursor_pointer()
                .border_color(theme.accent.opacity(0.5))
                .bg(theme.accent.opacity(0.12))
                .text_color(theme.accent)
                .hover(|el| el.bg(theme.accent.opacity(0.22)))
        })
        .when(enabled && !primary, |el| {
            el.cursor_pointer()
                .border_color(theme.border)
                .text_color(theme.text_muted)
                .hover(|el| el.bg(theme.element_hover).text_color(theme.text))
        })
        .when(!enabled, |el| {
            el.border_color(theme.border).text_color(theme.text_faint)
        });
    super::toolbar_control(
        button,
        theme,
        false,
    )
    .when_some(
        if enabled {
            if primary {
                theme.ui_style.design_roles.primary_colour
            } else {
                theme.ui_style.design_roles.secondary_colour
            }
        } else {
            None
        },
        |el, role| {
            let colour = role.colour(theme);
            el.border_color(colour).text_color(colour)
        },
    )
    .child(label)
}

/// A work-item status segment; the caller attaches its action.
pub fn outline_status_segment(
    label: &'static str,
    active: bool,
    _completed: bool,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(SharedString::from(format!(
            "work-item-status-{}",
            label.to_lowercase()
        )))
        .px(px(8.0 * super::layout_spacing(theme)))
        .py(px(2.0 * super::layout_spacing(theme)))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .when(active, |el| {
            el.bg(theme.element_active).text_color(theme.text)
        })
        .when(!active, |el| el.text_color(theme.text_muted))
        .when(true, |el| super::toolbar_control(el, theme, false))
        .hover(|el| el.text_color(theme.text))
        .child(label)
}

/// Group surface for the status segments.
pub fn outline_status_group(theme: &Theme) -> Div {
    div()
        .flex()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(6.0))
        .bg(theme.element_hover.opacity(0.5))
}

/// Item-details panel frame.
pub fn outline_details_frame(theme: &Theme) -> Stateful<Div> {
    div()
        .id("work-item-details")
        .debug_selector(|| "work-item-details".into())
        .flex_none()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .border_l_1()
        .border_color(theme.border)
        .bg(
            if theme
                .ui_style
                .design_roles
                .details_page_surface
                .unwrap_or(false)
            {
                theme.bg
            } else {
                theme.surface
            },
        )
        .when_some(theme.ui_style.design_roles.details_border, |el, visible| {
            el.border_color(if visible {
                theme.border
            } else {
                gpui::transparent_black()
            })
        })
}

/// Scrollable item-details body.
pub fn outline_details_body(theme: &Theme) -> Stateful<Div> {
    div()
        .id("work-item-details-body")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(
            theme.ui_style.tokens.grid.unwrap_or(12.0) * super::layout_spacing(theme)
        ))
        .px(px(if theme.ui_style.tokens.grid.is_some() {
            16.0
        } else {
            14.0
        }))
        .py(px(
            theme.ui_style.tokens.grid.unwrap_or(10.0) * super::layout_spacing(theme)
        ))
}

/// Title in the item panel.
pub fn outline_details_title(title: String, theme: &Theme) -> Stateful<Div> {
    div()
        .id("work-item-title")
        .debug_selector(|| "work-item-title".into())
        .cursor_text()
        .text_size(crate::typography::ui_rems(
            theme.ui_style.tokens.title_size.unwrap_or(15.0) + super::layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text)
        .child(SharedString::from(title))
}

/// Item section heading with a count.
pub fn outline_list_heading(label: String, theme: &Theme) -> Div {
    div()
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_muted)
        .child(SharedString::from(label))
}

use super::{
    ButtonSize, ButtonVariant, button, design_surface, layout_spacing,
    layout_type_adjustment, toolbar_control,
};

mod chips_links;
mod details;
mod guides_proposals;
mod item_page;
mod pickers;
mod required_instructions;
mod rows;
mod sections;
mod validation_bindings;
pub use chips_links::*;
pub use details::*;
pub(crate) use guides_proposals::outline_proposal_diff;
pub use guides_proposals::*;
pub use item_page::*;
pub use pickers::*;
pub(crate) use required_instructions::outline_revision_line;
pub use required_instructions::*;
pub use rows::*;
pub use sections::*;
pub use validation_bindings::*;
