//! The Guided layout's per-page help card.

use crate::theme::Theme;
use gpui::{AnyElement, SharedString, div, prelude::*, px};

/// A dismissible help card for the top of a page. It renders only when the
/// layout has help cards (Guided) and the user hasn't dismissed `page`'s card
/// on this device. Dismissal persists in the UI settings; Settings →
/// Appearance → "Show help cards again" brings every card back.
///
/// Selectors: the card is `help-card-<page>` and its button
/// `dismiss-help-<page>`.
pub fn help_card(
    page: &'static str,
    title: &'static str,
    body: &'static str,
    theme: &Theme,
    cx: &gpui::App,
) -> Option<AnyElement> {
    if !crate::ui_style::help_card_visible(page, theme, cx) {
        return None;
    }
    Some(help_card_frame(page, title, body, theme).into_any_element())
}

fn help_card_frame(
    page: &'static str,
    title: &'static str,
    body: &'static str,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let radius = theme.ui_style.radius_roles().control.unwrap_or(6.0);
    div()
        .id(SharedString::from(format!("help-card-{page}")))
        .debug_selector(move || format!("help-card-{page}"))
        .relative()
        .overflow_hidden()
        .flex()
        .items_start()
        .gap(px(10.0))
        .pl(px(14.0))
        .pr(px(12.0))
        .py(px(9.0))
        .mb(px(8.0))
        .rounded(px(radius))
        .border_1()
        .border_color(theme.border)
        .bg(theme.bg)
        // The accent edge on the leading side.
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(3.0))
                .bg(theme.accent),
        )
        .text_size(crate::typography::ui_rems(12.5))
        .line_height(crate::typography::ui_rems(18.0))
        .text_color(theme.text_muted)
        .child(
            crate::icons::icon(crate::icons::INFO_CIRCLE)
                .mt(px(2.0))
                .size(px(14.0))
                .flex_none()
                .text_color(theme.accent),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(title),
                )
                .child(body),
        )
        .child(
            div()
                .id(SharedString::from(format!("dismiss-help-{page}")))
                .debug_selector(move || format!("dismiss-help-{page}"))
                .flex_none()
                .cursor_pointer()
                .text_color(theme.text_faint)
                .hover(|el| el.text_color(theme.text))
                .child("Dismiss")
                .on_click(move |_, _, cx| crate::ui_style::dismiss_help_card(page, cx)),
        )
}
