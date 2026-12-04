use super::*;

/// Root surface for the outline tree.
pub fn outline_tree(theme: &Theme) -> Stateful<Div> {
    div()
        .id("work-outline")
        .relative()
        .debug_selector(|| "work-outline".into())
        .when_some(
            theme.ui_style.design_roles.outline_page_surface,
            |el, page| el.when(page, |el| el.bg(theme.page_bg())),
        )
}

pub fn outline_overview_header(theme: &Theme) -> Div {
    div()
        .when_some(
            theme.ui_style.design_roles.outline_page_surface,
            |el, page| el.when(page, |el| el.bg(theme.page_bg())),
        )
}

/// Width of the D-68 role stripe, in px.
pub const ROLE_STRIPE_WIDTH: f32 = 3.0;

/// D-72 geometry of the role stripe in `layout`: how far before the row's
/// content it starts, and its inset from the row's top and bottom, in px.
pub fn outline_role_stripe_geometry(layout: crate::ui_style::UiLayout) -> (f32, f32) {
    match layout {
        crate::ui_style::UiLayout::Compact => (5.0, 3.0),
        crate::ui_style::UiLayout::Minimal | crate::ui_style::UiLayout::Guided => (4.0, 4.0),
    }
}

/// The row-local x of the role stripe on a row whose content starts at
/// `content_x` (its indent): right of the tree guide, just left of the content.
pub fn outline_role_stripe_x(content_x: f32, layout: crate::ui_style::UiLayout) -> f32 {
    content_x - outline_role_stripe_geometry(layout).0
}

/// D-68: the role stripe on a chat or work-item row in the Overview rail, in
/// the row's role colour ([`Theme::role_strip`], or the plain-row fallback).
/// D-72: it is indented with
/// the row, drawn just left of the content at `content_x`. The row must be
/// `relative`. Only those rows may paint it (colour_rules_lint).
pub fn outline_role_stripe(
    selector: String,
    content_x: f32,
    colour: gpui::Hsla,
    theme: &Theme,
) -> Div {
    let (_, inset) = outline_role_stripe_geometry(theme.ui_style.layout);
    div()
        .debug_selector(move || selector.clone())
        .absolute()
        .left(px(outline_role_stripe_x(content_x, theme.ui_style.layout)))
        .top(px(inset))
        .bottom(px(inset))
        .w(px(ROLE_STRIPE_WIDTH))
        .rounded(px(2.0))
        .bg(colour)
}

/// One hover action on an Overview rail row (02-outline: "hover: open · pin
/// · archive"): a small icon-only ghost button with the label as its tooltip
/// and accessible name. Selector `outline-hover-{action}-{key}`.
pub fn outline_hover_action(
    key: &str,
    action: &'static str,
    icon: &'static str,
    label: &'static str,
    active: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let tokens = theme.ui_style.tokens;
    let selector = format!("outline-hover-{action}-{key}");
    let tip = SharedString::from(label);
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(tokens.control_size - 6.0))
        .rounded(px(tokens.control_radius.unwrap_or(3.0)))
        .cursor_pointer()
        .role(gpui::Role::Button)
        .aria_label(label)
        .hover(|el| el.bg(theme.element_hover))
        .tooltip(move |_, cx| {
            cx.new(|_| crate::work_outline::chips::TextTooltip(tip.clone()))
                .into()
        })
        .child(
            crate::icons::icon(icon)
                .size(px(tokens.control_icon_size - 2.0))
                .text_color(if active {
                    theme.pinned_icon()
                } else {
                    theme.text_muted
                }),
        )
}

/// The cluster of hover actions at a rail row's trailing edge. It takes the
/// place of the row's trailing metadata while the pointer is over the row.
pub fn outline_hover_actions(key: &str, theme: &Theme) -> Div {
    let selector = format!("outline-hover-actions-{key}");
    div()
        .debug_selector(move || selector.clone())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(2.0 * crate::components::layout_spacing(theme)))
}

/// Row chrome; selection, drag handling and content remain with the caller.
pub fn outline_row(id: SharedString, height: f32, indent: f32, theme: &Theme) -> Stateful<Div> {
    let selector = id.to_string();
    let row = div()
        .id(id)
        .group("outline-row")
        .debug_selector(move || selector.clone())
        .h(px(height))
        .w_full()
        .flex()
        .items_center()
        .gap(px(theme.ui_style.tokens.grid.unwrap_or(4.0)))
        .pl(px(indent))
        .pr(px(8.0))
        .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(4.0)))
        .text_size(crate::typography::ui_rems(
            theme.ui_style.tokens.body_size.unwrap_or(12.5),
        ))
        .border_1()
        .border_color(gpui::transparent_black());
    super::design_surface(
        row,
        theme,
        crate::style_overrides::DesignSurface::OutlineRow,
    )
}

pub fn outline_row_theme(theme: &Theme, selected: bool) -> Theme {
    let mut result = theme.clone();
    if selected && theme.ui_style.design_roles.primary_colour.is_some() {
        let colour = theme
            .ui_style
            .design_roles
            .primary_colour
            .map(|role| role.colour(theme))
            .unwrap_or(theme.accent);
        result.text = if theme
            .ui_style
            .design_roles
            .surface(crate::style_overrides::DesignSurface::OutlineRow)
            .page_colour
            .is_some()
        {
            theme.text
        } else {
            theme.identity_text(colour)
        };
        result.text_muted = result.text;
        result.text_faint = result.text.opacity(0.8);
    }
    result
}

pub fn outline_row_selection<T: gpui::Styled>(element: T, theme: &Theme, selected: bool) -> T {
    let element = if let Some(radius) = theme.ui_style.design_roles.panel_radius {
        element.rounded(px(radius))
    } else {
        element
    };
    let element = if let Some(role) = theme
        .ui_style
        .design_roles
        .primary_colour
        .filter(|_| selected)
    {
        let colour = role.colour(theme);
        element.bg(colour).border_color(colour)
    } else {
        element
    };
    super::design_surface(
        element,
        theme,
        crate::style_overrides::DesignSurface::OutlineRow,
    )
}

/// Partial accent for a role: a slim strip along the leading edge of a
/// `relative` row or card. Never a wash behind the content. Transparent roles
/// paint nothing.
pub fn role_accent_strip(color: gpui::Hsla, theme: &Theme) -> Option<Div> {
    let radius = px(theme.ui_style.tokens.panel_radius.unwrap_or(4.0));
    // A flush 4px rail on the leading edge.
    (color.a > 0.0).then(|| {
        div()
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .w(px(4.0))
            .bg(color)
            .rounded(radius)
    })
}

/// Overview filter menu trigger.
pub fn outline_filter_trigger(theme: &Theme) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    let trigger = div()
        .id("overview-filter-menu")
        .debug_selector(|| "overview-filter-menu".into())
        .relative()
        .px(px(8.0 * scale))
        .py(px(3.0 * scale))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .cursor_pointer()
        .text_color(theme.text_muted)
        .bg(theme.element_hover.opacity(0.5));
    super::toolbar_control(
        trigger,
        theme,
        false,
    )
    .child("⋯")
}

/// Checkable overview filter menu row.
pub fn outline_filter_row(
    id: &'static str,
    label: &'static str,
    checked: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    let row = div()
        .id(id)
        .debug_selector(move || id.into())
        .px(px(8.0 * scale))
        .py(px(5.0 * scale))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(4.0)))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(
            11.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text)
        .hover(|el| el.bg(theme.element_hover));
    row
        .child(format!("{}  {}", if checked { "✓" } else { "　" }, label))
}

/// Compact metadata chip used on outline rows.
pub fn outline_metadata_chip(label: String, theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    div()
        .flex_none()
        .px(px(5.0 * scale))
        .py(px(scale))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(
            9.5 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.accent)
        .child(SharedString::from(label))
}

/// A compact path label for an associated work item.
pub fn outline_path_chip(id: SharedString, label: String, theme: &Theme) -> Stateful<Div> {
    let scale = super::layout_spacing(theme);
    div()
        .id(id)
        .debug_selector(|| "work-item-path-chip".into())
        .min_w_0()
        .max_w(px(160.0))
        .px(px(5.0 * scale))
        .py(px(scale))
        .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(4.0)))
        .border_1()
        .border_color(theme.border)
        .truncate()
        .text_size(crate::typography::ui_rems(
            9.0 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted)
        .child(SharedString::from(label))
}

/// Status marker and count for a pending user action.
pub fn outline_attention(id: SharedString, count: u32, theme: &Theme) -> Stateful<Div> {
    let color =
        crate::status_style::status_style(crate::status_style::Status::Waiting, theme.appearance)
            .color;
    div()
        .id(id)
        .debug_selector(|| "work-item-attention".into())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(3.0 * super::layout_spacing(theme)))
        .text_size(crate::typography::ui_rems(
            9.5 + super::layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(color)
        .child(crate::status_style::indicator_for_theme(
            crate::status_style::Status::Waiting,
            theme,
        ))
        .when(count > 1, |el| {
            el.child(SharedString::from(count.to_string()))
        })
}

/// Required-action row surface.
pub fn outline_required_action_row(id: SharedString, theme: &Theme) -> Stateful<Div> {
    let selector = id.to_string();
    let scale = super::layout_spacing(theme);
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex()
        .flex_col()
        .gap(px(2.0 * scale))
        .px(px(6.0 * scale))
        .py(px(4.0 * scale))
        .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(4.0)))
        .hover(|el| el.bg(theme.element_hover.opacity(0.5)))
}

/// Template editor node header.
pub fn outline_template_header(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(4.0 * super::layout_spacing(theme)))
}

/// Template editor node and its nested descendants.
pub fn outline_template_node(depth: usize, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(3.0 * super::layout_spacing(theme)))
        .when(depth > 0, |el| {
            el.ml(px(10.0))
                .pl(px(6.0))
                .border_l_1()
                .border_color(theme.border)
        })
}

/// Proposal content row in item details.
pub fn outline_proposal_row(selector: String, theme: &Theme) -> Div {
    let scale = super::layout_spacing(theme);
    div()
        .debug_selector(move || selector.clone())
        .flex()
        .flex_col()
        .gap(px(4.0 * scale))
        .pl(px(14.0))
        .py(px(2.0 * scale))
}

/// Proposal provenance metadata line.
pub fn outline_proposal_provenance(theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(4.0 * super::layout_spacing(theme)))
        .text_size(crate::typography::ui_rems(
            10.5 + super::layout_type_adjustment(theme),
        ))
        .text_color(theme.text_faint)
}

/// Waiting-date section and its label.
pub fn outline_waiting_section(theme: &Theme) -> Div {
    div()
        .debug_selector(|| "work-item-waiting-control".into())
        .flex()
        .flex_col()
        .gap(px(4.0 * super::layout_spacing(theme)))
        .child(
            div()
                .text_color(theme.text_muted)
                .text_size(crate::typography::ui_rems(
                    11.0 + super::layout_type_adjustment(theme),
                ))
                .child("Waiting until…"),
        )
}

/// Preserve the original Default Minimal footer while sizing Archive in other appearances.
pub fn outline_details_footer(archived: bool, theme: &Theme) -> Div {
    let original = theme.ui_style.id == crate::ui_style::UiStyleId::Default
        && theme.ui_style.layout == crate::ui_style::UiLayout::Minimal;
    div().when(!archived && !original, |el| el.flex().items_start())
}
