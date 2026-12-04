//! Shared interface primitives. Callers supply semantic intent; the active
//! appearance determines their treatment.

pub(crate) mod code_ref;
pub(crate) mod code_block;
pub(crate) mod browser_parts;
pub(crate) mod linear_parts;
mod settings_parts;
pub(crate) use settings_parts::{
    settings_accent_swatch, settings_account_forget, settings_account_switch,
    settings_appearance_preview, settings_archive_tile, settings_archived_row,
    settings_autosave_choice, settings_background_thumbnail, settings_choice,
    settings_compact_action, settings_destination, settings_device_switcher,
    settings_error_strip, settings_ghost_action, settings_import_close,
    settings_import_error, settings_import_mode, settings_import_warning, settings_layout_card,
    settings_meta_line, settings_option_card, settings_page_header, settings_page_subtitle,
    settings_picker, settings_report_panel, settings_row_tile, settings_row_tile_tinted,
    settings_row_title, settings_send_behavior_group, settings_send_behavior_option,
    settings_send_behavior_reset, settings_shortcut_key,
    settings_team_visibility, settings_theme_import_checkbox, settings_theme_import_row,
    settings_theme_miniature, settings_unarchive_action, settings_warning_strip,
};

mod ledger_parts;
pub use ledger_parts::*;
pub(crate) mod dialog_parts;
mod help_card_parts;
pub use help_card_parts::{explainer, help_card, learn_strip};
mod directive_parts;
pub use directive_parts::directive_review_chip;
mod outline_parts;
mod changes_parts;
pub(crate) use changes_parts::*;
pub use outline_parts::*;
pub(crate) use outline_parts::{outline_proposal_diff, outline_revision_line};
pub(crate) mod dock_parts;
pub(crate) mod shell_parts;
pub(crate) mod side_chat_parts;
pub(crate) mod scheduled_task_parts;
pub(crate) mod table_parts;
pub(crate) mod quota_parts;
pub(crate) mod mast_manager_parts;
pub(crate) mod swarm_parts;

use crate::motion;
use crate::theme::{Theme, hairline, ink};
use gpui::{AnyElement, Div, ElementId, SharedString, Stateful, div, prelude::*, px};

pub(crate) fn session_link_chip<T: gpui::Styled>(chip: T, theme: &Theme) -> T {
    chip.rounded(px(4.0))
        .border_1()
        .border_color(theme.border_strong)
}

mod conversation_parts;
pub use conversation_parts::{
    ConversationComposerBody, agent_message_theme, 
    conversation_answer_button, conversation_answer_input, conversation_appshot_card,
    conversation_appshot_remove, conversation_appshot_strip, conversation_attach_key,
    conversation_attachment_remove, conversation_attachment_strip, conversation_attachment_thumb,
    conversation_code_copy_action, conversation_code_frame, conversation_code_icon_action,
    conversation_code_theme, conversation_code_token_color, conversation_column,
    conversation_composer_body,
    conversation_error_chip, conversation_footer_slot, conversation_input_surface,
    conversation_markdown_bullet_color, conversation_markdown_bullet_size, conversation_markdown_gap, conversation_markdown_text_size, conversation_message_copy_button,
    conversation_message_expander, conversation_model_picker,
    conversation_panel_radius, conversation_picker_approval, conversation_picker_footer_chip,
    conversation_picker_footer_content, conversation_picker_footer_label,
    conversation_picker_footer_row, conversation_picker_label,
    conversation_picker_suffix, conversation_picker_trigger, conversation_question_card,
    conversation_question_chip, conversation_question_id, conversation_question_pill,
    conversation_reveal, conversation_send_hint, conversation_send_key, conversation_skill_chip,
    conversation_skill_remove, conversation_subagent_chip_frame, conversation_thought_line,
    conversation_tool_chip_frame, conversation_tool_detail_frame, conversation_tool_file_badge,
    conversation_tool_group_header, conversation_tool_header, conversation_tool_icon_tile,
    conversation_tool_more_lines, conversation_tool_output_line, conversation_tool_panel,
    conversation_tool_patch_header, conversation_tool_stat_row, conversation_tool_theme,
    conversation_user_bubble, conversation_wizard_surface, user_message_theme,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Danger,
    Ghost,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonSize {
    Sm,
    Md,
}

/// Preserve a red danger role; neutral theme danger roles fall back to the
/// theme's red terminal role, then the existing Cofactr signal colour.
fn danger_fill(theme: &Theme) -> gpui::Hsla {
    fn is_red(color: gpui::Hsla) -> bool {
        color.s >= 0.25 && (color.h <= 0.10 || color.h >= 0.90)
    }
    [theme.danger_strong, theme.terminal.ansi[1]]
        .into_iter()
        .find(|color| is_red(*color))
        .unwrap_or_else(|| gpui::rgb(0xfe4b25).into())
}

fn layout_type_adjustment(theme: &Theme) -> f32 {
    match theme.ui_style.layout {
        crate::ui_style::UiLayout::Minimal => 0.0,
        crate::ui_style::UiLayout::Compact => -1.0,
        // Guided keeps Minimal's type; it adds labels and hints, not size.
        crate::ui_style::UiLayout::Guided => 0.0,
    }
}

fn layout_spacing(theme: &Theme) -> f32 {
    theme.ui_style.spacing_scale().small / crate::surface_chrome::CONTROL_GAP
}

/// Apply explicit surface decisions after the component's style defaults.
pub(crate) fn design_surface<T: gpui::Styled>(mut element: T, theme: &Theme, surface: crate::style_overrides::DesignSurface) -> T {
    let roles = theme.ui_style.design_roles.surface(surface);
    if let Some(visible) = roles.border { element = if visible { element.border_1().border_color(theme.border) } else { element.border_color(gpui::transparent_black()) }; }
    // Rows rest unpainted: turning page colour off must not fill every resting row.
    let row = matches!(surface, crate::style_overrides::DesignSurface::SidebarRow | crate::style_overrides::DesignSurface::OutlineRow);
    match roles.page_colour {
        Some(true) => element = element.bg(theme.page_bg()),
        Some(false) if !row => element = element.bg(theme.inset_bg()),
        _ => {}
    }
    element
}

/// A button without an event handler. Callers attach their action after building.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    theme: &Theme,
) -> Stateful<Div> {
    button_with_identity(id, label, variant, size, theme, theme.identity_color(""))
}

/// Opacity of a disabled button.
pub const DISABLED_BUTTON_OPACITY: f32 = 0.5;

/// [`button`] with a `disabled` flag: dimmed, no hover restyle, default cursor.
/// Callers must still skip attaching their click handler when disabled.
pub fn button_disabled(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    theme: &Theme,
    disabled: bool,
) -> Stateful<Div> {
    button_full(id, label, variant, size, theme, theme.identity_color(""), disabled)
}

/// Kept for callers that pass an agent identity; the default style ignores it.
pub fn button_with_identity(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    theme: &Theme,
    identity: gpui::Hsla,
) -> Stateful<Div> {
    button_full(id, label, variant, size, theme, identity, false)
}

fn button_full(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    theme: &Theme,
    _identity: gpui::Hsla,
    disabled: bool,
) -> Stateful<Div> {
    let label = label.into();
    let (horizontal, vertical, font, radius) = match size {
        ButtonSize::Sm => (6.0, 1.0, 10.5, 4.0),
        ButtonSize::Md => (12.0, 6.0, 13.0, 8.0),
    };
    let (spacing_scale, font_adjustment, height) = match theme.ui_style.layout {
        crate::ui_style::UiLayout::Minimal => (1.0, 0.0, None),
        crate::ui_style::UiLayout::Compact => (0.75, -1.0, Some(24.0)),
        crate::ui_style::UiLayout::Guided => (1.0, 0.0, Some(30.0)),
    };
    let button = div()
        .id(id)
        .flex_none()
        .px(px(horizontal * spacing_scale))
        .py(px(vertical * spacing_scale))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(radius)))
        .when(size == ButtonSize::Md, |el| {
            el.when_some(height, |el, height| {
                el.min_h(px(height)).flex().items_center()
            })
        })
        .text_size(crate::typography::ui_rems(font + font_adjustment))
        .cursor_pointer()
        .when(disabled, |el| el.cursor_default().opacity(DISABLED_BUTTON_OPACITY));
    match variant {
        ButtonVariant::Secondary => {
            let button = button
                .border_1()
                .border_color(theme.border)
                .text_color(theme.text_muted)
                .when(!disabled, |el| el.hover(|el| el.bg(theme.element_hover).text_color(theme.text)));
            button
                .when_some(theme.ui_style.design_roles.control_radius, |el, radius| el.rounded(px(radius)))
                .when_some(theme.ui_style.design_roles.secondary_colour, |el, role| { let colour = role.colour(theme); el.border_color(colour).text_color(colour) })
                .child(label)
        }
        ButtonVariant::Primary => {
            button
                .bg(theme.text)
                .text_color(theme.on_solid)
                .font_weight(gpui::FontWeight::MEDIUM)
                .when(!disabled, |el| el.hover(|el| el.opacity(0.9)))
                .when_some(theme.ui_style.design_roles.control_radius, |el, radius| el.rounded(px(radius)))
                .when_some(theme.ui_style.design_roles.primary_colour, |el, role| { let colour = role.colour(theme); el.bg(colour).text_color(theme.identity_text(colour)) })
                .child(label)
        }
        ButtonVariant::Danger => {
            let fill = danger_fill(theme);
            button
                .bg(fill)
                .text_color(theme.identity_text(fill))
                .font_weight(gpui::FontWeight::MEDIUM)
                .when(!disabled, |el| el.hover(|el| el.opacity(0.9)))
                .child(label)
        }
        ButtonVariant::Ghost => {
            let button = button
                .text_color(theme.text_muted)
                .when(!disabled, |el| el.hover(|el| el.bg(theme.element_hover).text_color(theme.text)));
            button.child(label)
        }
    }
}

pub fn section_card(theme: &Theme) -> gpui::Div {
    div()
        .mt(px(24.0))
        .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(12.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.card_glass_bg())
        .overflow_hidden()
        .flex()
        .flex_col()
}

pub fn badge(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex_none()
        .px(px(8.0 * layout_spacing(theme)))
        .py(px(2.0 * layout_spacing(theme)))
        .rounded_full()
        .when_some(theme.ui_style.tokens.chip_radius, |el, radius| {
            el.rounded(px(radius))
        })
        .border_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(
            10.5 + layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted)
        .child(label.into())
}

pub fn badge_active(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    let emerald = theme.success;
    let emerald_text = theme.success_muted; // emerald-300
    div()
        .flex_none()
        .px(px(8.0 * layout_spacing(theme)))
        .py(px(2.0 * layout_spacing(theme)))
        .rounded_full()
        .when_some(theme.ui_style.tokens.chip_radius, |el, radius| {
            el.rounded(px(radius))
        })
        .bg(emerald.opacity(0.12))
        .text_size(crate::typography::ui_rems(
            10.5 + layout_type_adjustment(theme),
        ))
        .text_color(emerald_text.opacity(0.9))
        .child(label.into())
}

pub fn toggle_switch(theme: &Theme, on: bool) -> gpui::Div {
    let scale = layout_spacing(theme);
    div()
        .flex_none()
        .w(px(32.0 * scale))
        .h(px(18.0 * scale))
        .rounded_full()
        .bg(if on {
            theme.text
        } else {
            ink(0.15)
        })
        .relative()
        .child(
            div()
                .absolute()
                .top(px(2.0 * scale))
                .left(px(if on { 16.0 * scale } else { 2.0 * scale }))
                .size(px(14.0 * scale))
                .rounded_full()
                .bg(if on { theme.on_solid } else { ink(0.7) }),
        )
}

pub fn field_label(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(
            13.0 + layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text)
        .child(label.into())
}

pub fn card_row(theme: &Theme, first: bool) -> gpui::Div {
    div()
        .px(px(20.0))
        .py(px(14.0 * layout_spacing(theme)))
        .when(!first, |el| el.border_t_1().border_color(theme.border))
        .hover(|s| s.bg(ink(0.015)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(14.0 * layout_spacing(theme)))
}

/// A selectable row; selection uses the active theme's semantic role.
pub fn list_row(theme: &Theme, selected: bool) -> Div {
    card_row(theme, true)
        .px(px(12.0 * layout_spacing(theme)))
        .when(selected, |el| el.bg(theme.element_active))
}

pub fn menu_row(theme: &Theme, active: bool, fade_key: impl Into<SharedString>) -> gpui::Div {
    let row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0 * layout_spacing(theme)))
        .px(px(8.0 * layout_spacing(theme)))
        .py(px(6.0 * layout_spacing(theme)))
        .rounded(px(theme
            .ui_style
            .tokens
            .control_radius
            .unwrap_or(crate::popover::MENU_ITEM_RADIUS)))
        .when_some(theme.ui_style.tokens.grid, |el, grid| {
            el.py(px(grid * layout_spacing(theme)))
        })
        .text_size(crate::typography::ui_rems(
            theme.ui_style.tokens.body_size.unwrap_or(13.0) + layout_type_adjustment(theme),
        ))
        .cursor_pointer();
    if active {
        row.bg(crate::theme::card_selected_bg())
            .text_color(theme.text)
    } else {
        let fade_key = fade_key.into();
        let mut row = row
            .text_color(motion::hover_blend(
                &fade_key,
                theme.text.opacity(0.9),
                theme.text,
            ))
            .bg(motion::hover_blend(
                &fade_key,
                crate::theme::wash(0.0),
                crate::theme::card_selected_bg(),
            ));
        // Imperative form — the caller's `.id(...)` makes the element stateful
        // (hover listeners need element state, `.on_hover` needs `Stateful`).
        row.interactivity()
            .on_hover(motion::hover_listener(fade_key));
        row
    }
}

pub fn search_input_frame(theme: &Theme, input: AnyElement) -> gpui::Div {
    div()
        .mb(px(4.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(8.0)))
        .bg(ink(0.04))
        .text_size(crate::typography::ui_rems(13.0))
        .child(input)
}

pub fn toolbar_search_frame(theme: &Theme, input: AnyElement) -> gpui::Div {
    let frame = search_input_frame(theme, input);
    design_surface(frame, theme, crate::style_overrides::DesignSurface::Toolbar)
}

pub fn dialog_field(theme: &Theme, input: AnyElement) -> gpui::Div {
    div()
        .w_full()
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(8.0)))
        .border_1()
        .border_color(hairline(0.08))
        .bg(ink(0.04))
        .text_size(crate::typography::ui_rems(14.0))
        .child(input)
}

/// Apply the style's toolbar overrides; without overrides the element is unchanged.
pub fn toolbar_control<T: gpui::Styled>(element: T, theme: &Theme, primary: bool) -> T {
    let element = if let Some(radius) = theme.ui_style.design_roles.control_radius { element.rounded(px(radius)) } else { element };
    let role = if primary { theme.ui_style.design_roles.primary_colour } else { theme.ui_style.design_roles.secondary_colour };
    let element = if let Some(role) = role {
        let colour = role.colour(theme);
        if primary { element.bg(colour).border_color(colour).text_color(theme.identity_text(colour)) }
        else { element.border_color(colour).text_color(colour) }
    } else { element };
    let element = design_surface(element, theme, crate::style_overrides::DesignSurface::Toolbar);
    if theme.ui_style.design_roles.surface(crate::style_overrides::DesignSurface::Toolbar).page_colour.is_some() { element.text_color(theme.text) } else { element }
}

/// Semantic status colour supplied by the active theme.
#[derive(Clone, Copy)]
pub enum Status {
    Success,
    Warning,
    Danger,
}

pub fn status_dot(theme: &Theme, status: Status) -> Div {
    let color = match status {
        Status::Success => theme.success,
        Status::Warning => theme.warning,
        Status::Danger => theme.danger,
    };
    div().size(px(7.0)).rounded_full().bg(color)
}

/// How many path titles a header breadcrumb shows: Guided shows the whole
/// path, the other layouts the last two.
pub fn breadcrumb_depth(theme: &Theme) -> usize {
    if theme.ui_style.behavior.full_breadcrumbs {
        usize::MAX
    } else {
        2
    }
}

/// Status dot with the word revealed by the active layout.
pub fn status_indicator(theme: &Theme, status: Status, label: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(status_dot(theme, status))
        .when(theme.ui_style.behavior.status_words, |el| el.child(label))
}

fn tab_horizontal_inset(style: crate::ui_style::UiStyle) -> f32 {
    if style.layout == crate::ui_style::UiLayout::Minimal {
        8.0
    } else {
        12.0 * style.spacing_scale().small / crate::surface_chrome::CONTROL_GAP
    }
}

/// A single selectable segment. The caller owns selection and activation.
pub fn tab(theme: &Theme, label: impl Into<SharedString>, selected: bool) -> Div {
    let horizontal_inset = tab_horizontal_inset(theme.ui_style);
    div()
        .when(selected, |el| {
            el.px(px(horizontal_inset))
                .py(px(5.0 * layout_spacing(theme)))
        })
        .when(selected, |el| el.bg(theme.surface_raised))
        .when(
            theme.ui_style.layout != crate::ui_style::UiLayout::Minimal,
            |el| {
                el.text_size(crate::typography::ui_rems(
                    13.0 + layout_type_adjustment(theme),
                ))
            },
        )
        .child(label.into())
}

/// Render the existing user-message shell; the caller supplies formatted content.
pub fn user_message_bubble(
    theme: &Theme,
    _identity: gpui::Hsla,
    width: f32,
    line_height: f32,
    pending: bool,
    content: AnyElement,
) -> AnyElement {
    let bubble = div()
        .min_w_0()
        .max_w(px(width * 0.8))
        .bg(crate::theme::user_bubble_bg())
        .rounded(px(theme
            .ui_style
            .radius_roles()
            .bubble
            .unwrap_or(Theme::BUBBLE_RADIUS)))
        .px(px(16.0 * layout_spacing(theme)))
        .py(px(10.0 * layout_spacing(theme)))
        .text_size(crate::typography::ui_rems(
            theme.ui_style.type_roles().body.unwrap_or(14.0) + layout_type_adjustment(theme),
        ))
        .line_height(crate::typography::ui_rems(line_height))
        .text_color(theme.text)
        .when(pending, |el| el.opacity(0.65))
        .child(content);
    design_surface(bubble, theme, crate::style_overrides::DesignSurface::Message).into_any_element()
}

/// Wrap the assistant reply when design overrides ask for a surface.
#[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
pub fn agent_message_bubble(
    theme: &Theme,
    _identity: gpui::Hsla,
    _first: bool,
    _first_block: bool,
    _continues: bool,
    _continued_by_next: bool,
    _gap: f32,
    _model: Option<String>,
    content: AnyElement,
) -> AnyElement {
    let bubble = content;
    let roles = theme.ui_style.design_roles.surface(crate::style_overrides::DesignSurface::Message);
    if roles.border.is_none() && roles.page_colour.is_none() && theme.ui_style.design_roles.bubble_radius.is_none() { return bubble; }
    design_surface(div().when_some(theme.ui_style.design_roles.bubble_radius, |el, radius| el.rounded(px(radius))).child(bubble), theme, crate::style_overrides::DesignSurface::Message).into_any_element()
}

pub fn agent_message_row_gap(_theme: &Theme, _continues: bool, gap: f32) -> f32 {
    gap
}

/// Frame an existing input entity while retaining its focus and editing behavior.
pub fn text_input(theme: &Theme, input: AnyElement) -> Div {
    div()
        .p(px(8.0 * layout_spacing(theme)))
        .border_1()
        .border_color(theme.border)
        .when_some(theme.ui_style.radius_roles().control, |el, radius| {
            el.rounded(px(radius))
        })
        .child(input)
}

/// Icon action with a layout-controlled optional label.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: &'static str,
    label: &'static str,
    theme: &Theme,
) -> Stateful<Div> {
    let labels = theme.ui_style.behavior.labels == crate::ui_style::LabelMode::All;
    let control = div()
        .id(id)
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .size(px(theme.ui_style.tokens.control_size))
        .text_color(theme.text)
        .child(
            crate::icons::icon(icon)
                .size(px(theme.ui_style.tokens.control_icon_size))
                .text_color(theme.text),
        );
    control.when(labels, |el| {
        el.w_auto().px(px(8.0 * layout_spacing(theme))).child(label)
    })
}

/// Section title with optional guidance for the Guided layout.
pub fn section_header(
    theme: &Theme,
    label: impl Into<SharedString>,
    help: Option<&'static str>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .child(field_label(theme, label))
        .when(
            theme.ui_style.behavior.hints == crate::ui_style::HintMode::Inline,
            |el| {
            el.when_some(help, |el, help| {
                el.child(
                    div()
                        .text_size(crate::typography::ui_rems(
                            theme.ui_style.type_roles().secondary.unwrap_or(12.0),
                        ))
                        .text_color(theme.text_muted)
                        .child(help),
                )
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_button_dims_for_every_variant() {
        let theme = Theme::for_selection(crate::theme::Appearance::Dark, "mast-dark", Default::default(), mast_theme::SurfacePreference::Opaque);
        for variant in [ButtonVariant::Primary, ButtonVariant::Secondary, ButtonVariant::Danger, ButtonVariant::Ghost] {
            let mut on = button_disabled("b", "x", variant, ButtonSize::Sm, &theme, false);
            assert_eq!(on.style().opacity, None);
            let mut off = button_disabled("b", "x", variant, ButtonSize::Sm, &theme, true);
            assert_eq!(off.style().opacity, Some(DISABLED_BUTTON_OPACITY));
        }
    }

    #[test]
    fn page_colour_off_leaves_resting_sidebar_and_outline_rows_unpainted() {
        use crate::style_overrides::DesignSurface;
        use crate::ui_style::{UiLayout, UiStyle, UiStyleId};
        use gpui::Styled as _;
        let overrides = crate::style_overrides::Overrides::parse(r#"{"version":"mast.style-overrides/v1","styles":{"default":{"surfaces":{"sidebarRow":{"pageColour":false},"outlineRow":{"pageColour":false},"toolbar":{"pageColour":false}}}}}"#);
        let theme = Theme::dark().with_ui_style(overrides.apply(UiStyle::resolve(UiStyleId::Default, UiLayout::Minimal)));
        for surface in [DesignSurface::SidebarRow, DesignSurface::OutlineRow] {
            assert_eq!(design_surface(div(), &theme, surface).style().background, None, "{surface:?}");
        }
        assert!(design_surface(div(), &theme, DesignSurface::Toolbar).style().background.is_some(), "other surfaces still take the inset colour");
    }

    #[test]
    fn design_overrides_change_targeted_shared_surfaces_without_changing_empty_defaults() {
        use crate::ui_style::{UiLayout, UiStyle, UiStyleId};
        use gpui::Styled as _;
        let empty = crate::style_overrides::Overrides::default();
        let overrides = crate::style_overrides::Overrides::parse(r#"{"version":"mast.style-overrides/v1","styles":{"default":{"controlRadius":3,"primaryColour":"success","surfaces":{"toolbar":{"border":true,"pageColour":true},"composer":{"border":true},"code":{"pageColour":true},"tool":{"border":true,"pageColour":true}}}}}"#);
        for id in UiStyleId::ALL {
            let base_style = UiStyle::resolve(*id, UiLayout::Minimal);
            let base = Theme::dark().with_ui_style(base_style);
            let no_override = Theme::dark().with_ui_style(empty.apply(base_style));
            assert_eq!(toolbar_control(div(), &base, true).style(), toolbar_control(div(), &no_override, true).style());
            assert_eq!(conversation_parts::conversation_input_surface(div(), &base, base.accent, 8.0, base.border).style(), conversation_parts::conversation_input_surface(div(), &no_override, base.accent, 8.0, base.border).style());
        }
        let base = Theme::dark().with_ui_style(UiStyle::resolve(UiStyleId::Default, UiLayout::Minimal));
        let changed = Theme::dark().with_ui_style(overrides.apply(base.ui_style));
        assert_ne!(toolbar_control(div(), &base, true).style(), toolbar_control(div(), &changed, true).style());
        // The default composer border already is `theme.border`, so start from another colour to see the override replace it.
        assert_ne!(conversation_parts::conversation_input_surface(div(), &base, base.accent, 8.0, base.accent).style(), conversation_parts::conversation_input_surface(div(), &changed, base.accent, 8.0, base.accent).style());
        assert_ne!(conversation_parts::conversation_tool_chip_frame(false, 32.0, 28.0, 4.0, 1.0, &base).style(), conversation_parts::conversation_tool_chip_frame(false, 32.0, 28.0, 4.0, 1.0, &changed).style());
        assert_ne!(conversation_parts::conversation_code_frame("base".into(), None, vec![], div().into_any_element(), &base).style(), conversation_parts::conversation_code_frame("changed".into(), None, vec![], div().into_any_element(), &changed).style());
    }

    #[test]
    fn tab_inset_preserves_default_minimal_and_scales_all_other_combinations() {
        use crate::ui_style::{UiLayout, UiStyle, UiStyleId};
        for (style, expected) in [(UiStyleId::Default, [8.0, 9.0, 15.0])] {
            for (&layout, inset) in UiLayout::ALL.iter().zip(expected) {
                assert_eq!(tab_horizontal_inset(UiStyle::resolve(style, layout)), inset);
            }
        }
    }

    #[test]
    fn dark_theme_component_foregrounds_contrast() {
        for id in ["mast-dark", "github-dark"] {
            let theme = Theme::for_selection(
                crate::theme::Appearance::Dark,
                id,
                Default::default(),
                mast_theme::SurfacePreference::Opaque,
            );
            let fill = danger_fill(&theme);
            assert!(
                fill.s >= 0.25 && (fill.h <= 0.10 || fill.h >= 0.90),
                "danger hue in {id}"
            );
            let danger_text = theme.identity_text(fill);
            assert!(
                crate::theme::contrast_ratio(danger_text, fill) >= 4.5,
                "danger in {id}"
            );
        }
    }
}
