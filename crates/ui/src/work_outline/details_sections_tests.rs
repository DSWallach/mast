use std::cell::Cell;
use std::sync::Arc;

use gpui::AppContext;

use super::*;
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};

#[gpui::test]
fn a_closed_section_never_calls_its_body_and_an_open_one_does_once(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| crate::state::AppState::new());
    let details = cx.new(|cx| {
        let mut details = WorkItemDetails::new(state, gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), cx);
        details.set_data(Some(Arc::new(fixture_snapshot("space-1"))), Arc::default());
        details
    });
    let theme = Theme::default();
    details.update(cx, |details, cx| {
        let kind = details.detail_kind();
        let built = Cell::new(0_usize);
        let draw = |details: &mut WorkItemDetails, id: &'static str, forced_open: bool, cx: &mut gpui::Context<WorkItemDetails>| {
            details.section(id, "Section", Vec::new(), forced_open, &theme, cx, |_, _| {
                built.set(built.get() + 1);
                gpui::div().into_any_element()
            });
        };

        // "chats" opens by default.
        draw(details, "chats", false, cx);
        assert_eq!(built.get(), 1, "an open section builds its body once");

        details.sections.set(kind, "chats", false, None);
        draw(details, "chats", false, cx);
        assert_eq!(built.get(), 1, "a section the user closed does not call its body");

        draw(details, "chats", true, cx);
        assert_eq!(built.get(), 2, "a forced-open section builds its body whatever was stored");
        assert_eq!(details.sections.choice(kind, "chats"), Some(false), "and the stored choice is left alone");

        // "description" is closed by default.
        draw(details, "description", false, cx);
        assert_eq!(built.get(), 2, "a section closed by default does not call its body");
    });
}

#[gpui::test]
fn collapse_all_keeps_the_children_of_a_section_that_is_forced_open(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| crate::state::AppState::new());
    let details = cx.new(|cx| {
        let mut details = WorkItemDetails::new(state, gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), cx);
        details.set_data(Some(Arc::new(fixture_snapshot("space-1"))), Arc::default());
        details
    });
    let theme = Theme::default();
    details.update(cx, |details, cx| {
        let draw = |details: &mut WorkItemDetails, forced_open: bool, cx: &mut gpui::Context<WorkItemDetails>| {
            details.section("instructions", "Instructions", Vec::new(), forced_open, &theme, cx, |_, _| gpui::div().into_any_element());
        };
        let kind = details.detail_kind();
        details.sections.set(kind, "instructions", true, None);

        details.instructions_expanded.insert("one".into());
        draw(details, true, cx);
        details.set_all_sections(false, cx);
        assert!(!details.instructions_expanded.is_empty(), "a forced-open section keeps its expanded children");

        draw(details, false, cx);
        details.sections.set(kind, "instructions", true, None);
        details.set_all_sections(false, cx);
        assert!(details.instructions_expanded.is_empty(), "a section that closes folds its children");
    });
}

/// FU-D: the item page's glance rail sits beside the sections only while the
/// body fits it (`side_column_fits`); a narrow Item tab stacks the cards below
/// the sections instead of squeezing them, and Compact draws no rail at all.
#[gpui::test]
fn the_glance_rail_stacks_below_the_sections_on_a_narrow_page(cx: &mut gpui::TestAppContext) {
    use crate::ui_style::UiStyle;
    cx.update(|cx| {
        gpui_base::init(cx);
        cx.set_global(Theme::default().with_ui_style(UiStyle::MINIMAL));
    });
    let state = cx.new(|_| crate::state::AppState::new());
    let (details, vcx) = cx.add_window_view(move |_, cx| {
        let mut details = WorkItemDetails::new(state, gpui::WeakEntity::new_invalid(), "space-1".into(), LAUNCH.into(), cx);
        details.set_data(Some(Arc::new(fixture_snapshot("space-1"))), Arc::default());
        details.panel_surface = true;
        details
    });
    let draw = |vcx: &mut gpui::VisualTestContext| {
        for _ in 0..2 {
            vcx.update(|window, cx| window.draw(cx).clear());
            vcx.run_until_parked();
        }
        vcx.update(|window, cx| window.draw(cx).clear());
    };
    for style in [UiStyle::MINIMAL, UiStyle::COMPACT, UiStyle::GUIDED] {
        vcx.update(|_, cx| cx.set_global(Theme::default().with_ui_style(style)));
        for width in [320.0_f32, 700.0, 1400.0] {
            vcx.simulate_resize(gpui::size(gpui::px(width), gpui::px(4000.0)));
            details.update(vcx, |_, cx| cx.notify());
            draw(vcx);
            let beside = vcx.debug_bounds("page-side-column");
            let stacked = vcx.debug_bounds("page-side-stacked");
            let label = format!("{:?} at {width} px", style.layout);
            if !style.behavior.side_column {
                assert!(beside.is_none() && stacked.is_none(), "{label}: Compact draws no glance rail");
                assert!(vcx.debug_bounds("work-item-glance").is_none(), "{label}: no glance card");
                continue;
            }
            assert!(vcx.debug_bounds("work-item-glance").is_some(), "{label}: the glance card stays reachable");
            let body = details.read_with(vcx, |details, _| details.glance_width).expect("the probe measured the body");
            let fits = vcx.update(|_, cx| crate::components::side_column_fits(body, Theme::of(cx)));
            if width >= 1400.0 {
                assert!(fits, "{label}: a wide page fits the rail ({body} px body)");
                let rail = beside.unwrap_or_else(|| panic!("{label}: the rail sits beside the sections"));
                assert!(stacked.is_none(), "{label}: not stacked");
                assert!((f32::from(rail.size.width) - crate::components::SIDE_COLUMN_WIDTH).abs() < 0.5, "{label}: rail keeps its width");
            } else {
                assert!(!fits, "{label}: a narrow page does not fit the rail ({body} px body)");
                assert!(beside.is_none(), "{label}: no squeezed side column");
                let cards = stacked.unwrap_or_else(|| panic!("{label}: the cards stack below the sections"));
                assert!((f32::from(cards.size.width) - body).abs() < 1.0, "{label}: stacked cards take the body width");
                let glance = vcx.debug_bounds("work-item-glance").unwrap();
                let sections = vcx.debug_bounds("details-group-work").expect("the Work group is drawn");
                assert!(glance.origin.y >= sections.origin.y + sections.size.height, "{label}: the cards sit below the sections");
            }
        }
    }
}
