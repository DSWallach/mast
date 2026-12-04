use super::parse_bold;
use crate::guided_help::{Explainer, LearnStrip};
use crate::ui_style::{UiLayout, UiStyle};
use gpui::{div, prelude::*, Context, Render, Window};

static TEST_EXPLAINER: Explainer = Explainer {
    id: "test",
    dismiss_key: "explainer-test",
    text: "A **term** and more.",
};
static TEST_STRIP: LearnStrip = LearnStrip {
    page: "test",
    dismiss_key: "learn-test",
    what: "What **it** is.",
    how: "How it works.",
    usage: "How to use **it**.",
};

#[test]
fn bold_markers_become_ranges() {
    let (plain, ranges) = parse_bold("A **term** and **another** one");
    assert_eq!(plain, "A term and another one");
    assert_eq!(ranges, [2..6, 11..18]);
    assert_eq!(&plain[ranges[1].clone()], "another");
    let (plain, ranges) = parse_bold("No markers");
    assert_eq!(plain, "No markers");
    assert!(ranges.is_empty());
    // Multi-byte text keeps byte ranges on character boundaries.
    let (plain, ranges) = parse_bold("**⌘K** searches");
    assert_eq!(&plain[ranges[0].clone()], "⌘K");
}

struct Host;

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let theme = crate::theme::Theme::default().with_ui_style(UiStyle::GUIDED);
        div()
            .children(crate::components::explainer(&TEST_EXPLAINER, &theme, cx))
            .children(crate::components::learn_strip(&TEST_STRIP, &theme, cx))
    }
}

fn draw(vcx: &mut gpui::VisualTestContext) {
    vcx.run_until_parked();
    vcx.update(|window, cx| window.draw(cx).clear());
}

#[gpui::test]
fn explainers_and_strips_render_only_in_guided(cx: &mut gpui::TestAppContext) {
    struct Layouts;
    impl Render for Layouts {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
            static EXPLAINERS: [Explainer; 3] = [
                Explainer {
                    id: "minimal",
                    dismiss_key: "explainer-minimal",
                    text: "x",
                },
                Explainer {
                    id: "compact",
                    dismiss_key: "explainer-compact",
                    text: "x",
                },
                Explainer {
                    id: "guided",
                    dismiss_key: "explainer-guided",
                    text: "x",
                },
            ];
            static STRIPS: [LearnStrip; 3] = [
                LearnStrip {
                    page: "minimal",
                    dismiss_key: "learn-minimal",
                    what: "a",
                    how: "b",
                    usage: "c",
                },
                LearnStrip {
                    page: "compact",
                    dismiss_key: "learn-compact",
                    what: "a",
                    how: "b",
                    usage: "c",
                },
                LearnStrip {
                    page: "guided",
                    dismiss_key: "learn-guided",
                    what: "a",
                    how: "b",
                    usage: "c",
                },
            ];
            div().children(
                [UiStyle::MINIMAL, UiStyle::COMPACT, UiStyle::GUIDED].map(|style| {
                    let theme = crate::theme::Theme::default().with_ui_style(style);
                    let index = match style.layout {
                        UiLayout::Minimal => 0,
                        UiLayout::Compact => 1,
                        UiLayout::Guided => 2,
                    };
                    div()
                        .children(crate::components::explainer(&EXPLAINERS[index], &theme, cx))
                        .children(crate::components::learn_strip(&STRIPS[index], &theme, cx))
                }),
            )
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let (_, vcx) = cx.add_window_view(|_, _| Layouts);
    vcx.update(|_, cx| crate::settings::init(Default::default(), directory.path(), cx));
    draw(vcx);
    for layout in ["minimal", "compact"] {
        let (explainer, strip) = (
            format!("explainer-{layout}"),
            format!("learn-strip-{layout}"),
        );
        assert!(vcx.debug_bounds(&explainer).is_none(), "{layout}");
        assert!(vcx.debug_bounds(&strip).is_none(), "{layout}");
    }
    assert!(vcx.debug_bounds("explainer-guided").is_some());
    assert!(vcx.debug_bounds("learn-strip-guided").is_some());
}

#[gpui::test]
fn dismissing_hides_each_and_show_help_cards_again_restores_them(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let (_, vcx) = cx.add_window_view(|_, _| Host);
    vcx.update(|_, cx| crate::settings::init(Default::default(), directory.path(), cx));
    draw(vcx);

    let dismiss = vcx.debug_bounds("dismiss-explainer-test").unwrap();
    vcx.simulate_click(dismiss.center(), gpui::Modifiers::default());
    draw(vcx);
    assert!(vcx.debug_bounds("explainer-test").is_none());
    // Dismissing the explainer leaves the strip alone.
    assert!(vcx.debug_bounds("learn-strip-test").is_some());

    let dismiss = vcx.debug_bounds("dismiss-learn-test").unwrap();
    vcx.simulate_click(dismiss.center(), gpui::Modifiers::default());
    draw(vcx);
    assert!(vcx.debug_bounds("learn-strip-test").is_none());
    assert_eq!(
        crate::settings::UiSettings::load(directory.path()).dismissed_help_cards,
        ["explainer-test", "learn-test"]
    );

    vcx.update(|_, cx| assert!(crate::ui_style::show_help_cards_again(cx)));
    draw(vcx);
    assert!(vcx.debug_bounds("explainer-test").is_some());
    assert!(vcx.debug_bounds("learn-strip-test").is_some());
}
