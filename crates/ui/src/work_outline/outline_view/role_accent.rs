//! How a role row shows its role: a partial accent (a strip on the row's
//! leading edge) and a small text chip, never a tinted row.

use gpui::{AnyElement, Hsla, IntoElement, SharedString, div, prelude::*, px};

use super::super::model::RoleRowKind;
use crate::theme::Theme;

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
        .w(px(3.0))
        .rounded(px(2.0))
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
            .rounded(px(4.0))
            .border_1()
            .border_color(color.opacity(0.5))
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
