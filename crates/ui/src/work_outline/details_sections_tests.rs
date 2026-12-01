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
