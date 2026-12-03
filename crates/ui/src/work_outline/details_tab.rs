//! The Details tab of the right pane (roles A4): the same item Details the
//! Overview shows, laid out as stacked section cards for a 420px pane. It
//! reuses every section renderer; only the frame, the order and the role
//! tree differ. Also the instruction draft the tab shares with the Overview
//! page through `AppState`.
use super::*;
use crate::state::instruction_drafts::{DraftSync, SharedInstructionDraft, plan_draft_sync};

/// Section order of the tab, for the tests and the doc: title and status,
/// coordination (roles), required actions, plan and artifacts, description,
/// instructions, children, references.
#[cfg(test)]
pub(crate) const TAB_SECTION_ORDER: [&str; 8] = [
    "title-status",
    "coordination",
    "required-actions",
    "artifacts",
    "description",
    "instructions",
    "children",
    "references",
];

impl WorkItemDetails {
    /// The tab's copy of the item Details.
    pub(crate) fn new_embedded(
        state: Entity<AppState>,
        shell: WeakEntity<Shell>,
        space_id: String,
        item_id: String,
        role_chat_id: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut details = Self::new(state, shell, space_id, item_id, cx);
        details.embedded = true;
        details.role_chat_id = Some(role_chat_id);
        details
    }

    /// Open an instruction editor holding `text` that differs from where it
    /// started (shell tests need a dirty draft).
    #[cfg(test)]
    pub(crate) fn start_dirty_instruction(&mut self, text: &str, cx: &mut Context<Self>) {
        self.instruction_draft = Some(InstructionDraft {
            instruction_id: None,
            original: String::new(),
            op: Default::default(),
        });
        self.set_instruction_text(text, cx);
        self.sync_shared_draft(cx);
    }

    pub(crate) fn is_embedded(&self) -> bool {
        self.embedded
    }

    /// Bring this surface level with the shared instruction draft: publish a
    /// new or edited local draft, adopt the other surface's, and follow an
    /// end (save, cancel, discard) on either side.
    pub(crate) fn sync_shared_draft(&mut self, cx: &mut Context<Self>) {
        if self.is_space_root() {
            return;
        }
        let local = self
            .instruction_draft
            .as_ref()
            .map(|_| self.instruction_input.read(cx).text().to_string());
        let shared = self.state.read(cx).instruction_draft(&self.space_id, &self.item_id).cloned();
        match plan_draft_sync(local.as_deref(), shared.as_ref(), self.draft_seen.as_deref()) {
            DraftSync::Nothing => {}
            DraftSync::Write => {
                let (Some(draft), Some(text)) = (self.instruction_draft.as_ref(), local) else {
                    return;
                };
                let shared = SharedInstructionDraft {
                    instruction_id: draft.instruction_id.clone(),
                    original: draft.original.clone(),
                    text: text.clone(),
                };
                let (space, item) = (self.space_id.clone(), self.item_id.clone());
                self.state.update(cx, |state, _| state.set_instruction_draft(&space, &item, shared));
                self.draft_seen = Some(text);
            }
            DraftSync::Adopt => {
                let Some(shared) = shared else { return };
                match self.instruction_draft.as_mut() {
                    Some(draft) => {
                        draft.instruction_id = shared.instruction_id.clone();
                        draft.original = shared.original.clone();
                    }
                    None => {
                        self.instruction_draft = Some(InstructionDraft {
                            instruction_id: shared.instruction_id.clone(),
                            original: shared.original.clone(),
                            op: Default::default(),
                        });
                        self.reveal_section("instructions", cx);
                    }
                }
                self.instruction_input.update(cx, |input, cx| input.set_text(shared.text.clone(), cx));
                self.draft_seen = Some(shared.text);
            }
            DraftSync::Clear => self.clear_shared_draft(cx),
            DraftSync::Drop => {
                self.instruction_draft = None;
                self.draft_seen = None;
            }
        }
    }

    /// The instruction draft ended on this side: end it for the other too.
    pub(super) fn clear_shared_draft(&mut self, cx: &mut Context<Self>) {
        let (space, item) = (self.space_id.clone(), self.item_id.clone());
        self.state.update(cx, |state, _| state.clear_instruction_draft(&space, &item));
        self.draft_seen = None;
    }

    /// The tab body: a header card with the role's accent strip, then the
    /// sections in the tab's order. No close button, breadcrumb or footer: the
    /// tab is sticky, and Archive stays on the Overview page.
    pub(super) fn render_details_tab(
        &mut self,
        frame: gpui::Stateful<gpui::Div>,
        item: &WorkItemView,
        snapshot: &Arc<WorkOutlineSnapshot>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let _ = window;
        let strip_key = header_strip_key(snapshot, item, self.role_chat_id.as_deref());
        let title = self.render_title(item, theme, cx);
        let chips = self.render_header_chips(item, snapshot, theme, cx);
        let actions = self.render_action_bar(item, snapshot, theme, cx);
        // The role type shows as an edge strip on the card, never a tint.
        let header = div()
            .id("details-tab-header")
            .debug_selector(|| "details-tab-header".into())
            .flex()
            .flex_row()
            .gap(px(8.0))
            .child(
                div()
                    .flex_none()
                    .w(px(3.0))
                    
                    .bg(strip_key.map_or(theme.border, |key| theme.role_strip(key))),
            )
            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(8.0)).child(title).child(chips).child(actions));
        let tree = self.render_role_tree(snapshot, theme, cx);
        let manager = self.render_manager_section(snapshot, theme, cx);
        let coordination = section_group("details-tab-coordination", "Coordination", vec![manager, tree], theme);
        let sections = vec![
            self.render_required_actions_section(snapshot, theme, cx),
            self.render_artifacts_section(item, snapshot, theme, cx),
            self.render_description_section(item, snapshot, theme, cx),
            self.render_instructions_section(Some(item), snapshot, theme, cx),
            self.render_effective_section(item, snapshot, theme, cx),
            self.render_items_section(item, snapshot, theme, cx),
            self.render_references_section(item, snapshot, theme, cx),
        ];
        let error = self.error.clone();
        frame.child(
            crate::components::outline_details_body(theme)
                .child(header)
                .children(coordination)
                .children(sections.into_iter().flatten())
                .when_some(error, |el, error| {
                    el.child(
                        crate::components::outline_detail_text(error, 11.0, theme.warning, theme)
                            .debug_selector(|| "work-item-details-error".into()),
                    )
                }),
        )
    }
}

#[cfg(test)]
#[path = "details_tab_tests.rs"]
mod tests;

/// The Role colours entry of the tab's header strip: the role the tab's chat
/// holds on the item, else the role held on the item (a project's Manager or
/// Coordinator, or an item's Lead or Coordinator), so the strip matches that
/// role's row in the Outline.
pub(crate) fn header_strip_key(
    snapshot: &WorkOutlineSnapshot,
    item: &WorkItemView,
    chat_id: Option<&str>,
) -> Option<mast_theme::RoleColorKey> {
    let on_item = || snapshot.standing_roles.iter().filter(|role| role.scope_item_id == item.id);
    let held = chat_id.and_then(|chat| on_item().find(|role| role.current_chat_id.as_deref() == Some(chat)));
    held.into_iter()
        .chain(on_item())
        .find_map(|role| super::model::RoleRowKind::for_role(role.role, item.is_project))
        .map(super::model::RoleRowKind::color_key)
}
