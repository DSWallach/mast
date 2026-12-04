use gpui::{px, AppContext as _, TestAppContext, VisualTestContext};

use super::*;
use crate::theme::Theme;

fn page(cx: &mut TestAppContext, reply: BriefingEditionReply) -> (Entity<BriefingPage>, &mut VisualTestContext) {
    cx.update(|cx| cx.set_global(Theme::default()));
    let state = cx.new(|_| AppState::new());
    let (page, cx) = cx.add_window_view(|_, cx| BriefingPage::fixture(state.clone(), reply, cx));
    cx.simulate_resize(gpui::size(px(1000.0), px(2400.0)));
    cx.run_until_parked();
    (page, cx)
}

#[gpui::test]
fn the_whole_quiet_row_toggles_by_click_and_by_key(cx: &mut TestAppContext) {
    let (page, cx) = page(cx, fixtures::space());
    let open = |cx: &mut VisualTestContext| page.read_with(cx, |p, _| p.quiet_open);
    assert!(!open(cx));

    // A click anywhere on the row, not only the caret.
    let bounds = cx.debug_bounds("briefing-quiet").expect("the Quiet row is drawn");
    let near_the_end = gpui::point(bounds.right() - px(20.0), bounds.top() + px(10.0));
    cx.simulate_click(near_the_end, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(open(cx));

    // Focused, Enter and Space toggle it too.
    cx.update(|window, cx| page.read(cx).quiet_focus.clone().focus(window, cx));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(!open(cx));
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    assert!(open(cx));
}

#[gpui::test]
fn a_lookalike_link_asks_and_cant_be_trusted(cx: &mut TestAppContext) {
    let (page, cx) = page(cx, fixtures::space());
    page.update(cx, |p, cx| p.activate_link("https://github.com@evil.test/login", "github.com login", cx));
    cx.run_until_parked();
    let confirm = page.read_with(cx, |p, _| p.confirm.clone()).expect("it asks first");
    assert_eq!(confirm.host, "evil.test");
    assert!(!confirm.can_trust);
    assert!(cx.debug_bounds("briefing-link-confirm").is_some());
    // "Don't ask again" is ignored for a host that can't be trusted.
    page.update(cx, |p, cx| p.confirm_open(true, cx));
    assert!(page.read_with(cx, |p, _| p.confirm.is_none() && p.trusted_hosts.is_empty()));
}

#[gpui::test]
fn trusting_a_host_skips_the_question_next_time(cx: &mut TestAppContext) {
    let (page, cx) = page(cx, fixtures::space());
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = events.clone();
    cx.update(|_, cx| {
        cx.subscribe(&page, move |_, event: &BriefingPageEvent, _| seen.borrow_mut().push(event.clone())).detach();
    });
    let url = "https://ci.internal.example/build/42";
    page.update(cx, |p, cx| p.activate_link(url, "build 42", cx));
    let confirm = page.read_with(cx, |p, _| p.confirm.clone()).expect("an unknown host asks");
    assert!(confirm.can_trust);
    page.update(cx, |p, cx| p.confirm_open(true, cx));
    cx.run_until_parked();
    assert_eq!(*events.borrow(), [BriefingPageEvent::TrustHost("ci.internal.example".into())]);
    page.update(cx, |p, cx| p.activate_link(url, "build 42", cx));
    assert!(page.read_with(cx, |p, _| p.confirm.is_none()), "a trusted host opens straight away");
}

#[gpui::test]
fn a_mast_artifact_link_opens_in_mast_and_a_bad_scheme_is_blocked(cx: &mut TestAppContext) {
    let (page, cx) = page(cx, fixtures::space());
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = events.clone();
    cx.update(|_, cx| {
        cx.subscribe(&page, move |_, event: &BriefingPageEvent, _| seen.borrow_mut().push(event.clone())).detach();
    });
    page.update(cx, |p, cx| p.activate_link("mast-artifact:abc", "report", cx));
    page.update(cx, |p, cx| p.activate_link("javascript:alert(1)", "x", cx));
    cx.run_until_parked();
    assert_eq!(*events.borrow(), [BriefingPageEvent::OpenArtifact("mast-artifact:abc".into())]);
    assert!(page.read_with(cx, |p, _| p.toast.is_some() && p.confirm.is_none()));
}

#[gpui::test]
fn the_feed_cap_gap_row_draws_when_the_section_opens(cx: &mut TestAppContext) {
    let (page, cx) = page(cx, fixtures::space());
    let (key, task_id) = page.read_with(cx, |p, cx| {
        let view = p.view_model(cx).unwrap();
        let section = view.sections.iter().find(|s| s.name == "Overnight watchdog").unwrap();
        (section.key.clone(), section.task.task_id.clone())
    });
    let gap = format!("briefing-gap-{}", super::view::selector_key(&key)).leak();
    assert!(cx.debug_bounds(gap).is_none(), "closed sections hide their runs");
    page.update(cx, |p, cx| p.toggle_section(&key, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds(gap).is_some());
}

#[gpui::test]
fn holding_enter_on_the_quiet_row_toggles_once(cx: &mut TestAppContext) {
    let (page, cx) = page(cx, fixtures::space());
    cx.update(|window, cx| page.read(cx).quiet_focus.clone().focus(window, cx));
    cx.run_until_parked();
    let press = |held: bool, cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse("enter").unwrap(),
                    is_held: held,
                    prefer_character_input: false,
                }),
                cx,
            );
        });
        cx.run_until_parked();
    };
    press(false, cx);
    press(true, cx);
    press(true, cx);
    assert!(page.read_with(cx, |p, _| p.quiet_open), "key repeat is ignored");
}

#[gpui::test]
fn a_digest_body_renders_as_markdown_and_its_links_are_checked(cx: &mut TestAppContext) {
    let (page, cx) = page(cx, fixtures::space());
    let (key, task_id, body) = page.read_with(cx, |p, cx| {
        let view = p.view_model(cx).unwrap();
        let section = view.sections.iter().find(|s| s.name == "Build-queue nudger").unwrap();
        (section.key.clone(), section.task.task_id.clone(), section.body.clone().unwrap())
    });
    assert!(body.contains("<b>") && body.contains("<code>") && body.contains("](https://"), "the fixture carries markup");

    // The allowlisted tags format like their Markdown twins, and the link is
    // a real link, not literal brackets.
    let tree = crate::markdown::parser::parse_report(&body);
    let crate::markdown::parser::Block::Paragraph { runs } = &tree.blocks[0].block else {
        panic!("one paragraph: {tree:?}");
    };
    let styled = |text: &str| runs.iter().find(|r| r.text == text).map(|r| r.style.clone());
    assert!(styled("b").is_some_and(|s| s.bold) && styled("both").is_some_and(|s| s.bold), "{runs:?}");
    assert!(styled("d").is_some_and(|s| s.code) && styled("cargo nextest").is_some_and(|s| s.code), "{runs:?}");
    assert!(runs.iter().all(|r| !r.text.contains('<')), "no tag is left as text: {runs:?}");
    assert!(runs.iter().any(|r| r.style.link.as_deref() == Some("https://ci.internal.example/queue")));

    let selector = format!("briefing-body-{}", super::view::selector_key(&key)).leak();
    assert!(cx.debug_bounds(selector).is_none());
    page.update(cx, |p, cx| p.toggle_section(&key, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds(selector).is_some(), "the body draws through the Markdown renderer");

    // A body link click goes through the page's link check: an unknown host asks first.
    cx.update(|window, cx| {
        let ui = page.update(cx, |p, cx| p.body_link_ui(cx));
        let target = crate::markdown::render::LinkTarget::new("the queue", "https://ci.internal.example/queue");
        crate::markdown::render::activate_link(target, crate::markdown::render::LinkAction::Primary, Some(&ui), window, cx);
    });
    cx.run_until_parked();
    let confirm = page.read_with(cx, |p, _| p.confirm.clone()).expect("an unknown host asks before opening");
    assert_eq!(confirm.host, "ci.internal.example");
}
