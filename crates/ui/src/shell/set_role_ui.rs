//! "Set Lead… / Set Coordinator…": a light popover anchored beside the item's
//! Outline row (Set Role C), a front end to the engine's item role launch
//! (Start Chat with a Lead or Coordinator role under the nearest live Manager
//! or Lead). It lays out the role cards, the reports-to chain and the
//! context-packet meter, and shows the engine's refusals inline with Start
//! disabled. "Use an existing chat" sends `AdoptManagerChat` with the role:
//! the host runs a launch's checks and moves the chat under its parent role;
//! the popover never reparents a chat itself.
//!
//! There is no scrim: Esc (the Shell's modal Escape) and a click outside the
//! card dismiss it. Left / Right / Tab move between the role cards and Enter
//! starts the picked role.
use super::*;

use gpui::{Bounds, Div, point};

use super::work_outline_ui::WorkOutlineModal;
use crate::work_outline::model::row_key;
use crate::work_outline::set_role::{self, ChainLink, RoleChoice, RolePacket};

/// Popover width, as in the mockup.
const POPOVER_WIDTH: f32 = 420.0;
/// Gap between the row's edge and the popover.
const ROW_GAP: f32 = 12.0;
/// The popover's header sits this far above the row's top, so the row lines
/// up with the role cards' first line.
const HEADER_LIFT: f32 = 14.0;

/// The role cards, two to a row: the item roles, then the check roles.
const CHOICES: [RoleChoice; 4] = RoleChoice::ALL;
/// Cards per row.
const CARDS_PER_ROW: usize = 2;

pub(super) struct SetRoleDialog {
    space_id: String,
    item_id: String,
    item_title: String,
    choice: RoleChoice,
    packet: RolePacket,
    /// The reports-to chain per role, by `RoleChoice::index`.
    chains: [Vec<ChainLink>; 4],
    refusals: [Option<String>; 4],
    /// "Use an existing chat" is picked: the chats it may use, and the pick.
    use_existing: bool,
    candidates: Vec<(String, String)>,
    /// Candidates with live Workers: hidden under Reviewer and Verifier.
    with_workers: Vec<String>,
    /// A Verifier here would run read-only under its parent: no builds.
    verifier_read_only: bool,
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

    /// The candidates the picked role may use: a check role is a leaf, so a
    /// chat that runs Workers is not offered for it.
    fn shown_candidates(&self) -> impl Iterator<Item = &(String, String)> {
        let check_role = self.choice.standing_kind().is_check_role();
        self.candidates.iter().filter(move |(id, _)| !check_role || !self.with_workers.contains(id))
    }

    /// The picked chat, while the picked role still offers it.
    fn picked_shown(&self) -> Option<String> {
        let picked = self.picked.as_deref()?;
        self.shown_candidates().any(|(id, _)| id == picked).then(|| picked.to_owned())
    }

    /// Why Start would do nothing now, if so.
    fn blocked(&self) -> bool {
        self.refusal().is_some()
            || (self.packet.over() && !self.use_existing)
            || (self.use_existing && self.picked_shown().is_none())
    }
}

/// Where the popover sits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Placement {
    /// Beside the row, with a short connector at the row's middle. In the
    /// window's lower half the popover grows up from the row (`origin` is
    /// then its bottom-left), so it never snaps away from its connector.
    Beside { origin: Point<Pixels>, connector: Point<Pixels>, upward: bool },
    /// Under the row (the Outline is too wide to fit the popover beside it).
    Below { origin: Point<Pixels> },
    /// No row on screen (the Details button with the Outline hidden).
    Floating { origin: Point<Pixels> },
}

impl Placement {
    pub(super) fn origin(self) -> Point<Pixels> {
        match self {
            Self::Beside { origin, .. } | Self::Below { origin } | Self::Floating { origin } => origin,
        }
    }
}

/// Place the popover for `row` (window bounds) in a `viewport`-sized window.
pub(super) fn placement(row: Option<Bounds<Pixels>>, viewport: gpui::Size<Pixels>) -> Placement {
    let width = px(POPOVER_WIDTH);
    let Some(row) = row else {
        return Placement::Floating {
            origin: point(((viewport.width - width) / 2.0).max(px(8.0)), px(72.0)),
        };
    };
    let beside = row.right() + px(ROW_GAP);
    if beside + width + px(8.0) <= viewport.width {
        let connector = point(row.right(), row.center().y);
        if row.center().y > viewport.height / 2.0 {
            let bottom = (row.bottom() + px(HEADER_LIFT)).min(viewport.height - px(8.0));
            return Placement::Beside { origin: point(beside, bottom), connector, upward: true };
        }
        return Placement::Beside {
            origin: point(beside, (row.top() - px(HEADER_LIFT)).max(px(8.0))),
            connector,
            upward: false,
        };
    }
    let left = (row.left() + px(24.0)).min(viewport.width - width - px(8.0)).max(px(8.0));
    Placement::Below { origin: point(left, row.bottom() + px(6.0)) }
}

impl Shell {
    pub(crate) fn open_set_role(
        &mut self,
        space_id: &str,
        item_id: &str,
        choice: RoleChoice,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.state.read(cx).work_outline(space_id).snapshot().cloned();
        let candidates = snapshot
            .as_deref()
            .map(|snapshot| set_role::adoptable_role_chats(snapshot, &self.state.read(cx).chats, space_id))
            .unwrap_or_default();
        let with_workers = snapshot
            .as_deref()
            .map(|snapshot| {
                let chats = &self.state.read(cx).chats;
                candidates
                    .iter()
                    .filter(|(id, _)| set_role::runs_live_workers(snapshot, chats, id))
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let verifier_read_only = snapshot
            .as_deref()
            .is_some_and(|snapshot| set_role::verifier_runs_read_only(snapshot, &self.state.read(cx).chats, item_id));
        let refusals = self.set_role_refusals(space_id, item_id, None, cx);
        let (item_title, packet, chains) = match snapshot.as_deref() {
            Some(snapshot) => {
                let chats = &self.state.read(cx).chats;
                (
                    snapshot.item(item_id).map(|item| item.title.clone()).unwrap_or_default(),
                    set_role::role_packet(snapshot, item_id),
                    CHOICES.map(|choice| set_role::reports_to_links(snapshot, Some(chats), item_id, choice)),
                )
            }
            None => (String::new(), RolePacket { chars: 0, limit: set_role::PACKET_LIMIT }, Default::default()),
        };
        // Start on the first role of the same kind (item role or check role)
        // that is not refused, so the popover opens on something usable when
        // the one asked for is not.
        let choice = if refusals[choice.index()].is_some() {
            CHOICES
                .into_iter()
                .find(|other| other.is_check() == choice.is_check() && refusals[other.index()].is_none())
                .unwrap_or(choice)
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
                use_existing: false,
                candidates,
                with_workers,
                verifier_read_only,
                picked: None,
                submitting: false,
                error: None,
            }),
            cx,
        );
    }

    /// The item's Outline row in window coordinates, while it is on screen.
    pub(super) fn set_role_row_bounds(&self, space_id: &str, item_id: &str, cx: &App) -> Option<Bounds<Pixels>> {
        let outline = self.overview_page.as_ref()?.read(cx).outline_entity();
        outline.read(cx).row_window_bounds(&row_key::item(space_id, item_id))
    }

    fn submit_set_role(&mut self, cx: &mut Context<Self>) {
        let Some(WorkOutlineModal::SetRole(dialog)) = self.work_outline_modal.as_mut() else {
            return;
        };
        if dialog.submitting || dialog.blocked() {
            return;
        }
        let (space_id, item_id) = (dialog.space_id.clone(), dialog.item_id.clone());
        let kind = dialog.choice.standing_kind();
        if dialog.use_existing {
            let Some(chat_id) = dialog.picked_shown() else {
                return;
            };
            dialog.submitting = true;
            dialog.error = None;
            let task = self.state.read(cx).work_outline_actions().adopt_manager_chat(mast_proto::AdoptManagerChatParams {
                project_item_id: item_id,
                chat_id: chat_id.clone(),
                operation_id: crate::work_outline::actions::new_operation_id(),
                target_device_id: None,
                role: Some(kind),
            });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                this.update(cx, |this, cx| {
                    match result {
                        Ok(_) => {
                            this.work_outline_modal = None;
                            this.work_outline_modal_focus_pending = false;
                            this.work_outline_prior_focus = None;
                            this.open_chat(chat_id, cx);
                        }
                        Err(error) => {
                            if let Some(WorkOutlineModal::SetRole(dialog)) = this.work_outline_modal.as_mut() {
                                dialog.submitting = false;
                                dialog.error = Some(error.message);
                            }
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
            return;
        }
        // Start a new chat: the Start Chat dialog replaces this popover.
        if let Err(message) = self.open_start_chat_as(&space_id, &item_id, Some(kind), cx)
            && let Some(WorkOutlineModal::SetRole(dialog)) = self.work_outline_modal.as_mut()
        {
            dialog.error = Some(message.into());
        }
        cx.notify();
    }

    /// Keys inside the popover: Left / Right / Up / Down / Tab move between
    /// the role cards, Enter starts. Esc is the Shell's modal Escape.
    fn set_role_key(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || event.is_held {
            return;
        }
        match event.keystroke.key.as_str() {
            key @ ("left" | "right" | "up" | "down" | "tab") => {
                // Cards sit in a grid: Left / Right / Tab step, Up / Down move a row.
                let step = match key {
                    "up" => CHOICES.len() - CARDS_PER_ROW,
                    "down" => CARDS_PER_ROW,
                    "left" => CHOICES.len() - 1,
                    "tab" if modifiers.shift => CHOICES.len() - 1,
                    _ => 1,
                };
                with_dialog(self, cx, |dialog| dialog.choice = CHOICES[(dialog.choice.index() + step) % CHOICES.len()]);
                cx.stop_propagation();
            }
            "enter" if !modifiers.shift => {
                self.submit_set_role(cx);
                cx.stop_propagation();
            }
            _ => {}
        }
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

impl Shell {
    /// The refusal per role, by `RoleChoice::index`. `adopting` is the chat
    /// picked under "Use an existing chat": the engine leaves it out of its
    /// parent's counts.
    fn set_role_refusals(
        &self,
        space_id: &str,
        item_id: &str,
        adopting: Option<&str>,
        cx: &Context<Self>,
    ) -> [Option<String>; 4] {
        let state = self.state.read(cx);
        let snapshot = state.work_outline(space_id).snapshot().cloned();
        CHOICES.map(|choice| set_role::refusal_with_chats(snapshot.as_deref(), &state.chats, item_id, adopting, choice))
    }
}

/// Recount the refusals after the chat to adopt (or "new chat") changes.
fn refresh_set_role_refusals(shell: &mut Shell, cx: &mut Context<Shell>) {
    let Some(WorkOutlineModal::SetRole(dialog)) = shell.work_outline_modal.as_ref() else {
        return;
    };
    let adopting = dialog.use_existing.then(|| dialog.picked_shown()).flatten();
    let refusals = shell.set_role_refusals(&dialog.space_id, &dialog.item_id, adopting.as_deref(), cx);
    with_dialog(shell, cx, |dialog| dialog.refusals = refusals);
}

fn role_key(kind: mast_proto::StandingRoleKind) -> mast_theme::RoleColorKey {
    match kind {
        mast_proto::StandingRoleKind::Coordinator => mast_theme::RoleColorKey::Coordinator,
        mast_proto::StandingRoleKind::Lead => mast_theme::RoleColorKey::Lead,
        mast_proto::StandingRoleKind::SpaceManager => mast_theme::RoleColorKey::SpaceManager,
        mast_proto::StandingRoleKind::Reviewer => mast_theme::RoleColorKey::Reviewer,
        mast_proto::StandingRoleKind::Verifier => mast_theme::RoleColorKey::Verifier,
        _ => mast_theme::RoleColorKey::ProjectManager,
    }
}

/// A short coloured edge: how a role shows its type (never a wash).
fn rail(color: gpui::Hsla, height: f32) -> Div {
    div().flex_none().w(px(3.0)).h(px(height)).rounded_full().bg(color)
}

fn small_label(theme: &Theme, text: &'static str) -> Div {
    div()
        .flex_none()
        .w(px(78.0))
        .pt(px(3.0))
        .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().secondary.unwrap_or(12.0)))
        .text_color(theme.text_muted)
        .child(text)
}

/// What a role does, in a few words, for its card.
fn card_hint(dialog: &SetRoleDialog, choice: RoleChoice) -> &'static str {
    match choice {
        RoleChoice::Verifier if dialog.verifier_read_only => set_role::VERIFIER_BUILDS_UNAVAILABLE,
        RoleChoice::Lead => "Plans and delegates",
        RoleChoice::Coordinator => "Writes and lands",
        RoleChoice::Reviewer => "Reviews, never commits",
        RoleChoice::Verifier => "Builds and tests",
    }
}

fn role_cards(dialog: &SetRoleDialog, theme: &Theme, cx: &mut Context<Shell>) -> Div {
    let mut cards = div().flex().flex_col().gap(px(8.0));
    for row in CHOICES.chunks(CARDS_PER_ROW) {
        cards = cards.child(role_card_row(dialog, row, theme, cx));
    }
    cards
}

fn role_card_row(dialog: &SetRoleDialog, row: &[RoleChoice], theme: &Theme, cx: &mut Context<Shell>) -> Div {
    let mut cards = div().flex().flex_row().gap(px(8.0));
    for &choice in row {
        let selected = dialog.choice == choice;
        let refused = dialog.refusals[choice.index()].is_some();
        let accent = theme.role_strip(role_key(choice.standing_kind()));
        let selector = format!("set-role-card-{}", choice.name().to_lowercase());
        let name = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme.text)
            .child(choice.name())
            .when(selected && !refused, |el| {
                el.child(crate::icons::icon(crate::icons::CHECK).size(px(13.0)).text_color(accent))
            })
            .when(refused, |el| {
                el.child(crate::icons::icon(crate::icons::DANGER_TRIANGLE).size(px(13.0)).text_color(theme.warning))
            });
        let card = div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(10.0))
            .py(px(9.0))
            .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(10.0)))
            .border_1()
            .border_color(if selected { accent } else { theme.border })
            .cursor_pointer()
            .when(refused && !selected, |el| el.opacity(0.6))
            .child(rail(accent, 30.0))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(name)
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().secondary.unwrap_or(12.0)))
                            .text_color(theme.text_muted)
                            .child(card_hint(dialog, choice)),
                    ),
            )
            // A refused role can still be picked: the popover then says why.
            .on_click(cx.listener(move |this, _, _, cx| {
                with_dialog(this, cx, |dialog| dialog.choice = choice);
            }));
        cards = cards.child(card);
    }
    cards
}

fn chain_row(links: &[ChainLink], theme: &Theme) -> Div {
    let mut chain = div()
        .debug_selector(|| "set-role-chain".into())
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(4.0));
    for (ix, link) in links.iter().enumerate() {
        if ix > 0 {
            chain = chain.child(
                crate::icons::icon(crate::icons::ALT_ARROW_RIGHT).size(px(12.0)).text_color(theme.text_muted),
            );
        }
        let accent = theme.role_strip(role_key(link.kind));
        chain = chain.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .pl(px(6.0))
                .pr(px(8.0))
                .py(px(3.0))
                .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(6.0)))
                .border_1()
                .border_color(if link.new { accent } else { theme.border })
                .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().secondary.unwrap_or(12.0)))
                .child(rail(accent, 14.0))
                .child(
                    div()
                        .text_color(if link.new { theme.text } else { theme.text_muted })
                        .child(SharedString::from(format!("{} \u{b7} {}", link.role_name(), link.title))),
                )
                .when(link.new, |el| {
                    el.child(div().text_color(theme.text_muted).child("new"))
                }),
        );
    }
    chain
}

fn packet_meter(packet: RolePacket, theme: &Theme) -> Div {
    let over = packet.over();
    let fill = (packet.chars as f32 / packet.limit.max(1) as f32).clamp(0.0, 1.0);
    let k = |chars: usize| format!("{:.1}k", chars as f32 / 1000.0);
    div()
        .debug_selector(|| "set-role-packet".into())
        .flex_1()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .flex_1()
                .h(px(6.0))
                .rounded_full()
                .bg(theme.border)
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(fill))
                        .rounded_full()
                        .bg(if over { theme.warning } else { theme.text_muted }),
                ),
        )
        .child(
            div()
                .flex_none()
                .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().secondary.unwrap_or(12.0)))
                .text_color(if over { theme.warning } else { theme.text_muted })
                .child(SharedString::from(format!("{} / {} chars", k(packet.chars), k(packet.limit)))),
        )
}

fn chat_mode(dialog: &SetRoleDialog, theme: &Theme, cx: &mut Context<Shell>) -> Div {
    let segment = |label: &'static str, existing: bool, selector: &'static str, cx: &mut Context<Shell>| {
        let on = dialog.use_existing == existing;
        div()
            .id(selector)
            .debug_selector(|| selector.into())
            .px(px(10.0))
            .py(px(3.0))
            .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(6.0)))
            .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().body.unwrap_or(12.5)))
            .when(on, |el| el.bg(theme.border).text_color(theme.text))
            .when(!on, |el| el.text_color(theme.text_muted))
            .cursor_pointer()
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                with_dialog(this, cx, |dialog| dialog.use_existing = existing);
                refresh_set_role_refusals(this, cx);
            }))
    };
    div()
        .flex()
        .flex_row()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(8.0)))
        .border_1()
        .border_color(theme.border)
        .child(segment("New chat", false, "set-role-mode-new", cx))
        .child(segment("Existing\u{2026}", true, "set-role-mode-existing", cx))
}

fn existing_chats(dialog: &SetRoleDialog, theme: &Theme, cx: &mut Context<Shell>) -> Div {
    let mut existing = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_wrap()
        .gap(px(4.0))
        .debug_selector(|| "set-role-existing".into());
    if dialog.shown_candidates().next().is_none() {
        existing = existing.child(
            div()
                .debug_selector(|| "set-role-existing-none".into())
                .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().body.unwrap_or(12.5)))
                .text_color(theme.text_muted)
                .child(set_role::ITEM_ROLE_NO_CANDIDATES),
        );
    }
    for (ix, (id, title)) in dialog.shown_candidates().enumerate() {
        let selector = format!("set-role-adopt:{id}");
        let picked = dialog.picked.as_deref() == Some(id.as_str());
        let id = id.clone();
        existing = existing.child(
            crate::components::outline_destination_choice(500 + ix, title.clone(), picked, theme)
                .debug_selector(move || selector.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    with_dialog(this, cx, |dialog| dialog.picked = Some(id));
                    refresh_set_role_refusals(this, cx);
                })),
        );
    }
    existing
}

/// An inline notice: the engine's refusal for the picked role, or a host
/// error. A warning edge and icon, never a wash; read out as an alert with
/// its text.
fn notice(theme: &Theme, selector: &'static str, text: String) -> gpui::Stateful<Div> {
    div()
        .id(selector)
        .role(gpui::Role::Alert)
        .aria_label(SharedString::from(text.clone()))
        .debug_selector(|| selector.into())
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(8.0)))
        .border_1()
        .border_color(theme.warning.opacity(0.55))
        .child(
            div()
                .pt(px(1.0))
                .child(crate::icons::icon(crate::icons::DANGER_TRIANGLE).size(px(14.0)).text_color(theme.warning)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().body.unwrap_or(12.5)))
                .line_height(px(17.0))
                .text_color(theme.text)
                .child(SharedString::from(text)),
        )
}

/// The popover's card: header, role cards, the picked role's blurb, the
/// Reports to / Chat / Packet rows, any refusal, and the footer.
fn set_role_card(dialog: &SetRoleDialog, viewport_height: f32, theme: &Theme, cx: &mut Context<Shell>) -> Div {
    let accent = theme.role_strip(role_key(dialog.choice.standing_kind()));
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(rail(accent, 18.0))
        .child(
            div()
                .flex_none()
                .text_size(crate::typography::ui_rems(theme.ui_style.tokens.title_size.unwrap_or(15.0)))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child("Set role"),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(theme.text_muted)
                .child(SharedString::from(format!("\u{b7} {}", dialog.item_title.trim()))),
        )
        .child(
            div()
                .id("set-role-close")
                .debug_selector(|| "set-role-close".into())
                .flex_none()
                .p(px(4.0))
                .rounded(px(theme.ui_style.tokens.chip_radius.unwrap_or(6.0)))
                .cursor_pointer()
                .hover({
                    let wash = theme.border;
                    move |el| el.bg(wash)
                })
                .child(crate::icons::icon(crate::icons::CLOSE).size(px(14.0)).text_color(theme.text_muted))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.cancel_work_outline_modal(window, cx);
                })),
        );

    let row = |label: &'static str, value: AnyElement| {
        div().flex().flex_row().items_start().gap(px(8.0)).child(small_label(theme, label)).child(value)
    };
    let mut details = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(row("Reports to", chain_row(&dialog.chains[dialog.choice.index()], theme).into_any_element()))
        .child(row("Chat", chat_mode(dialog, theme, cx).into_any_element()));
    if dialog.use_existing {
        details = details.child(row("Use", existing_chats(dialog, theme, cx).into_any_element()));
    }
    details = details.child(row("Packet", packet_meter(dialog.packet, theme).into_any_element()));

    let blocked = dialog.blocked();
    let submit_label = if dialog.submitting {
        "Setting\u{2026}".to_owned()
    } else if dialog.use_existing {
        "Use this chat".to_owned()
    } else {
        format!("Start {}", dialog.choice.name())
    };
    let submit = popover::btn_primary(theme, &submit_label)
        .id("set-role-submit")
        .debug_selector(|| "set-role-submit".into());
    let submit = if blocked {
        submit.opacity(0.45).cursor_default()
    } else {
        submit.on_click(cx.listener(|this, _, _, cx| this.submit_set_role(cx)))
    };
    // The ui-driver reads Start's state from its wrapper: `-on` when it starts.
    let submit_state = if blocked { "set-role-submit-off" } else { "set-role-submit-on" };
    let submit = div().debug_selector(move || submit_state.into()).child(submit);
    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(popover::kbd_hint(theme, "Esc"))
        .child(
            div()
                .flex_1()
                .text_size(crate::typography::ui_rems(theme.ui_style.type_roles().secondary.unwrap_or(12.0)))
                .text_color(theme.text_muted)
                .child("to cancel"),
        )
        .child(
            popover::btn_ghost(theme, "Cancel", "set-role-cancel")
                .id("set-role-cancel")
                .debug_selector(|| "set-role-cancel".into())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.cancel_work_outline_modal(window, cx);
                })),
        )
        .child(submit);

    popover::dialog_card(theme)
        .w(px(POPOVER_WIDTH))
        .p(px(16.0))
        .gap(px(12.0))
        .max_h(px((viewport_height - 16.0).max(200.0)))
        .debug_selector(|| "set-role-dialog".into())
        .child(header)
        .child(
            div()
                .id("set-role-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(role_cards(dialog, theme, cx))
                .child(popover::dialog_body(theme, dialog.choice.blurb()))
                .child(details)
                .when_some(dialog.refusal().map(str::to_owned), |body, reason| {
                    body.child(notice(theme, "set-role-refusal", reason))
                })
                .when_some(dialog.error.clone(), |body, error| body.child(notice(theme, "set-role-error", error))),
        )
        .child(footer)
}

/// The Set Role popover beside its row, with its connector. Keys go to the
/// modal focus (focused by the Shell when the popover opens); a mouse-down
/// outside the card dismisses it.
pub(super) fn set_role_popover(
    dialog: &SetRoleDialog,
    shell: &Shell,
    viewport: gpui::Size<Pixels>,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let row = shell.set_role_row_bounds(&dialog.space_id, &dialog.item_id, cx);
    let placement = placement(row, viewport);
    let accent = theme.role_strip(role_key(dialog.choice.standing_kind()));
    let card = set_role_card(dialog, f32::from(viewport.height), theme, cx);
    let card = div()
        .id("set-role-popover")
        .debug_selector(|| "set-role-popover".into())
        .occlude()
        .track_focus(&shell.work_outline_modal_focus)
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| this.set_role_key(event, cx)))
        .on_mouse_down_out(cx.listener(|this, _, window, cx| {
            this.cancel_work_outline_modal(window, cx);
        }))
        .child(crate::frost::frosted(
            theme.ui_style.tokens.panel_radius.unwrap_or(16.0),
            crate::frost::MENU_BLUR,
            card,
        ));
    let popover = gpui::deferred(
        gpui::anchored()
            .position(placement.origin())
            .anchor(if matches!(placement, Placement::Beside { upward: true, .. }) {
                gpui::Anchor::BottomLeft
            } else {
                gpui::Anchor::TopLeft
            })
            .snap_to_window_with_margin(px(8.0))
            .child(crate::motion::dialog_in("set-role-popover-in", card)),
    )
    .priority(2);
    let mut layer = div().absolute().top_0().left_0().size_0().child(popover);
    if let Placement::Beside { connector, .. } = placement {
        layer = layer.child(
            gpui::deferred(
                gpui::anchored().position(point(connector.x, connector.y - px(1.0))).child(
                    div()
                        .debug_selector(|| "set-role-connector".into())
                        .w(px(ROW_GAP))
                        .h(px(2.0))
                        .rounded_full()
                        .bg(accent),
                ),
            )
            .priority(2),
        );
    }
    layer.into_any_element()
}

#[cfg(test)]
#[path = "set_role_ui_tests.rs"]
mod tests;
