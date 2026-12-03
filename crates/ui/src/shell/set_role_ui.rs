//! "Set Manager… / Set Coordinator…": a modal front end to the engine calls
//! that already exist (Start Chat with a standing role, `AdoptManagerChat`).
//! It lays out role cards, the reports-to chain and the context-packet meter;
//! it never creates or reparents a role itself.
use super::*;

use super::work_outline_ui::WorkOutlineModal;
use crate::work_outline::actions::new_operation_id;
use mast_proto::AdoptManagerChatParams;
use crate::work_outline::set_role::{self, RoleChoice, RolePacket};

const MAX_CANDIDATES: usize = 8;

pub(super) struct SetRoleDialog {
    space_id: String,
    item_id: String,
    item_title: String,
    choice: RoleChoice,
    packet: RolePacket,
    /// The reports-to chain per role, by `RoleChoice::index`.
    chains: [Vec<String>; 2],
    refusals: [Option<String>; 2],
    /// Ordinary chats that could be adopted, newest first.
    candidates: Vec<(String, String)>,
    use_existing: bool,
    picked: Option<String>,
    submitting: bool,
    error: Option<String>,
}

impl SetRoleDialog {
    pub(super) fn is_submitting(&self) -> bool {
        self.submitting
    }

    fn refusal(&self) -> Option<&str> {
        self.refusals[self.choice.index()].as_deref()
    }
}

impl Shell {
    pub(crate) fn open_set_role(
        &mut self,
        space_id: &str,
        item_id: &str,
        choice: RoleChoice,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.read(cx);
        let snapshot = state.work_outline(space_id).snapshot().cloned();
        let refusals = [RoleChoice::Manager, RoleChoice::Coordinator]
            .map(|choice| set_role::refusal(snapshot.as_deref(), item_id, choice));
        let (item_title, packet, chains, candidates) = match snapshot.as_deref() {
            Some(snapshot) => {
                let in_a_role = |id: &str| {
                    snapshot
                        .standing_roles
                        .iter()
                        .any(|role| role.chain.iter().any(|chat| chat == id))
                };
                let mut chats: Vec<_> = state
                    .chats
                    .iter()
                    .filter(|chat| {
                        chat.space_id.as_deref() == Some(space_id)
                            && !chat.archived
                            && chat.parent_chat_id.is_none()
                            && chat.side_of.is_none()
                            && chat.scheduled_task.is_none()
                            && !in_a_role(&chat.id)
                    })
                    .collect();
                chats.sort_by_key(|chat| std::cmp::Reverse(chat.last_message_at.unwrap_or(chat.created_at)));
                (
                    snapshot.item(item_id).map(|item| item.title.clone()).unwrap_or_default(),
                    set_role::role_packet(snapshot, item_id),
                    [RoleChoice::Manager, RoleChoice::Coordinator]
                        .map(|choice| set_role::reports_to_chain(snapshot, item_id, choice)),
                    chats
                        .into_iter()
                        .take(MAX_CANDIDATES)
                        .map(|chat| (chat.id.clone(), chat.title.clone().unwrap_or_else(|| "New session".into())))
                        .collect(),
                )
            }
            None => (String::new(), RolePacket { chars: 0, limit: set_role::PACKET_LIMIT }, [Vec::new(), Vec::new()], Vec::new()),
        };
        // Start on the first role that is not refused, so the dialog opens on
        // something usable when only one of the two is.
        let choice = if refusals[choice.index()].is_some() && refusals[1 - choice.index()].is_none() {
            [RoleChoice::Manager, RoleChoice::Coordinator][1 - choice.index()]
        } else {
            choice
        };
        self.begin_work_outline_modal(
            WorkOutlineModal::SetRole(SetRoleDialog {
                space_id: space_id.to_owned(),
                item_id: item_id.to_owned(),
                item_title,
                choice,
                packet,
                chains,
                refusals,
                candidates,
                use_existing: false,
                picked: None,
                submitting: false,
                error: None,
            }),
            cx,
        );
    }

    fn submit_set_role(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(WorkOutlineModal::SetRole(dialog)) = self.work_outline_modal.as_mut() else {
            return;
        };
        if dialog.submitting || dialog.refusal().is_some() {
            return;
        }
        let (space_id, item_id) = (dialog.space_id.clone(), dialog.item_id.clone());
        let Some(kind) = dialog.choice.standing_kind() else {
            return;
        };
        if !dialog.use_existing {
            // Start a new chat: the Start Chat dialog replaces this one.
            if let Err(message) = self.open_start_chat_as(&space_id, &item_id, Some(kind), cx)
                && let Some(WorkOutlineModal::SetRole(dialog)) = self.work_outline_modal.as_mut()
            {
                dialog.error = Some(message.into());
            }
            cx.notify();
            return;
        }
        let Some(chat_id) = dialog.picked.clone() else {
            dialog.error = Some("Pick a chat to adopt".into());
            cx.notify();
            return;
        };
        dialog.submitting = true;
        dialog.error = None;
        let task = self.state.read(cx).work_outline_actions().adopt_manager_chat(AdoptManagerChatParams {
            project_item_id: item_id,
            chat_id,
            operation_id: new_operation_id(),
            target_device_id: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(_) => {
                    this.resolve_work_outline_modal(false, window, cx);
                }
                Err(error) => {
                    if let Some(WorkOutlineModal::SetRole(dialog)) = this.work_outline_modal.as_mut() {
                        dialog.submitting = false;
                        dialog.error = Some(error.message);
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

fn with_dialog(shell: &mut Shell, cx: &mut Context<Shell>, edit: impl FnOnce(&mut SetRoleDialog)) {
    if let Some(WorkOutlineModal::SetRole(dialog)) = shell.work_outline_modal.as_mut()
        && !dialog.submitting
    {
        edit(dialog);
        cx.notify();
    }
}

pub(super) fn set_role_card(dialog: &SetRoleDialog, viewport_height: f32, theme: &Theme, cx: &mut Context<Shell>) -> AnyElement {
    let variant = set_role::roles_variant();
    let mut cards = div().flex().gap(px(8.0));
    if variant == 1 {
        cards = cards.flex_col().gap(px(2.0));
    }
    for (ix, choice) in [RoleChoice::Manager, RoleChoice::Coordinator].into_iter().enumerate() {
        let selected = dialog.choice == choice;
        let refused = dialog.refusals[ix].clone();
        // TODO(A5): theme.role_border(..)
        let accent = match choice {
            RoleChoice::Manager => theme.manager_accent(),
            RoleChoice::Coordinator => theme.success,
        };
        let selector = format!("set-role-card-{}", choice.name().to_lowercase());
        let mut card = div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .when(variant != 1, |el| el.flex_1().p(px(10.0)).rounded(px(theme.ui_style.radius_roles().panel.unwrap_or(6.0))).border_1())
            .when(variant == 1, |el| el.py(px(2.0)).pl(px(8.0)).border_l_2())
            .border_color(if selected { accent } else if variant == 1 { gpui::transparent_black() } else { theme.border })
            .when(variant == 3 && selected, |el| el.bg(accent.opacity(0.1)))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).text_color(accent).child(choice.name()))
            .child(div().text_sm().text_color(theme.text_muted).child(choice.blurb()));
        if variant == 1 && !selected {
            card = div()
                .id(SharedString::from(format!("set-role-card-{}", choice.name().to_lowercase())))
                .py(px(2.0))
                .pl(px(8.0))
                .border_l_2()
                .border_color(gpui::transparent_black())
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).text_color(accent).child(choice.name()));
        }
        card = match refused {
            Some(reason) => card
                .opacity(0.55)
                .child(div().text_xs().text_color(theme.warning).child(SharedString::from(reason))),
            None => card.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                with_dialog(this, cx, |dialog| dialog.choice = choice);
            })),
        };
        cards = cards.child(card);
    }

    let chain_labels = &dialog.chains[dialog.choice.index()];
    let mut chain = div().flex().flex_col().gap(px(2.0));
    if variant == 1 {
        chain = chain.child(div().text_color(theme.text_muted).child(SharedString::from(chain_labels.join(" \u{203a} "))));
    }
    for (ix, label) in chain_labels.iter().enumerate().filter(|_| variant != 1) {
        chain = chain.child(
            div()
                .pl(px(12.0 * ix as f32))
                .text_color(if ix + 1 == chain_labels.len() { theme.text } else { theme.text_muted })
                .child(SharedString::from(format!("{} {label}", if ix == 0 { "" } else { "\u{21b3}" }))),
        );
    }

    let fraction = dialog.packet.fraction().clamp(0.0, 1.0);
    let over = dialog.packet.over();
    let meter = div()
        .debug_selector(|| "set-role-packet".into())
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(div().text_sm().text_color(theme.text_muted).child(SharedString::from(format!(
            "Context packet: {} / {} characters",
            dialog.packet.chars, dialog.packet.limit
        ))))
        .when(variant != 1, |el| el.child(
            div().h(px(if variant == 3 { 6.0 } else { 3.0 })).w_full().rounded_full().bg(theme.border).child(
                div()
                    .h_full()
                    .w(gpui::relative(fraction))
                    .rounded_full()
                    .bg(if over { theme.warning } else { theme.accent }),
            ),
        ));

    let mode = |label: &'static str, existing: bool, selector: &'static str, cx: &mut Context<Shell>| {
        let on = dialog.use_existing == existing;
        div()
            .id(selector)
            .debug_selector(|| selector.into())
            .cursor_pointer()
            .child(SharedString::from(format!("{} {label}", if on { "\u{25c9}" } else { "\u{25cb}" })))
            .on_click(cx.listener(move |this, _, _, cx| {
                with_dialog(this, cx, |dialog| dialog.use_existing = existing);
            }))
    };
    let mut existing = div().flex().flex_col().gap(px(2.0));
    if dialog.use_existing {
        if dialog.candidates.is_empty() {
            existing = existing.child(div().text_color(theme.text_muted).child("No ordinary chat in this Space can take the role."));
        }
        for (ix, (id, title)) in dialog.candidates.iter().enumerate() {
            let picked = dialog.picked.as_deref() == Some(id.as_str());
            let id = id.clone();
            let selector = format!("set-role-candidate-{ix}");
            existing = existing.child(
                div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector.clone())
                    .pl(px(16.0))
                    .cursor_pointer()
                    .text_color(if picked { theme.text } else { theme.text_muted })
                    .child(SharedString::from(format!("{} {title}", if picked { "\u{25cf}" } else { "\u{25cb}" })))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let id = id.clone();
                        with_dialog(this, cx, move |dialog| dialog.picked = Some(id));
                    })),
            );
        }
    }

    let refusal = dialog.refusal().map(str::to_owned);
    let blocked = refusal.is_some() || over;
    let submit_label = if dialog.submitting {
        "Setting…"
    } else if dialog.use_existing {
        "Adopt chat"
    } else {
        "Start new chat"
    };
    let mut submit = popover::btn_primary(theme, submit_label)
        .id("set-role-submit")
        .debug_selector(|| "set-role-submit".into());
    submit = if blocked {
        submit.opacity(0.5)
    } else {
        submit.on_click(cx.listener(|this, _, window, cx| this.submit_set_role(window, cx)))
    };

    popover::dialog_card(theme)
        .max_h(px((viewport_height - 32.0).max(160.0)))
        .overflow_hidden()
        .debug_selector(|| "set-role-dialog".into())
        .child(div().flex_none().child(popover::dialog_title(theme, &format!("Set role · {}", dialog.item_title))))
        .child(
            div()
                .id("set-role-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .mt(px(8.0))
                .child(cards)
                .child(div().flex().flex_col().gap(px(4.0)).child(div().text_sm().text_color(theme.text_muted).child("Reports to")).child(chain))
                .child(meter)
                .child(div().flex().flex_col().gap(px(4.0)).child(mode("Start a new chat", false, "set-role-mode-new", cx)).child(mode("Use an existing chat", true, "set-role-mode-existing", cx)).child(existing))
                .when_some(refusal, |body, reason| body.child(div().text_color(theme.warning).child(SharedString::from(reason))))
                .when_some(dialog.error.clone(), |body, error| body.child(div().text_color(theme.warning).child(SharedString::from(error)))),
        )
        .child(
            div()
                .flex_none()
                .mt(px(16.0))
                .flex()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_ghost(theme, "Cancel", "set-role-cancel")
                        .id("set-role-cancel")
                        .debug_selector(|| "set-role-cancel".into())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_work_outline_modal(window, cx);
                        })),
                )
                .child(submit),
        )
        .into_any_element()
}
