//! R13 card height cap (page 04, "Card height cap"). A Needs you card stops
//! growing at the layout's `needs_card_max_h` (340 px, 232 px in Compact).
//! The header (kind, title, origin) and the action row stay pinned and only
//! the body between them scrolls, with its own scroll handle. Command text
//! shows `needs_card_mono_lines` lines (4, 3 in Compact) under a fade, with
//! "Show all · N lines" to open it and "Show less" to close it again.
use super::*;

/// Command text size: the mockup's 11.5 px, 11 px in Compact.
pub fn needs_command_text_px(theme: &Theme) -> f32 {
    11.5 + layout_type_adjustment(theme) * 0.5
}

const COMMAND_LINE_HEIGHT: f32 = 1.45;
const COMMAND_PAD_Y: f32 = 6.0;
const COMMAND_PAD_X: f32 = 8.0;
const COMMAND_FADE: f32 = 22.0;

/// Height of a closed command block at default type: its visible lines plus
/// the block's vertical padding (`calc(4 * 1.45em + 12px)` in the mockup).
pub fn needs_command_collapsed_px(theme: &Theme) -> f32 {
    theme.ui_style.tokens.needs_card_mono_lines as f32
        * COMMAND_LINE_HEIGHT
        * needs_command_text_px(theme)
        + 2.0 * COMMAND_PAD_Y
}

/// Lines in `text`, counted the way "Show all · N lines" reports them.
pub fn needs_command_line_count(text: &str) -> usize {
    text.lines().count().max(1)
}

/// Whether `text` runs past the layout's visible command lines and so gets
/// the fade and the "Show all" toggle.
pub fn needs_command_overflows(text: &str, theme: &Theme) -> bool {
    needs_command_line_count(text) > theme.ui_style.tokens.needs_card_mono_lines
}

/// Label of the command toggle.
pub fn needs_command_toggle_label(text: &str, expanded: bool) -> String {
    if expanded {
        "Show less".into()
    } else {
        format!("Show all · {} lines", needs_command_line_count(text))
    }
}

/// Cap a card surface at the layout's height. The card must be a flex
/// column whose children are a [`needs_card_head`], a [`needs_card_body`]
/// and a [`needs_card_actions`].
pub fn needs_card_capped<E: Styled>(card: E, theme: &Theme) -> E {
    // `flex_none`: clipping drops the card's automatic minimum height, so
    // without it a long list would squeeze cards below their content.
    card.flex_none()
        .max_h(px(theme.ui_style.tokens.needs_card_max_h))
        .overflow_hidden()
}

/// The pinned header of a capped card: kind, title and origin.
pub fn needs_card_head(theme: &Theme) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(2.0 * layout_spacing(theme)))
}

/// The scrolling body of a capped card. It gives up height before the
/// header and actions do, and scrolls on its own handle.
pub fn needs_card_body(
    selector: String,
    handle: &gpui::ScrollHandle,
    theme: &Theme,
) -> Stateful<Div> {
    let id = SharedString::from(selector.clone());
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex()
        .flex_col()
        .gap(px(2.0 * layout_spacing(theme)))
        .flex_shrink(1.0)
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(handle)
}

/// The pinned action row of a capped card. `capped` (the body scrolls)
/// draws the rule that separates it from the clipped body.
pub fn needs_card_actions(capped: bool, theme: &Theme) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(2.0 * layout_spacing(theme)))
        .when(capped, |el| {
            el.border_t_1()
                .border_color(theme.border)
                .pt(px(4.0 * layout_spacing(theme)))
        })
}

/// [`needs_card_actions`] for the body `handle` tracks. The rule reads the
/// body as measured on the last frame, so the row carries a probe that
/// checks again once this frame's body is laid out and redraws `view` when
/// the answer changed: a card that grows past the cap (or shrinks under it)
/// gets its rule on the next frame rather than at the next unrelated redraw.
pub fn needs_card_actions_for(handle: &gpui::ScrollHandle, view: gpui::EntityId, theme: &Theme) -> Div {
    let drawn = needs_card_is_capped(handle);
    let probe_handle = handle.clone();
    needs_card_actions(drawn, theme).child(
        gpui::canvas(
            |_, _, _| {},
            move |_, _, _, cx| {
                if needs_card_is_capped(&probe_handle) != drawn {
                    cx.notify(view);
                }
            },
        )
        .absolute()
        .size_0(),
    )
}

/// Whether a body tracked by `handle` scrolled past the cap on the last
/// frame it drew.
pub fn needs_card_is_capped(handle: &gpui::ScrollHandle) -> bool {
    f32::from(handle.max_offset().y) > 0.5
}

/// A command shown in monospace inside a Needs you card. Closed, it shows
/// the layout's line count under a fade; open, it shows every line and the
/// card body scrolls.
pub fn needs_command_block(selector: String, text: String, expanded: bool, theme: &Theme) -> Div {
    let size = needs_command_text_px(theme);
    let clipped = !expanded && needs_command_overflows(&text, theme);
    let fill = theme.inset_bg();
    div()
        .debug_selector(move || selector.clone())
        .relative()
        .flex_none()
        .w_full()
        .overflow_hidden()
        .px(px(COMMAND_PAD_X))
        .py(px(COMMAND_PAD_Y))
        .rounded(px(6.0))
        .bg(fill)
        .font_family(theme.font_mono.clone())
        .text_size(crate::typography::ui_rems(size))
        .line_height(gpui::relative(COMMAND_LINE_HEIGHT))
        .text_color(theme.text)
        .children(
            text.lines()
                .map(|line| div().child(SharedString::from(line.to_owned())))
                .collect::<Vec<_>>(),
        )
        // The fade paints after the lines so it sits over them.
        .when(clipped, |el| {
            el.max_h(crate::typography::ui_rems(needs_command_collapsed_px(
                theme,
            )))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(COMMAND_FADE))
                    .bg(gpui::linear_gradient(
                        180.0,
                        gpui::linear_color_stop(fill.opacity(0.0), 0.0),
                        gpui::linear_color_stop(fill, 1.0),
                    )),
            )
        })
}

/// The "Show all · N lines" / "Show less" control under a command block.
pub fn needs_command_toggle(
    selector: String,
    text: &str,
    expanded: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let label = needs_command_toggle_label(text, expanded);
    let id = SharedString::from(selector.clone());
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex_none()
        .cursor_pointer()
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(label.clone()))
        .text_size(crate::typography::ui_rems(
            11.0 + layout_type_adjustment(theme),
        ))
        .text_color(theme.text_muted)
        .hover(|el| el.text_color(theme.text))
        .child(SharedString::from(label))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_style::{UiLayout, UiStyle};
    use gpui::{Context, Render, Window};

    const LAYOUTS: [UiStyle; 3] = [UiStyle::MINIMAL, UiStyle::COMPACT, UiStyle::GUIDED];

    fn name(layout: UiLayout) -> &'static str {
        match layout {
            UiLayout::Minimal => "minimal",
            UiLayout::Compact => "compact",
            UiLayout::Guided => "guided",
        }
    }

    fn long_command(lines: usize) -> String {
        (1..=lines)
            .map(|line| format!("cargo nextest run -p mast-ui --partition count:{line}/12"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    struct Host {
        handles: Vec<gpui::ScrollHandle>,
        body_lines: usize,
        expanded: bool,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            div()
                .flex()
                .gap(px(8.0))
                .items_start()
                .children(LAYOUTS.iter().zip(&self.handles).map(|(style, handle)| {
                    let theme = crate::theme::Theme::default().with_ui_style(*style);
                    let layout = name(style.layout);
                    let card = format!("card-{layout}");
                    needs_card_capped(
                        div()
                            .debug_selector(move || card.clone())
                            .w(px(320.0))
                            .flex()
                            .flex_col(),
                        &theme,
                    )
                    .child(
                        needs_card_head(&theme).child(
                            div()
                                .debug_selector(move || format!("head-{layout}"))
                                .child("Approve command"),
                        ),
                    )
                    .child(
                        needs_card_body(format!("body-{layout}"), handle, &theme)
                            .child(needs_command_block(
                                format!("command-{layout}"),
                                long_command(12),
                                self.expanded,
                                &theme,
                            ))
                            .children((0..self.body_lines).map(|line| {
                                div().child(SharedString::from(format!("detail {line}")))
                            })),
                    )
                    .child(
                        needs_card_actions(needs_card_is_capped(handle), &theme).child(
                            div()
                                .debug_selector(move || format!("actions-{layout}"))
                                .child("Approve once"),
                        ),
                    )
                }))
        }
    }

    fn draw(vcx: &mut gpui::VisualTestContext) {
        vcx.update(|window, cx| window.draw(cx).clear());
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear());
    }

    #[test]
    fn command_toggle_counts_lines_and_follows_the_layout() {
        let text = long_command(4);
        for style in LAYOUTS {
            let theme = crate::theme::Theme::default().with_ui_style(style);
            // Four lines fit Minimal and Guided; Compact shows three.
            assert_eq!(
                needs_command_overflows(&text, &theme),
                style.layout == UiLayout::Compact,
                "{:?}",
                style.layout
            );
        }
        assert_eq!(
            needs_command_toggle_label(&text, false),
            "Show all · 4 lines"
        );
        assert_eq!(needs_command_toggle_label(&text, true), "Show less");
        assert_eq!(needs_command_line_count(""), 1);
        let minimal = crate::theme::Theme::default().with_ui_style(UiStyle::MINIMAL);
        let compact = crate::theme::Theme::default().with_ui_style(UiStyle::COMPACT);
        // calc(4 * 1.45 * 11.5px + 12px) and calc(3 * 1.45 * 11px + 12px).
        assert!((needs_command_collapsed_px(&minimal) - (4.0 * 1.45 * 11.5 + 12.0)).abs() < 1e-3);
        assert!((needs_command_collapsed_px(&compact) - (3.0 * 1.45 * 11.0 + 12.0)).abs() < 1e-3);
    }

    #[gpui::test]
    fn long_cards_stop_at_the_layout_cap_with_actions_pinned(cx: &mut gpui::TestAppContext) {
        let (host, vcx) = cx.add_window_view(|_, _| Host {
            handles: (0..3).map(|_| gpui::ScrollHandle::new()).collect(),
            body_lines: 40,
            expanded: false,
        });
        draw(vcx);
        for (index, style) in LAYOUTS.iter().enumerate() {
            let layout = name(style.layout);
            let max = style.tokens.needs_card_max_h;
            let card = vcx
                .debug_bounds(Box::leak(format!("card-{layout}").into_boxed_str()))
                .unwrap();
            let head = vcx
                .debug_bounds(Box::leak(format!("head-{layout}").into_boxed_str()))
                .unwrap();
            let actions = vcx
                .debug_bounds(Box::leak(format!("actions-{layout}").into_boxed_str()))
                .unwrap();
            let height = f32::from(card.size.height);
            assert!(
                (height - max).abs() < 0.5,
                "{layout}: card {height} px, cap {max} px"
            );
            // The header and the action row stay inside the capped card.
            assert!(
                head.top() >= card.top() && head.bottom() <= card.bottom(),
                "{layout} head"
            );
            assert!(
                actions.top() >= card.top() && actions.bottom() <= card.bottom(),
                "{layout} actions"
            );
            let handle = host.read_with(vcx, |host, _| host.handles[index].clone());
            assert!(needs_card_is_capped(&handle), "{layout} body scrolls");
            // The closed command shows the layout's lines, not all twelve.
            let command = vcx
                .debug_bounds(Box::leak(format!("command-{layout}").into_boxed_str()))
                .unwrap();
            let theme = crate::theme::Theme::default().with_ui_style(*style);
            let collapsed = needs_command_collapsed_px(&theme);
            assert!(
                f32::from(command.size.height) <= collapsed + 0.5,
                "{layout}: command {} px, closed {collapsed} px",
                f32::from(command.size.height)
            );
        }

        // Opened, the command shows every line; the card stays capped and
        // its actions stay visible.
        host.update(vcx, |host, cx| {
            host.expanded = true;
            cx.notify();
        });
        draw(vcx);
        for style in LAYOUTS {
            let layout = name(style.layout);
            let card = vcx
                .debug_bounds(Box::leak(format!("card-{layout}").into_boxed_str()))
                .unwrap();
            let actions = vcx
                .debug_bounds(Box::leak(format!("actions-{layout}").into_boxed_str()))
                .unwrap();
            let command = vcx
                .debug_bounds(Box::leak(format!("command-{layout}").into_boxed_str()))
                .unwrap();
            let theme = crate::theme::Theme::default().with_ui_style(style);
            assert!(
                f32::from(command.size.height) > needs_command_collapsed_px(&theme) + 1.0,
                "{layout} opens"
            );
            assert!(
                (f32::from(card.size.height) - style.tokens.needs_card_max_h).abs() < 0.5,
                "{layout} stays capped"
            );
            assert!(
                actions.bottom() <= card.bottom(),
                "{layout} actions visible"
            );
        }
    }

    #[gpui::test]
    fn short_cards_keep_their_natural_height(cx: &mut gpui::TestAppContext) {
        let (host, vcx) = cx.add_window_view(|_, _| Host {
            handles: (0..3).map(|_| gpui::ScrollHandle::new()).collect(),
            body_lines: 0,
            expanded: false,
        });
        draw(vcx);
        for (index, style) in LAYOUTS.iter().enumerate() {
            let layout = name(style.layout);
            let card = vcx
                .debug_bounds(Box::leak(format!("card-{layout}").into_boxed_str()))
                .unwrap();
            assert!(
                f32::from(card.size.height) < style.tokens.needs_card_max_h - 1.0,
                "{layout}"
            );
            let handle = host.read_with(vcx, |host, _| host.handles[index].clone());
            assert!(!needs_card_is_capped(&handle), "{layout} has no rule");
        }
    }
}
