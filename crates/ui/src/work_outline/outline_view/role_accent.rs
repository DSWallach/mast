//! How a role row shows its role (Outline C): a rail on the row's leading
//! edge and a text label in the role colour. It is a partial strip, never a
//! tinted row.

use gpui::{AnyElement, Hsla, IntoElement, SharedString, div, prelude::*, px};

use super::super::model::{RoleRowKind, RowRole};
use crate::theme::Theme;

/// The accent of a role: its configured Role colours strip (Settings →
/// Appearance → Role colours), so a preset repaints every row of that role.
pub(super) fn role_accent(theme: &Theme, kind: RoleRowKind) -> Hsla {
    theme.role_strip(kind.color_key())
}

/// What a row paints for its role and pin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct RowPaint {
    /// The leading-edge rail: the role's colour, else the pinned accent.
    pub rail: Option<Hsla>,
    /// The role label and its text colour.
    pub label: Option<(RowRole, Hsla)>,
    /// The row outline. A pinned role row keeps the pinned accent here, so
    /// the role rail never replaces it.
    pub border: Option<Hsla>,
}

/// The rail, label and border of a row with `role` (see
/// [`super::super::model::OutlineRow::row_role`]). A role whose colour is off
/// (Worker, until Settings turns the Worker colour on) paints nothing, so the
/// row stays plain or shows only its pin.
pub(super) fn row_paint(theme: &Theme, role: Option<RowRole>, pinned: bool) -> RowPaint {
    let visible = |color: Hsla| (color.a > 0.0).then_some(color);
    let role = role.and_then(|role| {
        visible(theme.role_strip(role.color_key())).map(|strip| (role, strip))
    });
    match role {
        Some((role, strip)) => RowPaint {
            rail: Some(strip),
            label: Some((role, theme.identity_foreground(strip))),
            border: pinned
                .then(|| theme.pinned_role_border())
                .flatten()
                .or_else(|| theme.role_border(role.color_key())),
        },
        None if pinned => {
            let key = mast_theme::RoleColorKey::Pinned;
            RowPaint {
                rail: visible(theme.role_strip(key)),
                label: None,
                border: theme.role_border(key),
            }
        }
        None => RowPaint {
            rail: None,
            label: None,
            border: None,
        },
    }
}

/// D-68: the stripe of an eligible row with no role colour of its own (no
/// role, or a Worker while the Worker colour is off): the theme accent, or
/// the Worker hue with the Worker colour on. Kept to this one branch because
/// Manager-UI's alternative (no stripe unless the Worker colour is on) is
/// still an open choice with David.
pub(super) fn plain_row_stripe(theme: &Theme) -> Hsla {
    if theme.worker_colour_enabled() {
        theme.role_strip(mast_theme::RoleColorKey::Worker)
    } else {
        theme.accent
    }
}

/// The role label: the role's name in its colour, in capitals so it reads
/// as a tag rather than as part of the title.
pub(super) fn role_label(key: &str, role: RowRole, color: Hsla) -> AnyElement {
    let selector = format!("outline-role-label-{key}");
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(color)
        .child(SharedString::from(role.name().to_uppercase()))
        .into_any_element()
}

/// The role label of a role row in the full Overview, plus a "handing off"
/// chip while a hand-off is in flight.
pub(super) fn role_chips(
    key: &str,
    kind: RoleRowKind,
    handing_off: bool,
    theme: &Theme,
) -> AnyElement {
    let label = theme.identity_foreground(role_accent(theme, kind));
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(role_label(key, RowRole::of_kind(kind), label))
        .when(handing_off, |el| el.child(handing_off_chip(key, theme)))
        .into_any_element()
}

fn handing_off_chip(key: &str, theme: &Theme) -> AnyElement {
    let id = format!("outline-handing-off-{key}");
    div()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id.clone())
        .flex_none()
        .px(px(5.0))
        .rounded(px(theme.ui_style.radius_roles().chip.unwrap_or(4.0)))
        .border_1()
        .border_color(theme.warning.opacity(0.5))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .text_color(theme.identity_foreground(theme.warning))
        .child("handing off")
        .into_any_element()
}

#[cfg(test)]
#[path = "role_accent_tests.rs"]
mod tests;
