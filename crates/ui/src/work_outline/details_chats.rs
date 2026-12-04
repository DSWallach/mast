//! The Chats and Items sections of Work Item Details, as tables (R12): the
//! Chats of the item and its descendants (with the Associate list) and its
//! immediate child items. A child module of `details_panel`, so it uses the
//! surface's private state directly.
use std::collections::HashSet;

use gpui::{AnyElement, Context, div, prelude::*, px};
use mast_proto::{WorkItemView, WorkOutlineSnapshot};

use super::super::chips;
use super::super::{item_page_model, required_actions};
use super::{DetailsEvent, WorkItemDetails};
use super::super::section_summaries::{chats_summary, items_summary};
use crate::components::{FactTone, TableColumn, details_table, details_table_cell, details_table_row, details_table_text, item_fact_chip};
use crate::theme::Theme;

impl WorkItemDetails {
    pub(crate) fn disassociate(&mut self, chat_id: String, cx: &mut Context<Self>) {
        cx.emit(DetailsEvent::ReassociateChat {
            space_id: self.space_id.clone(),
            chat_id,
            work_item_id: None,
        });
    }

    fn associate(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.associate_open = false;
        cx.emit(DetailsEvent::ReassociateChat {
            space_id: self.space_id.clone(),
            chat_id,
            work_item_id: Some(self.item_id.clone()),
        });
        cx.notify();
    }

    /// The Chats table (R12): the item's own chats, then its descendants'
    /// live chats, with status, model, branch and age; and the list to
    /// associate another. Compact drops the Item column; Guided adds Open.
    pub(super) fn render_chats_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let rows = item_page_model::chat_rows(item, snapshot, &self.chats);
        let counts = item_page_model::chat_counts(&rows);
        let summary = chats_summary(counts.total, counts.working, counts.needs_you);
        Some(self.section("chats", "Chats", summary, false, theme, cx, move |this, cx| {
            let behavior = theme.ui_style.behavior;
            // The docked details pane (320 px at least) keeps status, chat
            // and actions; the full-page Item tab adds the rest.
            let wide = this.panel_surface;
            let show_item = wide && behavior.side_column && rows.iter().any(|row| row.item_title.is_some());
            let show_open = wide && behavior.labels == crate::ui_style::LabelMode::All;
            let now = chrono::Utc::now();
            let mut columns = vec![TableColumn::fixed("", 14.0), TableColumn::flex("Chat")];
            if show_item {
                columns.push(TableColumn::fixed("Item", 140.0));
            }
            if wide {
                columns.extend([
                    TableColumn::fixed("Model", 110.0),
                    TableColumn::fixed("Branch", 150.0),
                    TableColumn::numeric("Updated", 64.0),
                ]);
            }
            columns.push(TableColumn::fixed("", if show_open { 160.0 } else { 96.0 }));
            let col = |label: &str| columns.iter().find(|column| column.label == label).copied().expect("column");
            let chat_rows = rows.into_iter().enumerate().map(|(ix, row)| {
                let missing = row.status.is_none();
                let indicator = row.status.map(|status| {
                    let status = crate::status_style::Status::from(status);
                    crate::components::outline_chat_indicator(status, format!("work-item-chat-status-{ix}"), crate::status_style::status_style(status, theme.appearance).color, theme, cx.entity_id(), cx)
                });
                let open_id = row.chat_id.clone();
                let open_button_id = row.chat_id.clone();
                let remove_id = row.chat_id.clone();
                let updated = if row.activity > 0 { required_actions::age_label(row.activity, now) } else { "—".to_owned() };
                details_table_row(("work-item-chat", ix), theme)
                    .debug_selector(move || format!("work-item-chat-{ix}"))
                    .child(details_table_cell(&columns[0], theme).children(indicator))
                    .child(details_table_cell(&columns[1], theme).child(
                        crate::components::outline_details_chat_label(ix, row.title, missing, theme)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if !missing {
                                    cx.emit(DetailsEvent::OpenChat(open_id.clone()));
                                }
                            })),
                    ))
                    .when(show_item, |el| {
                        el.child(details_table_cell(&col("Item"), theme).child(details_table_text(row.item_title.unwrap_or_else(|| "This item".into()), true, theme)))
                    })
                    .when(wide, |el| {
                        el.child(details_table_cell(&col("Model"), theme).child(details_table_text(row.model.unwrap_or_else(|| "—".into()), true, theme)))
                            .child(details_table_cell(&col("Branch"), theme).child(details_table_text(row.branch.unwrap_or_else(|| "—".into()), true, theme)))
                            .child(details_table_cell(&col("Updated"), theme).child(details_table_text(updated, true, theme)))
                    })
                    .child(
                        details_table_cell(columns.last().expect("actions column"), theme)
                            .justify_end()
                            .when(show_open && !missing, |el| {
                                el.child(
                                    crate::work_outline::hints::details_button(("work-item-chat-open-button", ix), "Open", theme)
                                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(DetailsEvent::OpenChat(open_button_id.clone())))),
                                )
                            })
                            .when(row.own, |el| {
                                el.child(
                                    crate::work_outline::hints::details_button(("work-item-chat-remove", ix), "Disassociate", theme)
                                        .debug_selector(move || format!("work-item-chat-remove-{ix}"))
                                        .on_click(cx.listener(move |this, _, _, cx| this.disassociate(remove_id.clone(), cx))),
                                )
                            }),
                    )
            }).collect::<Vec<_>>();
            let empty = chat_rows.is_empty().then(|| {
                crate::components::outline_detail_text("No chats on this item yet. Start Chat or Associate one.".into(), 11.0, theme.text_faint, theme).p(px(8.0))
            });
            let associated: HashSet<&str> = snapshot
                .items
                .iter()
                .flat_map(|other| other.chat_ids.iter().map(String::as_str))
                .collect();
            let candidates: Vec<(String, String)> = if this.associate_open {
                this.chats
                    .iter()
                    .filter(|chat| {
                        chat.visible
                            && chat.space_id.as_deref() == Some(this.space_id.as_str())
                            && !associated.contains(chat.id.as_str())
                    })
                    .map(|chat| (chat.id.clone(), chat.title.clone()))
                    .collect()
            } else {
                Vec::new()
            };
            let associate_list = this.associate_open.then(|| {
                div()
                    .debug_selector(|| "work-item-associate-list".into())
                    .flex()
                    .flex_col()
                    .pl(px(8.0))
                    .when(candidates.is_empty(), |el| {
                        el.child(
                            crate::components::outline_detail_text("No unassociated chats in this Space".into(), 11.0, theme.text_faint, theme),
                        )
                    })
                    .children(candidates.into_iter().enumerate().map(|(ix, (id, title))| {
                        crate::components::outline_associate_chat(ix, title, theme)
                            .on_click(cx.listener(move |this, _, _, cx| this.associate(id.clone(), cx)))
                    }))
            });
            crate::components::outline_details_list(theme)
                .child(
                    div().flex().items_center().justify_end().child(
                        crate::work_outline::hints::details_button("work-item-associate-toggle", "Associate…", theme)
                            .debug_selector(|| "work-item-associate-toggle".into())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.associate_open = !this.associate_open;
                                cx.notify();
                            })),
                    ),
                )
                .child(details_table("work-item-chats-table", &columns, theme).children(chat_rows).children(empty))
                .when_some(associate_list, |el, list| el.child(list))
                .into_any_element()
        }))
    }

    /// The Items table (R12): the item's live immediate children with their
    /// status, chats, what needs you and age; Guided adds each child's Lead.
    /// `None` when it has none.
    pub(super) fn render_items_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let rows = item_page_model::child_rows(item, snapshot, &self.chats);
        if rows.is_empty() {
            return None;
        }
        let needing = rows.iter().filter(|row| row.needs_you > 0).count();
        let summary = items_summary(rows.len(), needing);
        Some(self.section("items", "Items", summary, false, theme, cx, move |this, cx| {
            // The docked details pane drops Lead and Updated to fit 320 px.
            let wide = this.panel_surface;
            let show_lead = wide && theme.ui_style.behavior.labels == crate::ui_style::LabelMode::All;
            let now = chrono::Utc::now();
            let mut columns = vec![TableColumn::flex("Item"), TableColumn::fixed("Status", 110.0)];
            if show_lead {
                columns.push(TableColumn::fixed("Lead", 120.0));
            }
            columns.extend([TableColumn::numeric("Chats", 50.0), TableColumn::numeric("Needs you", 70.0)]);
            if wide {
                columns.push(TableColumn::numeric("Updated", 64.0));
            }
            let col = |label: &str| columns.iter().find(|column| column.label == label).copied().expect("column");
            let table_rows = rows.into_iter().enumerate().map(|(ix, row)| {
                let (glyph, label, color) = chips::status_style(row.status, theme);
                let (glyph, label, color) = if row.waiting_until.is_some() { ("◷", "Waiting", theme.text_muted) } else { (glyph, label, color) };
                let space_id = this.space_id.clone();
                let item_id = row.item_id.clone();
                let chats = if row.chats.working > 0 { format!("{}/{}", row.chats.working, row.chats.total) } else { row.chats.total.to_string() };
                details_table_row(("work-item-child", ix), theme)
                    .debug_selector(move || format!("work-item-child-{ix}"))
                    .cursor_pointer()
                    .child(details_table_cell(&columns[0], theme).child(crate::components::outline_child_title(row.title, theme)))
                    .child(
                        details_table_cell(&col("Status"), theme)
                            .child(crate::components::outline_item_indicator(glyph, color, theme))
                            .child(details_table_text(label, true, theme)),
                    )
                    .when(show_lead, |el| {
                        el.child(details_table_cell(&col("Lead"), theme).child(details_table_text(row.lead.unwrap_or_else(|| "—".into()), true, theme)))
                    })
                    .child(details_table_cell(&col("Chats"), theme).child(details_table_text(chats, true, theme)))
                    .child(details_table_cell(&col("Needs you"), theme).when(row.needs_you > 0, |el| {
                        el.child(item_fact_chip("work-item-child-needs-you", None, row.needs_you.to_string(), FactTone::Warning, theme))
                    }))
                    .when(wide, |el| {
                        el.child(details_table_cell(&col("Updated"), theme).child(details_table_text(required_actions::age_label(row.updated_at, now), true, theme)))
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(DetailsEvent::OpenItem {
                            space_id: space_id.clone(),
                            item_id: item_id.clone(),
                        })
                    }))
            });
            details_table("work-item-items-table", &columns, theme).children(table_rows).into_any_element()
        }))
    }
}
