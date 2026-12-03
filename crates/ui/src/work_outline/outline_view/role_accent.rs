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

/// The accent of a role: its configured Role colours strip (Settings →
/// Appearance → Role colours), so a preset repaints every row of that role.
pub(super) fn role_accent(theme: &Theme, kind: RoleRowKind) -> Hsla {
    theme.role_strip(kind.color_key())
}

/// The Role colours entry a row paints with: its role's own (folded into an
/// item row too), else the pinned entry for a pinned plain Chat.
pub(super) fn role_paint_key(
    role: Option<RoleRowKind>,
    pinned: bool,
) -> Option<mast_theme::RoleColorKey> {
    role.map(RoleRowKind::color_key)
        .or(pinned.then_some(mast_theme::RoleColorKey::Pinned))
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

#[cfg(test)]
mod paint_tests {
    use super::*;
    use mast_theme::RoleColorKey;

    #[test]
    fn every_role_row_paints_its_own_role_colours() {
        let cases = [
            (RoleRowKind::ProjectManager, RoleColorKey::ProjectManager),
            (RoleRowKind::ItemManager, RoleColorKey::ItemManager),
            (RoleRowKind::ProjectCoordinator, RoleColorKey::Coordinator),
            (RoleRowKind::ItemCoordinator, RoleColorKey::Coordinator),
        ];
        for (kind, key) in cases {
            assert_eq!(role_paint_key(Some(kind), false), Some(key));
            // A pinned role keeps its role strip; the pin shows as its border.
            assert_eq!(role_paint_key(Some(kind), true), Some(key));
        }
        assert_eq!(role_paint_key(None, true), Some(RoleColorKey::Pinned));
        assert_eq!(role_paint_key(None, false), None);
    }
}
