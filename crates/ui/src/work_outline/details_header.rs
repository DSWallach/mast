//! The header of Work Item Details below the title: the status row (the
//! Pending / Active / Completed picker and the chips that say where the item
//! stands) and the action bar (Open plan, documentation, Review, Start Chat,
//! Expand all and Collapse all). A child module of `details_panel`, so it
//! uses the surface's private state directly.
use gpui::{AnyElement, Context, div, prelude::*, px};
use mast_proto::{WorkItemView, WorkOutlineSnapshot};

use super::super::chips;
use super::super::item_page_model;
use super::super::store::{WorkItemEffectiveStatus, WorkItemStatus};
use super::waiting_section::day_label;
use super::{DetailsEvent, WorkItemDetails};
use crate::theme::Theme;

impl WorkItemDetails {
    /// The status picker and the facts as chips (R12): the Manager, the
    /// branch, what needs you, the working chats, then waiting, archived,
    /// project and who created the item. Minimal shows counts without words.
    pub(super) fn render_header_chips(
        &self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::components::{FactTone, item_fact_chip, role_chat_chip};
        let behavior = theme.ui_style.behavior;
        let terse = behavior.single_summary_chip;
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
        let rows = item_page_model::chat_rows(item, snapshot, &self.chats);
        let counts = item_page_model::chat_counts(&rows);
        let manager = item_page_model::manager_of(snapshot, &item.id, &self.chats);
        let branch = item_page_model::item_branch(&rows, manager.as_ref(), &self.chats);
        let manager_chip = manager.map(|manager| {
            let label = if behavior.labels == crate::ui_style::LabelMode::All {
                format!("Manager · {}", manager.title)
            } else {
                manager.title
            };
            let chat_id = manager.chat_id;
            role_chat_chip("work-item-manager-chip", "M", label, theme)
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(DetailsEvent::OpenChat(chat_id.clone()))))
        });
        let needs = item.rollup.unresolved_user_action_count;
        let needs_chip = (needs > 0 || item.effective_status == WorkItemEffectiveStatus::UserActionRequired).then(|| {
            let label = match (terse, needs) {
                (true, 0) => "!".to_owned(),
                (true, n) => n.to_string(),
                (false, 0) => "Needs you".to_owned(),
                (false, n) => format!("{n} needs you"),
            };
            item_fact_chip("work-item-needs-you-chip", None, label, FactTone::Warning, theme)
        });
        let working_chip = (counts.working > 0).then(|| {
            let label = if terse { counts.working.to_string() } else { format!("{} working", counts.working) };
            item_fact_chip("work-item-working-chip", Some(theme.busy), label, FactTone::Plain, theme)
        });
        let waiting = item.waiting_until.map(|until| format!("Waiting until {}", day_label(until)));
        let created_by = self.render_created_by(item, theme, cx);
        let directives = self.render_directive_chip(item, snapshot, theme, cx);
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(crate::components::outline_status_group(theme).children(status_pills))
            .children(manager_chip)
            .when_some(branch, |el, branch| el.child(item_fact_chip("work-item-branch-chip", None, branch, FactTone::Line, theme)))
            .children(needs_chip)
            .children(working_chip)
            .when_some(waiting, |el, label| el.child(item_fact_chip("work-item-waiting-chip", None, label, FactTone::Line, theme)))
            .when(item.archived_at.is_some(), |el| {
                el.child(item_fact_chip("work-item-archived-chip", None, "Archived", FactTone::Line, theme))
            })
            .when_some(directives, |el, chip| el.child(chip))
            .when(item.is_project, |el| el.child(item_fact_chip("work-item-project-chip", None, "Project", FactTone::Line, theme)))
            .when_some(created_by, |el, line| el.child(line))
            .into_any_element()
    }

    /// Guided's path line above the title: each ancestor, then the item's id.
    pub(super) fn render_path_line(&self, item: &WorkItemView, snapshot: &WorkOutlineSnapshot, theme: &Theme) -> Option<AnyElement> {
        if !theme.ui_style.behavior.full_breadcrumbs {
            return None;
        }
        let path = super::super::model::item_path(snapshot, &item.id);
        let ancestors: Vec<&str> = path.iter().take(path.len().saturating_sub(1)).map(|step| step.title.as_str()).collect();
        let short_id: String = item.id.chars().take(8).collect();
        let text = if ancestors.is_empty() {
            format!("item {short_id}")
        } else {
            format!("{} › {} · item {short_id}", ancestors.join(" › "), item.title)
        };
        Some(crate::components::item_path_line(text, theme).into_any_element())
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
                    ("work-item-set-lead", "Set Lead\u{2026}", RoleChoice::Lead),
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

    /// The item page's sections with the glance rail placed: beside them when
    /// the body is wide enough (`side_column_fits`), else stacked below them
    /// so a narrow Item tab keeps the sections readable and every card
    /// reachable. A paint probe records the body width; a change redraws.
    /// Before the first paint the rail sits beside, as on wide pages.
    pub(super) fn place_glance_rail(&self, sections: Vec<AnyElement>, rail: Option<Vec<AnyElement>>, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(rail) = rail else { return sections };
        let seen = self.glance_width;
        let beside = seen.is_none_or(|width| crate::components::side_column_fits(width, theme));
        let details = cx.entity().downgrade();
        let probe = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, _, cx| {
                let width = f32::from(bounds.size.width);
                if seen.is_some_and(|seen| (seen - width).abs() < 0.5) {
                    return;
                }
                let details = details.clone();
                cx.defer(move |cx| {
                    let _ = details.update(cx, |this, cx| {
                        if this.glance_width != Some(width) {
                            this.glance_width = Some(width);
                            cx.notify();
                        }
                    });
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        vec![
            div()
                .relative()
                .w_full()
                .child(crate::components::page_with_side_cards(sections, rail, beside, theme))
                .child(probe)
                .into_any_element(),
        ]
    }

    /// The glance rail beside the item page's sections (R12), on a page shown
    /// as a tab in a layout with a side column: where the item stands, its
    /// latest chat activity and (Guided) its keys. `None` elsewhere.
    pub(super) fn render_glance_rail(&self, item: &WorkItemView, snapshot: &WorkOutlineSnapshot, theme: &Theme, cx: &mut Context<Self>) -> Option<Vec<AnyElement>> {
        use crate::components::{glance_row, glance_value, key_hint, side_card, side_card_note, fact_dot};
        let behavior = theme.ui_style.behavior;
        if !(self.panel_surface && behavior.side_column) {
            return None;
        }
        let guided = behavior.labels == crate::ui_style::LabelMode::All;
        let rows = item_page_model::chat_rows(item, snapshot, &self.chats);
        let manager = item_page_model::manager_of(snapshot, &item.id, &self.chats);
        let branch = item_page_model::item_branch(&rows, manager.as_ref(), &self.chats);
        let reports_to = guided.then(|| item_page_model::reports_to(snapshot, &item.id, &self.chats)).flatten();
        let (_, status_label, status_color) = chips::status_style(item.effective_status, theme);
        let glance = side_card("work-item-glance", "At a glance", theme)
            .child(glance_row("Status", theme).child(fact_dot(status_color)).child(glance_value(status_label, false, theme)))
            .child(glance_row("Manager", theme).child(glance_value(manager.map_or_else(|| "None".to_owned(), |m| m.title), false, theme)))
            .when_some(reports_to, |el, top| el.child(glance_row("Reports to", theme).child(glance_value(top.title, false, theme))))
            .child(glance_row("Branch", theme).child(glance_value(branch.unwrap_or_else(|| "—".into()), true, theme)))
            .child(side_card_note("Behind main, quota and 7-day spend are not reported to the app yet.", theme));
        let now = chrono::Utc::now();
        let mut recent: Vec<_> = rows.into_iter().filter(|row| row.activity > 0).collect();
        recent.sort_by_key(|row| std::cmp::Reverse(row.activity));
        let activity = side_card("work-item-activity", "Activity", theme)
            .when(recent.is_empty(), |el| el.child(side_card_note("No chat activity yet.", theme)))
            .children(recent.into_iter().take(4).map(|row| {
                let color = row.status.map_or(theme.text_faint, |status| {
                    let status = crate::status_style::Status::from(status);
                    crate::status_style::status_style(status, theme.appearance).color
                });
                glance_row(super::super::required_actions::age_label(row.activity, now), theme)
                    .child(fact_dot(color))
                    .child(glance_value(row.title, false, theme))
            }));
        let keys = guided.then(|| {
            let keymap = crate::settings::current(cx).keymap;
            let bound = [
                (super::super::command::WorkOutlineCommand::StartChatForWorkItem, "start a chat"),
                (super::super::command::WorkOutlineCommand::CreateChildWorkItem, "child item"),
                (super::super::command::WorkOutlineCommand::RenameWorkItem, "rename"),
                (super::super::command::WorkOutlineCommand::OpenEffectiveInstructions, "instructions"),
                (super::super::command::WorkOutlineCommand::ShowOutlineShortcuts, "all keys"),
            ]
            .into_iter()
            .filter_map(|(command, what)| {
                let keys = crate::work_outline::hints::hint_keys(&keymap, crate::work_outline::hints::HintKey::Command(command))?;
                Some(key_hint(keys, what, theme))
            })
            .collect::<Vec<_>>();
            // A keymap with none of these bound draws no Keys card at all.
            (!bound.is_empty()).then(|| side_card("work-item-keys", "Keys", theme).children(bound).into_any_element())
        }).flatten();
        Some([glance.into_any_element(), activity.into_any_element()].into_iter().chain(keys).collect())
    }
}
