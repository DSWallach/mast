//! The shared wrapper every item-details section renders through: it resolves
//! the section's open state (forced open, the user's stored choice, or the
//! default), builds the body only while open, and persists a toggle.
use gpui::{AnyElement, Context, IntoElement};

use super::WorkItemDetails;
use crate::components::SummaryChip;
use crate::theme::Theme;
use crate::work_outline::section_state::DetailKind;

impl WorkItemDetails {
    /// The kind of page this panel shows, which keys the stored open state.
    pub(super) fn detail_kind(&self) -> DetailKind {
        DetailKind::of(self.is_space_root(), self.item().is_some_and(|item| item.is_project))
    }

    /// Whether the section is open. `forced_open` is the rule that keeps a
    /// section open while a draft or a request needs it; it never writes the
    /// preference.
    pub(super) fn section_open(&mut self, id: &str, forced_open: bool, cx: &Context<Self>) -> bool {
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        let kind = self.detail_kind();
        self.sections.is_open(kind, id, forced_open)
    }

    /// Open a section for this session only (not stored).
    pub(super) fn reveal_section(&mut self, id: &str, cx: &Context<Self>) {
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        let kind = self.detail_kind();
        self.sections.reveal(kind, id);
    }

    fn toggle_section(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let open = self.section_open(id, false, cx);
        let dir = self.state.read(cx).data_dir.clone();
        let kind = self.detail_kind();
        self.sections.set(kind, id, !open, dir.as_deref());
        cx.notify();
    }

    /// Expand all (`true`) or Collapse all (`false`) for this kind of page.
    pub(super) fn set_all_sections(&mut self, open: bool, cx: &mut Context<Self>) {
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        let kind = self.detail_kind();
        self.sections.set_all(kind, open, dir.as_deref());
        cx.notify();
    }

    /// One section: header with `summary` chips, and the body built only while
    /// open. `body` receives `self` so it can use the usual render helpers.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn section(
        &mut self,
        id: &'static str,
        title: &'static str,
        summary: Vec<SummaryChip>,
        forced_open: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        body: impl FnOnce(&mut Self, &mut Context<Self>) -> AnyElement,
    ) -> AnyElement {
        let open = self.section_open(id, forced_open, cx);
        let built = open.then(|| body(self, cx));
        crate::components::detail_section(
            id,
            title,
            summary,
            open,
            cx.listener(move |this, _, _, cx| {
                if !forced_open {
                    this.toggle_section(id, cx);
                }
            }),
            move || built.unwrap_or_else(|| gpui::div().into_any_element()),
            theme,
        )
        .into_any_element()
    }
}

#[cfg(test)]
#[path = "details_sections_tests.rs"]
mod tests;
