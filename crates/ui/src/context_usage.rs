//! Context occupancy is read from the replicated chat snapshot, never local CLI state.
use crate::theme::Theme;
use gpui::{
    Context, IntoElement, PathBuilder, Render, SharedString, Window, canvas, div, point,
    prelude::*, px,
};
use mast_proto::ContextUsage;

/// The selected chat's usage measured against its chosen context limit: the
/// one number the ring, its tooltip and the handoff agree on. Read from the
/// chat's stored config, so an edit applies before the next turn reports.
pub fn limited_usage(state: &crate::state::AppState) -> Option<ContextUsage> {
    let limit = state
        .selected_chat_row()
        .and_then(|chat| chat.config.as_ref())
        .and_then(|config| mast_proto::context_limit_tokens(&config.model_options));
    state.context_usage.map(|usage| usage.within_limit(limit))
}

pub(crate) struct ContextIndicator {
    usage: Option<ContextUsage>,
    seen: crate::observe_gate::ObserveGate<Option<ContextUsage>>,
    _subscription: gpui::Subscription,
}

impl ContextIndicator {
    pub(crate) fn new(state: gpui::Entity<crate::state::AppState>, cx: &mut Context<Self>) -> Self {
        let usage = limited_usage(state.read(cx));
        let subscription = cx.observe(&state, |this: &mut Self, state, cx| {
            let usage = limited_usage(state.read(cx));
            if this.seen.changed(usage) {
                this.usage = usage;
                cx.notify();
            }
        });
        Self {
            usage,
            seen: crate::observe_gate::ObserveGate::seeded(usage),
            _subscription: subscription,
        }
    }
}

impl Render for ContextIndicator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        if has_window(self.usage) {
            render(self.usage, cx.entity(), &theme).into_any_element()
        } else {
            div().into_any_element()
        }
    }
}

fn render(
    usage: Option<ContextUsage>,
    indicator: gpui::Entity<ContextIndicator>,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let fraction = usage.and_then(ContextUsage::fraction);
    let industrial = theme.ui_style.controls == crate::ui_style::ControlVariant::Key;
    let display_text = theme.text_muted;
    let color = match fraction {
        Some(f) if f >= 0.9 => theme.danger,
        Some(f) if f >= 0.75 => theme.warning,
        Some(_) if industrial => display_text,
        None if industrial => display_text.opacity(0.7),
        Some(_) => theme.text_muted,
        None => theme.text_faint,
    };
    let track = if industrial {
        display_text.opacity(0.25)
    } else {
        theme.text_faint.opacity(0.25)
    };
    let ring = canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let mut arc = |fraction: f32, color| {
                if fraction <= 0.0 {
                    return;
                }
                let steps = (64.0 * fraction).ceil().max(2.0) as usize;
                let mut path = PathBuilder::stroke(px(1.8));
                for i in 0..=steps {
                    let angle = -std::f32::consts::FRAC_PI_2
                        + std::f32::consts::TAU * fraction * i as f32 / steps as f32;
                    let p = point(
                        center.x + px(6.0 * angle.cos()),
                        center.y + px(6.0 * angle.sin()),
                    );
                    if i == 0 {
                        path.move_to(p);
                    } else {
                        path.line_to(p);
                    }
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            };
            arc(1.0, track);
            arc(fraction.unwrap_or(0.0).clamp(0.0, 1.0) as f32, color);
        },
    )
    .size(px(16.0));
    let label = percentage_label(usage);
    div()
        .id("context-usage")
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(6.0))
        .rounded(px(6.0))
        .text_size(px(11.0))
        .text_color(color)
        .when(industrial, |el| el.font_family(theme.font_mono.clone()))
        .hover(|s| s.bg(crate::theme::ink(0.05)))
        .child(ring)
        .child(
            div()
                .debug_selector(|| format!("context-usage-{label}"))
                .child(SharedString::from(label)),
        )
        .tooltip(move |_, cx| {
            cx.new(|cx| UsageCard {
                seen: crate::observe_gate::ObserveGate::seeded(indicator.read(cx).usage),
                _subscription: cx.observe(&indicator, |this: &mut UsageCard, indicator, cx| {
                    if this.seen.changed(indicator.read(cx).usage) {
                        cx.notify();
                    }
                }),
                indicator: indicator.clone(),
            })
            .into()
        })
}

fn percentage_label(usage: Option<ContextUsage>) -> String {
    usage
        .and_then(ContextUsage::fraction)
        .map(|fraction| format!("{:.0}%", fraction * 100.0))
        .unwrap_or_else(|| "—".into())
}

struct UsageCard {
    indicator: gpui::Entity<ContextIndicator>,
    seen: crate::observe_gate::ObserveGate<Option<ContextUsage>>,
    _subscription: gpui::Subscription,
}

fn with_separators(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// whether the indicator has anything to measure against: harnesses that
/// never report a window get no indicator at all, rather than a permanently
/// empty ring.
pub fn has_window(usage: Option<ContextUsage>) -> bool {
    usage
        .and_then(|usage| usage.window)
        .is_some_and(|window| window > 0)
}

fn details(usage: Option<ContextUsage>) -> String {
    match usage.unwrap_or_default() {
        ContextUsage {
            tokens: Some(tokens),
            window: Some(window),
        } if window > 0 => {
            format!(
                "{} / {} tokens\n{} tokens remaining",
                with_separators(tokens),
                with_separators(window),
                with_separators(window.saturating_sub(tokens))
            )
        }
        ContextUsage {
            tokens: Some(tokens),
            ..
        } => format!(
            "{} tokens used\nContext limit not reported",
            with_separators(tokens)
        ),
        ContextUsage {
            window: Some(window),
            ..
        } if window > 0 => format!(
            "{} token capacity\nWaiting for context usage",
            with_separators(window)
        ),
        _ => "Context usage not reported by this harness yet".into(),
    }
}

impl Render for UsageCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &Theme::of(cx).for_popup();
        let card = crate::popover::popover_card(theme)
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child("Context window"),
            )
            .child(
                // the lines break only at their own newlines: a tooltip sizes
                // from the unwrapped text, so soft wrapping clipped the last line
                div()
                    .text_size(px(12.0))
                    .line_height(px(19.0))
                    .whitespace_nowrap()
                    .text_color(theme.text_muted)
                    .child(SharedString::from(details(self.indicator.read(cx).usage))),
            );
        crate::frost::frosted(crate::popover::CARD_RADIUS, crate::frost::MENU_BLUR, card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn percentage_and_details_use_the_same_usage() {
        let usage = Some(ContextUsage {
            tokens: Some(183_925),
            window: Some(1_000_000),
        });
        assert_eq!(percentage_label(usage), "18%");
        assert!(details(usage).contains("183,925 / 1,000,000 tokens"));
    }

    #[test]
    fn indicator_needs_a_reported_window() {
        assert!(!has_window(None));
        assert!(!has_window(Some(ContextUsage {
            tokens: Some(1_200),
            window: None,
        })));
        assert!(!has_window(Some(ContextUsage {
            tokens: Some(1_200),
            window: Some(0),
        })));
        assert!(has_window(Some(ContextUsage {
            tokens: None,
            window: Some(200_000),
        })));
    }

    #[test]
    fn missing_usage_is_distinct_from_zero_and_overflow() {
        assert!(details(None).contains("not reported"));
        assert!(
            details(Some(ContextUsage {
                tokens: Some(0),
                window: Some(200)
            }))
            .contains("200 tokens remaining")
        );
        assert!(
            details(Some(ContextUsage {
                tokens: Some(250),
                window: Some(200)
            }))
            .contains("0 tokens remaining")
        );
        assert!(
            details(Some(ContextUsage {
                tokens: Some(10),
                window: Some(0)
            }))
            .contains("limit not reported")
        );
    }

    #[test]
    fn token_counts_are_grouped_by_thousands() {
        assert_eq!(with_separators(0), "0");
        assert_eq!(with_separators(999), "999");
        assert_eq!(with_separators(5417), "5,417");
        assert_eq!(with_separators(1_048_576), "1,048,576");
        assert_eq!(
            details(Some(ContextUsage {
                tokens: Some(5417),
                window: Some(1_048_576)
            })),
            "5,417 / 1,048,576 tokens\n1,043,159 tokens remaining"
        );
    }
}
