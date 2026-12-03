//! The Mast Manager's slot on the Overview, its Sessions group and its tags,
//! in the Manager hue (D-47 Role colours A) with an amber need-you count.
use gpui::{Div, ElementId, Hsla, SharedString, Stateful, div, prelude::*, px};

use crate::theme::Theme;

/// The Manager hue every Mast Manager surface uses.
pub(crate) fn mast_manager_hue(theme: &Theme) -> Hsla {
    theme.manager_accent()
}

/// The hub avatar: the role's glyph on a Manager wash. `off` greys it out
/// for the placeholder states.
pub(crate) fn mast_manager_avatar(size: f32, off: bool, theme: &Theme) -> Div {
    let hue = if off { theme.text_muted } else { mast_manager_hue(theme) };
    div()
        .flex_none()
        .size(px(size))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(size * 0.28))
        .bg(hue.opacity(if off { 0.10 } else { 0.16 }))
        .border_1()
        .border_color(hue.opacity(0.35))
        .child(
            crate::icons::icon(crate::icons::GLOBAL)
                .size(px(size * 0.55))
                .text_color(if off { hue } else { theme.identity_foreground(hue) }),
        )
}

/// The fixed slot's frame (all three states). `hued` gives the enabled
/// state its Manager edge; the placeholders keep a quiet border. `selected`
/// (the held chat is the open chat) deepens the wash and the edge.
pub(crate) fn mast_manager_slot_frame(
    id: &'static str,
    hued: bool,
    selected: bool,
    in_sidebar: bool,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .when(!in_sidebar, |el| el.flex_1())
        // In the sidebar the card fills the column and never grows past it.
        .when(in_sidebar, |el| el.w_full())
        .min_w_0()
        .relative()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
        .border_1()
        .border_color(match (hued, selected) {
            (true, true) => mast_manager_hue(theme),
            (true, false) => mast_manager_hue(theme).opacity(0.55),
            (false, _) => theme.border,
        })
        .when(hued, |el| {
            el.bg(mast_manager_hue(theme).opacity(if selected { 0.14 } else { 0.05 }))
        })
}

/// The Start button, filled with the Manager hue in every UI style
/// (`button_with_identity` only uses the identity colour in Horizon).
pub(crate) fn mast_manager_start_button(
    id: &'static str,
    label: &'static str,
    size: crate::components::ButtonSize,
    theme: &Theme,
) -> Stateful<Div> {
    let hue = mast_manager_hue(theme);
    crate::components::button_with_identity(
        id,
        label,
        crate::components::ButtonVariant::Primary,
        size,
        theme,
        hue,
    )
    .bg(hue)
    .text_color(theme.identity_text(hue))
}

/// The small capitalised "MAST MANAGER" kicker above the chat title.
pub(crate) fn mast_manager_kicker(theme: &Theme) -> Div {
    div()
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(theme.identity_foreground(mast_manager_hue(theme)))
        .child(SharedString::from(
            crate::personal_assistant::ROLE_LABEL.to_uppercase(),
        ))
}

fn tag(color: Hsla, text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex_none()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(theme.ui_style.radius_roles().chip.unwrap_or(4.0)))
        .bg(color.opacity(0.14))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.identity_foreground(color))
        .child(text.into())
}

/// The amber "N need you" tag.
pub(crate) fn mast_manager_need_tag(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    tag(theme.warning, text, theme).flex_none().id(id)
}

/// A role badge: the Manager hue for "Mast Manager", neutral for "Current".
pub(crate) fn mast_manager_badge(text: &'static str, mast_manager: bool, theme: &Theme) -> Div {
    if mast_manager {
        tag(mast_manager_hue(theme), text, theme)
    } else {
        tag(theme.text_muted, text, theme).text_color(theme.text_muted)
    }
    .flex_none()
}

/// The card the enabled slot's info icon shows on hover: latest digest, per-Space top
/// blockers and Open chat.
pub(crate) fn mast_manager_digest_card(theme: &Theme) -> Stateful<Div> {
    let popup = theme.for_popup();
    crate::popover::popover_card(&popup)
        .id("overview-mast-manager-digest")
        .debug_selector(|| "overview-mast-manager-digest".into())
        .w(px(320.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
}

/// One "Space: top blocker" line in the digest card.
pub(crate) fn mast_manager_blocker_line(
    space: impl Into<SharedString>,
    blocker: impl Into<SharedString>,
    theme: &Theme,
) -> Div {
    let popup = theme.for_popup();
    div()
        .flex()
        .gap(px(6.0))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .child(
            div()
                .flex_none()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(popup.text)
                .child(space.into()),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(popup.text_muted)
                .child(blocker.into()),
        )
}
