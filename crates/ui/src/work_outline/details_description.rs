//! The Description section of Work Item Details: the text, its editor with
//! explicit Save and Cancel, and the Linear sync marker. A child module of
//! `details_panel`, so it uses the surface's private state directly.
use gpui::{AnyElement, Context, Focusable, Window, div, prelude::*, px};
use mast_proto::{FieldPatch, WorkItemChanges, WorkItemView, WorkOutlineSnapshot};

use super::WorkItemDetails;
use crate::components::SummaryChip;
use crate::theme::Theme;

/// The first line of `text`, cut to 40 characters.
fn description_preview(text: &str) -> String {
    const LIMIT: usize = 40;
    let text = text.trim();
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > LIMIT || text.lines().nth(1).is_some() {
        let cut: String = line.chars().take(LIMIT).collect();
        format!("{cut}\u{2026}")
    } else {
        line.to_owned()
    }
}

impl WorkItemDetails {
    pub(super) fn begin_description_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .item()
            .and_then(|item| item.description.clone())
            .unwrap_or_default();
        self.editing_description = true;
        self.description_input
            .update(cx, |input, cx| input.set_text(text, cx));
        let handle = self.description_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    pub(super) fn save_description(&mut self, cx: &mut Context<Self>) {
        let text: String = self
            .description_input
            .read(cx)
            .text()
            .trim()
            .chars()
            .take(mast_proto::limits::MAX_DESCRIPTION_CHARS)
            .collect();
        let patch = if text.is_empty() {
            FieldPatch::Clear
        } else {
            FieldPatch::Set(text)
        };
        self.update_item(
            "description",
            WorkItemChanges {
                description: patch,
                ..Default::default()
            },
            cx,
            |this| this.editing_description = false,
        );
    }

    /// The description text or its editor; open while the editor is.
    pub(super) fn render_description_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let text = item.description.clone().filter(|d| !d.trim().is_empty());
        let summary = vec![SummaryChip::neutral(
            text.as_deref().map_or_else(|| "none".to_owned(), description_preview),
        )];
        let forced_open = self.editing_description;
        Some(self.section("description", "Description", summary, forced_open, theme, cx, move |this, cx| {
            let mut section = crate::components::outline_detail_section(theme);
            if this.editing_description {
                section = section
                    .child(
                        crate::components::outline_input_frame(&this.description_input, theme)
                            .debug_selector(|| "work-item-description-editor".into()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                crate::work_outline::hints::details_button("work-item-description-save", "Save", theme)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.save_description(cx)),
                                    ),
                            )
                            .child(
                                crate::work_outline::hints::details_button(
                                    "work-item-description-cancel",
                                    "Cancel",
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.editing_description = false;
                                        cx.notify();
                                    },
                                )),
                            ),
                    );
            } else {
                section = section.child(
                    crate::components::outline_description(text.clone().unwrap_or_else(|| "No description".into()), text.is_some(), theme)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin_description_edit(window, cx)
                        })),
                );
            }
            section
                .children(this.linear_sync_marker(
                    item,
                    snapshot,
                    mast_proto::linear::SYNC_FIELD_DESCRIPTION,
                    theme,
                ))
                .into_any_element()
        }))
    }
}
