//! The Guided layout's help: the per-page help card, the explainer block
//! beside a feature, and the page's What / How / Use strip.
//!
//! All three render only when the layout has help cards (Guided) and the
//! user hasn't dismissed them on this device. Each has a Dismiss control;
//! dismissals share `UiSettings.dismissed_help_cards`, so Settings →
//! Appearance → "Show help cards again" brings every one back. The text lives
//! in `crate::guided_help`.

use std::ops::Range;

use crate::guided_help::{Explainer, LearnStrip};
use crate::theme::Theme;
use gpui::{div, prelude::*, px, AnyElement, FontWeight, HighlightStyle, SharedString, StyledText};

/// A dismissible help card for the top of a page. It renders only when the
/// layout has help cards (Guided) and the user hasn't dismissed `page`'s card
/// on this device. Dismissal persists in the UI settings; Settings →
/// Appearance → "Show help cards again" brings every card back. `body` may
/// mark terms in `**bold**`.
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

/// The explainer block beside a feature (the mockups' `.exp`): one muted
/// paragraph on the inset fill, terms in bold, with a Dismiss control.
/// Guided only; dismissal is keyed `explainer-<id>`.
///
/// Selectors: `explainer-<id>` and `dismiss-explainer-<id>`.
pub fn explainer(
    explainer: &'static Explainer,
    theme: &Theme,
    cx: &gpui::App,
) -> Option<AnyElement> {
    let key = explainer.dismiss_key;
    if !crate::ui_style::help_card_visible(key, theme, cx) {
        return None;
    }
    let id = explainer.id;
    let radius = theme.ui_style.radius_roles().control.unwrap_or(6.0);
    Some(
        div()
            .id(SharedString::from(format!("explainer-{id}")))
            .debug_selector(move || format!("explainer-{id}"))
            .flex()
            .items_start()
            .gap(px(8.0))
            .px(px(8.0))
            .py(px(4.0))
            .mt(px(2.0))
            .mb(px(6.0))
            .rounded(px(radius))
            .bg(theme.inset_bg())
            .text_size(crate::typography::ui_rems(12.0))
            .line_height(crate::typography::ui_rems(17.5))
            .text_color(theme.text_muted)
            .child(
                crate::icons::icon(crate::icons::INFO_CIRCLE)
                    .mt(px(2.0))
                    .size(px(13.0))
                    .flex_none()
                    .text_color(theme.text_faint),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(rich_text(explainer.text, theme)),
            )
            .child(dismiss_control(
                format!("dismiss-explainer-{id}"),
                key,
                theme,
            ))
            .into_any_element(),
    )
}

/// The page's What / How / Use strip (the mockups' `.learn`): three columns
/// with a rule between them, on the page background under a top border.
/// Columns wrap under each other in a narrow host. Guided only; dismissal is
/// keyed `learn-<page>`.
///
/// Selectors: `learn-strip-<page>` and `dismiss-learn-<page>`.
pub fn learn_strip(
    strip: &'static LearnStrip,
    theme: &Theme,
    cx: &gpui::App,
) -> Option<AnyElement> {
    let key = strip.dismiss_key;
    if !crate::ui_style::help_card_visible(key, theme, cx) {
        return None;
    }
    let page = strip.page;
    let column = |heading: &'static str, body: &'static str, last: bool| {
        div()
            .flex_1()
            .min_w(px(220.0))
            .flex()
            .flex_col()
            .gap(px(3.0))
            .px(px(14.0))
            .py(px(10.0))
            .when(!last, |el| el.border_r_1().border_color(theme.border))
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.text)
                    .child(heading),
            )
            .child(rich_text(body, theme))
    };
    Some(
        div()
            .id(SharedString::from(format!("learn-strip-{page}")))
            .debug_selector(move || format!("learn-strip-{page}"))
            .relative()
            .flex_none()
            .w_full()
            .flex()
            .flex_wrap()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.page_bg())
            .text_size(crate::typography::ui_rems(12.0))
            .line_height(crate::typography::ui_rems(17.5))
            .text_color(theme.text_muted)
            .child(column("What this page is", strip.what, false))
            .child(column("How it works", strip.how, false))
            .child(column("How to use it", strip.usage, true).pr(px(64.0)))
            .child(
                div()
                    .absolute()
                    .top(px(10.0))
                    .right(px(12.0))
                    .child(dismiss_control(format!("dismiss-learn-{page}"), key, theme)),
            )
            .into_any_element(),
    )
}

fn dismiss_control(selector: String, key: &'static str, theme: &Theme) -> impl IntoElement {
    let debug = selector.clone();
    div()
        .id(SharedString::from(selector))
        .debug_selector(move || debug.clone())
        .flex_none()
        .cursor_pointer()
        .text_color(theme.text_faint)
        .hover(|el| el.text_color(theme.text))
        .child("Dismiss")
        .on_click(move |_, _, cx| crate::ui_style::dismiss_help_card(key, cx))
}

/// `text` with its `**bold**` markers removed, and the byte ranges of the
/// bold runs in the result.
pub(crate) fn parse_bold(text: &str) -> (String, Vec<Range<usize>>) {
    let mut plain = String::with_capacity(text.len());
    let mut ranges = Vec::new();
    let mut open: Option<usize> = None;
    for (index, part) in text.split("**").enumerate() {
        if index > 0 {
            match open.take() {
                Some(start) => ranges.push(start..plain.len()),
                None => open = Some(plain.len()),
            }
        }
        plain.push_str(part);
    }
    (plain, ranges)
}

/// `text` with its keys spelt for this platform and its `**bold**` runs
/// highlighted.
fn rich_text(text: &str, theme: &Theme) -> AnyElement {
    let (plain, ranges) = parse_bold(&crate::guided_help::fill_keys(text));
    if ranges.is_empty() {
        return plain.into_any_element();
    }
    let bold = HighlightStyle {
        color: Some(theme.text),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    StyledText::new(plain)
        .with_highlights(ranges.into_iter().map(|range| (range, bold)))
        .into_any_element()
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
                .child(rich_text(body, theme)),
        )
        .child(dismiss_control(format!("dismiss-help-{page}"), page, theme))
}

#[cfg(test)]
#[path = "help_card_parts_tests.rs"]
mod tests;
