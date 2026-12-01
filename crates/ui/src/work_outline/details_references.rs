//! The External references section of Work Item Details: the PRs, issues and
//! links attached to the item, with Add and Remove. A child module of
//! `details_panel`, so it uses the surface's private state directly.
use gpui::{AnyElement, Context, Focusable, SharedString, Window, div, prelude::*, px};
use mast_proto::{
    CreateWorkItemExternalReferenceParams, RemoveWorkItemExternalReferenceParams, WorkItemView,
    WorkOutlineSnapshot,
};

use super::super::actions::new_operation_id;
use super::super::chips::TextTooltip;
use super::{WorkItemDetails, parse_reference};
use crate::components::SummaryChip;
use crate::theme::Theme;

impl WorkItemDetails {
    pub(super) fn add_reference(&mut self, cx: &mut Context<Self>) {
        let raw = self.reference_input.read(cx).text().to_string();
        let Some(parsed) = parse_reference(&raw) else {
            self.error = Some("Enter an http(s) URL".into());
            cx.notify();
            return;
        };
        let Some(parsed) = self.linear_gate_reference(parsed, cx) else {
            return;
        };
        let change = self.snapshot.as_deref().map(|snapshot| {
            super::super::action_log::link_entry(
                snapshot,
                super::super::action_log::ReferenceData {
                    work_item_id: self.item_id.clone(),
                    provider: parsed.provider.clone(),
                    reference_type: parsed.reference_type.clone(),
                    external_id: parsed.external_id.clone(),
                    url: parsed.url.clone(),
                    cached_title: None,
                },
                None,
            )
        });
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .create_external_reference(CreateWorkItemExternalReferenceParams {
                work_item_id: self.item_id.clone(),
                provider: parsed.provider,
                reference_type: parsed.reference_type,
                external_id: parsed.external_id,
                url: parsed.url,
                cached_title: None,
                operation_id: new_operation_id(),
            });
        let input = self.reference_input.clone();
        self.run_logged("reference:add", task, change, cx, move |this| {
            this.adding_reference = false;
            let _ = input;
        });
    }

    fn remove_reference(&mut self, reference_id: String, cx: &mut Context<Self>) {
        let change = self
            .snapshot
            .as_deref()
            .and_then(|snapshot| super::super::action_log::unlink_entry(snapshot, &reference_id, None));
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .remove_external_reference(RemoveWorkItemExternalReferenceParams {
                reference_id: reference_id.clone(),
                operation_id: new_operation_id(),
            });
        self.run_logged(
            format!("reference:{reference_id}"),
            task,
            change,
            cx,
            |_| {},
        );
    }

    fn open_reference(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .shell
            .update(cx, |shell, cx| {
                shell.open_work_item_reference(&url, window, cx)
            })
            .is_err()
        {
            cx.open_url(&url);
        }
    }

    /// The item's external references; open while one is being added.
    pub(super) fn render_references_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let references: Vec<_> = snapshot
            .external_references
            .iter()
            .filter(|reference| reference.work_item_id == item.id)
            .cloned()
            .collect();
        let summary = vec![SummaryChip::neutral(references.len().to_string())];
        let forced_open = self.adding_reference;
        Some(self.section("references", "External references", summary, forced_open, theme, cx, move |this, cx| {
            let mut section = crate::components::outline_details_list(theme).children(
                references.into_iter().enumerate().map(|(ix, reference)| {
                    let label = reference
                        .cached_title
                        .clone()
                        .unwrap_or_else(|| reference.external_id.clone());
                    let tip: SharedString =
                        format!("{} · {}", reference.provider, reference.url).into();
                    let url = reference.url.clone();
                    let id = reference.id.clone();
                    crate::components::outline_reference_row(theme)
                        .child(
                            crate::icons::icon(crate::icons::GLOBAL)
                                .size(px(10.0))
                                .text_color(theme.text_faint),
                        )
                        .child(
                            crate::components::outline_reference_link(ix, label, theme)
                                .tooltip(move |_, cx| cx.new(|_| TextTooltip(tip.clone())).into())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_reference(url.clone(), window, cx)
                                })),
                        )
                        .child(
                            crate::work_outline::hints::details_button(
                                ("work-item-reference-remove", ix),
                                "Remove",
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.remove_reference(id.clone(), cx),
                            )),
                        )
                }),
            );
            if this.adding_reference {
                section = section
                    .child(
                        div()
                            .on_key_down(cx.listener(
                                |this, event: &gpui::KeyDownEvent, window, cx| {
                                    if event.keystroke.key == "enter" {
                                        this.add_reference(cx);
                                        cx.stop_propagation();
                                        window.prevent_default();
                                    }
                                },
                            ))
                            .child(crate::components::outline_input_frame(&this.reference_input, theme)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                crate::work_outline::hints::details_button("work-item-reference-save", "Add", theme)
                                    .on_click(cx.listener(|this, _, _, cx| this.add_reference(cx))),
                            )
                            .child(
                                crate::work_outline::hints::details_button("work-item-reference-cancel", "Cancel", theme)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.adding_reference = false;
                                        cx.notify();
                                    })),
                            ),
                    );
            } else {
                section = section.child(
                    div().child(
                        crate::work_outline::hints::details_button("work-item-reference-add", "Add reference", theme)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.adding_reference = true;
                                this.reference_input
                                    .update(cx, |input, cx| input.set_text("", cx));
                                let handle = this.reference_input.read(cx).focus_handle(cx);
                                window.focus(&handle, cx);
                                cx.notify();
                            })),
                    ),
                );
            }
            section.into_any_element()
        }))
    }
}
