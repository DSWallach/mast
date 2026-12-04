//! Device-local presentation style and its structural metrics.

use serde::{Deserialize, Deserializer, Serialize};

/// The single remaining visual style. Saved values from removed styles
/// (`industrial`, `horizon`, `area`) and unknown strings load as `Default`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UiStyleId {
    #[default]
    Default,
}

impl UiStyleId {
    pub const ALL: &'static [Self] = &[Self::Default];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
        }
    }
    pub const fn recommended_themes(self) -> (&'static str, &'static str) {
        match self {
            Self::Default => ("mast-light", "mast-dark"),
        }
    }
}

impl<'de> Deserialize<'de> for UiStyleId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?;
        Ok(Self::Default)
    }
}

/// Density and guidance are independent of the visual style.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiLayout {
    #[default]
    Minimal,
    Compact,
    Guided,
}

impl UiLayout {
    pub const ALL: &'static [Self] = &[Self::Minimal, Self::Compact, Self::Guided];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Minimal => "Minimal",
            Self::Compact => "Compact",
            Self::Guided => "Guided",
        }
    }
}

/// Compact draws the Overview rail at this width (the mockup's 232 px).
pub const COMPACT_RAIL_WIDTH: f32 = 232.0;
/// Compact's type step: the 13 px list and base text renders at 12 px.
pub const COMPACT_TYPE_SCALE: f32 = 12.0 / 13.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StyleTokens {
    pub type_scale: f32,
    /// One-line Overview and list row height: 30 / 24 / 32 px.
    pub sidebar_row_compact_h: f32,
    pub sidebar_row_extra_h: f32,
    pub outline_row_delta: f32,
    /// Overview rail width this layout uses in place of the device width.
    /// `None` keeps the width the user dragged to.
    pub rail_width: Option<f32>,
    pub control_size: f32,
    pub control_icon_size: f32,
    /// `None` preserves the primitive's existing geometry.
    pub control_radius: Option<f32>,
    pub panel_radius: Option<f32>,
    pub chip_radius: Option<f32>,
    pub bubble_radius: Option<f32>,
    pub rule_width: Option<f32>,
    /// Optional grid and type roles; absent values preserve existing metrics.
    pub grid: Option<f32>,
    pub label_size: Option<f32>,
    pub secondary_size: Option<f32>,
    pub body_size: Option<f32>,
    pub title_size: Option<f32>,
    pub display_size: Option<f32>,
    /// Needs-you cards stop growing at this height (340 / 232 / 340 px);
    /// the header and action row stay pinned and the body scrolls.
    pub needs_card_max_h: f32,
    /// Command blocks inside a card show this many lines before "Show all".
    pub needs_card_mono_lines: usize,
}

/// Optional values preserve each existing primitive's Minimal metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypeRoles {
    pub label: Option<f32>,
    pub secondary: Option<f32>,
    pub body: Option<f32>,
    pub title: Option<f32>,
    pub display: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpacingScale {
    pub small: f32,
    pub medium: f32,
    pub large: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RadiusRoles {
    pub control: Option<f32>,
    pub chip: Option<f32>,
    pub panel: Option<f32>,
    pub bubble: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelMode {
    IconOnly,
    Primary,
    All,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reveal {
    Hover,
    Always,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintMode {
    Tooltip,
    Inline,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Soft,
    Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyleBehavior {
    pub compact_overview_navigation: bool,
    pub labels: LabelMode,
    pub reveal: Reveal,
    pub hints: HintMode,
    pub motion: Motion,
    pub status_words: bool,
    pub help_cards: bool,
    /// The chat header shows the whole item path instead of the last two titles.
    pub full_breadcrumbs: bool,
    /// Closed item sections show only their first summary chip.
    pub single_summary_chip: bool,
    /// A status bar along the window's bottom edge: running, needs you, the
    /// active build, branch and quota (R8).
    pub status_bar: bool,
    pub outline_columns: bool,
    /// No right pane (D-70): an opened right-pane surface becomes the main
    /// window and the page's own content docks along the bottom (R7).
    pub pane_dock: bool,
    pub walkthrough_rail: bool,
    /// Secondary entries, groups and columns are shown (Minimal and Guided);
    /// Compact drops them: the palette's Items group, the popover's log tail
    /// and finished rows, the rail row's hover actions (R9, R10, R19).
    pub secondary_surfaces: bool,
    /// Pages keep a side column beside their main list: the item page's
    /// glance rail and the origin-chat column on Needs you. Compact drops it
    /// and folds what it holds into the page header or behind a button.
    pub side_column: bool,
    /// D-70: the right pane wears its own accent-tinted fill (`--pane`).
    /// Minimal and Guided only; Compact has no right pane.
    pub pane_fill: bool,
    /// Tables and KPI rows keep their secondary columns (the mockups' `.mg`):
    /// Minimal and Guided. Compact drops them to fit a 14-inch screen.
    pub secondary_columns: bool,
    /// Tables, KPI rows and forms show their detail columns and fields (the
    /// mockups' `.g`): Guided only.
    pub detail_columns: bool,
    /// Pages keep a side column beside their main list: the item page's
    /// glance rail and the origin-chat column on Needs you. Compact drops it
    /// and folds what it holds into the page header or behind a button.
    pub side_column: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiStyle {
    pub id: UiStyleId,
    pub layout: UiLayout,
    pub tokens: StyleTokens,
    pub behavior: StyleBehavior,
    pub design_roles: crate::style_overrides::DesignRoles,
}

impl UiStyle {
    pub const MINIMAL: Self = Self {
        id: UiStyleId::Default,
        layout: UiLayout::Minimal,
        tokens: StyleTokens {
            type_scale: 1.0,
            sidebar_row_compact_h: 30.0,
            sidebar_row_extra_h: 0.0,
            outline_row_delta: 2.0,
            rail_width: None,
            control_size: 28.0,
            control_icon_size: 16.0,
            control_radius: None,
            panel_radius: None,
            chip_radius: None,
            bubble_radius: None,
            rule_width: None,
            grid: None,
            label_size: None,
            secondary_size: None,
            body_size: None,
            title_size: None,
            display_size: None,
            needs_card_max_h: 340.0,
            needs_card_mono_lines: 4,
        },
        design_roles: crate::style_overrides::DesignRoles::NONE,
        behavior: StyleBehavior {
            compact_overview_navigation: false,
            labels: LabelMode::IconOnly,
            reveal: Reveal::Hover,
            hints: HintMode::Tooltip,
            motion: Motion::Soft,
            status_words: false,
            help_cards: false,
            full_breadcrumbs: false,
            single_summary_chip: true,
            status_bar: false,
            outline_columns: false,
            pane_dock: false,
            walkthrough_rail: false,
            secondary_surfaces: true,
            side_column: true,
            pane_fill: true,
            secondary_columns: true,
            detail_columns: false,
            side_column: true,
        },
    };
    pub const COMPACT: Self = Self {
        id: UiStyleId::Default,
        layout: UiLayout::Compact,
        tokens: StyleTokens {
            // 13 px list text renders at 12 px.
            type_scale: COMPACT_TYPE_SCALE,
            sidebar_row_compact_h: 24.0,
            sidebar_row_extra_h: 0.0,
            outline_row_delta: -4.0,
            rail_width: Some(COMPACT_RAIL_WIDTH),
            control_size: 24.0,
            control_icon_size: 14.0,
            control_radius: None,
            panel_radius: None,
            chip_radius: None,
            bubble_radius: None,
            rule_width: None,
            grid: None,
            label_size: None,
            secondary_size: None,
            body_size: None,
            title_size: None,
            display_size: None,
            needs_card_max_h: 232.0,
            needs_card_mono_lines: 3,
        },
        design_roles: crate::style_overrides::DesignRoles::NONE,
        behavior: StyleBehavior {
            compact_overview_navigation: true,
            labels: LabelMode::IconOnly,
            reveal: Reveal::Always,
            hints: HintMode::Tooltip,
            motion: Motion::Instant,
            status_words: false,
            help_cards: false,
            full_breadcrumbs: false,
            single_summary_chip: false,
            status_bar: true,
            outline_columns: true,
            pane_dock: true,
            walkthrough_rail: true,
            secondary_surfaces: false,
            side_column: false,
            pane_fill: false,
            secondary_columns: false,
            detail_columns: false,
            side_column: false,
        },
    };
    pub const GUIDED: Self = Self {
        id: UiStyleId::Default,
        layout: UiLayout::Guided,
        tokens: StyleTokens {
            type_scale: 1.0,
            sidebar_row_compact_h: 32.0,
            sidebar_row_extra_h: 4.0,
            outline_row_delta: 4.0,
            rail_width: None,
            control_size: 30.0,
            control_icon_size: 16.0,
            control_radius: None,
            panel_radius: None,
            chip_radius: None,
            bubble_radius: None,
            rule_width: None,
            grid: None,
            label_size: None,
            secondary_size: None,
            body_size: None,
            title_size: None,
            display_size: None,
            needs_card_max_h: 340.0,
            needs_card_mono_lines: 4,
        },
        design_roles: crate::style_overrides::DesignRoles::NONE,
        behavior: StyleBehavior {
            compact_overview_navigation: false,
            labels: LabelMode::All,
            reveal: Reveal::Always,
            hints: HintMode::Inline,
            motion: Motion::Soft,
            status_words: true,
            help_cards: true,
            full_breadcrumbs: true,
            single_summary_chip: false,
            status_bar: false,
            outline_columns: false,
            pane_dock: false,
            walkthrough_rail: false,
            secondary_surfaces: true,
            side_column: true,
            pane_fill: true,
            secondary_columns: true,
            detail_columns: true,
            side_column: true,
        },
    };
    pub const fn of(id: UiStyleId) -> Self {
        match id {
            UiStyleId::Default => Self::MINIMAL,
        }
    }

    pub const fn type_roles(self) -> TypeRoles {
        TypeRoles {
            label: self.tokens.label_size,
            secondary: self.tokens.secondary_size,
            body: self.tokens.body_size,
            title: self.tokens.title_size,
            display: self.tokens.display_size,
        }
    }

    /// Spacing derives from the existing control gap and the independent layout.
    pub fn spacing_scale(self) -> SpacingScale {
        let base = crate::surface_chrome::CONTROL_GAP;
        let factor = match self.layout {
            UiLayout::Minimal => 1.0,
            UiLayout::Compact => 0.75,
            UiLayout::Guided => 1.25,
        };
        SpacingScale {
            small: self.design_roles.spacing_small.unwrap_or(base * factor),
            medium: base * 2.0 * factor,
            large: base * 4.0 * factor,
        }
    }

    pub const fn radius_roles(self) -> RadiusRoles {
        RadiusRoles {
            control: self.tokens.control_radius,
            chip: self.tokens.chip_radius,
            panel: self.tokens.panel_radius,
            bubble: self.tokens.bubble_radius,
        }
    }

    /// Combine the look with independently selected density and guidance.
    pub const fn resolve(id: UiStyleId, layout: UiLayout) -> Self {
        let mut style = Self::of(id);
        let layout_style = match layout {
            UiLayout::Minimal => Self::MINIMAL,
            UiLayout::Compact => Self::COMPACT,
            UiLayout::Guided => Self::GUIDED,
        };
        style.layout = layout;
        style.tokens.type_scale = layout_style.tokens.type_scale;
        style.tokens.sidebar_row_compact_h = layout_style.tokens.sidebar_row_compact_h;
        style.tokens.sidebar_row_extra_h = layout_style.tokens.sidebar_row_extra_h;
        style.tokens.outline_row_delta = layout_style.tokens.outline_row_delta;
        style.tokens.rail_width = layout_style.tokens.rail_width;
        style.tokens.control_size = layout_style.tokens.control_size;
        style.tokens.control_icon_size = layout_style.tokens.control_icon_size;
        style.tokens.needs_card_max_h = layout_style.tokens.needs_card_max_h;
        style.tokens.needs_card_mono_lines = layout_style.tokens.needs_card_mono_lines;
        style.behavior = layout_style.behavior;
        style
    }
}

/// Keep hover-only actions visible in styles that request persistent controls.
pub fn reveal_on_hover<T: gpui::Styled + gpui::InteractiveElement>(
    element: T,
    group: impl Into<gpui::SharedString>,
    style: UiStyle,
    visible: bool,
) -> T {
    use gpui::Styled as _;
    if style.behavior.reveal == Reveal::Always {
        element.opacity(1.0)
    } else {
        element
            .opacity(if visible { 1.0 } else { 0.0 })
            .group_hover(group, |s| s.opacity(1.0))
    }
}

struct UiStyleState(UiStyleId, UiLayout);
impl gpui::Global for UiStyleState {}

pub fn init(id: UiStyleId, cx: &mut gpui::App) {
    cx.set_global(UiStyleState(id, UiLayout::Minimal));
}

/// Change the presentation style without saving device settings.
pub fn set_style_in_memory(id: UiStyleId, cx: &mut gpui::App) {
    let layout = cx
        .try_global::<UiStyleState>()
        .map(|state| state.1)
        .unwrap_or_default();
    cx.set_global(UiStyleState(id, layout));
    crate::typography::reinstall_theme(cx);
    cx.refresh_windows();
}

/// Change layout without saving device settings (used by the gallery).
pub fn set_layout_in_memory(layout: UiLayout, cx: &mut gpui::App) {
    let id = current(cx).id;
    cx.set_global(UiStyleState(id, layout));
    crate::typography::reinstall_theme(cx);
    cx.refresh_windows();
}

pub fn init_with_layout(id: UiStyleId, layout: UiLayout, cx: &mut gpui::App) {
    cx.set_global(UiStyleState(id, layout));
}

pub fn current(cx: &gpui::App) -> UiStyle {
    let (id, layout) = cx
        .try_global::<UiStyleState>()
        .map(|state| (state.0, state.1))
        .unwrap_or_default();
    crate::style_overrides::current(cx).apply(UiStyle::resolve(id, layout))
}

/// Resolve a style for a single view without changing the application's choice.
/// Components that accept a theme can render independently using the returned
/// theme; the original theme and the application global remain unchanged.
pub fn theme_for_view(
    theme: &crate::theme::Theme,
    id: UiStyleId,
    layout: UiLayout,
    overrides: &crate::style_overrides::Overrides,
) -> crate::theme::Theme {
    theme.clone().with_ui_style(overrides.apply(UiStyle::resolve(id, layout)))
}

pub fn set_layout(layout: UiLayout, window: &mut gpui::Window, cx: &mut gpui::App) -> bool {
    let style = current(cx);
    if style.layout == layout {
        return false;
    }
    cx.set_global(UiStyleState(style.id, layout));
    window.set_rem_size(gpui::px(crate::typography::effective_rem_px(cx)));
    crate::typography::reinstall_theme(cx);
    crate::settings::update(crate::settings::SavePolicy::Immediate, cx, |settings| {
        settings.ui_layout = layout
    });
    cx.refresh_windows();
    true
}

pub fn set_style(id: UiStyleId, window: &mut gpui::Window, cx: &mut gpui::App) -> bool {
    if current(cx).id == id {
        return false;
    }
    cx.set_global(UiStyleState(id, current(cx).layout));
    window.set_rem_size(gpui::px(crate::typography::effective_rem_px(cx)));
    crate::typography::reinstall_theme(cx);
    window.set_background_appearance(crate::theme::Theme::of(cx).window_background_appearance());
    crate::appearance::reapply_window_background(cx);
    crate::settings::update(crate::settings::SavePolicy::Immediate, cx, |settings| {
        settings.ui_style = id
    });
    true
}

/// Whether the help card for `page` shows: the layout has help cards and the
/// user hasn't dismissed this page's card on this device.
pub fn help_card_visible(page: &str, theme: &crate::theme::Theme, cx: &gpui::App) -> bool {
    theme.ui_style.behavior.help_cards
        && !crate::settings::current(cx)
            .dismissed_help_cards
            .iter()
            .any(|card| card == page)
}

/// Remember that the help card for `page` was dismissed on this device.
pub fn dismiss_help_card(page: &str, cx: &mut gpui::App) {
    crate::settings::update(crate::settings::SavePolicy::Immediate, cx, |settings| {
        if !settings.dismissed_help_cards.iter().any(|card| card == page) {
            settings.dismissed_help_cards.push(page.to_owned());
        }
    });
    cx.refresh_windows();
}

/// Bring back every dismissed help card (Settings → Appearance). Returns
/// whether any card was dismissed.
pub fn show_help_cards_again(cx: &mut gpui::App) -> bool {
    let changed = crate::settings::update(crate::settings::SavePolicy::Immediate, cx, |settings| {
        settings.dismissed_help_cards.clear()
    });
    cx.refresh_windows();
    changed
}

#[cfg(test)]
mod tests {
    #[test]
    fn overview_sidebar_behavior_follows_layout() {
        use super::{UiLayout, UiStyle, UiStyleId};
        for &id in UiStyleId::ALL {
            for (layout, compact) in [(UiLayout::Minimal, false), (UiLayout::Compact, true), (UiLayout::Guided, false)] {
                let behavior = UiStyle::resolve(id, layout).behavior;
                assert_eq!(behavior.compact_overview_navigation, compact);
            }
        }
    }
    use super::*;
    #[test]
    fn spacing_and_radius_roles_follow_layout_and_style_independently() {
        let base = UiStyle::resolve(UiStyleId::Default, UiLayout::Minimal).spacing_scale();
        for &id in UiStyleId::ALL {
            let compact = UiStyle::resolve(id, UiLayout::Compact);
            let guided = UiStyle::resolve(id, UiLayout::Guided);
            assert_eq!(compact.spacing_scale().small, base.small * 0.75);
            assert_eq!(guided.spacing_scale().small, base.small * 1.25);
            assert_eq!(
                compact.radius_roles().bubble,
                UiStyle::of(id).radius_roles().bubble
            );
            assert_eq!(
                guided.type_roles().display,
                UiStyle::of(id).type_roles().display
            );
        }
    }

    #[test]
    fn each_layout_preserves_each_style_look() {
        for &id in UiStyleId::ALL {
            let look = UiStyle::of(id);
            for &layout in UiLayout::ALL {
                let resolved = UiStyle::resolve(id, layout);
                assert_eq!(resolved.id, id);
                assert_eq!(resolved.layout, layout);
                let layout_metrics = UiStyle::resolve(UiStyleId::Default, layout).tokens;
                assert_eq!(resolved.tokens.control_size, layout_metrics.control_size);
                assert_eq!(
                    resolved.tokens.sidebar_row_compact_h,
                    layout_metrics.sidebar_row_compact_h
                );
                assert_eq!(resolved.tokens.panel_radius, look.tokens.panel_radius);
                assert_eq!(
                    resolved.behavior.labels,
                    match layout {
                        UiLayout::Minimal => LabelMode::IconOnly,
                        UiLayout::Compact => LabelMode::IconOnly,
                        UiLayout::Guided => LabelMode::All,
                    }
                );
            }
        }
    }

    #[test]
    fn removed_styles_load_silently_as_default_and_keep_layout() {
        for removed in ["industrial", "horizon", "area", "bogus"] {
            assert_eq!(
                serde_json::from_str::<UiStyleId>(&format!("\"{removed}\"")).unwrap(),
                UiStyleId::Default
            );
        }
        assert_eq!(serde_json::to_string(&UiStyleId::Default).unwrap(), "\"default\"");
        let directory = tempfile::tempdir().unwrap();
        let path = crate::settings::UiSettings::path(directory.path());
        for (legacy, layout) in [
            ("minimal", UiLayout::Minimal),
            ("dense", UiLayout::Compact),
            ("guided", UiLayout::Guided),
            ("industrial", UiLayout::Minimal),
            ("horizon", UiLayout::Minimal),
            ("area", UiLayout::Minimal),
        ] {
            std::fs::write(&path, format!(r#"{{"uiStyle":"{legacy}"}}"#)).unwrap();
            let settings = crate::settings::UiSettings::load(directory.path());
            assert_eq!((settings.ui_style, settings.ui_layout), (UiStyleId::Default, layout));
            std::fs::write(
                &path,
                format!(r#"{{"uiStyle":"{legacy}","uiLayout":"guided"}}"#),
            )
            .unwrap();
            assert_eq!(
                crate::settings::UiSettings::load(directory.path()).ui_layout,
                UiLayout::Guided
            );
        }
    }

    #[test]
    fn removed_style_themes_fall_back_to_mast_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = crate::settings::UiSettings::path(directory.path());
        for (light, dark) in [
            ("industrial-light", "industrial-dark"),
            ("horizon-light", "horizon-dark"),
            ("area-light", "area-dark"),
        ] {
            std::fs::write(
                &path,
                format!(r#"{{"uiStyle":"industrial","themeSelection":{{"light":"{light}","dark":"{dark}"}}}}"#),
            )
            .unwrap();
            let saved = crate::settings::UiSettings::load(directory.path());
            assert_eq!(saved.ui_style, UiStyleId::Default);
            assert_eq!(saved.theme_selection.variant_id(mast_theme::Appearance::Light), "mast-light");
            assert_eq!(saved.theme_selection.variant_id(mast_theme::Appearance::Dark), "mast-dark");
        }
    }

    #[test]
    fn styles_recommend_their_theme_pairs() {
        assert_eq!(UiStyleId::Default.recommended_themes(), ("mast-light", "mast-dark"));
    }

    #[test]
    fn registry_has_unique_labels_and_round_trips() {
        let mut labels = std::collections::HashSet::new();
        for &id in UiStyleId::ALL {
            assert!(!id.label().is_empty());
            assert!(labels.insert(id.label()));
            assert_eq!(
                serde_json::from_str::<UiStyleId>(&serde_json::to_string(&id).unwrap()).unwrap(),
                id
            );
            assert_eq!(UiStyle::of(id).id, id);
        }
    }
    #[gpui::test]
    fn style_switch_preserves_selected_themes(cx: &mut gpui::TestAppContext) {
        use gpui::{Context, Render, Window, div};
        struct Host;
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                div()
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let (_, vcx) = cx.add_window_view(|_, _| Host);
        vcx.update(|_, cx| {
            crate::settings::init(Default::default(), directory.path(), cx);
            init(UiStyleId::Default, cx);
            crate::appearance::init(
                crate::appearance::AppearanceMode::Light,
                mast_theme::ThemeSelection {
                    light: "github-light".into(),
                    dark: "github-dark".into(),
                },
                Default::default(),
                Default::default(),
                cx,
            );
        });
        vcx.update(|window, cx| {
            assert_eq!(
                crate::theme::Theme::of(cx).variant_id.as_ref(),
                "github-light"
            );
            crate::appearance::set_mode(crate::appearance::AppearanceMode::Dark, cx);
            assert_eq!(
                crate::theme::Theme::of(cx).variant_id.as_ref(),
                "github-dark"
            );
            set_style(UiStyleId::Default, window, cx);
            assert_eq!(
                crate::theme::Theme::of(cx).variant_id.as_ref(),
                "github-dark"
            );
            assert_eq!(crate::appearance::themes(cx).light, "github-light");
        });
    }

    #[gpui::test]
    fn help_card_dismissal_persists(cx: &mut gpui::TestAppContext) {
        use gpui::{Context, Render, Window, div, prelude::*};
        struct Host;
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
                let theme = crate::theme::Theme::default().with_ui_style(UiStyle::GUIDED);
                div().children(crate::components::help_card(
                    "test-card",
                    "Title",
                    "Help",
                    &theme,
                    cx,
                ))
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let (_, vcx) = cx.add_window_view(|_, _| Host);
        vcx.update(|_, cx| crate::settings::init(Default::default(), directory.path(), cx));
        vcx.update(|window, cx| window.draw(cx).clear());
        let bounds = vcx.debug_bounds("dismiss-help-test-card").unwrap();
        vcx.simulate_click(bounds.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(vcx.debug_bounds("dismiss-help-test-card").is_none());
        assert_eq!(
            crate::settings::UiSettings::load(directory.path()).dismissed_help_cards,
            ["test-card"]
        );
        // "Show help cards again" brings the card back and clears the saved list.
        vcx.update(|_, cx| assert!(show_help_cards_again(cx)));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(vcx.debug_bounds("help-card-test-card").is_some());
        assert!(
            crate::settings::UiSettings::load(directory.path())
                .dismissed_help_cards
                .is_empty()
        );
    }

    #[gpui::test]
    fn help_cards_render_only_in_guided(cx: &mut gpui::TestAppContext) {
        use gpui::{Context, Render, Window, div, prelude::*};
        struct Host;
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
                div().children([UiStyle::MINIMAL, UiStyle::COMPACT, UiStyle::GUIDED].map(|style| {
                    let theme = crate::theme::Theme::default().with_ui_style(style);
                    let page = match style.layout {
                        UiLayout::Minimal => "page-minimal",
                        UiLayout::Compact => "page-compact",
                        UiLayout::Guided => "page-guided",
                    };
                    div().children(crate::components::help_card(page, "Title", "Body", &theme, cx))
                }))
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let (_, vcx) = cx.add_window_view(|_, _| Host);
        vcx.update(|_, cx| crate::settings::init(Default::default(), directory.path(), cx));
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(vcx.debug_bounds("help-card-page-minimal").is_none());
        assert!(vcx.debug_bounds("help-card-page-compact").is_none());
        assert!(vcx.debug_bounds("help-card-page-guided").is_some());
    }

    #[test]
    fn help_card_dismissals_round_trip_per_page() {
        let directory = tempfile::tempdir().unwrap();
        let mut settings = crate::settings::UiSettings::default();
        settings.dismissed_help_cards = vec!["outline".into(), "appearance".into()];
        settings.save(directory.path()).unwrap();
        let loaded = crate::settings::UiSettings::load(directory.path());
        assert_eq!(loaded.dismissed_help_cards, ["outline", "appearance"]);
        let mut theme = crate::theme::Theme::default().with_ui_style(UiStyle::GUIDED);
        assert!(theme.ui_style.behavior.help_cards);
        theme = theme.with_ui_style(UiStyle::MINIMAL);
        assert!(!theme.ui_style.behavior.help_cards);
    }

    #[test]
    fn each_preset_has_the_mockup_tokens() {
        // (row, control, type scale, rail width) per layout.
        let expected = [
            (UiLayout::Minimal, 30.0, 28.0, 1.0, None),
            (UiLayout::Compact, 24.0, 24.0, 12.0 / 13.0, Some(232.0)),
            (UiLayout::Guided, 32.0, 30.0, 1.0, None),
        ];
        for (layout, row, control, scale, rail) in expected {
            let style = UiStyle::resolve(UiStyleId::Default, layout);
            assert_eq!(style.tokens.sidebar_row_compact_h, row, "{layout:?} row");
            assert_eq!(style.tokens.control_size, control, "{layout:?} control");
            assert_eq!(style.tokens.type_scale, scale, "{layout:?} type");
            assert_eq!(style.tokens.rail_width, rail, "{layout:?} rail");
            // List rows (28 px base plus the layout delta) match the sidebar rows.
            assert_eq!(28.0 + style.tokens.outline_row_delta, row, "{layout:?} list row");
        }
        // Needs-you card cap: 340 px and 4 command lines; Compact 232 px and 3.
        for (layout, max_h, lines) in [
            (UiLayout::Minimal, 340.0, 4),
            (UiLayout::Compact, 232.0, 3),
            (UiLayout::Guided, 340.0, 4),
        ] {
            let style = UiStyle::resolve(UiStyleId::Default, layout);
            assert_eq!(style.tokens.needs_card_max_h, max_h, "{layout:?} card cap");
            assert_eq!(style.tokens.needs_card_mono_lines, lines, "{layout:?} command lines");
        }
        // Compact renders 13 px base text at 12 px.
        assert!((13.0 * UiStyle::COMPACT.tokens.type_scale - 12.0).abs() < 1e-4);
    }

    #[test]
    fn each_preset_has_the_mockup_behaviour() {
        let minimal = UiStyle::MINIMAL.behavior;
        assert_eq!(minimal.labels, LabelMode::IconOnly);
        assert_eq!(minimal.hints, HintMode::Tooltip);
        assert!(!minimal.status_words && !minimal.help_cards && !minimal.full_breadcrumbs);
        assert!(minimal.single_summary_chip);

        let compact = UiStyle::COMPACT.behavior;
        assert_eq!(compact.labels, LabelMode::IconOnly);
        assert_eq!(compact.hints, HintMode::Tooltip);
        assert!(!compact.status_words && !compact.help_cards && !compact.full_breadcrumbs);
        assert!(!compact.single_summary_chip);
        assert!(compact.compact_overview_navigation);

        let guided = UiStyle::GUIDED.behavior;
        assert_eq!(guided.labels, LabelMode::All);
        assert_eq!(guided.hints, HintMode::Inline);
        assert!(guided.status_words && guided.help_cards && guided.full_breadcrumbs);
        assert!(!guided.single_summary_chip);
    }

    #[test]
    fn behaviour_readers_follow_the_layout() {
        for (style, depth, chips) in [
            (UiStyle::MINIMAL, 2, 1),
            (UiStyle::COMPACT, 2, 3),
            (UiStyle::GUIDED, usize::MAX, 3),
        ] {
            let theme = crate::theme::Theme::default().with_ui_style(style);
            assert_eq!(crate::components::breadcrumb_depth(&theme), depth);
            assert_eq!(crate::components::visible_summary_chips(3, false, &theme), chips);
            // An open section always shows every chip.
            assert_eq!(crate::components::visible_summary_chips(3, true, &theme), 3);
        }
        // Minimal's single chip on a closed section is the one that needs you.
        use crate::components::{SummaryChip, SummaryTone, shown_summary_chips};
        let chips = [
            SummaryChip::new("3 items", SummaryTone::Neutral),
            SummaryChip::attention("1 needs you"),
        ];
        let minimal = crate::theme::Theme::default().with_ui_style(UiStyle::MINIMAL);
        let shown = shown_summary_chips(&chips, false, &minimal);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].label.as_ref(), "1 needs you");
        assert_eq!(shown_summary_chips(&chips, true, &minimal).len(), 2);
        assert_eq!(shown_summary_chips(&chips[..1], false, &minimal)[0].label.as_ref(), "3 items");
    }

    #[test]
    fn compact_keeps_its_own_rail_width() {
        let mut settings = crate::settings::UiSettings::default();
        let minimal_width = settings.sidebar_width;
        settings.ui_layout = UiLayout::Compact;
        assert_eq!(settings.rail_width(), COMPACT_RAIL_WIDTH);
        settings.set_rail_width(250.0);
        assert_eq!((settings.compact_sidebar_width, settings.sidebar_width), (250.0, minimal_width));
        settings.ui_layout = UiLayout::Guided;
        assert_eq!(settings.rail_width(), minimal_width);
        settings.set_rail_width(310.0);
        assert_eq!((settings.compact_sidebar_width, settings.sidebar_width), (250.0, 310.0));
        settings.ui_layout = UiLayout::Compact;
        settings.reset_rail_width();
        assert_eq!(settings.rail_width(), COMPACT_RAIL_WIDTH);
        let encoded = serde_json::to_string(&settings).unwrap();
        assert!(encoded.contains("compactSidebarWidth"));
        let decoded: crate::settings::UiSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.compact_sidebar_width, COMPACT_RAIL_WIDTH);
        // Older settings files without the field load the Compact default.
        let legacy: crate::settings::UiSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.compact_sidebar_width, COMPACT_RAIL_WIDTH);
    }
    #[test]
    fn minimal_preserves_existing_metrics() {
        let t = UiStyle::MINIMAL.tokens;
        assert_eq!(
            (
                t.grid,
                t.label_size,
                t.secondary_size,
                t.body_size,
                t.title_size
            ),
            (None, None, None, None, None)
        );
        assert_eq!(
            (
                t.control_radius,
                t.panel_radius,
                t.chip_radius,
                t.rule_width
            ),
            (None, None, None, None)
        );
        assert_eq!(
            (
                t.type_scale,
                t.sidebar_row_compact_h,
                t.sidebar_row_extra_h,
                t.outline_row_delta,
                t.control_size,
                t.control_icon_size
            ),
            (1.0, 30.0, 0.0, 2.0, 28.0, 16.0)
        );
        assert_eq!(
            UiStyle::MINIMAL.behavior,
            StyleBehavior {
                compact_overview_navigation: false,
                labels: LabelMode::IconOnly,
                reveal: Reveal::Hover,
                hints: HintMode::Tooltip,
                motion: Motion::Soft,
                status_words: false,
                help_cards: false,
                full_breadcrumbs: false,
                single_summary_chip: true,
                status_bar: false,
                outline_columns: false,
                pane_dock: false,
                walkthrough_rail: false,
                secondary_surfaces: true,
                side_column: true,
                pane_fill: true,
                secondary_columns: true,
                detail_columns: false,
                side_column: true,
            }
        );
    }
    #[test]
    fn guided_metrics_and_help_card_dismissals() {
        let style = UiStyle::GUIDED;
        assert_eq!(
            (
                style.tokens.control_size,
                style.tokens.sidebar_row_extra_h,
                style.tokens.outline_row_delta
            ),
            (30.0, 4.0, 4.0)
        );
        assert_eq!(style.behavior.labels, LabelMode::All);
        assert!(style.behavior.help_cards);
        let mut settings = crate::settings::UiSettings::default();
        assert!(settings.dismissed_help_cards.is_empty());
        settings.dismissed_help_cards.push("review-intro".into());
        let encoded = serde_json::to_string(&settings).unwrap();
        assert!(encoded.contains("dismissedHelpCards"));
        let decoded: crate::settings::UiSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.dismissed_help_cards, settings.dismissed_help_cards);
    }
    #[test]
    fn settings_default_unknown_and_dense() {
        use crate::settings::UiSettings;
        assert_eq!(UiSettings::default().ui_style, UiStyleId::Default);
        for json in ["{}", r#"{"uiStyle":"bogus"}"#] {
            assert_eq!(
                serde_json::from_str::<UiSettings>(json).unwrap().ui_style,
                UiStyleId::Default
            );
        }
        let mut settings = UiSettings::default();
        settings.ui_style = UiStyleId::Default;
        assert_eq!(
            serde_json::from_str::<UiSettings>(&serde_json::to_string(&settings).unwrap())
                .unwrap()
                .ui_style,
            UiStyleId::Default
        );
    }
    #[test]
    fn style_id_defaults_and_round_trips() {
        assert_eq!(UiStyleId::default(), UiStyleId::Default);
        assert_eq!(
            serde_json::from_str::<UiStyleId>("\"unknown\"").unwrap(),
            UiStyleId::Default
        );
        assert_eq!(
            serde_json::from_str::<UiStyleId>(&serde_json::to_string(&UiStyleId::Default).unwrap())
                .unwrap(),
            UiStyleId::Default
        );
    }
}
