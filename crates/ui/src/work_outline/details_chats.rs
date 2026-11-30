//! The Chats and Items sections of Work Item Details: the Chats associated
//! with the item (with the Associate list) and its immediate child items. A
//! child module of `details_panel`, so it uses the surface's private state
//! directly.
use std::collections::HashSet;

use gpui::{AnyElement, Context, div, prelude::*, px};
use mast_proto::{WorkItemView, WorkOutlineSnapshot};

use super::super::chips;
use super::{DetailsEvent, WorkItemDetails};
use crate::components::SummaryChip;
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

    /// The Chats associated with the item, and the list to associate another.
    pub(super) fn render_chats_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let summary = vec![SummaryChip::neutral(item.chat_ids.len().to_string())];
        Some(self.section("chats", "Chats", summary, false, theme, cx, move |this, cx| {
            let chat_rows = item.chat_ids.iter().enumerate().map(|(ix, chat_id)| {
                let chat = this.chats.iter().find(|chat| &chat.id == chat_id);
                let label =
                    chat.map_or_else(|| format!("Missing chat · {chat_id}"), |c| c.title.clone());
                let indicator = chat.map(|c| {
                    let status = crate::status_style::Status::from(c.status);
                    crate::components::outline_chat_indicator(status, format!("work-item-chat-status-{ix}"), crate::status_style::status_style(status, theme.appearance).color, theme, cx.entity_id(), cx)
                });
                let open_id = chat_id.clone();
                let remove_id = chat_id.clone();
                let missing = chat.is_none();
                crate::components::outline_details_list_row(("work-item-chat", ix), 24.0, theme)
                    .debug_selector(move || format!("work-item-chat-{ix}"))
                    .when_some(indicator, |el, indicator| el.child(indicator))
                    .child(
                        crate::components::outline_details_chat_label(ix, label, missing, theme)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if !missing {
                                    cx.emit(DetailsEvent::OpenChat(open_id.clone()));
                                }
                            })),
                    )
                    .child(
                        crate::work_outline::hints::details_button(("work-item-chat-remove", ix), "Disassociate", theme)
                            .debug_selector(move || format!("work-item-chat-remove-{ix}"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.disassociate(remove_id.clone(), cx)
                            })),
                    )
            }).collect::<Vec<_>>();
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
                .children(chat_rows)
                .when_some(associate_list, |el, list| el.child(list))
                .into_any_element()
        }))
    }

    /// The item's immediate child items; `None` when it has none.
    pub(super) fn render_items_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let children: Vec<WorkItemView> = item
            .child_ids
            .iter()
            .filter_map(|id| snapshot.item(id).cloned())
            .filter(|child| child.archived_at.is_none())
            .collect();
        if children.is_empty() {
            return None;
        }
        let needing = children.iter().filter(|child| child.rollup.unresolved_user_action_count > 0).count();
        let mut summary = vec![SummaryChip::neutral(children.len().to_string())];
        if needing > 0 {
            summary.push(SummaryChip::attention(format!("{needing} need you")));
        }
        Some(self.section("items", "Items", summary, false, theme, cx, move |this, cx| {
            crate::components::outline_details_list(theme)
                .children(children.into_iter().enumerate().map(|(ix, child)| {
                    let (glyph, _, color) = chips::status_style(child.effective_status, theme);
                    let space_id = this.space_id.clone();
                    let item_id = child.id.clone();
                    crate::components::outline_details_list_row(("work-item-child", ix), 22.0, theme)
                        .cursor_pointer()
                        .child(div().w(px(12.0)).text_color(color).child(crate::components::outline_item_indicator(glyph, color, theme)))
                        .child(crate::components::outline_child_title(child.title, theme))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::OpenItem {
                                space_id: space_id.clone(),
                                item_id: item_id.clone(),
                            })
                        }))
                }))
                .into_any_element()
        }))
    }
}
