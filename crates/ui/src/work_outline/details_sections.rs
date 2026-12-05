//! The shared wrapper every item-details section renders through: it resolves
//! the section's open state (forced open, the user's stored choice, or the
//! default), builds the body only while open, and persists a toggle.
use gpui::{AnyElement, Context, IntoElement};

use super::WorkItemDetails;
use crate::components::SummaryChip;
use crate::theme::Theme;
use crate::work_outline::section_state::DetailKind;

/// A group label and its sections, or nothing when the group has none.
pub(in crate::work_outline) fn section_group(
    selector: &'static str,
    label: &'static str,
    sections: Vec<Option<AnyElement>>,
    theme: &Theme,
) -> Vec<AnyElement> {
    let mut group: Vec<AnyElement> = sections.into_iter().flatten().collect();
    if !group.is_empty() {
        group.insert(0, crate::components::detail_group_label(selector, label, theme).into_any_element());
    }
    group
}

/// A [`section_group`] with the Guided explainer under its label.
pub(in crate::work_outline) fn explained_group(
    selector: &'static str,
    label: &'static str,
    explainer: &'static crate::guided_help::Explainer,
    sections: Vec<Option<AnyElement>>,
    theme: &Theme,
    cx: &gpui::App,
) -> Vec<AnyElement> {
    let mut group = section_group(selector, label, sections, theme);
    if !group.is_empty()
        && let Some(explainer) = crate::components::explainer(explainer, theme, cx)
    {
        group.insert(1, explainer);
    }
    group
}

/// The first element of a section renderer's result, whether it returns one
/// element or an optional one, for building a [`section_group`].
pub(in crate::work_outline) fn one<T: IntoElement>(rendered: impl IntoIterator<Item = T>) -> Option<AnyElement> {
    rendered.into_iter().next().map(IntoElement::into_any_element)
}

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
        let side_column = cx.try_global::<crate::theme::Theme>().is_none_or(|theme| theme.ui_style.behavior.side_column);
        self.sections.is_open_in_layout(kind, id, forced_open, side_column)
    }

    /// Open a section for this session only (not stored).
    pub(super) fn reveal_section(&mut self, id: &str, cx: &Context<Self>) {
        // The Details tab keeps its own per-item keys.
        if self.embedded {
            return self.reveal_tab_section(id, cx);
        }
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
        if open {
            self.collapse_nested(id, cx);
        }
        cx.notify();
    }

    /// Expand all (`true`) or Collapse all (`false`) for this kind of page.
    pub(super) fn set_all_sections(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.embedded {
            return self.set_all_tab_sections(open, cx);
        }
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        let kind = self.detail_kind();
        let side_column = cx.try_global::<crate::theme::Theme>().is_none_or(|theme| theme.ui_style.behavior.side_column);
        let was_open: Vec<&'static str> = if open {
            Vec::new()
        } else {
            crate::work_outline::section_state::registry(kind)
                .iter()
                .map(|spec| spec.id)
                .filter(|id| self.sections.is_open_in_layout(kind, id, false, side_column) && !self.forced_sections.contains(id))
                .collect()
        };
        self.sections.set_all(kind, open, dir.as_deref());
        for id in was_open {
            self.collapse_nested(id, cx);
        }
        cx.notify();
    }

    /// Fold the expanders inside a section back to collapsed once the section
    /// closes, so reopening it shows its children collapsed.
    pub(super) fn collapse_nested(&mut self, id: &str, cx: &mut Context<Self>) {
        match id {
            "required-actions" | "directives" => {
                self.required_actions.update(cx, |list, cx| list.collapse_nested(cx));
            }
            "templates" => self.templates.expanded.clear(),
            "friction" => self.friction.collapse(),
            "instructions" => self.instructions_expanded.clear(),
            "models" => self.models.collapse(),
            _ => {}
        }
    }

    /// Track a section's forcing rule across renders: when it ends and the
    /// section closes without a toggle, its children fold too.
    pub(super) fn note_forced_open(&mut self, id: &'static str, forced_open: bool, open: bool, cx: &mut Context<Self>) {
        // A forcing rule recorded on another page says nothing about this one.
        let page = (self.detail_kind(), self.item_id.clone());
        if self.forced_page.as_ref() != Some(&page) {
            self.forced_sections.clear();
            self.forced_page = Some(page);
        }
        if forced_open {
            self.forced_sections.insert(id);
        } else if self.forced_sections.remove(id) && !open {
            self.collapse_nested(id, cx);
        }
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
        // The right-pane Details tab draws its sections as an accordion.
        if self.embedded {
            return self.accordion_section(id, title, summary, forced_open, theme, cx, body);
        }
        let open = self.section_open(id, forced_open, cx);
        self.note_forced_open(id, forced_open, open, cx);
        let built = open.then(|| body(self, cx));
        let focus = self.section_focus.entry(id).or_insert_with(|| cx.focus_handle()).clone();
        let on_key_down = cx.listener(move |this, _: &gpui::KeyDownEvent, _, cx| {
            if !forced_open {
                this.toggle_section(id, cx);
            }
        });
        crate::components::detail_section_keyed(
            id,
            None,
            title,
            summary,
            open,
            cx.listener(move |this, _, _, cx| {
                if !forced_open {
                    this.toggle_section(id, cx);
                }
            }),
            Some(crate::components::SectionKeyboard {
                focus,
                on_key_down: Box::new(move |event, window, cx| on_key_down(event, window, cx)),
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
