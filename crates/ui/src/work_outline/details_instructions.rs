//! Work Item Details → **Instructions** (local list, add/edit with explicit
//! Save/Cancel, reorder, remove (archive), provenance badge with the Chat excerpt on
//! demand, the inheritance toggle) and **Effective instructions** (ordered
//! entries with source, local/inherited markers, the precedence rule, and
//! budget usage). Also the Space-root variant of the details surface.
//!
//! Persistence policy (acceptance 28): an instruction is written only by
//! Save (button or Enter); Cancel discards the draft; blur never saves;
//! closing the surface, switching items, opening a Chat, or Escape with an
//! unsaved draft goes through `confirm_discard` ("Keep Editing / Discard").
//! Edits and archives that change an assigned Chat's effective instructions,
//! and the inheritance toggle, go through the drift confirmation first.
use super::*;

/// Instructions longer than this many lines are clipped until "Show more".
pub(crate) const COLLAPSED_LINES: usize = 4;
/// Line height (rems) of the instruction text; the clip is an exact multiple.
const LINE_HEIGHT_REMS: f32 = 16.0;
/// Rough characters per wrapped line in the details panel, used to decide
/// whether an instruction would exceed [`COLLAPSED_LINES`].
const CHARS_PER_LINE: usize = 56;

/// Whether `text` probably wraps past [`COLLAPSED_LINES`]: explicit lines plus
/// an estimate of soft wrapping. Short instructions get no toggle.
pub(crate) fn needs_collapse(text: &str) -> bool {
    let lines: usize = text
        .lines()
        .map(|line| line.chars().count().div_ceil(CHARS_PER_LINE).max(1))
        .sum();
    lines > COLLAPSED_LINES
}

use mast_proto::{
    ArchiveWorkItemInstructionParams, CreateWorkItemInstructionParams, InstructionPlacement,
    InstructionScope, MoveWorkItemInstructionParams, UpdateWorkItemInstructionParams,
    WorkItemInstructionView, WorkOutlineError,
};

use crate::work_outline::actions::{OperationSlot, instruction_error_text};
use crate::work_outline::command::WorkOutlineDriftRequest;
use crate::work_outline::instructions::{self, OutlineChange};

/// The one open instruction editor.
#[derive(Debug, Clone)]
pub(crate) struct InstructionDraft {
    /// `None` = a new instruction (appended last).
    pub instruction_id: Option<String>,
    /// Text when the draft opened (dirty = the input differs).
    pub original: String,
    /// Reused across retries of the same text.
    pub op: OperationSlot,
}

impl WorkItemDetails {
    /// The scope this surface edits: the item, or `None` for the Space root.
    fn scope_item(&self) -> Option<&str> {
        (!self.is_space_root()).then_some(self.item_id.as_str())
    }

    fn local_instructions(&self) -> Vec<WorkItemInstructionView> {
        self.snapshot
            .as_ref()
            .map(|snapshot| {
                instructions::live_instructions(snapshot, self.scope_item())
                    .into_iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// An instruction draft whose text differs from where it started.
    pub(crate) fn instruction_draft_dirty(&self, cx: &gpui::App) -> bool {
        self.instruction_draft.as_ref().is_some_and(|draft| {
            self.instruction_input.read(cx).text().trim() != draft.original.trim()
        })
    }

    /// Open the editor for `instruction_id` (or a new instruction). A dirty
    /// draft elsewhere is never replaced silently.
    pub(crate) fn begin_instruction_draft(
        &mut self,
        instruction_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.instruction_draft_dirty(cx) {
            self.instructions_error = Some("Save or cancel the open instruction first".into());
            cx.notify();
            return;
        }
        let original = instruction_id
            .as_deref()
            .and_then(|id| {
                self.local_instructions()
                    .into_iter()
                    .find(|instruction| instruction.id == id)
            })
            .map(|instruction| instruction.text)
            .unwrap_or_default();
        self.reveal_section("instructions", cx);
        self.instructions_error = None;
        self.instruction_draft = Some(InstructionDraft {
            instruction_id,
            original: original.clone(),
            op: OperationSlot::default(),
        });
        self.instruction_input
            .update(cx, |input, cx| input.set_text(original, cx));
        let handle = self.instruction_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Tests drive drafts through this.
    #[cfg(test)]
    pub(crate) fn set_instruction_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.instruction_input
            .update(cx, |input, cx| input.set_text(text, cx));
    }

    /// Cancel: discard the draft (an explicit action; no confirmation).
    pub(crate) fn cancel_instruction(&mut self, cx: &mut Context<Self>) {
        self.instruction_draft = None;
        self.clear_shared_draft(cx);
        self.instructions_error = None;
        cx.notify();
    }

    fn run_instruction(
        &mut self,
        key: impl Into<String>,
        task: super::super::actions::ActionTask,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self) + 'static,
    ) {
        self.run_instruction_logged(key, task, None, cx, on_ok);
    }

    /// [`Self::run_instruction`] that records `change` in the action log once
    /// the engine acknowledges the request.
    fn run_instruction_logged(
        &mut self,
        key: impl Into<String>,
        task: super::super::actions::ActionTask,
        change: Option<super::super::action_log::Draft>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self) + 'static,
    ) {
        let key = key.into();
        if !self.in_flight.insert(key.clone()) {
            return;
        }
        self.instructions_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result: Result<_, WorkOutlineError> = task.await;
            this.update(cx, |this, cx| {
                this.in_flight.remove(&key);
                match result {
                    Ok(_) => {
                        if let Some(change) = change {
                            let space_id = this.space_id.clone();
                            this.state
                                .update(cx, |state, _| state.action_log.record(&space_id, change));
                        }
                        on_ok(this)
                    }
                    Err(error) => this.instructions_error = Some(instruction_error_text(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Run `then` now when `change` alters no assigned Chat's effective
    /// instructions; otherwise only after the Shell's drift confirmation.
    pub(crate) fn with_drift_confirm(
        &mut self,
        change: OutlineChange,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let impact = self
            .snapshot
            .as_ref()
            .map(|snapshot| instructions::drift_impact(snapshot, &change))
            .unwrap_or_default();
        if !impact.needs_confirmation() {
            then(self, cx);
            return;
        }
        let weak = cx.entity().downgrade();
        let request = WorkOutlineDriftRequest {
            title: change.title().into(),
            confirm_label: change.confirm_label().into(),
            impact,
            on_decision: Box::new(move |confirmed, _window, cx| {
                if confirmed {
                    weak.update(cx, |this, cx| then(this, cx)).ok();
                }
            }),
        };
        if let Some(shell) = self.shell.upgrade() {
            shell.update(cx, |shell, cx| {
                shell.open_work_outline_drift_confirm(request, cx)
            });
            return;
        }
        #[cfg(test)]
        {
            self.captured_drift = Some(request);
        }
        #[cfg(not(test))]
        {
            drop(request);
            self.instructions_error = Some("This change needs the app window to confirm".into());
            cx.notify();
        }
    }

    /// Save the open draft (explicit). Unchanged text just closes it.
    pub(crate) fn save_instruction(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.instruction_draft.clone() else {
            return;
        };
        let text = self.instruction_input.read(cx).text().trim().to_owned();
        if text.is_empty() {
            self.instructions_error = Some("Enter the instruction text".into());
            cx.notify();
            return;
        }
        let max = mast_proto::limits::MAX_INSTRUCTION_TEXT_CHARS;
        let chars = text.chars().count();
        if chars > max {
            self.instructions_error = Some(format!(
                "This instruction is {chars} characters; the limit is {max}"
            ));
            cx.notify();
            return;
        }
        match draft.instruction_id {
            Some(id) if text == draft.original.trim() => {
                let _ = id;
                self.cancel_instruction(cx);
            }
            Some(id) => {
                let change = OutlineChange::EditInstruction {
                    instruction_id: id.clone(),
                    text: text.clone(),
                };
                self.with_drift_confirm(change, cx, move |this, cx| {
                    this.send_instruction_update(id, text, cx)
                });
            }
            None => self.send_instruction_create(text, cx),
        }
    }

    fn draft_operation_id(&mut self, inputs: &str) -> String {
        match self.instruction_draft.as_mut() {
            Some(draft) => draft.op.id_for(inputs),
            None => super::super::actions::new_operation_id(),
        }
    }

    fn send_instruction_update(&mut self, id: String, text: String, cx: &mut Context<Self>) {
        let operation_id = self.draft_operation_id(&text);
        let change = self.snapshot.as_deref().and_then(|snapshot| {
            super::super::action_log::instruction_edit_entry(snapshot, &id, &text, None)
        });
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .update_instruction(UpdateWorkItemInstructionParams {
                instruction_id: id,
                text,
                operation_id,
            });
        self.run_instruction_logged("instruction:save", task, change, cx, |this| {
            this.instruction_draft = None
        });
    }

    fn send_instruction_create(&mut self, text: String, cx: &mut Context<Self>) {
        let operation_id = self.draft_operation_id(&text);
        let scope = match self.scope_item() {
            Some(id) => InstructionScope::WorkItem {
                work_item_id: id.to_owned(),
            },
            None => InstructionScope::SpaceRoot,
        };
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .create_instruction(CreateWorkItemInstructionParams {
                space_id: self.space_id.clone(),
                scope,
                text,
                placement: None,
                source: None,
                operation_id,
            });
        self.run_instruction("instruction:save", task, cx, |this| {
            this.instruction_draft = None
        });
    }

    /// Remove = archive the instruction (drift-confirmed when it changes an
    /// assigned Chat).
    pub(crate) fn archive_instruction(&mut self, id: String, cx: &mut Context<Self>) {
        let change = OutlineChange::ArchiveInstruction {
            instruction_id: id.clone(),
        };
        self.with_drift_confirm(change, cx, move |this, cx| {
            let task = this
                .state
                .read(cx)
                .work_outline_actions()
                .archive_instruction(ArchiveWorkItemInstructionParams {
                    instruction_id: id.clone(),
                    operation_id: super::super::actions::new_operation_id(),
                });
            this.run_instruction(format!("instruction:{id}"), task, cx, |_| {});
        });
    }

    /// Move one step up or down within the scope.
    pub(crate) fn move_instruction(&mut self, id: String, up: bool, cx: &mut Context<Self>) {
        let list = self.local_instructions();
        let Some(ix) = list.iter().position(|instruction| instruction.id == id) else {
            return;
        };
        let placement = if up {
            let Some(previous) = ix.checked_sub(1).and_then(|p| list.get(p)) else {
                return;
            };
            InstructionPlacement::Before {
                sibling_instruction_id: previous.id.clone(),
            }
        } else {
            let Some(next) = list.get(ix + 1) else {
                return;
            };
            InstructionPlacement::After {
                sibling_instruction_id: next.id.clone(),
            }
        };
        let change = self.snapshot.as_deref().and_then(|snapshot| {
            let scope: Vec<String> = list.iter().map(|i| i.id.clone()).collect();
            super::super::action_log::instruction_move_entry(
                snapshot,
                &scope,
                &id,
                placement.clone(),
                None,
            )
        });
        let task = self.state.read(cx).work_outline_actions().move_instruction(
            MoveWorkItemInstructionParams {
                instruction_id: id.clone(),
                placement,
                operation_id: super::super::actions::new_operation_id(),
            },
        );
        self.run_instruction_logged(format!("instruction:{id}"), task, change, cx, |_| {});
    }

    /// "Inherit parent instructions" (drift-confirmed).
    pub(crate) fn set_inheritance(&mut self, inherit: bool, cx: &mut Context<Self>) {
        if self
            .item()
            .is_none_or(|item| item.inherit_parent_instructions == inherit)
        {
            return;
        }
        let change = OutlineChange::SetInheritance {
            work_item_id: self.item_id.clone(),
            inherit,
        };
        self.with_drift_confirm(change, cx, move |this, cx| {
            this.update_item(
                "inherit",
                WorkItemChanges {
                    inherit_parent_instructions: Some(inherit),
                    ..Default::default()
                },
                cx,
                |_| {},
            );
        });
    }

    /// Expand Instructions (the Outline menu's "Space instructions").
    pub(crate) fn open_instructions(&mut self, cx: &mut Context<Self>) {
        self.reveal_section("instructions", cx);
        cx.notify();
    }

    /// Expand Effective Instructions (palette "Open Effective Instructions",
    /// and later the pre-launch check of Milestone 3).
    pub(crate) fn open_effective(&mut self, cx: &mut Context<Self>) {
        self.reveal_section("effective", cx);
        cx.notify();
    }

    // ----------------------------------------------------------------------
    // Rendering
    // ----------------------------------------------------------------------

    fn draft_editor(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let saving = self.in_flight.contains("instruction:save");
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(Self::editor_frame(
                &self.instruction_input,
                &self.instruction_skills,
                "work-item-instruction-editor",
                theme,
            ))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .child(
                        crate::work_outline::hints::details_button(
                            "work-item-instruction-save",
                            if saving { "Saving\u{2026}" } else { "Save" },
                            theme,
                        )
                        .debug_selector(|| "work-item-instruction-save".into())
                        .on_click(cx.listener(|this, _, _, cx| this.save_instruction(cx))),
                    )
                    .child(
                        crate::work_outline::hints::details_button("work-item-instruction-cancel", "Cancel", theme)
                            .debug_selector(|| "work-item-instruction-cancel".into())
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_instruction(cx))),
                    ),
            )
    }

    pub(super) fn render_instructions_section(
        &mut self,
        item: Option<&WorkItemView>,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let list = instructions::live_instructions(snapshot, self.scope_item());
        let list: Vec<WorkItemInstructionView> = list.into_iter().cloned().collect();
        let inherited = item.map_or(0, |item| {
            snapshot.effective_instructions(&item.id).entries.iter().filter(|entry| entry.inherited).count()
        });
        let summary = super::super::section_summaries::instructions_summary(list.len(), inherited);
        let forced_open = self.instruction_draft.is_some();
        let section = self.section("instructions", "Instructions", summary, forced_open, theme, cx, |this, cx| {
            let mut section = crate::components::outline_detail_section(theme);
            // Inheritance applies only below a parent work item.
            if let Some(item) = item.filter(|item| item.parent_work_item_id.is_some()) {
                let inherit = item.inherit_parent_instructions;
                section = section.child(
                    crate::components::outline_inheritance_toggle(inherit, theme)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.set_inheritance(!inherit, cx)),
                        ),
                );
            }
            let editing_id = this
                .instruction_draft
                .as_ref()
                .map(|draft| draft.instruction_id.clone());
            let last = list.len().saturating_sub(1);
            for (ix, instruction) in list.iter().enumerate() {
                let editing = editing_id.as_ref() == Some(&Some(instruction.id.clone()));
                if editing {
                    section = section.child(this.draft_editor(theme, cx));
                    continue;
                }
                let badge = instructions::provenance_badge(instruction);
                let excerpt = instruction
                    .source
                    .as_ref()
                    .and_then(|source| source.excerpt.clone())
                    .filter(|_| this.excerpts_open.contains(&instruction.id));
                let toggle_id = instruction.id.clone();
                let (up_id, down_id, edit_id, archive_id, fold_id) = (
                    instruction.id.clone(),
                    instruction.id.clone(),
                    instruction.id.clone(),
                    instruction.id.clone(),
                    instruction.id.clone(),
                );
                // Template-linked rows (container templates): no text edits, and
                // "Remove" reads "Mute" (the same archive).
                let from_template = instruction.template_instruction_id.is_some();
                let collapsible = needs_collapse(&instruction.text);
                let expanded = this.instructions_expanded.contains(&instruction.id);
                section =
                    section.child(
                        crate::components::outline_instruction_row(ix, theme)
                            // Header: the number, the controls, and the provenance
                            // badge stay at the top whatever the text length.
                            .child(
                                crate::components::outline_instruction_header(ix, theme)
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_color(theme.text_faint)
                                            .child(SharedString::from(format!("{}.", ix + 1))),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(4.0))
                                            .when(ix > 0, |el| {
                                                el.child(
                                                    crate::work_outline::hints::details_button(
                                                        ("work-item-instruction-up", ix),
                                                        "\u{2191}",
                                                        theme,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.move_instruction(up_id.clone(), true, cx)
                                                    })),
                                                )
                                            })
                                            .when(ix < last, |el| {
                                                el.child(
                                                    crate::work_outline::hints::details_button(
                                                        ("work-item-instruction-down", ix),
                                                        "\u{2193}",
                                                        theme,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.move_instruction(
                                                            down_id.clone(),
                                                            false,
                                                            cx,
                                                        )
                                                    })),
                                                )
                                            })
                                            .when(!from_template, |el| {
                                                el.child(
                                                    crate::work_outline::hints::details_button(
                                                        ("work-item-instruction-edit", ix),
                                                        "Edit",
                                                        theme,
                                                    )
                                                    .debug_selector(move || {
                                                        format!("work-item-instruction-edit-{ix}")
                                                    })
                                                    .on_click(
                                                        cx.listener(move |this, _, window, cx| {
                                                            this.begin_instruction_draft(
                                                                Some(edit_id.clone()),
                                                                window,
                                                                cx,
                                                            )
                                                        }),
                                                    ),
                                                )
                                            })
                                            .child(
                                                crate::work_outline::hints::details_button(
                                                    ("work-item-instruction-archive", ix),
                                                    if from_template { "Mute" } else { "Remove" },
                                                    theme,
                                                )
                                                .debug_selector(move || {
                                                    format!("work-item-instruction-archive-{ix}")
                                                })
                                                .on_click(
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.archive_instruction(archive_id.clone(), cx)
                                                    }),
                                                ),
                                            ),
                                    )
                                    .when(from_template, |el| {
                                        el.child(
                                            crate::components::outline_instruction_template_badge(ix, theme),
                                        )
                                    })
                                    .when_some(badge, |el, badge| {
                                        el.child(
                                            crate::components::outline_instruction_provenance(ix, badge, theme)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if !this.excerpts_open.remove(&toggle_id) {
                                                        this.excerpts_open.insert(toggle_id.clone());
                                                    }
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            )
                            .child(
                                crate::components::outline_instruction_text(ix, instruction.text.clone(), LINE_HEIGHT_REMS, (collapsible && !expanded).then_some(LINE_HEIGHT_REMS * COLLAPSED_LINES as f32), theme),
                            )
                            .when(collapsible, |el| {
                                el.child(
                                    div().ml(px(14.0)).flex().child(
                                        crate::components::outline_instruction_fold(ix, expanded, theme)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !this.instructions_expanded.remove(&fold_id) {
                                                    this.instructions_expanded.insert(fold_id.clone());
                                                }
                                                cx.notify();
                                            })),
                                    ),
                                )
                            })
                            .when_some(excerpt, |el, excerpt| {
                                el.child(
                                    crate::components::outline_instruction_excerpt(ix, excerpt, theme),
                                )
                            }),
                    );
            }
            if editing_id == Some(None) {
                section = section.child(this.draft_editor(theme, cx));
            } else {
                section = section.child(
                    div().child(
                        crate::work_outline::hints::details_button("work-item-instruction-add", "Add instruction", theme)
                            .debug_selector(|| "work-item-instruction-add".into())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.begin_instruction_draft(None, window, cx)
                            })),
                    ),
                );
            }
            if let Some(error) = this.instructions_error.clone() {
                section = section.child(
                    crate::components::outline_detail_text(error, 11.0, theme.warning, theme)
                        .debug_selector(|| "work-item-instructions-error".into()),
                );
            }
            section.into_any_element()
        });
        Some(
            crate::components::outline_section("work-item-instructions", theme)
                .child(section)
                .into_any_element(),
        )
    }

    pub(super) fn render_effective_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let effective = snapshot.budgeted_instructions(&item.id);
        let mut summary = vec![crate::components::SummaryChip::neutral(effective.entry_count.to_string())];
        if !effective.within_budget {
            summary.push(crate::components::SummaryChip::new("over budget", crate::components::SummaryTone::Warning));
        }
        let section = self.section("effective", "Effective instructions", summary, false, theme, cx, |this, cx| {
            let mut section = crate::components::outline_detail_section(theme);
            let over = !effective.within_budget;
            section = section.child(
                crate::components::outline_detail_text(format!("{} / {} characters · {} / {} entries", effective.rendered_chars, effective.budget.max_chars, effective.entry_count, effective.budget.max_entries), 10.5, if over { theme.danger } else { theme.text_faint }, theme)
                    .debug_selector(|| "work-item-effective-budget".into()),
            );
            if let Some(error) = effective.budget_error.clone() {
                section = section.child(
                    crate::components::outline_detail_text(error, 11.0, theme.danger, theme)
                        .debug_selector(|| "work-item-effective-budget-error".into()),
                );
            }
            if effective.entries.is_empty() {
                section = section.child(
                    crate::components::outline_detail_text("No instructions apply".into(), 11.5, theme.text_faint, theme),
                );
            }
            for (ix, entry) in effective.entries.iter().enumerate() {
                let space_id = this.space_id.clone();
                // Mast-global entries belong to no Space item: not a link.
                let target = match entry.source_kind {
                    mast_proto::InstructionSourceKind::MastGlobal => None,
                    mast_proto::InstructionSourceKind::SpaceRoot => Some(SPACE_ROOT_ITEM_ID.to_owned()),
                    mast_proto::InstructionSourceKind::WorkItem => Some(entry.scope_id.clone()),
                };
                let local = !entry.inherited;
                section = section.child(
                    crate::components::outline_effective_entry(ix, theme)
                        .child(
                            crate::components::outline_effective_header(ix, theme)
                                .child(
                                    crate::components::outline_effective_marker(ix, local, theme),
                                )
                                .child(
                                    crate::components::outline_effective_source(ix, entry.scope_title.clone(), theme)
                                        .when_some(
                                            target.filter(|_| !local && entry.instruction_id != mast_proto::MANAGER_ROLE_INSTRUCTION_ID),
                                            |el, target| {
                                                el.on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(DetailsEvent::OpenItem {
                                                        space_id: space_id.clone(),
                                                        item_id: target.clone(),
                                                    })
                                                }))
                                            },
                                        ),
                                ),
                        )
                        .child(
                            crate::components::outline_effective_text(entry.text.clone(), theme),
                        ),
                );
            }
            if let Some(boundary) = effective
                .boundary_work_item_id
                .as_deref()
                .and_then(|id| snapshot.item(id))
            {
                section = section.child(
                    crate::components::outline_detail_text(format!("Parent instructions stop at “{}”", boundary.title), 10.5, theme.text_faint, theme)
                        .debug_selector(|| "work-item-effective-boundary".into()),
                );
            }
            section
                .child(
                    crate::components::outline_detail_text(effective.precedence_rule.clone(), 10.5, theme.text_faint, theme)
                        .debug_selector(|| "work-item-effective-precedence".into()),
                )
                .into_any_element()
        });
        Some(
            crate::components::outline_section("work-item-effective", theme)
                .child(section)
                .into_any_element(),
        )
    }

    /// The Space-root variant: Space-root instructions only.
    pub(crate) fn edit_pr_prompts(&mut self, cx: &mut Context<Self>) {
        let prompts = self
            .snapshot
            .as_ref()
            .and_then(|s| s.space_settings.pr_review_prompts.clone())
            .unwrap_or_else(mast_proto::PrReviewPrompts::legacy);
        self.pr_review_input
            .update(cx, |input, cx| input.set_text(prompts.review, cx));
        self.pr_self_review_input
            .update(cx, |input, cx| input.set_text(prompts.self_review, cx));
        self.pr_fix_ci_input
            .update(cx, |input, cx| input.set_text(prompts.fix_ci, cx));
        self.pr_prompts_editing = true;
        cx.notify();
    }

    pub(crate) fn save_pr_prompts(&mut self, cx: &mut Context<Self>) {
        let prompts = mast_proto::PrReviewPrompts {
            review: self.pr_review_input.read(cx).text().to_owned(),
            self_review: self.pr_self_review_input.read(cx).text().to_owned(),
            fix_ci: self.pr_fix_ci_input.read(cx).text().to_owned(),
        };
        let task = self.state.read(cx).work_outline_actions().mutate(
            mast_proto::WorkOutlineMutation::SetPrReviewPrompts(
                mast_proto::SetPrReviewPromptsParams {
                    space_id: self.space_id.clone(),
                    prompts,
                    operation_id: super::super::actions::new_operation_id(),
                },
            ),
        );
        self.run_instruction("pr-prompts:save", task, cx, |this| {
            this.pr_prompts_editing = false
        });
    }

    #[cfg(test)]
    pub(crate) fn set_pr_review_prompt_for_test(&mut self, text: &str, cx: &mut Context<Self>) {
        self.pr_review_input
            .update(cx, |input, cx| input.set_text(text.to_owned(), cx));
    }

    fn render_pr_prompts(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let forced_open = self.pr_prompts_editing;
        self.section("pr-prompts", "Pull request prompts", Vec::new(), forced_open, theme, cx, |this, cx| {
            this.pr_prompts_body(theme, cx).into_any_element()
        })
    }

    fn pr_prompts_body(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let mut section = div()
            .debug_selector(|| "space-pr-prompts".into())
            .flex()
            .flex_col()
            .gap(px(6.0));
        if self.pr_prompts_editing {
            section = section.child(
                div()
                    .text_color(theme.text_muted)
                    .child("Use {url}, {branch}, and {location} for launch details."),
            );
            for (label, input) in [
                ("PR review prompt", &self.pr_review_input),
                ("Self-review prompt", &self.pr_self_review_input),
                ("Fix CI prompt", &self.pr_fix_ci_input),
            ] {
                section = section
                    .child(div().text_color(theme.text).child(label))
                    .child(crate::components::outline_input_frame(input, theme));
            }
            section
                .child(
                    crate::work_outline::hints::details_button("pr-prompts-save", "Save", theme)
                        .debug_selector(|| "pr-prompts-save".into())
                        .on_click(cx.listener(|this, _, _, cx| this.save_pr_prompts(cx))),
                )
                .child(
                    crate::work_outline::hints::details_button("pr-prompts-cancel", "Cancel", theme).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.pr_prompts_editing = false;
                            cx.notify();
                        },
                    )),
                )
        } else {
            section.child(
                crate::work_outline::hints::details_button("pr-prompts-edit", "Edit prompts", theme)
                    .debug_selector(|| "pr-prompts-edit".into())
                    .on_click(cx.listener(|this, _, _, cx| this.edit_pr_prompts(cx))),
            )
        }
    }

    pub(crate) fn edit_review_launch(&mut self, cx: &mut Context<Self>) {
        let defaults = self
            .snapshot
            .as_ref()
            .and_then(|s| s.space_settings.pr_review_launch.clone())
            .unwrap_or_default();
        for (input, value) in [
            (&self.review_agent_input, defaults.agent),
            (&self.review_draft_model_input, defaults.draft_model),
            (&self.review_gate_model_input, defaults.gate_model),
        ] {
            input.update(cx, |input, cx| input.set_text(value.unwrap_or_default(), cx));
        }
        self.review_harness_draft = defaults.harness;
        self.review_launch_editing = true;
        cx.notify();
    }

    pub(crate) fn pick_review_harness(&mut self, harness: mast_proto::HarnessId, cx: &mut Context<Self>) {
        self.review_harness_draft =
            (harness != mast_proto::HarnessId::ClaudeCode).then_some(harness);
        cx.notify();
    }

    pub(crate) fn save_review_launch(&mut self, cx: &mut Context<Self>) {
        let text = |input: &Entity<ComposerInput>| Some(input.read(cx).text().to_owned());
        let defaults = mast_proto::PrReviewLaunchDefaults {
            agent: text(&self.review_agent_input),
            harness: self.review_harness_draft,
            draft_model: text(&self.review_draft_model_input),
            gate_model: text(&self.review_gate_model_input),
        }
        .normalized();
        let task = self.state.read(cx).work_outline_actions().mutate(
            mast_proto::WorkOutlineMutation::SetPrReviewLaunchDefaults(
                mast_proto::SetPrReviewLaunchDefaultsParams {
                    space_id: self.space_id.clone(),
                    defaults,
                    operation_id: super::super::actions::new_operation_id(),
                },
            ),
        );
        self.run_instruction("review-launch:save", task, cx, |this| {
            this.review_launch_editing = false
        });
    }

    #[cfg(test)]
    pub(crate) fn set_review_launch_for_test(
        &mut self,
        agent: &str,
        draft_model: &str,
        gate_model: &str,
        cx: &mut Context<Self>,
    ) {
        for (input, value) in [
            (&self.review_agent_input, agent),
            (&self.review_draft_model_input, draft_model),
            (&self.review_gate_model_input, gate_model),
        ] {
            input.update(cx, |input, cx| input.set_text(value.to_owned(), cx));
        }
    }

    /// Agent and models for code review launches (PR code reviews and branch
    /// reviews). Blank fields keep the launcher's own defaults.
    fn render_review_launch(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let forced_open = self.review_launch_editing;
        self.section("review-launch", "Review launch", Vec::new(), forced_open, theme, cx, |this, cx| {
            this.review_launch_body(theme, cx).into_any_element()
        })
    }

    fn review_launch_body(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let mut section = div()
            .debug_selector(|| "space-review-launch".into())
            .flex()
            .flex_col()
            .gap(px(6.0));
        if self.review_launch_editing {
            section = section.child(div().text_color(theme.text_muted).child(
                "PR code reviews and branch reviews start with these. The agent runs on \
                 Claude Code, Codex and Antigravity. Leave a field blank to keep the usual pick.",
            ));
            let picked = self
                .review_harness_draft
                .unwrap_or(mast_proto::HarnessId::ClaudeCode);
            let harnesses = div().flex().flex_row().gap(px(4.0)).children(
                REVIEW_HARNESSES.iter().map(|&(harness, label, selector)| {
                    crate::components::tab(theme, label, harness == picked)
                        .id(selector)
                        .debug_selector(move || selector.into())
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_review_harness(harness, cx)
                        }))
                }),
            );
            section = section
                .child(div().text_color(theme.text).child("Review agent"))
                .child(crate::components::outline_input_frame(
                    &self.review_agent_input,
                    theme,
                ))
                .child(div().text_color(theme.text).child("Harness for the models"))
                .child(harnesses);
            for (label, input) in [
                ("Draft review model", &self.review_draft_model_input),
                ("Merge gate review model", &self.review_gate_model_input),
            ] {
                section = section
                    .child(div().text_color(theme.text).child(label))
                    .child(crate::components::outline_input_frame(input, theme));
            }
            return section
                .child(
                    crate::work_outline::hints::details_button("review-launch-save", "Save", theme)
                        .debug_selector(|| "review-launch-save".into())
                        .on_click(cx.listener(|this, _, _, cx| this.save_review_launch(cx))),
                )
                .child(
                    crate::work_outline::hints::details_button("review-launch-cancel", "Cancel", theme)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.review_launch_editing = false;
                            cx.notify();
                        })),
                );
        }
        let defaults = self
            .snapshot
            .as_ref()
            .and_then(|s| s.space_settings.pr_review_launch.clone())
            .unwrap_or_default();
        let summary = review_launch_summary(&defaults);
        section
            .child(
                crate::components::outline_detail_text(summary, 11.5, theme.text_muted, theme)
                    .debug_selector(|| "review-launch-summary".into()),
            )
            .child(
                crate::work_outline::hints::details_button("review-launch-edit", "Edit defaults", theme)
                    .debug_selector(|| "review-launch-edit".into())
                    .on_click(cx.listener(|this, _, _, cx| this.edit_review_launch(cx))),
            )
    }

    pub(crate) fn edit_approval_rule(&mut self, rule: mast_proto::work_outline::ApprovalRule, cx: &mut Context<Self>) {
        self.approval_rule_note = None;
        self.approval_label_input.update(cx, |input, cx| input.set_text(rule.label.clone(), cx));
        self.approval_prefix_input.update(cx, |input, cx| input.set_text(shell_words::join(&rule.argv_prefix), cx));
        self.approval_regex_input.update(cx, |input, cx| input.set_text(rule.command_regex.clone().unwrap_or_default(), cx));
        self.approval_cwd_input.update(cx, |input, cx| input.set_text(rule.cwd_scope.clone().unwrap_or_default(), cx));
        let environment = rule.constraints.as_ref().and_then(|policy| policy.environment.as_ref()).map(|values| values.join("\n")).unwrap_or_default();
        self.approval_environment_input.update(cx, |input, cx| input.set_text(environment, cx));
        let script = rule.constraints.as_ref().and_then(|policy| policy.repository_executable.as_ref()).map(|script| script.path.clone()).unwrap_or_default();
        self.approval_script_input.update(cx, |input, cx| input.set_text(script, cx));
        self.approval_rule_draft = Some(rule);
        cx.notify();
    }

    pub(crate) fn toggle_approval_rule(&mut self, mut rule: mast_proto::work_outline::ApprovalRule, cx: &mut Context<Self>) {
        rule.enabled = !rule.enabled;
        let task = self.state.read(cx).work_outline_actions().mutate(
            mast_proto::WorkOutlineMutation::SetApprovalRule(mast_proto::SetApprovalRuleParams {
                space_id: self.space_id.clone(), rule, operation_id: super::super::actions::new_operation_id(),
            edit_environment: false, }));
        self.run_instruction("approval-rule:toggle", task, cx, |_| {});
    }

    pub(crate) fn save_approval_rule(&mut self, cx: &mut Context<Self>) {
        let Some(mut rule) = self.approval_rule_draft.clone() else { return; };
        let original_environment = rule.constraints.as_ref().and_then(|policy| policy.environment.clone());
        rule.label = self.approval_label_input.read(cx).text().trim().to_owned();
        rule.created_by = edited_rule_provenance(&rule.created_by);
        let Ok(prefix) = shell_words::split(self.approval_prefix_input.read(cx).text()) else {
            self.error = Some("The command prefix has an unclosed quote or escape.".into());
            cx.notify();
            return;
        };
        rule.argv_prefix = prefix;
        let regex = self.approval_regex_input.read(cx).text().trim().to_owned();
        rule.command_regex = (!regex.is_empty()).then_some(regex);
        let cwd = self.approval_cwd_input.read(cx).text().trim().to_owned();
        rule.cwd_scope = (!cwd.is_empty()).then_some(cwd);
        let environment: Vec<String> = self.approval_environment_input.read(cx).text().lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect();
        if !environment.is_empty() || rule.constraints.as_ref().is_some_and(|policy| policy.environment.is_some()) {
            rule.constraints.get_or_insert_with(Default::default).environment = Some(environment);
        }
        let edit_environment = rule.constraints.as_ref().and_then(|policy| policy.environment.clone()) != original_environment;
        let path = self.approval_script_input.read(cx).text().trim().to_owned();
        if path.is_empty() {
            if let Some(policy) = &mut rule.constraints { policy.repository_executable = None; }
        } else {
            // An editor save always asks the host to fingerprint the file again.
            rule.constraints.get_or_insert_with(Default::default).repository_executable = Some(mast_proto::work_outline::RepositoryApprovalExecutable { path, sha256: None });
        }
        if let Err(error) = rule.validate() {
            self.error = Some(error.into());
            cx.notify();
            return;
        }
        let task = self.state.read(cx).work_outline_actions().mutate(
            mast_proto::WorkOutlineMutation::SetApprovalRule(mast_proto::SetApprovalRuleParams {
                space_id: self.space_id.clone(), rule, operation_id: super::super::actions::new_operation_id(),
            edit_environment, }));
        self.run_instruction("approval-rule:save", task, cx, |this| this.approval_rule_draft = None);
    }

    fn test_approval_command(&mut self, cx: &mut Context<Self>) {
        let command = self.approval_test_input.read(cx).text().to_owned();
        let Some(snapshot) = &self.snapshot else { return; };
        let Some(path) = self.state.read(cx).space_row(&self.space_id).map(|space| space.path.clone()) else { return; };
        let root = std::path::Path::new(&path);
        let matches = mast_engine::approval_commands::matching_rule_labels(
            &command, mast_proto::work_outline::ApprovalRuleHarness::Codex,
            root, &[root], &snapshot.space_settings.approval_rules,
        );
        self.approval_test_result = Some(match matches {
            Some(labels) => format!("Would allow: {}", labels.join(", ")),
            None => "Would ask for approval".into(),
        });
        cx.notify();
    }

    fn prefill_approval_command(&mut self, cx: &mut Context<Self>) {
        let command = self.approval_test_input.read(cx).text().to_owned();
        let id = super::super::actions::new_operation_id();
        if let Some(rule) = mast_engine::approval_commands::prefill_rule_from_command(&serde_json::Value::String(command), id) {
            self.edit_approval_rule(rule, cx);
        } else {
            self.approval_test_result = Some("This command cannot be safely prefilled; enter a rule manually.".into());
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_approval_environment_for_test(&mut self, value: &str, cx: &mut Context<Self>) {
        self.approval_environment_input.update(cx, |input, cx| input.set_text(value.to_owned(), cx));
    }

    #[cfg(test)]
    pub(crate) fn prefill_approval_command_for_test(&mut self, command: &str, cx: &mut Context<Self>) -> Option<mast_proto::work_outline::ApprovalRule> {
        self.approval_test_input.update(cx, |input, cx| input.set_text(command.to_owned(), cx));
        self.prefill_approval_command(cx);
        self.approval_rule_draft.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_approval_command_for_test(&mut self, command: &str, cx: &mut Context<Self>) -> Option<String> {
        self.approval_test_input.update(cx, |input, cx| input.set_text(command.to_owned(), cx));
        self.test_approval_command(cx);
        self.approval_test_result.clone()
    }

    fn render_approval_rules(&mut self, snapshot: &mast_proto::WorkOutlineSnapshot, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let forced_open = self.approval_rule_draft.is_some();
        let enabled = snapshot.space_settings.approval_rules.iter().filter(|rule| rule.enabled).count();
        let summary = vec![crate::components::SummaryChip::neutral(format!("{enabled} on"))];
        self.section("approval-rules", "Approval rules", summary, forced_open, theme, cx, |this, cx| {
            this.approval_rules_body(snapshot, theme, cx).into_any_element()
        })
    }

    fn approval_rules_body(&self, snapshot: &mast_proto::WorkOutlineSnapshot, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let mut rules = snapshot.space_settings.approval_rules.clone();
        for suggestion in mast_proto::work_outline::suggested_approval_rules(&self.space_id) {
            if !rules.iter().any(|rule| rule.id == suggestion.id) { rules.push(suggestion); }
        }
        let mut section = div().debug_selector(|| "space-approval-rules".into()).flex().flex_col().gap(px(6.0));
        for rule in rules {
            let updated = rule.clone();
            let edit_rule = rule.clone();
            let button_id = SharedString::from(format!("approval-rule-{}", rule.id));
            let selector = button_id.clone();
            let last_used = rule.last_used_at.and_then(chrono::DateTime::from_timestamp_millis)
                .map(|date| date.format("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_else(|| "Never used".into());
            let label = SharedString::from(format!("{} · {} uses · {}", rule.label, rule.hit_count, last_used));
            section = section.child(crate::components::outline_detail_row(theme)
                .child(div().flex_1().min_w_0().truncate().text_color(theme.text_muted).child(label))
                .child(approval_rule_button(button_id, if rule.enabled { "On" } else { "Off" }, theme)
                    .debug_selector(move || selector.to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_approval_rule(updated.clone(), cx);
                    })))
                .child(approval_rule_button(SharedString::from(format!("approval-rule-edit-{}", rule.id)), "Edit", theme)
                    .on_click(cx.listener(move |this, _, _, cx| this.edit_approval_rule(edit_rule.clone(), cx)))));
        }
        if let Some(draft) = &self.approval_rule_draft {
            let repository_executable_label = match draft.constraints.as_ref().and_then(|policy| policy.repository_executable.as_ref()).and_then(|script| script.sha256.as_deref()) {
                Some(digest) => format!("Repository executable (pinned {}; saving pins the current contents)", &digest[..digest.len().min(12)]),
                None => "Repository executable".to_owned(),
            };
            for (label, input) in [("Label", &self.approval_label_input), ("Argv prefix", &self.approval_prefix_input), ("Command regex", &self.approval_regex_input), ("Cwd scope", &self.approval_cwd_input), (repository_executable_label.as_str(), &self.approval_script_input), ("Exact environment assignments (one per line)", &self.approval_environment_input)] {
                section = section.child(div().text_color(theme.text_muted).child(SharedString::from(label.to_owned()))).child(crate::components::outline_input_frame(input, theme));
            }
            if let Some(note) = &self.approval_rule_note {
                section = section.child(div().debug_selector(|| "approval-rule-note".into()).text_color(theme.text_muted).child(SharedString::from(note.clone())));
            }
            let harness = match draft.harness { mast_proto::work_outline::ApprovalRuleHarness::Any => "Any (Codex and Claude Code)", mast_proto::work_outline::ApprovalRuleHarness::Codex => "Codex", mast_proto::work_outline::ApprovalRuleHarness::ClaudeCode => "Claude Code" };
            section = section.child(approval_rule_button("approval-rule-harness", harness, theme).on_click(cx.listener(|this, _, _, cx| {
                if let Some(rule) = &mut this.approval_rule_draft { rule.harness = match rule.harness { mast_proto::work_outline::ApprovalRuleHarness::Any => mast_proto::work_outline::ApprovalRuleHarness::Codex, mast_proto::work_outline::ApprovalRuleHarness::Codex => mast_proto::work_outline::ApprovalRuleHarness::ClaudeCode, mast_proto::work_outline::ApprovalRuleHarness::ClaudeCode => mast_proto::work_outline::ApprovalRuleHarness::Any }; }
                cx.notify();
            })))
                .child(approval_rule_button("approval-rule-save", "Save", theme).on_click(cx.listener(|this, _, _, cx| this.save_approval_rule(cx))))
                .child(approval_rule_button("approval-rule-cancel", "Cancel", theme).on_click(cx.listener(|this, _, _, cx| { this.approval_rule_draft = None; cx.notify(); })));
        } else {
            section = section.child(approval_rule_button("approval-rule-add", "Add rule", theme).on_click(cx.listener(|this, _, _, cx| {
                this.edit_approval_rule(mast_proto::work_outline::ApprovalRule {
                    id: super::super::actions::new_operation_id(), label: String::new(), created_by: "user".into(),
                    harness: mast_proto::work_outline::ApprovalRuleHarness::Any, enabled: false, argv_prefix: Vec::new(),
                    command_regex: None, cwd_scope: None, require_isolated_home: false, constraints: None, hit_count: 0, last_used_at: None,
                }, cx);
            })));
        }
        section = section.child(div().text_color(theme.text_muted).child("Test as Codex in the Space root"))
            .child(crate::components::outline_input_frame(&self.approval_test_input, theme))
            .child(approval_rule_button("approval-rule-test", "Test command", theme).on_click(cx.listener(|this, _, _, cx| this.test_approval_command(cx))))
            .child(approval_rule_button("approval-rule-prefill", "Create rule from command…", theme).on_click(cx.listener(|this, _, _, cx| this.prefill_approval_command(cx))));
        if let Some(result) = &self.approval_test_result {
            section = section.child(div().debug_selector(|| "approval-rule-test-result".into()).text_color(theme.text_muted).child(SharedString::from(result.clone())));
        }
        section
    }

    pub(super) fn render_space_root(
        &mut self,
        frame: gpui::Stateful<gpui::Div>,
        close: gpui::Stateful<gpui::Div>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let label = self
            .state
            .read(cx)
            .space_row(&self.space_id)
            .map(|space| space.display_name().to_owned())
            .unwrap_or_default();
        let header = crate::components::outline_space_header(label, theme)
            .child(close);
        let Some(snapshot) = self.snapshot.clone() else {
            return frame.child(header).child(
                crate::components::outline_detail_text("Loading…".into(), 12.0, theme.text_muted, theme).px(px(16.0)),
            );
        };
        let required_actions = self.render_required_actions_section(&snapshot, theme, cx);
        let instructions = self.render_instructions_section(None, &snapshot, theme, cx);
        let context_profiles = self.render_context_profiles_section(theme, cx);
        let directives = self.render_directives_section(None, &snapshot, theme, cx);
        let proposals = self.render_proposals_section(&snapshot, theme, cx);
        let execution = self.render_execution_section(&snapshot, theme, cx);
        let linear = self.render_space_linear(&snapshot, theme, cx);
        let worker_automation = self.render_worker_automation(&snapshot, theme, cx);
        let worker_context_window = self.render_worker_context_window(&snapshot, theme, cx);
        let worker_call_nudge = self.render_worker_call_nudge(&snapshot, theme, cx);
        let models = self.render_models_section(None, &snapshot, theme, cx);
        let pr_sync = self.render_space_pr_sync(&snapshot, theme, cx);
        let pr_prompts = self.render_pr_prompts(theme, cx);
        let review_launch = self.render_review_launch(theme, cx);
        let templates = self.render_templates_section(&snapshot, theme, cx);
        let friction = self.render_friction_section(theme, cx);
        let approval_rules = self.render_approval_rules(&snapshot, theme, cx);
        let space_manager = self.render_space_manager_section(&snapshot, theme, cx);
        let attention = section_group(
            "details-group-attention",
            "Attention",
            vec![one(required_actions), one(Some(friction)), one(proposals)],
            theme,
        );
        let instruction_group = section_group(
            "details-group-instructions",
            "Instructions",
            vec![
                one(instructions),
                one(Some(context_profiles)),
                one(directives),
                one(execution),
                one(Some(templates)),
            ],
            theme,
        );
        let automation = section_group(
            "details-group-automation",
            "Automation",
            vec![
                one(Some(worker_automation)),
                one(Some(worker_context_window)),
                one(Some(worker_call_nudge)),
                one(Some(approval_rules)),
            ],
            theme,
        );
        let models_review = section_group(
            "details-group-models-review",
            "Models and review",
            vec![one(models), one(Some(review_launch)), one(Some(pr_prompts))],
            theme,
        );
        let integrations = section_group(
            "details-group-integrations",
            "Integrations",
            vec![one(Some(linear)), one(Some(pr_sync))],
            theme,
        );
        // Roles stays last (D-52), after every other group.
        let roles = section_group("details-group-roles", "Roles", vec![one(Some(space_manager))], theme);
        frame.child(header).child(
            crate::components::outline_details_body(theme)
                .debug_selector(|| "space-root-details".into())
                .child(crate::components::outline_space_title(theme))
                .children(attention)
                .children(instruction_group)
                .children(automation)
                .children(models_review)
                .children(integrations)
                .children(roles),
        )
    }

    /// Space settings → Roles → Space Manager: the on/off row, its chat, the
    /// latest Space status and "Skip bulk confirmation". The card entity
    /// lives on the panel so it keeps its state across redraws.
    fn render_space_manager_section(
        &mut self,
        snapshot: &mast_proto::WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let summary = crate::settings::space_manager::summary(snapshot);
        let chip = crate::components::SummaryChip::neutral(if summary.enabled { "on" } else { "off" }.to_owned());
        self.section("space-manager", "Space Manager", vec![chip], false, theme, cx, |this, cx| {
            let current = this
                .space_manager_card
                .as_ref()
                .filter(|card| card.read(cx).space_id() == this.space_id)
                .cloned();
            let card = current.unwrap_or_else(|| {
                let (state, shell, space_id) = (this.state.clone(), this.shell.clone(), this.space_id.clone());
                let card = cx.new(|cx| crate::settings::space_manager::SpaceManagerSettings::new(state, shell, space_id, cx));
                this.space_manager_card = Some(card.clone());
                card
            });
            div()
                .debug_selector(|| "space-root-space-manager".into())
                .child(card)
                .into_any_element()
        })
    }
}

/// The harnesses a Space's review launch defaults can name: the ones that
/// run agent definitions. (harness, label, debug selector)
const REVIEW_HARNESSES: [(mast_proto::HarnessId, &str, &str); 3] = [
    (mast_proto::HarnessId::ClaudeCode, "Claude Code", "review-launch-harness-claude-code"),
    (mast_proto::HarnessId::Codex, "Codex", "review-launch-harness-codex"),
    (mast_proto::HarnessId::Antigravity, "Antigravity", "review-launch-harness-antigravity"),
];

/// One line describing a Space's review launch defaults.
pub(crate) fn review_launch_summary(defaults: &mast_proto::PrReviewLaunchDefaults) -> String {
    let defaults = defaults.normalized();
    if defaults.is_empty() {
        return "Not set: reviews use the launch dialog's agent pick.".into();
    }
    let unset = "usual pick";
    let harness = defaults.harness_or_default();
    let harness = REVIEW_HARNESSES
        .iter()
        .find(|(id, ..)| *id == harness)
        .map_or("Claude Code", |(_, label, _)| label);
    format!(
        "Agent: {} \u{b7} {harness} \u{b7} Draft: {} \u{b7} Merge gate: {}",
        defaults.agent.as_deref().unwrap_or("none"),
        defaults.draft_model.as_deref().unwrap_or(unset),
        defaults.gate_model.as_deref().unwrap_or(unset),
    )
}

/// The provenance an edited rule is saved with. Saving in the editor makes a rule the user's
/// own, even one an agent proposed: the host checks only rules still marked as an agent's against
/// its record of the proposal. A built-in rule keeps saying so; editing it does not turn it into
/// one the user wrote.
fn edited_rule_provenance(current: &str) -> String {
    if current == mast_proto::work_outline::BUILT_IN_RULE_PROVENANCE { current.to_owned() } else { "user".to_owned() }
}

/// Approval-rule settings actions use the shared secondary button.
fn approval_rule_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    theme: &crate::theme::Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::components::button(
        id,
        label,
        crate::components::ButtonVariant::Secondary,
        crate::components::ButtonSize::Sm,
        theme,
    )
}

#[cfg(test)]
mod review_launch_tests {
    use super::review_launch_summary;
    use mast_proto::{HarnessId, PrReviewLaunchDefaults};

    #[test]
    fn the_summary_names_the_agent_harness_and_models() {
        assert_eq!(
            review_launch_summary(&PrReviewLaunchDefaults::default()),
            "Not set: reviews use the launch dialog's agent pick."
        );
        let defaults = PrReviewLaunchDefaults {
            agent: Some("pr-review".into()),
            harness: Some(HarnessId::Codex),
            draft_model: Some("gpt-5-mini".into()),
            gate_model: None,
        };
        assert_eq!(
            review_launch_summary(&defaults),
            "Agent: pr-review \u{b7} Codex \u{b7} Draft: gpt-5-mini \u{b7} Merge gate: usual pick"
        );
        let claude = PrReviewLaunchDefaults {
            harness: None,
            ..defaults
        };
        assert!(review_launch_summary(&claude).contains("\u{b7} Claude Code \u{b7}"));
    }
}
