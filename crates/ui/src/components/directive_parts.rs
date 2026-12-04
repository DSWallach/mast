//! The directive-change chip (R20 route 2): `Directives: 4 to review ·
//! confirms 5h`, on a project's header and in a Manager chat's top bar. An
//! outlined, muted chip with the info glyph: directive changes are FYI, so it
//! never takes the attention colour.

use crate::theme::Theme;
use gpui::{SharedString, Stateful, div, prelude::*, px};

/// The chip. `id` doubles as its debug selector. The caller adds the click.
pub fn directive_review_chip(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<gpui::Div> {
    let id: SharedString = id.into();
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.0))
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(theme.text_muted)
        .cursor_pointer()
        .hover(|el| el.text_color(theme.text))
        .child(
            crate::icons::icon(crate::icons::INFO_CIRCLE)
                .size(px(11.0))
                .text_color(theme.text_faint),
        )
        .child(label.into())
}
