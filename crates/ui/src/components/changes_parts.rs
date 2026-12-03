//! Presentation primitives for changes and review walkthrough surfaces.

use crate::theme::Theme;
use gpui::{div, prelude::*, px};

/// Describe the new-side range and optional section without the diff syntax.
pub(crate) fn hunk_label(header: &str, symbol: Option<&str>) -> String {
    let Some((ranges, section)) = header.strip_prefix("@@ ").and_then(|s| s.split_once(" @@")) else {
        return header.to_owned();
    };
    let Some(range) = ranges.split_whitespace().find_map(|part| part.strip_prefix('+')) else {
        return header.to_owned();
    };
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    let (Ok(start), Ok(count)) = (start.parse::<u32>(), count.parse::<u32>()) else {
        return header.to_owned();
    };
    let lines = if count <= 1 {
        format!("Line {start}")
    } else {
        format!("Lines {start}–{}", start.saturating_add(count - 1))
    };
    let _ = section;
    if let Some(symbol) = symbol {
        format!("{lines} · in {symbol}")
    } else {
        lines
    }
}

pub(crate) fn review_draft_label<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element.px(px(Theme::SPACE_SM)).rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(6.0)))
        .bg(theme.warning.opacity(0.12)).text_color(theme.warning)
}

pub(crate) fn review_card<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element.bg(theme.surface_raised).rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(8.0)))
        .border_1().border_color(theme.border)
}

pub(crate) fn hunk_header<T: Styled + FluentBuilder>(element: T) -> T {
    element.text_size(crate::typography::ui_rems(11.0))
}

pub(crate) fn changes_body_text<T: Styled>(element: T) -> T {
    element.text_size(crate::typography::ui_rems(12.0))
}

pub(crate) fn review_action_label(label: &'static str, _theme: &Theme) -> gpui::SharedString {
    label.into()
}

pub(crate) fn file_toolbar_selection<T: Styled + FluentBuilder>(
    element: T,
    _theme: &Theme,
    selected: bool,
) -> T {
    element.when(selected, |element| element.bg(crate::theme::wash(0.1)))
}

pub(crate) fn review_text_action<T: Styled + ParentElement + FluentBuilder>(
    element: T,
    _theme: &Theme,
) -> T {
    element
}

pub(crate) fn changes_revision_label<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme
            .ui_style
            .tokens
            .chip_radius
            .unwrap_or(crate::surface_chrome::CONTROL_RADIUS)))
        .bg(crate::theme::ink(0.05))
}

pub(crate) fn changes_tooltip<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
}

pub(crate) fn file_drag_ghost<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
}

pub(crate) fn file_editor_tooltip(label: gpui::SharedString, theme: &Theme) -> impl IntoElement {
    let radius = theme.ui_style.tokens.control_radius.unwrap_or(6.0);
    let card = div()
        .max_w(px(360.0))
        .px(px(9.0))
        .py(px(6.0))
        .rounded(px(radius))
        .border_1()
        .border_color(theme.border)
        .bg(crate::popover::surface_bg(theme))
        .font_family(theme.font_sans.clone())
        .text_size(px(10.5))
        .text_color(theme.text_muted)
        .child(label);
    crate::frost::frosted(radius, crate::frost::MENU_BLUR, card)
}

pub(crate) fn walkthrough_heading(label: &str, _theme: &Theme) -> gpui::SharedString {
    label.to_owned().into()
}

pub(crate) fn walkthrough_section_label(label: &'static str, _theme: &Theme) -> gpui::SharedString {
    label.into()
}

pub(crate) fn file_save_status<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme
            .ui_style
            .tokens
            .control_radius
            .unwrap_or(crate::surface_chrome::CONTROL_RADIUS)))
}

pub(crate) enum ChangesWarning {
    Dirty,
    Partial,
}

pub(crate) fn changes_warning_badge<T: Styled + FluentBuilder>(
    element: T,
    theme: &Theme,
    warning: ChangesWarning,
) -> T {
    let (radius, opacity) = match warning {
        ChangesWarning::Dirty => (3.0, 0.85),
        ChangesWarning::Partial => (4.0, 0.75),
    };
    element
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(radius)))
        .bg(theme.warning.opacity(0.08))
        .text_color(theme.warning.opacity(opacity))
}

pub(crate) fn changes_suggested_badge<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(4.0)))
        .bg(theme.accent.opacity(0.14))
        .text_color(theme.accent)
}

pub(crate) enum FileCommentAction {
    Add,
    Remove,
}

pub(crate) fn file_comment_action<T: Styled + ParentElement + FluentBuilder>(
    element: T,
    theme: &Theme,
    action: FileCommentAction,
) -> T {
    let element = element.rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)));
    match action {
        FileCommentAction::Add => element.bg(theme.solid),
        FileCommentAction::Remove => element,
    }
}

pub(crate) fn file_comment_input<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(7.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.input_glass_bg())
}

pub(crate) enum FileAction {
    Retry,
    Refresh,
}

pub(crate) fn file_action<T: Styled + ParentElement + FluentBuilder>(
    element: T,
    theme: &Theme,
    action: FileAction,
) -> T {
    let radius = match action {
        FileAction::Retry => 7.0,
        FileAction::Refresh => 5.0,
    };
    element.rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(radius)))
}

pub(crate) fn changes_repository_chip<T: Styled + ParentElement + FluentBuilder>(
    element: T,
    theme: &Theme,
    active: bool,
) -> T {
    element
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(if active { theme.accent } else { theme.border })
        .when(active, |element| element.bg(theme.accent.opacity(0.08)))
}

pub(crate) fn changes_diff_header<T: Styled + StatefulInteractiveElement + FluentBuilder>(
    element: T,
    _theme: &Theme,
    default_hover: gpui::Hsla,
) -> T {
    element.hover(move |style| style.bg(default_hover))
}

pub(crate) enum ChangesSelector {
    Scope,
    Reference,
    Target,
}

pub(crate) fn changes_selector<T: Styled + ParentElement + FluentBuilder>(
    element: T,
    theme: &Theme,
    kind: ChangesSelector,
) -> T {
    let fallback = match kind {
        ChangesSelector::Scope | ChangesSelector::Reference => 6.0,
        ChangesSelector::Target => 5.0,
    };
    element.rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(fallback)))
}

pub(crate) fn file_search_row<T: Styled + StatefulInteractiveElement + FluentBuilder>(
    element: T,
    _theme: &Theme,
    selected: bool,
) -> T {
    element
        .when(selected, |element| element.bg(crate::theme::wash(0.1)))
        .when(!selected, |element| {
            element.hover(|style| style.bg(crate::theme::wash(0.055)))
        })
}

pub(crate) fn changes_file_row<T: Styled + StatefulInteractiveElement + FluentBuilder>(
    element: T,
    theme: &Theme,
) -> T {
    let hover = theme.element_hover;
    element
        .hover(move |style| style.bg(hover))
}

pub(crate) fn changes_file_list<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    // The review file list sits on the page background, never the rail grey.
    element.bg(theme.page_bg())
}

pub(crate) fn file_reveal<T: Styled + InteractiveElement>(
    element: T,
    theme: &Theme,
    group: impl Into<gpui::SharedString>,
) -> T {
    crate::ui_style::reveal_on_hover(element, group, theme.ui_style, false)
}

pub(crate) fn file_tree_row<T: Styled + StatefulInteractiveElement + FluentBuilder>(
    element: T,
    _theme: &Theme,
    selected: bool,
    focused: bool,
) -> T {
    element
        .when(selected, |element| {
            element.bg(crate::theme::wash(if focused { 0.12 } else { 0.08 }))
        })
        .when(!selected, |element| {
            element.hover(|style| style.bg(crate::theme::wash(0.055)))
        })
}

pub(crate) fn file_toolbar_button(
    id: &'static str,
    label: &'static str,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let guided = theme.ui_style.behavior.labels == crate::ui_style::LabelMode::All;
    gpui::div()
        .id(id)
        .size(px(crate::surface_chrome::CONTROL_SIZE))
        .flex_none()
        .when(guided, |element| {
            element
                .h(px(theme.ui_style.tokens.control_size))
                .w_auto()
                .min_w(px(theme.ui_style.tokens.control_size))
                .flex_shrink_1()
                .px(px(6.0))
                .gap(px(4.0))
                .flex_row_reverse()
                .child(
                    gpui::div()
                        .min_w_0()
                        .truncate()
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(theme.text_muted)
                        .child(label),
                )
        })
        .rounded(px(theme
            .ui_style
            .tokens
            .control_radius
            .unwrap_or(crate::surface_chrome::CONTROL_RADIUS)))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .role(gpui::Role::Button)
        .aria_label(label)
        .occlude()
        .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
            window.prevent_default()
        })
        .hover(|style| style.bg(crate::theme::wash(0.14)))
}

pub(crate) fn changes_loading(
    theme: &Theme,
    id: &'static str,
    owner: gpui::EntityId,
    cx: &mut gpui::App,
) -> gpui::AnyElement {
    crate::loaders::gradient_spinner(id, theme, 2.0, owner, cx).into_any_element()
}

pub(crate) fn explanation_trigger<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .bg(theme.surface_raised)
}

pub(crate) fn walkthrough_title<T: Styled>(element: T, theme: &Theme) -> T {
    element.text_size(crate::typography::ui_rems(
        theme.ui_style.tokens.title_size.unwrap_or(13.0),
    ))
}

pub(crate) fn walkthrough_chip<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(6.0)))
        .bg(theme.surface_raised)
}

pub(crate) fn walkthrough_guidance<T: FluentBuilder>(
    element: T,
    theme: &Theme,
    build: impl FnOnce(T) -> T,
) -> T {
    element.when(theme.ui_style.behavior.help_cards, build)
}

pub(crate) fn walkthrough_hints<T: FluentBuilder>(
    element: T,
    theme: &Theme,
    build: impl FnOnce(T) -> T,
) -> T {
    element.when(
        theme.ui_style.behavior.hints == crate::ui_style::HintMode::Inline,
        build,
    )
}

pub(crate) fn walkthrough_note_more<T: Styled + FluentBuilder>(element: T, _theme: &Theme) -> T {
    element
}

pub(crate) fn walkthrough_note_more_visible(
    _theme: &Theme,
    _expanded: bool,
    _height: f32,
    _limit: f32,
) -> bool {
    true
}

pub(crate) fn walkthrough_note_content(
    what: String,
    why: String,
    risk: String,
    _measured: std::rc::Rc<std::cell::Cell<f32>>,
    _owner: gpui::EntityId,
    theme: &Theme,
) -> gpui::AnyElement {
    let why = format!("Why: {why}");
    gpui::div()
        .flex()
        .flex_col()
        .gap_1()
        .child(super::code_block::inline_code(&what, theme, theme.text))
        .child(gpui::div().text_color(theme.text_muted).child(super::code_block::inline_code(&why, theme, theme.text_muted)))
        .child(gpui::div().text_color(theme.text_muted).child(super::code_block::inline_code(&risk, theme, theme.text_muted)))
        .into_any_element()
}

pub(crate) fn walkthrough_review_action<T: Styled + ParentElement + FluentBuilder>(
    element: T,
    _theme: &Theme,
    _reviewed: bool,
) -> T {
    element
}

pub(crate) fn walkthrough_progress<T: Styled + FluentBuilder>(element: T, _theme: &Theme) -> T {
    element
}

pub(crate) fn walkthrough_progress_label(progress: String, _theme: &Theme) -> gpui::AnyElement {
    gpui::div().child(progress).into_any_element()
}

pub(crate) fn walkthrough_mode<T: Styled + FluentBuilder>(element: T, theme: &Theme) -> T {
    element
        .px(px(Theme::SPACE_SM))
        .py(px(Theme::SPACE_XS))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .bg(theme.surface_raised)
        .text_color(theme.text)
}

pub(crate) fn walkthrough_segment<T: Styled + FluentBuilder>(element: T, theme: &Theme, selected: bool) -> T {
    walkthrough_mode(element, theme).px(px(Theme::SPACE_MD)).py(px(Theme::SPACE_XS))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .bg(if selected { theme.surface_raised } else { theme.bg })
        .text_color(if selected { theme.text } else { theme.text_muted })
}

pub(crate) fn walkthrough_step_row<T: Styled + FluentBuilder>(
    element: T,
    theme: &Theme,
    selected: bool,
) -> T {
    element
        .when(selected, |row| row.bg(theme.element_active))
}

pub(crate) fn walkthrough_navigation<T: Styled + FluentBuilder>(element: T, _theme: &Theme) -> T {
    element
}

pub(crate) fn walkthrough_notes<T: Styled + FluentBuilder>(element: T, _theme: &Theme) -> T {
    element
}

/// Icon action in the changes pane header.
pub(crate) fn changes_header_toggle(
    id: &'static str,
    icon_path: &'static str,
    active: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(crate::surface_chrome::CONTROL_SIZE))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(crate::surface_chrome::CONTROL_RADIUS))
        .cursor_pointer()
        // Latched: the blend is neither read nor driven, and its listener
        // would dirty the whole window on every enter/leave for nothing.
        .map(|el| {
            if active {
                el.bg(crate::theme::wash(0.14))
            } else {
                el.bg(crate::motion::hover_blend(
                    id,
                    crate::theme::wash(0.0),
                    crate::theme::wash(0.14),
                ))
                .on_hover(crate::motion::hover_listener(id))
            }
        })
        .occlude()
        .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
            window.prevent_default()
        })
        .child(
            crate::icons::icon(icon_path)
                .size(px(crate::surface_chrome::ICON_SIZE))
                .text_color(if active {
                    theme.text
                } else {
                    theme.text_muted.opacity(0.7)
                }),
        )
}

pub(crate) fn file_comment_button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(22.0))
        .px(px(10.0))
        .flex()
        .items_center()
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .text_size(px(11.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .cursor_pointer()
        .when(primary, |element| {
            element.bg(theme.solid).text_color(theme.on_solid)
        })
        .when(!primary, |element| {
            element
                .text_color(crate::motion::hover_blend(id, theme.text_muted, theme.text))
                .bg(crate::motion::hover_blend(
                    id,
                    gpui::transparent_black(),
                    theme.element_hover,
                ))
                .on_hover(crate::motion::hover_listener(id))
        })
        .when(true, |element| {
            element
        })
        .child(gpui::SharedString::from(label))
}
