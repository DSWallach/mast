//! How a role row shows its role: a partial accent (a strip on the row's
//! leading edge) and a small text chip, never a tinted row.

use gpui::{AnyElement, Hsla, IntoElement, SharedString, div, prelude::*, px};

use super::super::model::RoleRowKind;
use crate::theme::Theme;

/// Which of the three design-A variations to draw: `MAST_ROLES_VARIANT` = 1, 2
/// or 3 (default 1).
// TODO(roles-variants): remove after David's pick
pub(super) fn roles_variant() -> u8 {
    match std::env::var("MAST_ROLES_VARIANT").as_deref() {
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 1,
    }
}

/// The accent of a role.
// TODO(A5): swap for `theme.role_border(..)` / `theme.role_fill(..)` once
// work/roles-a5-colours-v2 lands; this is the only call site to change.
pub(super) fn role_accent(theme: &Theme, kind: RoleRowKind) -> Hsla {
    if kind.is_coordinator() {
        theme.success
    } else {
        theme.manager_accent()
    }
}

/// The leading-edge strip that marks a role row. Absolutely positioned: the
/// row paints it as a child, so only a thin part of the row carries colour.
pub(super) fn accent_strip(accent: Hsla) -> impl IntoElement {
    div()
        .absolute()
        .left(px(0.0))
        .top(px(3.0))
        .bottom(px(3.0))
        .w(px(if roles_variant() == 3 { 4.0 } else { 3.0 }))
        .rounded_full()
        .bg(accent)
}

/// The "Manager" / "Coordinator" chip, plus a "handing off" chip while a
/// hand-off is in flight.
pub(super) fn role_chips(
    key: &str,
    kind: RoleRowKind,
    handing_off: bool,
    theme: &Theme,
) -> AnyElement {
    let accent = role_accent(theme, kind);
    let chip = |id: String, text: &'static str, color: Hsla| {
        div()
            .id(SharedString::from(id.clone()))
            .debug_selector(move || id.clone())
            .flex_none()
            .px(px(5.0))
            .rounded(px(theme.ui_style.radius_roles().chip.unwrap_or(4.0)))
            .border_1()
            .border_color(match roles_variant() {
                1 => color.opacity(0.5),
                2 => gpui::transparent_black(),
                _ => color.opacity(0.45),
            })
            .when(roles_variant() >= 2, |el| el.bg(color.opacity(if roles_variant() == 2 { 0.14 } else { 0.2 })))
            .when(roles_variant() == 3, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
            .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
            .text_color(theme.identity_foreground(color))
            .child(text)
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(chip(format!("outline-role-chip-{key}"), kind.name(), accent))
        .when(handing_off, |el| {
            el.child(chip(
                format!("outline-handing-off-{key}"),
                "handing off",
                theme.warning,
            ))
        })
        .into_any_element()
}
