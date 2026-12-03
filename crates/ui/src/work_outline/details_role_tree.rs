//! The Details tab's role tree (Details C): a connector tree of the roles
//! around the item, to depth 3. The project's Manager or Coordinator is the
//! root, the item Leads hang under it, and Coordinators, Reviewers and
//! Verifiers sit under those. Elbow connectors (├ and └) join each node to
//! its parent. Lines and node edges use the Role colours of the parent and
//! the node; a role with no colour falls back to the border colour. A node
//! with a chat opens it.
//!
//! Standing roles come from the snapshot (`role_tree_rows`). Reviewers and
//! Verifiers are chats started under a role chat with a launch role: the
//! caller passes a chat id → role map built by [`launch_role_map`] from
//! each chat's `Chat.launch_role`.
use std::collections::HashMap;

use gpui::{AnyElement, Context, Hsla, SharedString, div, prelude::*, px};
use mast_proto::{Chat, ChatIndicator, LaunchRole, LeadDigest, StandingRoleKind, WorkOutlineSnapshot};
use mast_theme::RoleColorKey;

use super::WorkItemDetails;
use super::swarm_section::role_tree_rows;
use crate::theme::Theme;
use crate::work_outline::model::OutlineChat;
use crate::work_outline::tree_guides::GuideKind;

/// Levels the tree draws: root, Leads, and the roles under a Lead.
pub(crate) const MAX_DEPTH: usize = 3;

/// The role a node of the tree holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeRole {
    Manager,
    Coordinator,
    Lead,
    Reviewer,
    Verifier,
    Worker,
    Assistant,
    SpaceManager,
}

impl TreeRole {
    pub(crate) fn from_standing(kind: StandingRoleKind) -> Self {
        match kind {
            StandingRoleKind::Manager => Self::Manager,
            StandingRoleKind::Lead => Self::Lead,
            StandingRoleKind::Coordinator => Self::Coordinator,
            StandingRoleKind::Assistant => Self::Assistant,
            StandingRoleKind::SpaceManager => Self::SpaceManager,
            StandingRoleKind::Reviewer => Self::Reviewer,
            StandingRoleKind::Verifier => Self::Verifier,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Manager => "Manager",
            Self::Coordinator => "Coordinator",
            Self::Lead => "Lead",
            Self::Reviewer => "Reviewer",
            Self::Verifier => "Verifier",
            Self::Worker => "Worker",
            Self::Assistant => "Assistant",
            Self::SpaceManager => "Space Manager",
        }
    }

    /// Lower-case name for selectors.
    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Manager => "manager",
            Self::Coordinator => "coordinator",
            Self::Lead => "lead",
            Self::Reviewer => "reviewer",
            Self::Verifier => "verifier",
            Self::Worker => "worker",
            Self::Assistant => "assistant",
            Self::SpaceManager => "space-manager",
        }
    }

    /// The Role colours entry the node and its connectors take.
    pub(crate) fn color_key(self) -> Option<RoleColorKey> {
        match self {
            Self::Manager => Some(RoleColorKey::ProjectManager),
            Self::Coordinator => Some(RoleColorKey::Coordinator),
            Self::Lead => Some(RoleColorKey::Lead),
            Self::Reviewer => Some(RoleColorKey::Reviewer),
            Self::Verifier => Some(RoleColorKey::Verifier),
            Self::Worker => Some(RoleColorKey::Worker),
            Self::Assistant => None,
            Self::SpaceManager => Some(RoleColorKey::SpaceManager),
        }
    }

    /// The role's colour, or `None` when it has none (an Assistant, a Worker
    /// while the Worker colour is off, or a colour set to Off).
    pub(crate) fn colour(self, theme: &Theme) -> Option<Hsla> {
        let key = self.color_key()?;
        if key == RoleColorKey::Worker && !theme.worker_colour_enabled() {
            return None;
        }
        Some(theme.role_strip(key)).filter(|colour| colour.a > 0.0)
    }
}

/// Visible width of the keyboard focus ring.
const FOCUS_RING_W: f32 = 2.0;
/// The 1px border the ring is drawn over: an inset shadow starts at the
/// border's outer edge, so it spreads this much further to show its full width.
const FOCUS_RING_UNDER_BORDER: f32 = 1.0;

/// The keyboard focus ring of a role node or an accordion header: the theme's
/// focus border (`border_strong`), drawn as an inset ring so focus moves no
/// content. A full 2px shows inside the 1px border, so it reads apart from
/// the thin accent edge that marks "this chat" and from the 3px role rail.
pub(crate) fn focus_ring(theme: &Theme) -> Vec<gpui::BoxShadow> {
    vec![gpui::BoxShadow {
        color: theme.border_strong,
        offset: gpui::point(px(0.0), px(0.0)),
        blur_radius: px(0.0),
        spread_radius: px(FOCUS_RING_W + FOCUS_RING_UNDER_BORDER),
        inset: true,
    }]
}

/// The tree role for a chat's launch role, if it is one the tree shows as a
/// chat node: a Reviewer or a Verifier. Standing roles (Manager, Lead,
/// Coordinator) come from the snapshot instead.
pub(crate) fn tree_role_for_launch(role: LaunchRole) -> Option<TreeRole> {
    match role {
        LaunchRole::Reviewer => Some(TreeRole::Reviewer),
        LaunchRole::Verifier => Some(TreeRole::Verifier),
        _ => None,
    }
}

/// Chat id → tree role, from each chat's `Chat.launch_role`. Chats launched
/// before roles were stored carry none and stay out of the tree.
pub(crate) fn launch_role_map(chats: &[Chat]) -> HashMap<String, TreeRole> {
    chats
        .iter()
        .filter_map(|chat| Some((chat.id.clone(), tree_role_for_launch(chat.launch_role?)?)))
        .collect()
}

/// One node: who holds which role, where it sits and how it is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleTreeNode {
    pub depth: usize,
    pub role: TreeRole,
    pub title: String,
    pub chat_id: Option<String>,
    pub state: &'static str,
    pub summary: String,
    pub blockers: usize,
    /// The chat the Details tab sits beside.
    pub is_self: bool,
}

impl RoleTreeNode {
    /// Blocked, failing, or holding blockers.
    pub(crate) fn needs_attention(&self) -> bool {
        self.blockers > 0 || matches!(self.state, "blocked" | "failing")
    }

    /// A Reviewer or Verifier that is running or waiting: a review is due.
    pub(crate) fn review_due(&self) -> bool {
        matches!(self.role, TreeRole::Reviewer | TreeRole::Verifier) && matches!(self.state, "working" | "waiting")
    }
}

fn chat_state(status: ChatIndicator) -> &'static str {
    match status {
        ChatIndicator::Working => "working",
        ChatIndicator::AwaitingInput => "waiting",
        ChatIndicator::Errored => "failing",
        ChatIndicator::Completed => "done",
        ChatIndicator::Idle => "idle",
    }
}

/// The tree around `item_id`: its standing roles in `role_tree_rows` order,
/// each followed by the launch-role chats started under its chat, one level down.
/// Nothing deeper than [`MAX_DEPTH`] levels is listed.
pub(crate) fn role_tree_nodes(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    digests: &[LeadDigest],
    chats: &[OutlineChat],
    launch_roles: &HashMap<String, TreeRole>,
    self_chat: Option<&str>,
) -> Vec<RoleTreeNode> {
    let holders: std::collections::HashSet<&str> =
        snapshot.standing_roles.iter().filter_map(|role| role.current_chat_id.as_deref()).collect();
    let mut nodes = Vec::new();
    for row in role_tree_rows(snapshot, item_id, digests) {
        if row.depth >= MAX_DEPTH {
            continue;
        }
        let chat = row.chat_id.as_deref().and_then(|id| chats.iter().find(|chat| chat.id == id));
        // A Reviewer or Verifier whose chat is archived has left its item, as
        // the registry rules: the tree drops it, as the Outline drops its rail.
        if row.kind.is_check_role() && chat.is_some_and(|chat| chat.archived) {
            continue;
        }
        // A role whose chat errored is failing, whatever its digest says.
        let state = match chat.map(|chat| chat.status) {
            Some(ChatIndicator::Errored) if row.state != "blocked" => "failing",
            _ => row.state,
        };
        let depth = row.depth;
        let parent_chat = row.chat_id.clone();
        nodes.push(RoleTreeNode {
            depth,
            role: TreeRole::from_standing(row.kind),
            title: row.item_title,
            is_self: self_chat.is_some() && row.chat_id.as_deref() == self_chat,
            chat_id: row.chat_id,
            state,
            summary: row.summary,
            blockers: row.blockers,
        });
        let Some(parent_chat) = parent_chat.filter(|_| depth + 1 < MAX_DEPTH) else { continue };
        let mut marked: Vec<&OutlineChat> = chats
            .iter()
            .filter(|chat| chat.parent_chat_id.as_deref() == Some(parent_chat.as_str()))
            .filter(|chat| !chat.archived && !holders.contains(chat.id.as_str()))
            .collect();
        marked.sort_by_key(|chat| std::cmp::Reverse(chat.activity));
        for chat in marked {
            let Some(role) = launch_roles.get(&chat.id).copied() else { continue };
            nodes.push(RoleTreeNode {
                depth: depth + 1,
                role,
                title: chat.title.clone(),
                chat_id: Some(chat.id.clone()),
                state: chat_state(chat.status),
                summary: String::new(),
                blockers: 0,
                is_self: self_chat == Some(chat.id.as_str()),
            });
        }
    }
    nodes
}

/// The guide cells to the left of each node, one per column `0..depth`: the
/// parent's column holds the elbow (`Tee` when a later sibling follows,
/// `Last` for the last child); an older ancestor's column holds `Continue`
/// while that ancestor still has a later child below, else nothing.
pub(crate) fn connector_guides(depths: &[usize]) -> Vec<Vec<Option<GuideKind>>> {
    // Whether a node at `depth` follows row `ix` before the subtree that
    // holds `ix` at that depth ends.
    let later_at = |ix: usize, depth: usize| {
        depths[ix + 1..].iter().take_while(|d| **d >= depth).any(|d| *d == depth)
    };
    depths
        .iter()
        .enumerate()
        .map(|(ix, depth)| {
            (0..*depth)
                .map(|column| {
                    let child_depth = column + 1;
                    if child_depth == *depth {
                        Some(if later_at(ix, child_depth) { GuideKind::Tee } else { GuideKind::Last })
                    } else {
                        later_at(ix, child_depth).then_some(GuideKind::Continue)
                    }
                })
                .collect()
        })
        .collect()
}

/// Width of one guide column, and where its line and elbow sit.
const COLUMN: f32 = 18.0;
const LINE_X: f32 = 8.0;
const LINE_W: f32 = 2.0;
/// The elbow meets the node's first line.
const ELBOW_Y: f32 = 19.0;
/// Space above and below each node card; the guides run through it.
const ROW_PAD: f32 = 3.0;
/// The state chip: its side padding and its dot.
const CHIP_PAD_X: f32 = 7.0;
const CHIP_DOT: f32 = 6.0;
/// A node card: the gap between its head's parts and between its lines, its
/// padding, and the width of its role rail.
const HEAD_GAP: f32 = 6.0;
const LINE_GAP: f32 = 3.0;
const CARD_PAD_X: f32 = 10.0;
const CARD_PAD_Y: f32 = 7.0;
const RAIL_W: f32 = 3.0;

fn guide_cell(cell: Option<GuideKind>, colour: Hsla, selector: Option<String>) -> gpui::Div {
    let line = || div().absolute().left(px(LINE_X)).w(px(LINE_W)).bg(colour);
    let arm = || div().absolute().left(px(LINE_X)).top(px(ELBOW_Y)).right(px(0.0)).h(px(LINE_W)).bg(colour);
    let cell_div = div().relative().flex_none().w(px(COLUMN));
    let cell_div = match selector {
        Some(selector) => cell_div.debug_selector(move || selector.clone()),
        None => cell_div,
    };
    match cell {
        None => cell_div,
        Some(GuideKind::Continue) => cell_div.child(line().top(px(0.0)).bottom(px(0.0))),
        Some(GuideKind::Tee) => cell_div.child(line().top(px(0.0)).bottom(px(0.0))).child(arm()),
        Some(GuideKind::Last) => cell_div.child(line().top(px(0.0)).h(px(ELBOW_Y + LINE_W))).child(arm()),
    }
}

fn state_tone(state: &str, theme: &Theme) -> Hsla {
    match state {
        "blocked" | "failing" => theme.danger,
        "working" | "in progress" => theme.accent,
        "waiting" | "handing off" => theme.warning,
        "done" => theme.success,
        _ => theme.text_muted,
    }
}

fn state_chip(state: &'static str, theme: &Theme) -> gpui::Div {
    let tone = state_tone(state, theme);
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(Theme::SPACE_XS))
        .px(px(CHIP_PAD_X))
        .py(px(Theme::TEXT_STACK_GAP))
        .rounded_full()
        .border_1()
        .border_color(tone.opacity(0.45))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .text_color(tone)
        .child(div().size(px(CHIP_DOT)).rounded_full().bg(tone))
        .child(SharedString::from(state))
}

impl WorkItemDetails {
    /// The connector tree for the Details tab; `None` when no role sits
    /// around the item.
    pub(super) fn render_connector_tree(&mut self, nodes: &[RoleTreeNode], theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if nodes.is_empty() {
            return None;
        }
        let depths: Vec<usize> = nodes.iter().map(|node| node.depth).collect();
        let guides = connector_guides(&depths);
        let fallback = theme.border_strong;
        // The colour of the nearest node above at each depth: a column's line
        // belongs to the node it hangs from.
        let mut owners: Vec<Hsla> = Vec::with_capacity(MAX_DEPTH);
        let mut tree = div()
            .id("details-role-tree")
            .debug_selector(|| "details-role-tree".into())
            .flex()
            .flex_col();
        for (ix, (node, cells)) in nodes.iter().zip(guides).enumerate() {
            let colour = node.role.colour(theme);
            owners.truncate(node.depth);
            let row_cells: Vec<gpui::Div> = cells
                .into_iter()
                .enumerate()
                .map(|(column, cell)| {
                    let line = owners.get(column).copied().unwrap_or(fallback);
                    let selector = (column + 1 == node.depth).then(|| format!("details-role-elbow-d{}-{ix}", node.depth));
                    guide_cell(cell, line, selector)
                })
                .collect();
            owners.push(colour.unwrap_or(fallback));
            let card = self.role_node_card(ix, node, colour, theme, cx);
            tree = tree.child(
                div()
                    .debug_selector(move || format!("details-role-row-{ix}"))
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .children(row_cells)
                    .child(div().flex_1().min_w_0().py(px(ROW_PAD)).child(card)),
            );
        }
        Some(tree.into_any_element())
    }

    fn role_node_card(
        &mut self,
        ix: usize,
        node: &RoleTreeNode,
        colour: Option<Hsla>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selector = format!("details-role-node-{}-{ix}", node.role.slug());
        let label_colour = colour.map_or(theme.text_muted, |colour| theme.identity_foreground(colour));
        let mut head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(HEAD_GAP))
            .child(
                div()
                    .flex_none()
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(label_colour)
                    .child(SharedString::from(node.role.label().to_uppercase())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::typography::ui_rems(crate::settings::widgets::ROW_TITLE_SIZE))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(SharedString::from(node.title.clone())),
            );
        if node.is_self {
            head = head.child(
                div()
                    .flex_none()
                    .px(px(HEAD_GAP))
                    .rounded(px(Theme::CONTROL_RADIUS))
                    .bg(theme.accent_wash)
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .text_color(theme.accent)
                    .child("this chat"),
            );
        }
        head = head.child(state_chip(node.state, theme));
        let mut body = div().flex_1().min_w_0().flex().flex_col().gap(px(LINE_GAP)).px(px(CARD_PAD_X)).py(px(CARD_PAD_Y)).child(head);
        if !node.summary.is_empty() {
            body = body.child(
                div()
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(node.summary.lines().next().unwrap_or("").to_owned())),
            );
        }
        if node.blockers > 0 {
            body = body.child(
                div()
                    .px(px(CHIP_PAD_X))
                    .py(px(LINE_GAP))
                    .rounded(px(Theme::CONTROL_RADIUS))
                    .bg(theme.danger.opacity(0.1))
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .text_color(theme.danger)
                    .child(SharedString::from(format!(
                        "{} blocker{}",
                        node.blockers,
                        if node.blockers == 1 { "" } else { "s" }
                    ))),
            );
        }
        // Screen readers (and the UI driver) read a node as its role, title
        // and state; one that opens a chat is a button the keyboard reaches.
        let label = format!("{}: {}, {}", node.role.label(), node.title, node.state);
        // The role shows as an edge on the card, never a tint behind it.
        let mut card = div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .flex()
            .flex_row()
            .items_stretch()
            .overflow_hidden()
            .rounded(px(Theme::PANEL_RADIUS))
            .border_1()
            .border_color(if node.is_self { theme.accent.opacity(0.6) } else { theme.border })
            .bg(theme.surface_card)
            .child(div().flex_none().w(px(RAIL_W)).bg(colour.unwrap_or(theme.border)))
            .child(body);
        if let Some(chat) = node.chat_id.clone() {
            let ring = focus_ring(theme);
            card = card
                .role(gpui::Role::Button)
                .aria_label(SharedString::from(format!("Open chat, {label}")))
                .tab_index(0)
                .focus_visible(move |style| style.shadow(ring.clone()))
                .cursor_pointer()
                .hover(|el| el.bg(theme.surface_raised_hover))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(super::DetailsEvent::OpenChat(chat.clone()))));
        } else {
            card = card.role(gpui::Role::Group).aria_label(SharedString::from(label));
        }
        card
    }
}

#[cfg(test)]
#[path = "details_role_tree_tests.rs"]
mod tests;
