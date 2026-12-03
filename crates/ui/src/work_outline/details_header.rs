//! The header of Work Item Details below the title: the status row (the
//! Pending / Active / Completed picker and the chips that say where the item
//! stands) and the action bar (Open plan, documentation, Review, Start Chat,
//! Expand all and Collapse all). A child module of `details_panel`, so it
//! uses the surface's private state directly.
use gpui::{AnyElement, Context, Hsla, SharedString, div, prelude::*, px};
use mast_proto::{WorkItemView, WorkOutlineSnapshot};

use super::super::chips;
use super::super::store::{WorkItemEffectiveStatus, WorkItemStatus};
use super::waiting_section::day_label;
use super::{DetailsEvent, WorkItemDetails};
use crate::theme::Theme;

/// A small outlined fact beside the status picker.
fn header_chip(selector: &'static str, label: impl Into<SharedString>, text: Hsla, border: Hsla) -> gpui::Div {
    div()
        .debug_selector(move || selector.into())
        .flex_none()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(border)
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(text)
        .child(label.into())
}

impl WorkItemDetails {
    /// The status picker and the chips: attention, waiting, archived, project
    /// and who created the item.
    pub(super) fn render_header_chips(
        &self,
        item: &WorkItemView,
        _snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status_pills: Vec<_> = [
            WorkItemStatus::Pending,
            WorkItemStatus::Active,
            WorkItemStatus::Completed,
        ]
        .into_iter()
        .map(|status| {
            let active = item.status == status;
            crate::components::outline_status_segment(chips::base_status_label(status), active, status == WorkItemStatus::Completed, theme)
                .on_click(cx.listener(move |this, _, _, cx| this.set_status(status, cx)))
        })
        .collect();
        let attention = (item.effective_status == WorkItemEffectiveStatus::UserActionRequired
            || item.rollup.unresolved_user_action_count > 0)
            .then(|| {
                let (glyph, label, color) =
                    chips::status_style(WorkItemEffectiveStatus::UserActionRequired, theme);
                let count = item.rollup.unresolved_user_action_count;
                crate::components::outline_details_attention(glyph, label, color, count, theme)
            });
        let waiting = item.waiting_until.map(|until| format!("Waiting until {}", day_label(until)));
        let created_by = self.render_created_by(item, theme, cx);
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .children(crate::components::outline_status_readout(chips::base_status_label(item.status), theme))
            .child(crate::components::outline_status_group(theme).children(status_pills))
            .when_some(attention, |el, attention| el.child(attention))
            .when_some(waiting, |el, label| {
                el.child(header_chip("work-item-waiting-chip", label, theme.text_muted, theme.border))
            })
            .when(item.archived_at.is_some(), |el| {
                el.child(header_chip("work-item-archived-chip", "Archived", theme.text_muted, theme.border))
            })
            .when(item.is_project, |el| {
                el.child(header_chip("work-item-project-chip", "Project", theme.text_muted, theme.border))
            })
            .when_some(created_by, |el, line| el.child(line))
            .into_any_element()
    }

    /// Open plan, the documentation inventory and re-sync (projects), Review,
    /// Start Chat, and Expand all / Collapse all for the sections below.
    pub(super) fn render_action_bar(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let branch_review = self.shell.upgrade().and_then(|shell| {
            let shell = shell.read(cx);
            item.chat_ids.iter().find_map(|chat_id| {
                let target = shell.branch_review_target(chat_id)?;
                let exists = shell.existing_branch_review(chat_id, target, cx).is_some();
                Some((chat_id.clone(), exists))
            })
        });
        let inventory_label = if self.documentation_inventory_loading { "Checking documents…" } else { "View documentation inventory" };
        let resync_label = if self.resync_busy || self.resync_status_of() == "checking" {
            "Checking documents…"
        } else if matches!(self.resync_status_of(), "readyForReview" | "applying") {
            "View re-sync"
        } else {
            "Re-sync documentation"
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .when_some(self.pinned_plan_id(&item.id, cx), |el, plan_id| {
                el.child(
                    crate::work_outline::hints::details_button("work-item-open-plan", "Open plan", theme)
                        .debug_selector(|| "work-item-open-plan".into())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_artifact(plan_id.clone(), window, cx)
                        })),
                )
            })
            .when(item.is_project, |el| el.child(
                crate::work_outline::hints::details_button("project-document-inventory", inventory_label, theme)
                    .debug_selector(|| "project-document-inventory".into())
                    .on_click(cx.listener(|this, _, _, cx| this.scan_documentation(cx)))
            ))
            .when(item.is_project, |el| el.child(
                crate::work_outline::hints::details_button("project-resync-start", resync_label, theme)
                    .debug_selector(|| "project-resync-start".into())
                    .on_click(cx.listener(|this, _, _, cx| this.start_resync(cx)))
            ))
            .child(div().flex_1())
            .when_some(branch_review, |el, (chat_id, exists)| {
                el.child(crate::work_outline::hints::details_button("work-item-review-work", if exists { "Open review" } else { "Review this work" }, theme)
                    .debug_selector(|| "work-item-review-work".into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.shell.update(cx, |shell, cx| shell.open_branch_review_for_chat(chat_id.clone(), cx)).ok();
                    })))
            })
            .when(item.archived_at.is_none() && !self.embedded, |el| {
                let space_id = self.space_id.clone();
                let item_id = item.id.clone();
                el.child(
                    crate::work_outline::hints::details_button("work-item-start-chat", "Start Chat", theme)
                        .debug_selector(|| "work-item-start-chat".into())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::StartChat {
                                space_id: space_id.clone(),
                                item_id: item_id.clone(),
                            })
                        })),
                )
            })
            .when(!item.is_project && item.archived_at.is_none(), |el| {
                use crate::work_outline::hints::{HintKey, WithHint};
                use crate::work_outline::set_role::{RoleChoice, refusal};
                let mut el = el;
                for (id, label, choice) in [
                    ("work-item-set-manager", "Set Manager\u{2026}", RoleChoice::Manager),
                    ("work-item-set-coordinator", "Set Coordinator\u{2026}", RoleChoice::Coordinator),
                ] {
                    let refused = refusal(Some(snapshot), &item.id, choice);
                    let space_id = self.space_id.clone();
                    let item_id = item.id.clone();
                    let mut button = crate::work_outline::hints::details_button(id, label, theme).debug_selector(|| id.into());
                    button = match refused {
                        Some(reason) => button.opacity(0.5).hint(reason, HintKey::None),
                        None => button.on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::SetRole { space_id: space_id.clone(), item_id: item_id.clone(), choice })
                        })),
                    };
                    el = el.child(button);
                }
                el
            })
            .child(
                crate::work_outline::hints::details_button("details-expand-all", "Expand all", theme)
                    .debug_selector(|| "details-expand-all".into())
                    .on_click(cx.listener(|this, _, _, cx| this.set_all_sections(true, cx))),
            )
            .child(
                crate::work_outline::hints::details_button("details-collapse-all", "Collapse all", theme)
                    .debug_selector(|| "details-collapse-all".into())
                    .on_click(cx.listener(|this, _, _, cx| this.set_all_sections(false, cx))),
            )
            .into_any_element()
    }
}
