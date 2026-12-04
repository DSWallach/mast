//! Presentation primitives for settings pages.

use crate::appearance::AppearanceMode;
use crate::theme::ink;
use crate::theme::{Appearance, Theme};
use gpui::{AnyElement, Hsla, SharedString, div, prelude::*, px};
use mast_theme::{AccentSelection, SurfacePreference, ThemeSelection};

pub(crate) fn settings_ghost_action(theme: &Theme) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0 * super::layout_spacing(theme)))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(8.0)))
        .px(px(10.0 * super::layout_spacing(theme)))
        .py(px(6.0 * super::layout_spacing(theme)))
        .text_size(crate::typography::ui_rems(
            12.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted)
        .cursor_pointer()
}

/// Illustrates the spacing and guidance selected by a layout.
/// The one-line description under each Layout chooser card.
pub(crate) fn settings_layout_description(layout: crate::ui_style::UiLayout) -> &'static str {
    match layout {
        crate::ui_style::UiLayout::Minimal => {
            "Icons and dots, no helper text. Comfortable 30 px rows."
        }
        crate::ui_style::UiLayout::Compact => {
            "For 13–14 inch screens: 24 px rows, 12 px text, narrow rail."
        }
        crate::ui_style::UiLayout::Guided => {
            "Labels, status words, hints and dismissible help cards. 32 px rows."
        }
    }
}

/// A Layout chooser card: a small preview of the window at that layout's
/// proportions, the name with a check when chosen, and the description.
/// Selectors: `layout-card-<name>`.
pub(crate) fn settings_layout_card(
    theme: &Theme,
    layout: crate::ui_style::UiLayout,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    // Rail and right-pane fractions, rail line count and line gap, per mockup.
    // Compact has no right pane (D-70): an opened pane takes the main window
    // and the page's own content docks along the bottom.
    let (rail, right, rail_lines, gap) = match layout {
        crate::ui_style::UiLayout::Minimal => (0.28, Some(0.24), 6, 3.0),
        crate::ui_style::UiLayout::Compact => (0.22, None, 8, 2.0),
        crate::ui_style::UiLayout::Guided => (0.28, Some(0.24), 4, 5.0),
    };
    let lines = |count: usize, opacity: f32, width: f32| {
        div()
            .flex()
            .flex_col()
            .gap(px(gap))
            .p(px(5.0))
            .children((0..count).map(move |_| {
                div()
                    .h(px(4.0))
                    .w(gpui::relative(width))
                    .rounded(px(2.0))
                    .bg(theme.text_faint.opacity(opacity))
            }))
    };
    let opaque = |c: gpui::Hsla| gpui::hsla(c.h, c.s, c.l, 1.0);
    let main = match right {
        // The right pane in its own fill (`--pane`), apart from the window.
        Some(right) => div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .child(lines(4, 0.35, 0.7).flex_1().min_w_0())
            .child(
                lines(3, 0.35, 1.0)
                    .debug_selector(move || format!("layout-card-{}-pane", layout.label()))
                    .w(gpui::relative(right / (1.0 - rail)))
                    .h_full()
                    .bg(theme.pane_tint())
                    .border_l_1()
                    .border_color(theme.border),
            ),
        // The pane as the main window over the bottom dock.
        None => div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(lines(3, 0.35, 0.7).flex_1().min_h_0())
            .child(
                div()
                    .debug_selector(move || format!("layout-card-{}-dock", layout.label()))
                    .h(px(14.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px(px(5.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .h(px(4.0))
                            .w(gpui::relative(0.45))
                            .rounded(px(2.0))
                            .bg(theme.text_faint.opacity(0.35)),
                    ),
            ),
    };
    let preview = div()
        .h(px(54.0))
        .w_full()
        .flex()
        .overflow_hidden()
        .rounded(px(6.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.page_bg())
        // The miniature rail is drawn in the rail colour it depicts.
        .child(
            lines(rail_lines, 0.5, 1.0)
                .w(gpui::relative(rail))
                .h_full()
                .bg(opaque(theme.rail_bg()))
                .border_r_1()
                .border_color(theme.border),
        )
        .child(main);
    let name = layout.label();
    div()
        .id(SharedString::from(format!("layout-card-{name}")))
        .debug_selector(move || format!("layout-card-{name}"))
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(theme
            .ui_style
            .radius_roles()
            .panel
            .unwrap_or(crate::settings::widgets::OPTION_CARD_RADIUS)))
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .when(selected, |el| el.shadow(vec![gpui::BoxShadow {
            color: theme.accent_wash,
            offset: gpui::point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(2.0),
            inset: false,
        }]))
        .bg(theme.bg)
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text_muted)
        .child(preview)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(crate::typography::ui_rems(13.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .when(selected, |el| {
                    el.child(
                        crate::icons::icon(crate::icons::CHECK)
                            .size(px(14.0))
                            .flex_none()
                            .text_color(theme.accent),
                    )
                })
                .child(name),
        )
        .child(settings_layout_description(layout))
}

pub(crate) fn settings_page_header(theme: &Theme, title: &str, count: Option<usize>) -> gpui::Div {
    let title = if theme.ui_style.design_roles.tracked_caps.unwrap_or(false) {
        crate::popover::tracked_upper(title)
    } else {
        title.to_owned()
    };
    div()
        .flex()
        .flex_row()
        .items_baseline()
        .gap(px(10.0))
        .child(
            div()
                .text_size(crate::typography::ui_rems(
                    theme.ui_style.type_roles().title.unwrap_or(16.0)
                        + super::layout_type_adjustment(theme),
                ))
                .font_weight(theme.ui_style.design_roles.heading_weight.map(|weight| weight.weight()).unwrap_or(gpui::FontWeight::SEMIBOLD))
                .when_some(theme.ui_style.design_roles.heading_family, |el, family| el.font_family(match family { crate::style_overrides::HeadingFamily::Sans => theme.font_sans.clone(), crate::style_overrides::HeadingFamily::Mono => theme.font_mono.clone() }))
                .text_color(theme.text)
                .child(SharedString::from(title)),
        )
        .when_some(count, |el, count| {
            el.child(
                div()
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text_muted.opacity(0.7))
                    .child(SharedString::from(format!("{count}"))),
            )
        })
}

pub(crate) fn settings_option_card(
    theme: &Theme,
    icon_path: &'static str,
    label: impl Into<SharedString>,
    selected: bool,
    preview: AnyElement,
) -> gpui::Div {
    let label: SharedString = label.into();
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .child(
            div()
                .h(px(crate::settings::widgets::OPTION_CARD_HEIGHT))
                .w_full()
                .rounded(px(theme
                    .ui_style
                    .radius_roles()
                    .panel
                    .unwrap_or(crate::settings::widgets::OPTION_CARD_RADIUS)))
                .overflow_hidden()
                .border_1()
                .border_color(if selected { theme.accent } else { theme.border })
                .child(preview),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(crate::typography::ui_rems(13.0))
                .font_weight(if selected {
                    gpui::FontWeight::MEDIUM
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if selected {
                    theme.accent
                } else {
                    theme.text_muted
                })
                .child(crate::icons::icon(icon_path).size(px(16.0)).flex_none())
                .child(label),
        )
}

pub(crate) fn settings_row_tile(theme: &Theme, icon_path: &'static str) -> gpui::Div {
    settings_row_tile_tinted(theme, icon_path, None)
}

pub(crate) fn settings_row_tile_tinted(
    theme: &Theme,
    icon_path: &'static str,
    tint: Option<Hsla>,
) -> gpui::Div {
    div()
        .flex_none()
        .size(px(36.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(10.0)))
        .border_1()
        .border_color(theme.border)
        .bg(ink(0.03))
        .flex()
        .items_center()
        .justify_center()
        .child(
            crate::icons::icon(icon_path)
                .size(px(16.0))
                .text_color(tint.unwrap_or(theme.text_muted)),
        )
}

/// Selection control for a surface or background effect.
pub(crate) fn settings_choice(
    theme: &Theme,
    id: SharedString,
    label: &'static str,
    selected: bool,
    compact: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(if compact { 28.0 } else { 30.0 }))
        .px(px(if compact { 9.0 } else { 10.0 }))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(7.0)))
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .bg(if selected {
            theme.accent_wash
        } else {
            theme.surface_raised.opacity(0.28)
        })
        .text_size(crate::typography::ui_rems(if compact {
            11.0
        } else {
            11.5
        }))
        .font_weight(if selected {
            gpui::FontWeight::MEDIUM
        } else {
            gpui::FontWeight::NORMAL
        })
        .text_color(if selected && crate::theme::contrast_ratio(theme.accent, theme.bg) < 4.5 {
            // A light accent on a light theme would read fainter than the
            // unselected labels.
            theme.text
        } else if selected {
            theme.accent
        } else {
            theme.text_muted
        })
        .flex()
        .items_center()
        .cursor_pointer()
        .when(!selected, |control| {
            control.hover(|style| style.bg(theme.surface_raised_hover))
        })
        .child(SharedString::from(label))
}

/// Shortcut recording key; the page owns its keyboard and pointer actions.
pub(crate) fn settings_shortcut_key(
    theme: &Theme,
    index: usize,
    recording: bool,
) -> gpui::Stateful<gpui::Div> {
    let key = div()
        .id(("shortcut-combo", index))
        .min_w(px(96.0))
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(8.0)))
        .border_1()
        .flex()
        .justify_center()
        .font_family(theme.font_mono.clone())
        .text_size(crate::typography::ui_rems(12.0))
        .cursor_pointer();
    if recording {
        key.border_color(theme.text.opacity(0.3))
            .bg(theme.text)
            .text_color(theme.on_solid)
    } else {
        key.border_color(theme.border)
            .bg(theme.bg)
            .text_color(theme.text)
            .hover(|s| {
                s.border_color(theme.text.opacity(0.2))
                    .bg(crate::theme::ink(0.03))
            })
    }
}

/// A destination option in a settings row.
pub(crate) fn settings_destination(
    theme: &Theme,
    index: usize,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("appshot-destination", index))
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(7.0)))
        .border_1()
        .border_color(if selected {
            theme.text.opacity(0.24)
        } else {
            theme.border
        })
        .bg(if selected {
            ink(0.09)
        } else {
            gpui::transparent_black()
        })
        .text_size(px(11.0))
        .text_color(if selected {
            theme.text
        } else {
            theme.text_muted
        })
        .cursor_pointer()
}

/// Picker chrome, leaving focus and menu behavior to its owner.
pub(crate) fn settings_picker(
    theme: &Theme,
    id: SharedString,
    width: f32,
    open: bool,
    palette: bool,
) -> gpui::Stateful<gpui::Div> {
    let control = div()
        .id(id)
        .relative()
        .when(palette, |el| el.flex_none())
        .w(px(width))
        .h(px(if palette { 34.0 } else { 36.0 }))
        .px(px(if palette { 10.0 } else { 11.0 }))
        .rounded(px(theme
            .ui_style
            .radius_roles()
            .control
            .unwrap_or(if palette { 8.0 } else { 9.0 })))
        .border_1()
        .border_color(if open {
            theme.border_strong
        } else {
            theme.border
        })
        .bg(if palette {
            theme.surface_raised.opacity(if open { 0.75 } else { 0.42 })
        } else {
            ink(0.025)
        })
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer();
    if palette && !open {
        control.hover(|style| style.bg(theme.surface_raised_hover))
    } else {
        control
    }
}

fn bar(fraction: f32, tone: Hsla) -> gpui::Div {
    div()
        .h(px(5.0))
        .w(gpui::relative(fraction))
        .rounded(px(3.0))
        .bg(tone)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Corners {
    All,
    Left,
    Right,
}

fn miniature(theme: &Theme, corners: Corners, radius: f32) -> AnyElement {
    let line = theme.text.opacity(0.22);
    let strong = theme.text.opacity(0.34);
    let r = px(radius);
    let root = div().size_full().flex().flex_row().bg(theme.surface);
    let root = match corners {
        Corners::All => root.rounded(r),
        Corners::Left => root.rounded_tl(r).rounded_bl(r),
        Corners::Right => root.rounded_tr(r).rounded_br(r),
    };
    root.child(
        div()
            .w(px(44.0))
            .h_full()
            .flex_none()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(px(7.0))
            .px(px(8.0))
            .pt(px(14.0))
            .child(bar(0.70, strong))
            .child(bar(1.0, line))
            .child(bar(0.85, line))
            .child(bar(1.0, line)),
    )
    .child(
        div()
            .flex_1()
            .min_w_0()
            .my(px(8.0))
            .mr(px(8.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg)
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(px(7.0))
            .p(px(10.0))
            .child(bar(0.62, strong))
            .child(bar(0.88, line))
            .child(bar(0.76, line))
            .child(bar(0.52, line)),
    )
    .into_any_element()
}

fn miniature_split(
    themes: &ThemeSelection,
    accent: AccentSelection,
    surface: SurfacePreference,
    radius: f32,
) -> AnyElement {
    let light = Theme::for_selection(Appearance::Light, &themes.light, accent, surface);
    let dark = Theme::for_selection(Appearance::Dark, &themes.dark, accent, surface);
    div()
        .size_full()
        .flex()
        .flex_row()
        .child(div().w_1_2().h_full().overflow_hidden().child(miniature(
            &light,
            Corners::Left,
            radius,
        )))
        .child(div().w_1_2().h_full().overflow_hidden().child(miniature(
            &dark,
            Corners::Right,
            radius,
        )))
        .into_any_element()
}

pub(crate) fn settings_appearance_preview(
    active_theme: &Theme,
    mode: AppearanceMode,
    themes: &ThemeSelection,
    accent: AccentSelection,
    surface: SurfacePreference,
) -> AnyElement {
    let radius = active_theme
        .ui_style
        .radius_roles()
        .panel
        .unwrap_or(crate::settings::widgets::OPTION_CARD_RADIUS);
    match mode {
        AppearanceMode::System => miniature_split(themes, accent, surface, radius),
        AppearanceMode::Light => miniature(
            &Theme::for_selection(Appearance::Light, &themes.light, accent, surface),
            Corners::All,
            radius,
        ),
        AppearanceMode::Dark => miniature(
            &Theme::for_selection(Appearance::Dark, &themes.dark, accent, surface),
            Corners::All,
            radius,
        ),
    }
}

/// Theme import sample with its original preview frame.
pub(crate) fn settings_theme_miniature(theme: &Theme) -> AnyElement {
    miniature(
        theme,
        Corners::All,
        crate::settings::widgets::OPTION_CARD_RADIUS,
    )
}

pub(crate) fn settings_accent_swatch(
    page_theme: &Theme,
    selection: AccentSelection,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    let swatch_theme = Theme::for_selection(
        page_theme.appearance,
        page_theme.variant_id.as_ref(),
        selection,
        page_theme.surface_preference,
    );
    let sample = match selection {
        AccentSelection::ThemeDefault => div()
            .size_full()
            .rounded(px(page_theme
                .ui_style
                .radius_roles()
                .control
                .unwrap_or(6.0)))
            .bg(swatch_theme.accent_wash)
            .flex()
            .items_center()
            .justify_center()
            .gap(px(2.0))
            .child(
                div()
                    .w(px(4.0))
                    .h(px(13.0))
                    .rounded(px(2.0))
                    .bg(swatch_theme.glyph.light),
            )
            .child(
                div()
                    .w(px(4.0))
                    .h(px(16.0))
                    .rounded(px(2.0))
                    .bg(swatch_theme.glyph.mid),
            )
            .child(
                div()
                    .w(px(4.0))
                    .h(px(11.0))
                    .rounded(px(2.0))
                    .bg(swatch_theme.glyph.deep),
            ),
        AccentSelection::Preset(_) => div()
            .size_full()
            .rounded(px(page_theme
                .ui_style
                .radius_roles()
                .control
                .unwrap_or(6.0)))
            .bg(swatch_theme.accent),
    };
    div()
        .id(SharedString::from(format!("accent-{}", selection.label())))
        .flex_none()
        .w(px(30.0))
        .h(px(34.0))
        .pb(px(4.0))
        .border_b_2()
        .border_color(if selected {
            swatch_theme.accent
        } else {
            gpui::transparent_black()
        })
        .cursor_pointer()
        .child(
            div()
                .size(px(30.0))
                .p(px(2.0))
                .rounded(px(page_theme
                    .ui_style
                    .radius_roles()
                    .control
                    .unwrap_or(8.0)))
                .border_1()
                .border_color(if selected {
                    page_theme.border_strong
                } else {
                    page_theme.border
                })
                .bg(page_theme.surface_raised.opacity(0.42))
                .child(sample),
        )
}

pub(crate) fn settings_compact_action(
    theme: &Theme,
    label: &str,
    id: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    crate::popover::btn_ghost(theme, label, id.clone())
        .id(id)
        .h(px(28.0))
        .px(px(9.0))
        .py(px(0.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(7.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_raised.opacity(0.34))
        .flex()
        .items_center()
        .text_size(crate::typography::ui_rems(11.5))
}

/// Import mode card with an accessible selection indicator.
pub(crate) fn settings_import_mode(
    theme: &Theme,
    id: SharedString,
    label: &'static str,
    description: &'static str,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    let title = label.to_owned();
    div()
        .id(id)
        .flex_1()
        .min_w_0()
        .p(px(10.0))
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(9.0)))
        .border_1()
        .border_color(if active { theme.accent } else { theme.border })
        .bg(if active {
            theme.accent_wash
        } else {
            theme.surface_raised.opacity(0.28)
        })
        .cursor_pointer()
        .when(!active, |control| {
            control.hover(|style| style.bg(theme.surface_raised_hover))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(
                    div()
                        .size(px(16.0))
                        .rounded_full()
                        .border_1()
                        .border_color(if active {
                            theme.accent
                        } else {
                            theme.border_strong
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(active, |dot| {
                            dot.child(div().size(px(8.0)).rounded_full().bg(theme.accent))
                        }),
                )
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(12.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if active { theme.text } else { theme.text_muted })
                        .child(SharedString::from(title)),
                ),
        )
        .child(
            div()
                .mt(px(4.0))
                .ml(px(23.0))
                .text_size(crate::typography::ui_rems(10.5))
                .text_color(theme.text_muted)
                .child(description),
        )
}

/// Device selector shared by account and harness settings.
pub(crate) fn settings_device_switcher(
    theme: &Theme,
    id: &'static str,
    open: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(6.0)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .bg(if open {
            ink(0.06)
        } else {
            gpui::transparent_black()
        })
        .when(!open, |el| el.hover(|s| s.bg(ink(0.04))))
}

/// Autosave delay choice.
pub(crate) fn settings_autosave_choice(
    theme: &Theme,
    id: SharedString,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(7.0)))
        .border_1()
        .border_color(if active {
            theme.accent.opacity(0.7)
        } else {
            theme.border
        })
        .bg(if active {
            theme.accent.opacity(0.11)
        } else {
            crate::theme::wash(0.025)
        })
        .text_size(px(11.5))
        .text_color(if active { theme.text } else { theme.text_muted })
        .flex()
        .items_center()
        .cursor_pointer()
        .hover(|style| style.bg(crate::theme::wash(0.08)))
}

/// Container and options for the send-key setting.
pub(crate) fn settings_send_behavior_group(theme: &Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("composer-send-behavior")
        .flex()
        .flex_row()
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(9.0)))
        .p(px(2.0))
        .bg(ink(0.04))
}
pub(crate) fn settings_send_behavior_option(
    theme: &Theme,
    index: usize,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("composer-send-option", index))
        .min_w(px(72.0))
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(7.0)))
        .flex()
        .items_center()
        .justify_center()
        .font_family(theme.font_mono.clone())
        .text_size(px(12.0))
        .text_color(if selected {
            theme.text
        } else {
            theme.text_muted
        })
        .when(selected, |el| {
            el.bg(theme.bg)
            .border_1()
            .border_color(theme.border.opacity(0.8))
        })
}

/// Archived session row, glyph, and restore action.
pub(crate) fn settings_archived_row(theme: &Theme, index: usize) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("archived-row", index))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(8.0)))
        .px(px(12.0))
        .py(px(8.0))
        .hover(|s| s.bg(ink(0.03)))
}
pub(crate) fn settings_archive_tile(theme: &Theme) -> gpui::Div {
    div()
        .flex_none()
        .size(px(32.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(6.0)))
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .justify_center()
        .child(
            crate::icons::icon(crate::icons::ARCHIVE_MINIMALISTIC)
                .size(px(16.0))
                .text_color(theme.text_muted.opacity(0.6)),
        )
}
pub(crate) fn settings_unarchive_action(
    theme: &Theme,
    index: usize,
    hovered: bool,
    busy: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("unarchive", index))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(4.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(6.0)))
        .border_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text_muted)
        .opacity(if hovered || busy { 1.0 } else { 0.0 })
        .when(busy, |el| el.opacity(0.4))
        .cursor_pointer()
        .hover(|s| s.bg(theme.surface_raised).text_color(theme.text))
}

/// Account actions with the page's compact geometry.
pub(crate) fn settings_account_forget(
    theme: &Theme,
    index: usize,
    busy: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("account-forget", index))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(6.0)))
        .px(px(6.0))
        .py(px(4.0))
        .text_color(theme.text_muted)
        .cursor_pointer()
        .when(busy, |el| el.opacity(0.5))
        .hover(|s| s.bg(ink(0.06)).text_color(theme.text))
}
pub(crate) fn settings_account_switch(
    theme: &Theme,
    index: usize,
    busy: bool,
) -> gpui::Stateful<gpui::Div> {
    crate::popover::btn_primary(theme, if busy { "Switching…" } else { "Switch" })
        .id(("account-switch", index))
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(6.0)))
        .text_size(crate::typography::ui_rems(11.5))
        .when(busy, |el| el.opacity(0.5))
}

/// Team tab visibility choice.
pub(crate) fn settings_team_visibility(
    theme: &Theme,
    label: &'static str,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    let text = label.to_owned();
    div()
        .id(SharedString::from(format!("team-visibility-{label}")))
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(6.0)))
        .bg(if active {
            theme.accent.opacity(0.15)
        } else {
            crate::theme::wash(0.025)
        })
        .cursor_pointer()
        .child(SharedString::from(text))
}
/// A selectable imported theme variant.
pub(crate) fn settings_theme_import_row(
    theme: &Theme,
    id: SharedString,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .mt(px(8.0))
        .p(px(11.0))
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(10.0)))
        .border_1()
        .border_color(if selected {
            theme.accent.opacity(0.7)
        } else {
            theme.border
        })
        .bg(if selected {
            theme.accent_wash.opacity(0.42)
        } else {
            theme.surface_raised.opacity(0.22)
        })
        .flex()
        .flex_col()
}

pub(crate) fn settings_error_strip(theme: &Theme, message: impl Into<SharedString>) -> gpui::Div {
    let red = theme.danger; // red-400
    let red_text = theme.danger_muted; // red-300
    div()
        .mt(px(16.0))
        .px(px(16.0))
        .py(px(12.0))
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(12.0)))
        .border_1()
        .border_color(red.opacity(0.2))
        .bg(red.opacity(0.06))
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(red_text.opacity(0.9))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .child(
            div().flex_none().mt(px(2.0)).child(
                crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                    .size(px(16.0))
                    .text_color(red_text.opacity(0.9)),
            ),
        )
        .child(div().min_w_0().child(message.into()))
}

pub(crate) fn settings_warning_strip(theme: &Theme, message: impl Into<SharedString>) -> gpui::Div {
    let amber = theme.warning; // amber-400
    let amber_text = theme.warning_muted; // amber-200
    div()
        .mt(px(8.0))
        .px(px(16.0))
        .py(px(10.0))
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(12.0)))
        .border_1()
        .border_color(amber.opacity(0.2))
        .bg(amber.opacity(0.06))
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(amber_text.opacity(0.9))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .child(
            div().flex_none().mt(px(2.0)).child(
                crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                    .size(px(14.0))
                    .text_color(amber_text.opacity(0.9)),
            ),
        )
        .child(div().min_w_0().child(message.into()))
}

/// Theme import selection checkbox.
pub(crate) fn settings_theme_import_checkbox(
    theme: &Theme,
    id: SharedString,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(18.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(5.0)))
        .border_1()
        .border_color(if selected {
            theme.accent
        } else {
            theme.border_strong
        })
        .bg(if selected { theme.accent } else { theme.bg })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .when(selected, |item| {
            item.child(
                crate::icons::icon(crate::icons::CHECK)
                    .size(px(12.0))
                    .text_color(theme.on_accent),
            )
        })
}
/// Thumbnail of the selected composer background.
pub(crate) fn settings_background_thumbnail(theme: &Theme, path: std::path::PathBuf) -> gpui::Div {
    let radius = theme.ui_style.radius_roles().control;
    div()
        .flex_none()
        .size(px(36.0))
        .rounded(px(radius.unwrap_or(10.0)))
        .overflow_hidden()
        .border_1()
        .border_color(crate::theme::hairline(0.10))
        .child(
            gpui::img(path)
                .size(px(34.0))
                .rounded(px(radius.unwrap_or(9.0)))
                .object_fit(gpui::ObjectFit::Cover),
        )
}

pub(crate) fn settings_report_panel(
    theme: &Theme,
    report: &mast_theme::vscode::ImportReport,
) -> gpui::Stateful<gpui::Div> {
    let summary = format!(
        "{} mapped · {} adjusted · {} inferred/fallback · {} unsupported · {} warnings · {} validation",
        report.mappings.len(),
        report.adjustments.len(),
        report.fallbacks.len(),
        report.dropped.len(),
        report.warnings.len(),
        report.validation.len(),
    );
    div()
        .id(SharedString::from(format!(
            "theme-report-{}",
            report.source_hash
        )))
        .mt(px(8.0))
        .w_full()
        .max_h(px(168.0))
        .overflow_y_scroll()
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(8.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_raised.opacity(0.35))
        .p(px(10.0))
        .text_size(crate::typography::ui_rems(11.0))
        .line_height(px(16.0))
        .text_color(theme.text_muted)
        .child(div().text_color(theme.text).child(summary))
        .children(report.adjustments.iter().map(|adjustment| {
            div().mt(px(4.0)).child(SharedString::from(format!(
                "Adjusted · {} {} → {} · {}",
                adjustment.mast_role, adjustment.original, adjustment.resolved, adjustment.reason
            )))
        }))
        .children(report.fallbacks.iter().map(|message| {
            div()
                .mt(px(4.0))
                .child(SharedString::from(format!("Fallback · {message}")))
        }))
        .children(report.warnings.iter().map(|message| {
            div()
                .mt(px(4.0))
                .child(SharedString::from(format!("Warning · {message}")))
        }))
        .children(report.validation.iter().map(|issue| {
            div().mt(px(4.0)).child(SharedString::from(format!(
                "Validation {:?} {:?} · {}",
                issue.category, issue.severity, issue.message
            )))
        }))
        .children(report.dropped.iter().map(|message| {
            div()
                .mt(px(4.0))
                .child(SharedString::from(format!("Unsupported · {message}")))
        }))
        .children(report.mappings.iter().map(|mapping| {
            div().mt(px(4.0)).child(SharedString::from(format!(
                "{} ← {}",
                mapping.mast_role, mapping.vscode_key
            )))
        }))
}

/// Dismiss action on the theme import dialog.
pub(crate) fn settings_import_close(theme: &Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("theme-import-close")
        .size(px(28.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(7.0)))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_raised.opacity(0.28))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(theme.surface_raised_hover))
}

pub(crate) fn settings_row_title(theme: &Theme, title: impl Into<SharedString>) -> gpui::Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(crate::typography::ui_rems(
            theme
                .ui_style
                .type_roles()
                .body
                .unwrap_or(crate::settings::widgets::ROW_TITLE_SIZE)
                + super::layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text)
        .child(title.into())
}

pub(crate) fn settings_meta_line(theme: &Theme, fragments: Vec<AnyElement>) -> gpui::Div {
    let mut line = div()
        .mt(px(Theme::TEXT_STACK_GAP))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(8.0))
        .gap_y(px(2.0))
        .text_size(crate::typography::ui_rems(
            theme
                .ui_style
                .type_roles()
                .secondary
                .unwrap_or(crate::settings::widgets::ROW_DESCRIPTION_SIZE)
                + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted.opacity(0.65));
    let mut first = true;
    for fragment in fragments {
        if !first {
            line = line.child(
                div()
                    .text_color(theme.text_muted.opacity(0.3))
                    .child(SharedString::from("·")),
            );
        }
        line = line.child(fragment);
        first = false;
    }
    line
}

/// Reset the send-key setting.
pub(crate) fn settings_send_behavior_reset(theme: &Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("composer-send-reset")
        .size(px(26.0))
        .rounded(px(theme.ui_style.radius_roles().control.unwrap_or(7.0)))
        .flex()
        .items_center()
        .justify_center()
        .text_color(theme.text_muted)
        .cursor_pointer()
        .hover(|s| s.bg(ink(0.04)).text_color(theme.text))
}

/// Theme import warning and error surfaces.
pub(crate) fn settings_import_warning(theme: &Theme) -> gpui::Div {
    div()
        .mt(px(8.0))
        .p(px(10.0))
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(8.0)))
        .bg(theme.warning.opacity(0.08))
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.warning)
}
pub(crate) fn settings_import_error(theme: &Theme) -> gpui::Div {
    div()
        .mt(px(12.0))
        .p(px(10.0))
        .rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(8.0)))
        .bg(theme.danger.opacity(0.08))
        .flex()
        .items_start()
        .gap(px(7.0))
        .text_size(crate::typography::ui_rems(11.0))
        .line_height(px(16.0))
        .text_color(theme.danger)
        .child(
            crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                .size(px(13.0))
                .flex_none()
                .mt(px(1.0)),
        )
}

pub(crate) fn settings_page_subtitle(theme: &Theme, copy: impl Into<SharedString>) -> gpui::Div {
    div()
        .mt(px(4.0))
        .text_size(crate::typography::ui_rems(
            theme.ui_style.type_roles().body.unwrap_or(13.0) + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted)
        .child(copy.into())
}
