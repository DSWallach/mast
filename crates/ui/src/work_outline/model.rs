//! Pure Outline view model: flattens per-Space snapshots plus the live Chat
//! list into the visible row list the virtualized Outline renders.
//!
//! Rules (spec "Integrate with the existing overview", m0-contract §7):
//! - More than one Space: one collapsible root per Space. One (or zero)
//!   Space: items sit at depth 0, no root row.
//! - Work items nest by the snapshot's repaired tree; Chats sit under the
//!   item they are associated with, in their own Space's snapshot only.
//! - Child Chats (`parent_chat_id`) nest under their parent Chat when the
//!   parent is shown, otherwise under their own association or
//!   Unassociated Chats. They never disappear.
//! - Every other visible Chat lands under "Unassociated Chats" (per Space;
//!   projectless Chats only in the All-spaces view). A Space whose outline
//!   is not loaded still shows all its Chats there.
//! - An assignment whose Chat row is gone renders as an inspectable
//!   "missing chat" row under its item.
//! - Archived items are excluded unless `show_archived`; completed items are
//!   excluded while `hide_completed`. An excluded item still shows when its
//!   child item has something visible, so nothing below it vanishes. An
//!   archived item's Chats alone do not keep it in view: they move to
//!   Unassociated Chats.
//! - A Space the user hid from the Outline (`OutlineSpace::hidden`, multi-
//!   Space only) renders nothing, and its Chats are skipped rather than
//!   moved to the projectless group. With `show_hidden_spaces` it shows as a
//!   bare (childless) root row so it can be unhidden.
//! - A non-empty query keeps matches, their ancestors, and everything under a
//!   matching item; collapse state is ignored while searching.
//! - Collapsing a row hides its children except pinned sessions (Chats, or a
//!   Manager whose Chat is pinned) that sit directly under it. A collapsed
//!   ancestor further up hides the whole branch, pins included.
//!
//! Rows are keyed by stable strings ([`row_key`]) so selection and collapse
//! survive snapshot refreshes.
use std::collections::{HashMap, HashSet};

use mast_proto::{ChatIndicator, StandingRoleKind, StandingRoleState};

use super::store::{
    WorkItemEffectiveStatus, WorkItemStatus, WorkItemView, WorkOutlineLoad, WorkOutlineSnapshot,
};

/// Key of the projectless "Unassociated Chats" group (All-spaces view).
pub(crate) const PROJECTLESS_GROUP_KEY: &str = "unassoc:";

/// Stable row keys. Items carry their Space so two Spaces can never collide.
pub(crate) mod row_key {
    pub(crate) fn space(space_id: &str) -> String {
        format!("space:{space_id}")
    }
    pub(crate) fn item(space_id: &str, item_id: &str) -> String {
        format!("item:{space_id}:{item_id}")
    }
    pub(crate) fn chat(chat_id: &str) -> String {
        format!("chat:{chat_id}")
    }
    pub(crate) fn unassociated(space_id: Option<&str>) -> String {
        match space_id {
            Some(space_id) => format!("unassoc:{space_id}"),
            None => super::PROJECTLESS_GROUP_KEY.to_string(),
        }
    }
    pub(crate) fn notice(space_id: &str) -> String {
        format!("notice:{space_id}")
    }
    /// The Space Manager's own row (roles not combined with their item).
    /// A Space's Daily Briefing row (first under its Space).
    pub(crate) fn briefing(space_id: &str) -> String {
        format!("briefing:{space_id}")
    }
    pub(crate) fn space_manager(space_id: &str) -> String {
        format!("space-manager:{space_id}")
    }
    /// A project's Manager row: stable across hand-offs, which change only
    /// the Chat behind it.
    pub(crate) fn manager(space_id: &str, item_id: &str) -> String {
        format!("manager:{space_id}:{item_id}")
    }
    /// An item's Coordinator row (same stability as the Manager's).
    pub(crate) fn coordinator(space_id: &str, item_id: &str) -> String {
        format!("coordinator:{space_id}:{item_id}")
    }
    /// The row key of the `kind` role of an item.
    pub(crate) fn role(kind: super::RoleRowKind, space_id: &str, item_id: &str) -> String {
        if kind.is_coordinator() {
            coordinator(space_id, item_id)
        } else {
            manager(space_id, item_id)
        }
    }
}

/// One Space the Outline shows, with its current load state.
#[derive(Debug, Clone)]
pub(crate) struct OutlineSpace {
    pub id: String,
    pub label: String,
    pub load: WorkOutlineLoad,
    /// Hidden from the Outline by the user (device-local view state). Only
    /// meaningful with more than one Space.
    pub hidden: bool,
}

/// The Chat facts a row needs, copied in by the Overview (which owns link
/// status and staleness) so this module stays GUI-free.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutlineChat {
    pub id: String,
    pub space_id: Option<String>,
    pub parent_chat_id: Option<String>,
    pub title: String,
    pub status: ChatIndicator,
    pub archived: bool,
    pub stale: bool,
    pub branch: Option<String>,
    /// Model/harness label (same text as the Overview's model badge).
    pub harness: Option<String>,
    pub pr_number: Option<u64>,
    /// Whether the Overview's Chat filters (archived, stale, repo) let it
    /// show. Hidden Chats are skipped silently; Chats missing from the list
    /// altogether are "dangling".
    pub visible: bool,
    /// Last activity, unix millis; newer unpinned chats sort first.
    pub activity: i64,
    /// Mast agent-tool calls that failed in the session's last completed turn.
    pub tool_failures: Option<mast_proto::ToolFailures>,
    /// The role the Chat was launched in; picks its row's rail and label
    /// (Reviewer, Verifier, ...). `None` for a Chat launched before roles
    /// were stored.
    pub launch_role: Option<mast_proto::LaunchRole>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OutlineOptions {
    pub pinned_chats: HashSet<String>,
    pub hide_completed: bool,
    /// Keep only paths leading to visible chats.
    pub attention_only: bool,
    pub show_archived: bool,
    /// Trimmed, lowercased search text; empty matches everything.
    pub query: String,
    /// The All-spaces view: projectless Chats are listed.
    pub all_spaces: bool,
    /// Show hidden Spaces as bare, dimmed root rows (to unhide them).
    pub show_hidden_spaces: bool,
    /// Fold an item's only live Chat into the item's row. The Outline view
    /// turns it on; model-level callers get the plain item + Chat rows.
    pub compact_single_chat: bool,
    /// Pinned sessions stay listed under a collapsed row at any depth.
    pub pinned_always_visible: bool,
    /// Fold a live Manager or Coordinator Chat into its work item's row
    /// (`combineRoleWithItem`). Off at model level; the Outline view sets it.
    pub combine_role_with_item: bool,
    /// Spaces with a Daily Briefing today, by Space id, with their open
    /// asks: each gets a "Briefing" row first under its Space.
    pub briefing_spaces: std::collections::BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeTone {
    Muted,
    Warning,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ItemRow {
    pub space_id: String,
    pub item_id: String,
    pub title: String,
    pub waiting_until: Option<i64>,
    pub status: WorkItemStatus,
    pub effective_status: WorkItemEffectiveStatus,
    pub unresolved_actions: u32,
    pub chat_count: u32,
    pub has_references: bool,
    /// Associated Chats whose captured execution configuration differs from
    /// the item's current one (`executionExceptions`).
    pub execution_exceptions: u32,
    /// `(linked, current)` template revisions of a project whose template
    /// moved on (the "Template changed" chip).
    pub template_changed: Option<(u32, u32)>,
    /// Follows its container's rules (`templateNodeId`): the subtle
    /// "Follows template" mark on the row.
    pub follows_template: bool,
    /// Subtree rollup (descendant status totals, Milestone 4).
    pub rollup: mast_proto::WorkItemRollup,
    /// Pending instruction proposals targeting this item (Milestone 4).
    pub pending_proposals: usize,
    pub archived: bool,
    /// Shown only because something below it is visible.
    pub kept_for_descendants: bool,
    /// The item's only Chat, folded into this row (see [`compactable_chat`]).
    /// Its own row is not emitted; its key resolves to this row.
    pub compact_chat: Option<ChatRow>,
    /// The item's live Manager or Coordinator, folded into this row when
    /// `combine_role_with_item` is on. Its own row is not emitted; its keys
    /// and its Chat's key resolve to this row.
    pub combined_role: Option<Box<RoleRow>>,
    /// The combined role's Chat, so the row opens it like a compact Chat.
    pub combined_chat: Option<Box<ChatRow>>,
    /// Keys of the combined role's own sub-rows among this row's children:
    /// all a pinned combined row carries when it is hoisted out of a
    /// collapsed ancestor, as the role row would have.
    pub combined_kid_keys: Vec<String>,
}

impl ItemRow {
    /// The Chat folded into this row: a compact single Chat, or the Chat of
    /// the combined role. Either way the row opens it and its key resolves here.
    pub(crate) fn folded_chat(&self) -> Option<&ChatRow> {
        self.compact_chat.as_ref().or(self.combined_chat.as_deref())
    }

    pub(crate) fn needs_user_action(&self) -> bool {
        self.effective_status == WorkItemEffectiveStatus::UserActionRequired
            || self.unresolved_actions > 0
    }
}

/// Which standing role a [`RoleRow`] stands for, and at what level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoleRowKind {
    ProjectManager,
    ProjectCoordinator,
    Lead,
    ItemCoordinator,
}

impl RoleRowKind {
    /// The row kind for a standing role of `role` on an item, or `None` for a
    /// kind the Outline shows no row for.
    pub(crate) fn for_role(role: StandingRoleKind, is_project: bool) -> Option<Self> {
        match (role, is_project) {
            (StandingRoleKind::Manager, true) => Some(Self::ProjectManager),
            (StandingRoleKind::Manager, false) => Some(Self::Lead),
            // An item's Lead; a project has none.
            (StandingRoleKind::Lead, false) => Some(Self::Lead),
            (StandingRoleKind::Coordinator, true) => Some(Self::ProjectCoordinator),
            (StandingRoleKind::Coordinator, false) => Some(Self::ItemCoordinator),
            _ => None,
        }
    }

    pub(crate) fn is_project(self) -> bool {
        matches!(self, Self::ProjectManager | Self::ProjectCoordinator)
    }

    pub(crate) fn is_coordinator(self) -> bool {
        matches!(self, Self::ProjectCoordinator | Self::ItemCoordinator)
    }

    /// The Role colours entry (Settings → Appearance) this row paints with.
    /// Project and Item Coordinators share the one Coordinator entry.
    pub(crate) fn color_key(self) -> mast_theme::RoleColorKey {
        use mast_theme::RoleColorKey;
        match self {
            Self::ProjectManager => RoleColorKey::ProjectManager,
            Self::Lead => RoleColorKey::Lead,
            Self::ProjectCoordinator | Self::ItemCoordinator => RoleColorKey::Coordinator,
        }
    }

    /// "Manager", "Lead" or "Coordinator".
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ProjectManager => "Manager",
            Self::Lead => "Lead",
            Self::ProjectCoordinator | Self::ItemCoordinator => "Coordinator",
        }
    }
}

/// The role a row's rail and label show (Outline C). Standing role rows map
/// from their [`RoleRowKind`]; a Chat maps from its role marker through
/// [`LAUNCH_ROLE_ROWS`], so a new role is one table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowRole {
    Coordinator,
    Manager,
    Lead,
    Reviewer,
    Verifier,
    Worker,
}

/// A Chat's role marker and the row role it draws. The Assistant (and a role
/// this build does not know) draws none.
pub(crate) const LAUNCH_ROLE_ROWS: [(mast_proto::LaunchRole, RowRole); 6] = [
    (mast_proto::LaunchRole::Coordinator, RowRole::Coordinator),
    (mast_proto::LaunchRole::Manager, RowRole::Manager),
    (mast_proto::LaunchRole::Lead, RowRole::Lead),
    (mast_proto::LaunchRole::Reviewer, RowRole::Reviewer),
    (mast_proto::LaunchRole::Verifier, RowRole::Verifier),
    (mast_proto::LaunchRole::Worker, RowRole::Worker),
];

impl RowRole {
    pub(crate) const ALL: [RowRole; 6] = [
        Self::Coordinator,
        Self::Manager,
        Self::Lead,
        Self::Reviewer,
        Self::Verifier,
        Self::Worker,
    ];

    pub(crate) fn of_kind(kind: RoleRowKind) -> Self {
        match kind {
            RoleRowKind::ProjectManager => Self::Manager,
            RoleRowKind::Lead => Self::Lead,
            RoleRowKind::ProjectCoordinator | RoleRowKind::ItemCoordinator => Self::Coordinator,
        }
    }

    pub(crate) fn of_launch_role(role: mast_proto::LaunchRole) -> Option<Self> {
        LAUNCH_ROLE_ROWS
            .iter()
            .find(|(launch, _)| *launch == role)
            .map(|(_, row)| *row)
    }

    /// The Role colours entry (Settings → Appearance) the rail paints with.
    pub(crate) fn color_key(self) -> mast_theme::RoleColorKey {
        use mast_theme::RoleColorKey;
        match self {
            Self::Coordinator => RoleColorKey::Coordinator,
            Self::Manager => RoleColorKey::ProjectManager,
            Self::Lead => RoleColorKey::Lead,
            Self::Reviewer => RoleColorKey::Reviewer,
            Self::Verifier => RoleColorKey::Verifier,
            Self::Worker => RoleColorKey::Worker,
        }
    }

    /// The row's label text.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Coordinator => "Coordinator",
            Self::Manager => "Manager",
            Self::Lead => "Lead",
            Self::Reviewer => "Reviewer",
            Self::Verifier => "Verifier",
            Self::Worker => "Worker",
        }
    }
}

/// A Manager or Coordinator row: first among its item's children. A
/// placeholder until the first message creates the Chat (`chat_id` is `None`);
/// afterwards it stands for whichever Chat currently holds the role.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RoleRow {
    pub kind: RoleRowKind,
    pub space_id: String,
    pub item_id: String,
    /// The item's title, for the "Lead · <item>" label of an item role.
    pub item_title: String,
    pub chat_id: Option<String>,
    /// The holder's model label (the Overview's model badge); `None` until
    /// the Chat exists.
    pub model: Option<String>,
    pub status: Option<ChatIndicator>,
    /// The holder's chat title; `None` until the Chat exists.
    pub title: Option<String>,
    /// A hand-off is in flight (`StandingRoleState::HandingOff`).
    pub handing_off: bool,
}

impl RoleRow {
    /// The holder's title, else the role name ("Manager", "Lead", "Coordinator").
    pub(crate) fn label(&self) -> &str {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| self.kind.name())
    }

    /// [`Self::label`], with an item role's fallback naming its item:
    /// "Lead \u{b7} <item>".
    pub(crate) fn display_label(&self) -> String {
        let label = self.label();
        if self.title.as_deref().is_some_and(|t| !t.trim().is_empty())
            || self.kind.is_project()
            || self.item_title.trim().is_empty()
        {
            label.to_owned()
        } else {
            format!("{label} \u{b7} {}", self.item_title.trim())
        }
    }

    pub(crate) fn is_placeholder(&self) -> bool {
        self.chat_id.is_none()
    }
}

/// The Space Manager (option C). With roles combined with their item it
/// folds into its Space's row: the Space row gains the role's rail, a
/// "Space Manager \u{b7} <state>" sub-line and an SM chip. Otherwise it is
/// the Space's first row, with the same rail, sub-line and chip. A
/// placeholder until the chat is first opened (`chat_id` is `None`). The
/// role's chat is never an ordinary Chat row; its children sit under the
/// Space (combined) or under the Space Manager's row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpaceManagerRow {
    pub space_id: String,
    pub chat_id: Option<String>,
    /// The holder's chat title; `None` until the chat exists.
    pub title: Option<String>,
    pub status: Option<ChatIndicator>,
    /// A hand-off is in flight (`StandingRoleState::HandingOff`).
    pub handing_off: bool,
}

impl SpaceManagerRow {
    /// The own row's label: the holder's title, else "Space Manager".
    pub(crate) fn label(&self) -> &str {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or("Space Manager")
    }

    pub(crate) fn is_placeholder(&self) -> bool {
        self.chat_id.is_none()
    }

    /// The sub-line's state word.
    pub(crate) fn state_label(&self) -> &'static str {
        if self.handing_off {
            return "handing off";
        }
        match self.status {
            None => "starts when opened",
            Some(ChatIndicator::Working) => "working",
            Some(ChatIndicator::AwaitingInput) => "needs you",
            Some(ChatIndicator::Errored) => "error",
            Some(_) => "idle",
        }
    }
}

/// The Space's enabled Space Manager, as the Space row shows it. `None`
/// when the role is off. The placeholder is chrome: filtered and searched
/// views leave it out.
fn space_manager_row(
    space_id: &str,
    snapshot: &WorkOutlineSnapshot,
    chats: &HashMap<&str, &OutlineChat>,
    options: &OutlineOptions,
) -> Option<SpaceManagerRow> {
    let role = snapshot
        .standing_roles
        .iter()
        .find(|role| role.is_enabled_space_manager())?;
    let chat_id = role.current_chat_id.clone();
    if chat_id.is_none() && (options.attention_only || !options.query.is_empty()) {
        return None;
    }
    let status = chat_id
        .as_deref()
        .map(|id| chats.get(id).map_or(ChatIndicator::Idle, |chat| chat.status));
    let title = chat_id.as_deref().and_then(|id| chats.get(id)).map(|chat| chat.title.clone());
    Some(SpaceManagerRow {
        space_id: space_id.to_owned(),
        chat_id,
        title,
        status,
        handing_off: role.state == StandingRoleState::HandingOff,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatRow {
    pub chat: OutlineChat,
    /// `(space id, item id)` the Chat is associated with, if any.
    pub work_item: Option<(String, String)>,
    /// The assignment survives but the Chat row is gone.
    pub dangling: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OutlineRowKind {
    Space {
        space_id: String,
        label: String,
        /// Hidden from the Outline, shown only while hidden projects are
        /// revealed (dimmed, no children).
        hidden: bool,
    },
    Item(ItemRow),
    Role(RoleRow),
    /// The Space Manager's own row, first under its Space, when roles are
    /// not combined with their item.
    SpaceManager(SpaceManagerRow),
    /// The Space's Daily Briefing: a plain row (no role stripe, D-68), first
    /// under its Space, with the edition's open asks as a badge.
    Briefing {
        space_id: String,
        asks: usize,
    },
    Chat(ChatRow),
    Unassociated {
        space_id: Option<String>,
        label: String,
    },
    Notice {
        space_id: String,
        text: String,
        tone: NoticeTone,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutlineRow {
    pub key: String,
    pub depth: u16,
    /// Index of the parent row in [`OutlineModel::rows`].
    pub parent: Option<usize>,
    pub has_children: bool,
    pub collapsed: bool,
    /// Direct children (items, chats, notices) whether or not collapsed.
    pub child_count: usize,
    pub kind: OutlineRowKind,
}

impl OutlineRow {
    pub(crate) fn item(&self) -> Option<&ItemRow> {
        match &self.kind {
            OutlineRowKind::Item(item) => Some(item),
            _ => None,
        }
    }

    pub(crate) fn chat(&self) -> Option<&ChatRow> {
        match &self.kind {
            OutlineRowKind::Chat(chat) => Some(chat),
            _ => None,
        }
    }

    pub(crate) fn role(&self) -> Option<&RoleRow> {
        match &self.kind {
            OutlineRowKind::Role(manager) => Some(manager),
            _ => None,
        }
    }

    /// The role this row's rail and label show: a standing role row's own,
    /// the role folded into a combined item row, else the role marker of the
    /// Chat the row opens (its launch role). A Chat in a work item with no
    /// marker is a Worker; a projectless Chat has no role.
    ///
    /// Coordinator, Manager and Lead come only from the standing role, never
    /// from a launch role: `launch_role` is set once and kept for the stats
    /// ledger, so a hand-off source or a holder replaced through Set Role
    /// still carries it. A plain Chat row with such a marker holds no role
    /// and is drawn plain (or pinned, if pinned), even with the Worker colour on.
    pub(crate) fn row_role(&self) -> Option<RowRole> {
        if let Some(role) = self.role() {
            return Some(RowRole::of_kind(role.kind));
        }
        if let Some(role) = self.item().and_then(|item| item.combined_role.as_deref()) {
            return Some(RowRole::of_kind(role.kind));
        }
        let chat = self.open_chat().filter(|chat| !chat.dangling)?;
        match chat.chat.launch_role {
            None => chat.work_item.is_some().then_some(RowRole::Worker),
            Some(role) => match RowRole::of_launch_role(role)? {
                RowRole::Coordinator | RowRole::Manager | RowRole::Lead => None,
                row @ (RowRole::Reviewer | RowRole::Verifier | RowRole::Worker) => Some(row),
            },
        }
    }

    /// The Chat a compact item row stands for.
    pub(crate) fn compact_chat(&self) -> Option<&ChatRow> {
        self.item().and_then(|item| item.folded_chat())
    }

    /// The Chat Enter / click opens: a Chat row's own, or a compact item
    /// row's folded one.
    pub(crate) fn open_chat(&self) -> Option<&ChatRow> {
        self.chat().or_else(|| self.compact_chat())
    }

    /// The Space this row belongs to (`None` for the projectless group and
    /// its Chats).
    pub(crate) fn space_id(&self) -> Option<&str> {
        match &self.kind {
            OutlineRowKind::Space { space_id, .. }
            | OutlineRowKind::Notice { space_id, .. }
            | OutlineRowKind::Briefing { space_id, .. } => {
                Some(space_id)
            }
            OutlineRowKind::Item(item) => Some(&item.space_id),
            OutlineRowKind::Role(manager) => Some(&manager.space_id),
            OutlineRowKind::SpaceManager(row) => Some(&row.space_id),
            OutlineRowKind::Chat(chat) => chat.chat.space_id.as_deref(),
            OutlineRowKind::Unassociated { space_id, .. } => space_id.as_deref(),
        }
    }
}

/// The flattened, visible rows plus lookups.
#[derive(Debug, Clone, Default)]
pub(crate) struct OutlineModel {
    pub rows: Vec<OutlineRow>,
    index: HashMap<String, usize>,
    /// Completed items hidden by `hide_completed` (the reveal control's count).
    pub hidden_completed: usize,
    pub multi_space: bool,
    /// Spaces hidden from the Outline (multi-Space only; the toolbar count).
    pub hidden_spaces: usize,
    /// Each visible Space's enabled Space Manager, by Space id, when roles
    /// combine with their item: drawn on the Space row (or the single-Space
    /// root entry). Not combined, it is an [`OutlineRowKind::SpaceManager`]
    /// row instead and this is empty.
    pub space_managers: HashMap<String, SpaceManagerRow>,
}

impl OutlineModel {
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub(crate) fn position(&self, key: &str) -> Option<usize> {
        self.index.get(key).copied()
    }

    pub(crate) fn row(&self, key: &str) -> Option<&OutlineRow> {
        self.position(key).map(|ix| &self.rows[ix])
    }

    /// The key of the row that shows `key`: itself, or for a Chat folded
    /// into its item's compact row, the item's.
    pub(crate) fn canonical_key(&self, key: &str) -> Option<&str> {
        self.row(key).map(|row| row.key.as_str())
    }

    /// Keys of `ix`'s ancestors, nearest first.
    pub(crate) fn ancestor_keys(&self, ix: usize) -> Vec<&str> {
        let mut out = Vec::new();
        let mut cursor = self.rows.get(ix).and_then(|row| row.parent);
        while let Some(parent) = cursor {
            out.push(self.rows[parent].key.as_str());
            cursor = self.rows[parent].parent;
        }
        out
    }
}

// --------------------------------------------------------------------------
// Flatten
// --------------------------------------------------------------------------

/// Build tree node (pre-collapse). Rows are emitted from these.
struct Node {
    key: String,
    kind: OutlineRowKind,
    children: Vec<Node>,
}

struct Ctx<'a> {
    options: &'a OutlineOptions,
    chats: HashMap<&'a str, &'a OutlineChat>,
    /// Visible Chats per home row key (an item, a parent Chat, or an
    /// Unassociated group), pinned first and then newest first. Each home is consumed once.
    by_home: HashMap<String, Vec<&'a OutlineChat>>,
    hidden_completed: usize,
    /// The Reviewer or Verifier each Chat holds now, from the snapshots'
    /// standing roles: it labels the row ahead of the role the Chat was
    /// launched in.
    check_roles: HashMap<String, mast_proto::LaunchRole>,
}

fn text_matches(query: &str, fields: &[Option<&str>]) -> bool {
    query.is_empty()
        || fields
            .iter()
            .flatten()
            .any(|field| field.to_lowercase().contains(query))
}

fn compare_chats(a: &OutlineChat, b: &OutlineChat, pins: &HashSet<String>) -> std::cmp::Ordering {
    pins.contains(&b.id)
        .cmp(&pins.contains(&a.id))
        .then_with(|| b.activity.cmp(&a.activity))
        .then_with(|| a.id.cmp(&b.id))
}

/// Flatten `spaces` and `chats` into visible rows. `collapsed` holds row
/// keys the user folded.
pub(crate) fn flatten(
    spaces: &[OutlineSpace],
    chats: &[OutlineChat],
    collapsed: &HashSet<String>,
    options: &OutlineOptions,
) -> OutlineModel {
    let chat_by_id: HashMap<&str, &OutlineChat> =
        chats.iter().map(|chat| (chat.id.as_str(), chat)).collect();
    let multi_space = spaces.len() > 1;
    // Hiding only applies to Space roots, which exist with several Spaces.
    let is_hidden = |space: &OutlineSpace| multi_space && space.hidden;
    let hidden_ids: HashSet<&str> = spaces
        .iter()
        .filter(|space| is_hidden(space))
        .map(|space| space.id.as_str())
        .collect();
    let space_ids: HashSet<&str> = spaces
        .iter()
        .filter(|space| !is_hidden(space))
        .map(|space| space.id.as_str())
        .collect();

    // chat id -> item id, per Space, from each ready snapshot.
    let mut associated: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
    let mut check_roles: HashMap<String, mast_proto::LaunchRole> = HashMap::new();
    for space in spaces {
        if let Some(snapshot) = ready_snapshot(&space.load) {
            let map = associated.entry(space.id.as_str()).or_default();
            for item in &snapshot.items {
                for chat_id in &item.chat_ids {
                    map.insert(chat_id.as_str(), item.id.as_str());
                }
            }
            // A role's chat belongs to the role's scope item, wherever an
            // ordinary assignment may have moved it: the Manager row is its
            // one place. A Space-scoped role (the Space Manager) has no item
            // row: its chat keeps its ordinary home, with its children, and
            // the Space row links to it.
            for role in &snapshot.standing_roles {
                if role.scope_item_id == space.id {
                    continue;
                }
                if let Some(chat_id) = role.current_chat_id.as_deref() {
                    map.insert(chat_id, role.scope_item_id.as_str());
                    if role.role.is_check_role() {
                        check_roles.insert(chat_id.to_owned(), mast_proto::LaunchRole::of_standing_role(role.role));
                    }
                }
            }
        }
    }

    let mut by_home: HashMap<String, Vec<&OutlineChat>> = HashMap::new();
    for chat in chats.iter().filter(|chat| chat.visible) {
        if let Some(home) = chat_home(
            chat,
            &chat_by_id,
            &associated,
            &space_ids,
            &hidden_ids,
            options,
        ) {
            by_home.entry(home).or_default().push(chat);
        }
    }
    for list in by_home.values_mut() {
        list.sort_by(|a, b| compare_chats(a, b, &options.pinned_chats));
    }

    let mut ctx = Ctx {
        options,
        chats: chat_by_id,
        by_home,
        hidden_completed: 0,
        check_roles,
    };
    let root_matched = options.query.is_empty();
    let mut roots: Vec<Node> = Vec::new();
    for space in spaces {
        if is_hidden(space) {
            if options.show_hidden_spaces && options.query.is_empty() {
                roots.push(Node {
                    key: row_key::space(&space.id),
                    kind: OutlineRowKind::Space {
                        space_id: space.id.clone(),
                        label: space.label.clone(),
                        hidden: true,
                    },
                    children: Vec::new(),
                });
            }
            continue;
        }
        let mut children = space_children(space, &mut ctx, root_matched);
        if let Some(&asks) = options.briefing_spaces.get(&space.id)
            && options.query.is_empty()
            && (!options.attention_only || asks > 0)
        {
            children.insert(
                0,
                Node {
                    key: row_key::briefing(&space.id),
                    kind: OutlineRowKind::Briefing { space_id: space.id.clone(), asks },
                    children: Vec::new(),
                },
            );
        }
        if !multi_space {
            // Single Space: projectless Chats share its Unassociated group.
            if options.all_spaces {
                let extra = unassociated_chats(&mut ctx, None, root_matched);
                if !extra.is_empty() {
                    let key = row_key::unassociated(Some(&space.id));
                    if let Some(group) = children.iter_mut().find(|n| n.key == key) {
                        group.children.extend(extra);
                    } else {
                        children.push(unassociated_group(Some(&space.id), extra));
                    }
                }
            }
            roots.extend(children);
        } else if !children.is_empty() || (options.query.is_empty() && !options.attention_only) {
            roots.push(Node {
                key: row_key::space(&space.id),
                kind: OutlineRowKind::Space {
                    space_id: space.id.clone(),
                    label: space.label.clone(),
                    hidden: false,
                },
                children,
            });
        }
    }
    if (multi_space || spaces.is_empty()) && options.all_spaces {
        let extra = unassociated_chats(&mut ctx, None, root_matched);
        if !extra.is_empty() {
            roots.push(unassociated_group(None, extra));
        }
    }

    let space_managers = spaces
        .iter()
        .filter(|space| options.combine_role_with_item && !is_hidden(space))
        .filter_map(|space| {
            let snapshot = ready_snapshot(&space.load)?;
            space_manager_row(&space.id, snapshot, &ctx.chats, options)
                .map(|row| (space.id.clone(), row))
        })
        .collect();
    let searching = !options.query.is_empty();
    let mut model = OutlineModel {
        rows: Vec::new(),
        index: HashMap::new(),
        hidden_completed: ctx.hidden_completed,
        multi_space,
        hidden_spaces: hidden_ids.len(),
        space_managers,
    };
    let pins = Pins {
        ids: &options.pinned_chats,
        always_visible: options.pinned_always_visible,
    };
    for node in roots {
        emit(node, 0, None, collapsed, searching, pins, &mut model);
    }
    // A combined Space Manager's chat key resolves to its Space's row, so
    // opening that chat highlights it.
    let folded: Vec<(String, usize)> = model
        .space_managers
        .values()
        .filter_map(|sm| {
            let chat_id = sm.chat_id.as_deref()?;
            let ix = *model.index.get(&row_key::space(&sm.space_id))?;
            Some((row_key::chat(chat_id), ix))
        })
        .collect();
    model.index.extend(folded);
    model
}

/// A pinned session row: a Chat, a role whose current Chat is pinned, or an
/// item row with a pinned role Chat folded into it.
fn is_pinned_session(node: &Node, pins: &HashSet<String>) -> bool {
    match &node.kind {
        OutlineRowKind::Item(ItemRow {
            combined_chat: Some(chat),
            ..
        }) => pins.contains(&chat.chat.id),
        OutlineRowKind::Chat(row) => !row.dangling && pins.contains(&row.chat.id),
        OutlineRowKind::Role(RoleRow {
            chat_id: Some(chat_id),
            ..
        }) => pins.contains(chat_id),
        _ => false,
    }
}

fn ready_snapshot(load: &WorkOutlineLoad) -> Option<&WorkOutlineSnapshot> {
    load.snapshot()
        .map(|snapshot| snapshot.as_ref())
        .filter(|snapshot| snapshot.available)
}

/// The row key a visible Chat nests under, or `None` when it is out of
/// scope (projectless outside the All-spaces view).
fn chat_home(
    chat: &OutlineChat,
    chats: &HashMap<&str, &OutlineChat>,
    associated: &HashMap<&str, HashMap<&str, &str>>,
    space_ids: &HashSet<&str>,
    hidden_ids: &HashSet<&str>,
    options: &OutlineOptions,
) -> Option<String> {
    // A hidden Space's Chats are not in the Outline at all (List and the
    // sidebar still show them).
    if chat
        .space_id
        .as_deref()
        .is_some_and(|space_id| hidden_ids.contains(space_id))
    {
        return None;
    }
    let item_of = |c: &OutlineChat| {
        c.space_id
            .as_deref()
            .and_then(|space_id| associated.get(space_id))
            .and_then(|map| map.get(c.id.as_str()).copied())
    };
    if let Some(parent) = chat.parent_chat_id.as_deref() {
        // Nest under the parent only when the parent itself is shown; a
        // parent cycle (bad data) falls back to the Chat's own home. A child
        // started on a different item than its parent (a coordinator's child)
        // lives under that item instead.
        let elsewhere = item_of(chat)
            .is_some_and(|own| chats.get(parent).and_then(|p| item_of(p)) != Some(own));
        let parent_shown = chats.get(parent).is_some_and(|p| {
            p.visible
                && match p.space_id.as_deref() {
                    Some(space_id) if hidden_ids.contains(space_id) => false,
                    Some(space_id) => space_ids.contains(space_id) || options.all_spaces,
                    None => options.all_spaces,
                }
        });
        if parent != chat.id && parent_shown && !elsewhere && !parent_chain_cycles(chat, chats) {
            return Some(row_key::chat(parent));
        }
    }
    match chat.space_id.as_deref() {
        Some(space_id) if space_ids.contains(space_id) => Some(
            match associated
                .get(space_id)
                .and_then(|map| map.get(chat.id.as_str()))
            {
                Some(item) => row_key::item(space_id, item),
                None => row_key::unassociated(Some(space_id)),
            },
        ),
        // Projectless, or a Space the Outline does not show.
        _ => options.all_spaces.then(|| row_key::unassociated(None)),
    }
}

fn parent_chain_cycles(chat: &OutlineChat, chats: &HashMap<&str, &OutlineChat>) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    seen.insert(chat.id.as_str());
    let mut cursor = chat.parent_chat_id.as_deref();
    while let Some(id) = cursor {
        if !seen.insert(id) {
            return true;
        }
        cursor = chats.get(id).and_then(|c| c.parent_chat_id.as_deref());
    }
    false
}

fn space_children(space: &OutlineSpace, ctx: &mut Ctx<'_>, root_matched: bool) -> Vec<Node> {
    let mut children = Vec::new();
    let notice = match &space.load {
        WorkOutlineLoad::Loading => Some(("Loading outline…".to_string(), NoticeTone::Muted)),
        WorkOutlineLoad::Unsupported => Some((
            "This host needs an update to use the Work Outline".to_string(),
            NoticeTone::Warning,
        )),
        WorkOutlineLoad::Failed(reason) => Some((
            format!("Outline unavailable: {reason}"),
            NoticeTone::Warning,
        )),
        WorkOutlineLoad::Ready(snapshot) if !snapshot.available => {
            if snapshot.synced {
                Some((
                    "This Space is no longer available".to_string(),
                    NoticeTone::Muted,
                ))
            } else {
                Some(("Loading outline…".to_string(), NoticeTone::Muted))
            }
        }
        WorkOutlineLoad::Ready(_) => None,
    };
    if let Some((text, tone)) = notice.filter(|_| ctx.options.query.is_empty()) {
        children.push(Node {
            key: row_key::notice(&space.id),
            kind: OutlineRowKind::Notice {
                space_id: space.id.clone(),
                text,
                tone,
            },
            children: Vec::new(),
        });
    }
    if let Some(snapshot) = ready_snapshot(&space.load) {
        children.extend(space_manager_nodes(&space.id, snapshot, ctx, root_matched));
        let items: HashMap<&str, &WorkItemView> = snapshot
            .items
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        let mut seen: HashSet<&str> = HashSet::new();
        for root in &snapshot.root_work_item_ids {
            if let Some(node) = item_node(
                &space.id,
                root,
                &items,
                snapshot,
                ctx,
                root_matched,
                &mut seen,
            ) {
                children.push(node);
            }
        }
    }
    let unassociated = unassociated_chats(ctx, Some(&space.id), root_matched);
    if !unassociated.is_empty() {
        children.push(unassociated_group(Some(&space.id), unassociated));
    }
    children
}

/// The Space Manager's part of its Space's children. Its chat leaves its
/// ordinary home: combined with the Space row, the chat's children come
/// first under the Space; not combined, the Space Manager's own row comes
/// first, with the chat's children under it. Filtered and searched views
/// show the row only when its own chat or one of its children matches.
fn space_manager_nodes(
    space_id: &str,
    snapshot: &WorkOutlineSnapshot,
    ctx: &mut Ctx<'_>,
    root_matched: bool,
) -> Vec<Node> {
    let Some(row) = space_manager_row(space_id, snapshot, &ctx.chats, ctx.options) else {
        return Vec::new();
    };
    let mut kids = Vec::new();
    // The held chat itself passes the attention filter and the search the
    // way any chat row does: it is visible (the filters' verdict) and its
    // title or branch matches the query.
    let own_match = row.chat_id.as_deref().and_then(|id| ctx.chats.get(id)).is_some_and(|chat| {
        chat.visible
            && (root_matched || text_matches(&ctx.options.query, &[Some(&chat.title), chat.branch.as_deref()]))
    });
    if let Some(chat_id) = row.chat_id.as_deref() {
        for list in ctx.by_home.values_mut() {
            list.retain(|chat| chat.id != chat_id);
        }
        let homed = ctx.by_home.remove(&row_key::chat(chat_id)).unwrap_or_default();
        kids = homed
            .into_iter()
            .filter_map(|chat| chat_node(chat, None, ctx, root_matched))
            .collect();
    }
    let filtering = ctx.options.attention_only || !ctx.options.query.is_empty();
    if ctx.options.combine_role_with_item || (filtering && kids.is_empty() && !own_match) {
        return kids;
    }
    vec![Node {
        key: row_key::space_manager(space_id),
        kind: OutlineRowKind::SpaceManager(row),
        children: kids,
    }]
}

fn item_node<'s>(
    space_id: &str,
    item_id: &'s str,
    items: &HashMap<&'s str, &'s WorkItemView>,
    snapshot: &WorkOutlineSnapshot,
    ctx: &mut Ctx<'_>,
    ancestor_matched: bool,
    seen: &mut HashSet<&'s str>,
) -> Option<Node> {
    let item = items.get(item_id)?;
    // Defensive: the materializer already breaks cycles.
    if !seen.insert(item.id.as_str()) {
        return None;
    }
    let options = ctx.options;
    let under_match = ancestor_matched
        || (!options.query.is_empty() && text_matches(&options.query, &[Some(&item.title)]));
    let mut children: Vec<Node> = Vec::new();
    for child in &item.child_ids {
        if let Some(node) = item_node(space_id, child, items, snapshot, ctx, under_match, seen) {
            children.push(node);
        }
    }
    // Associated Chats (pinned first, then newest), then dangling assignments.
    let mut homed = ctx
        .by_home
        .remove(&row_key::item(space_id, &item.id))
        .unwrap_or_default();
    // An archived item with no visible child item stays hidden like any other
    // archived item: its Chats move to Unassociated Chats instead of pinning
    // the item in view (dimmed, and immovable since archived items cannot
    // move). The assignment itself is untouched.
    let archived_hidden = item.archived_at.is_some()
        && !options.show_archived
        && children.is_empty()
        && !options.attention_only;
    if archived_hidden && !homed.is_empty() {
        let unassociated = ctx
            .by_home
            .entry(row_key::unassociated(Some(space_id)))
            .or_default();
        unassociated.extend(std::mem::take(&mut homed));
        unassociated.sort_by(|a, b| compare_chats(a, b, &options.pinned_chats));
    }
    let mut chat_nodes: Vec<Node> = homed
        .into_iter()
        .filter_map(|chat| {
            chat_node(
                chat,
                Some((space_id.to_string(), item.id.clone())),
                ctx,
                under_match,
            )
        })
        .collect();
    for chat_id in &item.chat_ids {
        if !options.attention_only
            && !archived_hidden
            && !ctx.chats.contains_key(chat_id.as_str())
            && options.query.is_empty()
        {
            chat_nodes.push(Node {
                key: row_key::chat(chat_id),
                kind: OutlineRowKind::Chat(ChatRow {
                    chat: missing_chat(chat_id, space_id),
                    work_item: Some((space_id.to_string(), item.id.clone())),
                    dangling: true,
                }),
                children: Vec::new(),
            });
        }
    }
    let completed = item.effective_status == WorkItemEffectiveStatus::Completed;
    let archived = item.archived_at.is_some();
    // A role's Chat is shown by its role row (or folded into the item's row),
    // not as a Chat row beside it, and never as the item's compact Chat.
    let is_project = item.is_project;
    let hide_placeholder = archived || options.attention_only || !options.query.is_empty();
    let mut roles: Vec<RoleParts> = Vec::new();
    // A vacant project Manager shows only while the project is in Manager
    // mode (A1's coordination setting); a held role always shows.
    let manager_mode = matches!(
        item.effective_coordination(snapshot),
        mast_proto::ProjectCoordination::Manager { .. }
    );
    // In Coordinator mode the project's top role is a Coordinator instead.
    let coordinator_mode = matches!(
        item.effective_coordination(snapshot),
        mast_proto::ProjectCoordination::Coordinator
    );
    for role_kind in [StandingRoleKind::Manager, StandingRoleKind::Lead, StandingRoleKind::Coordinator] {
        let Some(kind) = RoleRowKind::for_role(role_kind, is_project) else {
            continue;
        };
        let role = snapshot.standing_role(role_kind, &item.id);
        let chat_id = role.and_then(|role| role.current_chat_id.clone());
        let chat_node = chat_id.as_deref().and_then(|id| {
            let at = chat_nodes.iter().position(|node| {
                matches!(&node.kind, OutlineRowKind::Chat(row) if row.chat.id == id && !row.dangling)
            })?;
            Some(chat_nodes.remove(at))
        });
        // The placeholder is chrome, not content: it never keeps a hidden
        // project in view, and it stays out of filtered and searched views.
        // Only a project's top role (its Manager, or its Coordinator in
        // Coordinator mode) has one; a role on another item exists once
        // something holds it.
        let mode_matches = match role_kind {
            StandingRoleKind::Coordinator => coordinator_mode,
            StandingRoleKind::Manager => manager_mode,
            // A Lead is an item role: never a placeholder.
            _ => false,
        };
        let placeholder = is_project
            && (chat_id.is_some() || mode_matches)
            && !hide_placeholder
            && chat_node.is_none();
        if role.is_none() && !placeholder {
            continue;
        }
        roles.push(RoleParts {
            kind,
            chat_id,
            chat_node,
            placeholder,
            handing_off: role.is_some_and(|role| role.state == StandingRoleState::HandingOff),
        });
    }
    let self_visible =
        (!archived || options.show_archived) && (!completed || !options.hide_completed);
    let has_visible_below = !children.is_empty()
        || !chat_nodes.is_empty()
        || roles.iter().any(|role| role.chat_node.is_some());
    if !(has_visible_below || (!options.attention_only && under_match && self_visible)) {
        if completed && !archived && options.hide_completed && options.query.is_empty() {
            ctx.hidden_completed += 1;
        }
        return None;
    }
    // An item with a role never compacts its Chat into its row.
    let has_role = !roles.is_empty() || snapshot.standing_roles.iter().any(|r| r.scope_item_id == item.id);
    let compact_chat = (options.compact_single_chat && !has_role)
        .then(|| compactable_chat(&children, &chat_nodes))
        .flatten();
    if compact_chat.is_some() {
        chat_nodes.clear();
    }
    let item_title = if item.title.trim().is_empty() {
        "Untitled".to_string()
    } else {
        item.title.clone()
    };
    // A live role folds into the item's row (the first one, when an item
    // holds several); a placeholder never does.
    let mut combined_role: Option<RoleRow> = None;
    let mut combined_chat: Option<ChatRow> = None;
    let mut combined_kids: Vec<Node> = Vec::new();
    let mut role_rows: Vec<Node> = Vec::new();
    for parts in roles {
        let combine = options.combine_role_with_item
            && combined_role.is_none()
            && parts.chat_node.is_some();
        if combine {
            combined_chat = match parts.chat_node.as_ref().map(|node| &node.kind) {
                Some(OutlineRowKind::Chat(row)) => Some(row.clone()),
                _ => None,
            };
        }
        let (row, kids) = role_row(space_id, &item.id, &item_title, parts);
        if combine {
            combined_role = row.as_ref().and_then(|node| match &node.kind {
                OutlineRowKind::Role(role) => Some(role.clone()),
                _ => None,
            });
            combined_kids = kids;
        } else if let Some(mut node) = row {
            node.children = kids;
            role_rows.push(node);
        }
    }
    // Keep pinned chats at the top of their own generation, before child
    // work items, without disturbing either group's existing order. A
    // combined role's sub-chats follow the pinned chats.
    let (pinned, other): (Vec<_>, Vec<_>) = chat_nodes.into_iter().partition(|node| {
        matches!(&node.kind, OutlineRowKind::Chat(row) if options.pinned_chats.contains(&row.chat.id))
    });
    let combined_kid_keys: Vec<String> = combined_kids.iter().map(|node| node.key.clone()).collect();
    let mut ordered: Vec<Node> = role_rows;
    ordered.extend(pinned);
    ordered.extend(combined_kids);
    ordered.extend(children);
    ordered.extend(other);
    let children = ordered;
    Some(Node {
        key: row_key::item(space_id, &item.id),
        kind: OutlineRowKind::Item(ItemRow {
            space_id: space_id.to_string(),
            item_id: item.id.clone(),
            title: item_title,
            status: item.status,
            waiting_until: item.waiting_until,
            effective_status: item.effective_status,
            unresolved_actions: item.rollup.unresolved_user_action_count,
            chat_count: item
                .rollup
                .associated_chat_count
                .max(snapshot.listed_chat_ids(item).count() as u32),
            has_references: !item.external_reference_ids.is_empty(),
            execution_exceptions: snapshot.execution_exception_chats(&item.id).len() as u32,
            template_changed: super::template_review::chip_revisions(snapshot, item),
            follows_template: item.template_node_id.is_some(),
            rollup: item.rollup.clone(),
            pending_proposals: super::required_actions::pending_proposal_count(
                snapshot,
                Some(&item.id),
            ),
            archived,
            kept_for_descendants: !self_visible,
            compact_chat,
            combined_role: combined_role.map(Box::new),
            combined_chat: combined_chat.map(Box::new),
            combined_kid_keys,
        }),
        children,
    })
}

/// One role found on an item, before it becomes a row.
struct RoleParts {
    kind: RoleRowKind,
    chat_id: Option<String>,
    chat_node: Option<Node>,
    placeholder: bool,
    handing_off: bool,
}

/// The row of a role, and the Chat nodes nested under its Chat. Built from the
/// role Chat's own node when it is shown; without one, `placeholder` builds it
/// from the role alone (no Chat yet). `None` when neither applies: a Chat the
/// filters hide.
fn role_row(
    space_id: &str,
    item_id: &str,
    item_title: &str,
    parts: RoleParts,
) -> (Option<Node>, Vec<Node>) {
    let RoleParts {
        kind,
        chat_id,
        chat_node,
        placeholder,
        handing_off,
    } = parts;
    let (model, status, title, children) = match chat_node {
        Some(Node {
            kind: OutlineRowKind::Chat(row),
            children,
            ..
        }) => (
            row.chat.harness,
            Some(row.chat.status),
            Some(row.chat.title),
            children,
        ),
        _ if placeholder => (None, None, None, Vec::new()),
        _ => return (None, Vec::new()),
    };
    let node = Node {
        key: row_key::role(kind, space_id, item_id),
        kind: OutlineRowKind::Role(RoleRow {
            kind,
            space_id: space_id.to_owned(),
            item_id: item_id.to_owned(),
            item_title: item_title.to_owned(),
            chat_id,
            model,
            status,
            title,
            handing_off,
        }),
        children: Vec::new(),
    };
    (Some(node), children)
}

/// A lone, live Chat is folded into its item's row. Anything that needs its
/// own row keeps the item and Chat rows apart: child items, a second Chat, a
/// sub-chat nested under the Chat, an archived Chat (shown only with
/// "show archived") or a missing one. Required Actions and proposals do not
/// expand it: the row already carries the attention indicator and chips.
fn compactable_chat(item_children: &[Node], chat_nodes: &[Node]) -> Option<ChatRow> {
    match (item_children, chat_nodes) {
        ([], [only]) if only.children.is_empty() => match &only.kind {
            OutlineRowKind::Chat(chat) if !chat.dangling && !chat.chat.archived => {
                Some(chat.clone())
            }
            _ => None,
        },
        _ => None,
    }
}

fn missing_chat(chat_id: &str, space_id: &str) -> OutlineChat {
    OutlineChat {
        id: chat_id.to_string(),
        space_id: Some(space_id.to_string()),
        parent_chat_id: None,
        title: "Missing chat".to_string(),
        status: ChatIndicator::Idle,
        archived: false,
        stale: false,
        branch: None,
        harness: None,
        pr_number: None,
        visible: true,
        activity: 0,
        launch_role: None,
        tool_failures: None,
    }
}

/// `chat` with the Reviewer or Verifier it holds now as its role: the
/// standing role comes first, the launch role is the fallback. An archived
/// chat has left its item, as the registry rules for a vacated Reviewer or
/// Verifier, so it shows neither: its row is a plain Worker's.
fn with_check_role(chat: &OutlineChat, check_roles: &HashMap<String, mast_proto::LaunchRole>) -> OutlineChat {
    let mut chat = chat.clone();
    if chat.archived {
        if matches!(chat.launch_role, Some(mast_proto::LaunchRole::Reviewer | mast_proto::LaunchRole::Verifier)) {
            chat.launch_role = Some(mast_proto::LaunchRole::Worker);
        }
    } else if let Some(role) = check_roles.get(&chat.id) {
        chat.launch_role = Some(*role);
    }
    chat
}

fn chat_node(
    chat: &OutlineChat,
    work_item: Option<(String, String)>,
    ctx: &mut Ctx<'_>,
    ancestor_matched: bool,
) -> Option<Node> {
    let options = ctx.options;
    let matched = ancestor_matched
        || text_matches(&options.query, &[Some(&chat.title), chat.branch.as_deref()]);
    let kids = ctx
        .by_home
        .remove(&row_key::chat(&chat.id))
        .unwrap_or_default();
    let children: Vec<Node> = kids
        .into_iter()
        .filter_map(|child| chat_node(child, work_item.clone(), ctx, matched))
        .collect();
    if !matched && children.is_empty() {
        return None;
    }
    Some(Node {
        key: row_key::chat(&chat.id),
        kind: OutlineRowKind::Chat(ChatRow {
            chat: with_check_role(chat, &ctx.check_roles),
            work_item,
            dangling: false,
        }),
        children,
    })
}

fn unassociated_chats(ctx: &mut Ctx<'_>, space_id: Option<&str>, matched: bool) -> Vec<Node> {
    let list = ctx
        .by_home
        .remove(&row_key::unassociated(space_id))
        .unwrap_or_default();
    list.into_iter()
        .filter_map(|chat| chat_node(chat, None, ctx, matched))
        .collect()
}

fn unassociated_group(space_id: Option<&str>, children: Vec<Node>) -> Node {
    Node {
        key: row_key::unassociated(space_id),
        kind: OutlineRowKind::Unassociated {
            space_id: space_id.map(str::to_string),
            label: if space_id.is_some() {
                "Unassociated Chats".to_string()
            } else {
                "Unassociated Chats · No Space".to_string()
            },
        },
        children,
    }
}

#[derive(Clone, Copy)]
struct Pins<'a> {
    ids: &'a HashSet<String>,
    always_visible: bool,
}

/// Pinned sessions below `children` that a collapsed ancestor would hide,
/// outermost first. A pinned session's own subtree stays with it; a pinned
/// combined item brings only its role's sub-rows, not the item's subtree.
fn hoisted_pins(children: Vec<Node>, pins: Pins) -> Vec<Node> {
    let mut found = Vec::new();
    for mut child in children {
        if is_pinned_session(&child, pins.ids) {
            found.push(kept_pin(child));
        } else {
            found.extend(hoisted_pins(std::mem::take(&mut child.children), pins));
        }
    }
    found
}

/// A pinned session kept in view under a collapsed ancestor. A combined item
/// row keeps only its role's sub-rows, as the role's own row would.
fn kept_pin(mut node: Node) -> Node {
    if let OutlineRowKind::Item(ItemRow { combined_chat: Some(_), combined_kid_keys, .. }) = &node.kind {
        let keep: HashSet<&str> = combined_kid_keys.iter().map(String::as_str).collect();
        let children = std::mem::take(&mut node.children);
        node.children = children.into_iter().filter(|kid| keep.contains(kid.key.as_str())).collect();
    }
    node
}

fn emit(
    node: Node,
    depth: u16,
    parent: Option<usize>,
    collapsed: &HashSet<String>,
    searching: bool,
    pins: Pins,
    model: &mut OutlineModel,
) {
    let has_children = !node.children.is_empty();
    let is_collapsed = has_children && !searching && collapsed.contains(&node.key);
    let ix = model.rows.len();
    model.index.insert(node.key.clone(), ix);
    if let OutlineRowKind::Item(item) = &node.kind
        && let Some(chat) = item.compact_chat.as_ref()
    {
        model.index.insert(row_key::chat(&chat.chat.id), ix);
    }
    // A combined role's keys, and its Chat's, resolve to the item's row, so
    // opening that Chat highlights it.
    if let OutlineRowKind::Item(ItemRow {
        combined_role: Some(role),
        ..
    }) = &node.kind
    {
        model
            .index
            .insert(row_key::role(role.kind, &role.space_id, &role.item_id), ix);
        if let Some(chat_id) = &role.chat_id {
            model.index.insert(row_key::chat(chat_id), ix);
        }
    }
    if let OutlineRowKind::SpaceManager(SpaceManagerRow {
        chat_id: Some(chat_id),
        ..
    }) = &node.kind
    {
        model.index.insert(row_key::chat(chat_id), ix);
    }
    // The role's Chat key resolves to its row too, so opening that Chat
    // highlights the row.
    if let OutlineRowKind::Role(RoleRow {
        chat_id: Some(chat_id),
        ..
    }) = &node.kind
    {
        model.index.insert(row_key::chat(chat_id), ix);
    }
    model.rows.push(OutlineRow {
        key: node.key,
        depth,
        parent,
        has_children,
        collapsed: is_collapsed,
        child_count: node.children.len(),
        kind: node.kind,
    });
    // Collapsing a row keeps its direct pinned sessions in view. Pins further
    // down stay hidden unless "Pinned items are always visible" is on, which
    // lists them directly under the collapsed row.
    let children = if !is_collapsed {
        node.children
    } else if pins.always_visible {
        hoisted_pins(node.children, pins)
    } else {
        node.children
            .into_iter()
            .filter(|child| is_pinned_session(child, pins.ids))
            .map(kept_pin)
            .collect()
    };
    for child in children {
        emit(
            child,
            depth + 1,
            Some(ix),
            collapsed,
            searching,
            pins,
            model,
        );
    }
}

// --------------------------------------------------------------------------
// Tree queries over one snapshot
// --------------------------------------------------------------------------

/// `item_id`'s ancestors and itself, root first. Cycle-guarded.
pub(crate) fn item_path<'a>(
    snapshot: &'a WorkOutlineSnapshot,
    item_id: &str,
) -> Vec<&'a WorkItemView> {
    let items: HashMap<&str, &WorkItemView> = snapshot
        .items
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect();
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = items.get(item_id).copied();
    while let Some(item) = cursor {
        if !seen.insert(item.id.as_str()) {
            break;
        }
        path.push(item);
        cursor = item
            .parent_work_item_id
            .as_deref()
            .and_then(|parent| items.get(parent).copied());
    }
    path.reverse();
    path
}

/// Joined breadcrumb text.
pub(crate) fn path_label<'a>(titles: impl IntoIterator<Item = &'a str>) -> String {
    titles
        .into_iter()
        .map(|title| {
            if title.trim().is_empty() {
                "Untitled"
            } else {
                title
            }
        })
        .collect::<Vec<_>>()
        .join(" › ")
}

/// Every descendant id of `item_id` (not including itself).
pub(crate) fn descendants(snapshot: &WorkOutlineSnapshot, item_id: &str) -> HashSet<String> {
    let items: HashMap<&str, &WorkItemView> = snapshot
        .items
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect();
    let mut out = HashSet::new();
    let mut stack: Vec<&str> = items
        .get(item_id)
        .map(|item| item.child_ids.iter().map(String::as_str).collect())
        .unwrap_or_default();
    while let Some(id) = stack.pop() {
        if id == item_id || !out.insert(id.to_string()) {
            continue;
        }
        if let Some(item) = items.get(id) {
            stack.extend(item.child_ids.iter().map(String::as_str));
        }
    }
    out
}

/// A destination in the move / associate pickers. `item_id == None` is the
/// Space root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Destination {
    pub item_id: Option<String>,
    pub title: String,
    pub depth: u32,
}

/// Valid parents for moving `moving` (or, with `None`, any live item): the
/// Space root plus every non-archived item except `moving` and its
/// descendants, in outline order.
pub(crate) fn destinations(
    snapshot: &WorkOutlineSnapshot,
    moving: Option<&str>,
) -> Vec<Destination> {
    let excluded: HashSet<String> = moving
        .map(|id| {
            let mut set = descendants(snapshot, id);
            set.insert(id.to_string());
            set
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    if moving.is_some() {
        out.push(Destination {
            item_id: None,
            title: "Top level".to_string(),
            depth: 0,
        });
    }
    let offset = u32::from(moving.is_some());
    for item in &snapshot.items {
        if item.archived_at.is_some() || excluded.contains(&item.id) {
            continue;
        }
        out.push(Destination {
            item_id: Some(item.id.clone()),
            title: if item.title.trim().is_empty() {
                "Untitled".to_string()
            } else {
                item.title.clone()
            },
            depth: item.depth + offset,
        });
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use super::super::store::fixture_ids::*;
    use super::super::store::{WorkItemChatAssignmentState, fixture_snapshot};
    use super::*;

    #[test]
    fn manager_row_label_is_the_chat_title_with_role_fallback() {
        let mut row = RoleRow {
            kind: RoleRowKind::ProjectManager,
            space_id: "s1".into(),
            item_id: API.into(),
            item_title: "Billing".into(),
            chat_id: None,
            model: None,
            status: None,
            title: None,
            handing_off: false,
        };
        assert_eq!(row.label(), "Manager");
        row.kind = RoleRowKind::ItemCoordinator;
        assert_eq!(row.display_label(), "Coordinator \u{b7} Billing");
        row.kind = RoleRowKind::ProjectManager;
        row.title = Some("  ".into());
        assert_eq!(row.label(), "Manager");
        row.title = Some("Release 4 Manager".into());
        assert_eq!(row.label(), "Release 4 Manager");
    }

    pub(crate) fn chat(id: &str, space: Option<&str>) -> OutlineChat {
        OutlineChat {
            id: id.into(),
            space_id: space.map(Into::into),
            parent_chat_id: None,
            title: format!("Chat {id}"),
            status: ChatIndicator::Idle,
            archived: false,
            stale: false,
            branch: None,
            harness: None,
            pr_number: None,
            visible: true,
            activity: 0,
            launch_role: None,
            tool_failures: None,
        }
    }

    pub(crate) fn ready(space: &str, label: &str, snapshot: WorkOutlineSnapshot) -> OutlineSpace {
        OutlineSpace {
            id: space.into(),
            label: label.into(),
            load: WorkOutlineLoad::Ready(Arc::new(snapshot)),
            hidden: false,
        }
    }

    /// The fixture's live chats (all but `chat-ghost`) in `space`.
    pub(crate) fn fixture_chats(space: &str) -> Vec<OutlineChat> {
        [
            CHAT_API,
            CHAT_AUTH,
            CHAT_UI,
            CHAT_LOOSE_A,
            CHAT_LOOSE_B,
            CHAT_ORPHAN,
        ]
        .iter()
        .map(|id| chat(id, Some(space)))
        .collect()
    }

    fn keys(model: &OutlineModel) -> Vec<(u16, String)> {
        model
            .rows
            .iter()
            .map(|row| (row.depth, row.key.clone()))
            .collect()
    }

    fn opts() -> OutlineOptions {
        OutlineOptions {
            all_spaces: true,
            ..Default::default()
        }
    }

    #[test]
    fn attention_filter_keeps_only_matching_chat_ancestors() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = fixture_chats("s1");
        for chat in &mut chats {
            chat.visible = chat.id == CHAT_AUTH;
        }
        let options = OutlineOptions {
            attention_only: true,
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        assert_eq!(
            keys(&model),
            vec![
                (0, row_key::item("s1", LAUNCH)),
                (1, row_key::item("s1", API)),
                (2, row_key::item("s1", API_AUTH)),
                (3, row_key::chat(CHAT_AUTH)),
            ]
        );
    }

    #[test]
    fn pinned_chat_precedes_sibling_items_but_stays_under_its_parent() {
        let mut snapshot = fixture_snapshot("s1");
        let assignment = snapshot
            .assignments
            .iter_mut()
            .find(|a| a.chat_id == CHAT_API)
            .unwrap();
        assignment.work_item_id = Some(LAUNCH.into());
        snapshot
            .items
            .iter_mut()
            .find(|i| i.id == API)
            .unwrap()
            .chat_ids
            .retain(|id| id != CHAT_API);
        snapshot
            .items
            .iter_mut()
            .find(|i| i.id == LAUNCH)
            .unwrap()
            .chat_ids
            .push(CHAT_API.into());
        let spaces = [ready("s1", "Repo", snapshot)];
        let options = OutlineOptions {
            pinned_chats: [CHAT_API.to_string()].into_iter().collect(),
            ..opts()
        };
        let model = flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &options);
        let parent = model.position(&row_key::item("s1", LAUNCH)).unwrap();
        let pinned = model.position(&row_key::chat(CHAT_API)).unwrap();
        let item = model.position(&row_key::item("s1", API)).unwrap();
        assert!(parent < pinned && pinned < item);
        assert_eq!(model.rows[pinned].parent, Some(parent));
        assert_eq!(model.rows[item].parent, Some(parent));

        let unpinned = flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &opts());
        assert!(
            unpinned.position(&row_key::item("s1", API)).unwrap()
                < unpinned.position(&row_key::chat(CHAT_API)).unwrap()
        );
    }

    #[test]
    fn pinned_chats_sort_first_among_siblings_without_moving_children() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = vec![
            chat("older", Some("s1")),
            chat("newer", Some("s1")),
            chat("child", Some("s1")),
        ];
        chats[1].activity = 10;
        chats[2].parent_chat_id = Some("older".into());
        let options = OutlineOptions {
            pinned_chats: ["older".to_string()].into_iter().collect(),
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        let older = model.position(&row_key::chat("older")).unwrap();
        let child = model.position(&row_key::chat("child")).unwrap();
        let newer = model.position(&row_key::chat("newer")).unwrap();
        assert!(older < child && child < newer);
    }

    #[test]
    fn pinned_child_sorts_first_only_within_its_parent() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = vec![
            chat("parent", Some("s1")),
            chat("older", Some("s1")),
            chat("newer", Some("s1")),
        ];
        chats[1].parent_chat_id = Some("parent".into());
        chats[2].parent_chat_id = Some("parent".into());
        chats[2].activity = 10;
        let options = OutlineOptions {
            pinned_chats: ["older".to_string()].into_iter().collect(),
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        let parent = model.position(&row_key::chat("parent")).unwrap();
        let older = model.position(&row_key::chat("older")).unwrap();
        let newer = model.position(&row_key::chat("newer")).unwrap();
        assert!(parent < older && older < newer);
        assert_eq!(model.rows[older].parent, Some(parent));
    }

    #[test]
    fn pinned_chat_from_hidden_archived_item_sorts_first_when_unassociated() {
        let (spaces, mut chats) = archived_synced_pr_spaces();
        chats.iter_mut().find(|c| c.id == CHAT_LOOSE_A).unwrap().activity = 100;
        let options = OutlineOptions {
            pinned_chats: [CHAT_PR.to_string()].into_iter().collect(),
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        assert!(
            model.position(&row_key::chat(CHAT_PR)).unwrap()
                < model.position(&row_key::chat(CHAT_LOOSE_A)).unwrap()
        );
    }

    fn manager_role(item: &str, chat: Option<&str>, chain: &[&str]) -> mast_proto::StandingRole {
        mast_proto::StandingRole {
            id: mast_proto::standing_role_id(StandingRoleKind::Manager, item),
            role: StandingRoleKind::Manager,
            scope_item_id: item.into(),
            current_chat_id: chat.map(Into::into),
            chain: chain.iter().map(|id| id.to_string()).collect(),
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        }
    }

    /// The fixture with `API` marked a project (it already holds `CHAT_API`
    /// and the child item `API_AUTH`) and an optional Manager role.
    fn project_snapshot(role: Option<mast_proto::StandingRole>) -> WorkOutlineSnapshot {
        let mut snapshot = fixture_snapshot("s1");
        let item = snapshot.items.iter_mut().find(|item| item.id == API).unwrap();
        item.is_project = true;
        if role.is_none() {
            item.coordination = Some(mast_proto::ProjectCoordination::Manager { delegate: true });
        }
        snapshot.standing_roles.extend(role);
        snapshot
    }

    fn space_manager_role(space: &str, chat: Option<&str>) -> mast_proto::StandingRole {
        mast_proto::StandingRole {
            id: mast_proto::standing_role_id(StandingRoleKind::SpaceManager, space),
            role: StandingRoleKind::SpaceManager,
            ..manager_role(space, chat, &chat.into_iter().collect::<Vec<_>>())
        }
    }

    /// `s1` holds an adopted Space Manager (`chat-sm`, working, with a child
    /// `chat-sm-worker`); `s2` has a placeholder.
    fn space_manager_fixture() -> (WorkOutlineSnapshot, [OutlineSpace; 2], Vec<OutlineChat>) {
        let mut held = fixture_snapshot("s1");
        held.standing_roles.push(space_manager_role("s1", Some("chat-sm")));
        let mut other = fixture_snapshot("s2");
        other.standing_roles.push(space_manager_role("s2", None));
        let spaces = [ready("s1", "Repo", held.clone()), ready("s2", "Other", other)];
        let mut chats = fixture_chats("s1");
        let mut sm_chat = chat("chat-sm", Some("s1"));
        sm_chat.status = ChatIndicator::Working;
        chats.push(sm_chat);
        let mut worker = chat("chat-sm-worker", Some("s1"));
        worker.parent_chat_id = Some("chat-sm".into());
        chats.push(worker);
        (held, spaces, chats)
    }

    #[test]
    fn space_row_combines_role_and_shows_placeholder() {
        // On but never opened: a placeholder on the Space row, no chat row.
        let mut snapshot = fixture_snapshot("s1");
        snapshot.standing_roles.push(space_manager_role("s1", None));
        let spaces = [ready("s1", "Repo", snapshot.clone())];
        let model = flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &combined(opts()));
        let sm = model.space_managers.get("s1").expect("placeholder");
        assert!(sm.is_placeholder());
        assert_eq!(sm.state_label(), "starts when opened");
        assert!(model.row(&row_key::space_manager("s1")).is_none());
        // Filtered and searched views leave the placeholder out.
        for options in [
            OutlineOptions { attention_only: true, ..combined(opts()) },
            OutlineOptions { query: "zzz".into(), ..combined(opts()) },
        ] {
            let model = flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &options);
            assert!(model.space_managers.is_empty());
        }

        // Held (adopted): the Space row stands for the chat, and the chat's
        // children come first under the Space rather than vanishing under an
        // item row the Space id never renders.
        let (mut held, spaces, chats) = space_manager_fixture();
        let model = flatten(&spaces, &chats, &HashSet::new(), &combined(opts()));
        let space_row = model.position(&row_key::space("s1")).expect("the Space row");
        let sm = &model.space_managers["s1"];
        assert_eq!((sm.chat_id.as_deref(), sm.state_label()), (Some("chat-sm"), "working"));
        assert!(model.space_managers["s2"].is_placeholder());
        assert!(model.rows.iter().all(|row| row.chat().is_none_or(|chat| chat.chat.id != "chat-sm")));
        assert_eq!(model.position(&row_key::chat("chat-sm")), Some(space_row), "opening the chat highlights the Space row");
        let worker_row = model.position(&row_key::chat("chat-sm-worker")).expect("its child keeps a row");
        assert_eq!(model.rows[worker_row].parent, Some(space_row));
        assert_eq!(worker_row, space_row + 1, "first under the Space");
        assert!(model.row(&row_key::item("s1", "s1")).is_none());
        let searched = OutlineOptions { query: "zzz".into(), ..combined(opts()) };
        let model = flatten(&spaces, &chats, &HashSet::new(), &searched);
        assert!(model.space_managers.contains_key("s1") && !model.space_managers.contains_key("s2"));

        // Off: a plain Space row and an ordinary chat row.
        held.standing_roles[0].disabled_at_ms = Some(1);
        let spaces = [ready("s1", "Repo", held)];
        let model = flatten(&spaces, &chats, &HashSet::new(), &combined(opts()));
        assert!(model.space_managers.is_empty());
        assert!(model.row(&row_key::chat("chat-sm")).is_some_and(|row| row.chat().is_some()));
    }

    #[test]
    fn space_manager_is_its_own_first_row_when_roles_are_not_combined() {
        let (mut held, spaces, chats) = space_manager_fixture();
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(model.space_managers.is_empty(), "the Space row stays plain");
        for space in ["s1", "s2"] {
            let space_row = model.position(&row_key::space(space)).unwrap();
            let sm_row = model.position(&row_key::space_manager(space)).expect("its own row");
            assert_eq!(sm_row, space_row + 1, "first under the Space root");
            assert_eq!(model.rows[sm_row].parent, Some(space_row));
            assert_eq!(model.rows[sm_row].space_id(), Some(space));
        }
        let sm_row = model.position(&row_key::space_manager("s1")).unwrap();
        let OutlineRowKind::SpaceManager(sm) = &model.rows[sm_row].kind else {
            panic!("a Space Manager row");
        };
        assert_eq!((sm.chat_id.as_deref(), sm.state_label()), (Some("chat-sm"), "working"));
        assert!(model.rows.iter().all(|row| row.chat().is_none_or(|chat| chat.chat.id != "chat-sm")));
        assert_eq!(model.position(&row_key::chat("chat-sm")), Some(sm_row));
        let worker_row = model.position(&row_key::chat("chat-sm-worker")).unwrap();
        assert_eq!(model.rows[worker_row].parent, Some(sm_row));
        let OutlineRowKind::SpaceManager(placeholder) = &model.rows[model.position(&row_key::space_manager("s2")).unwrap()].kind else {
            panic!("a placeholder row");
        };
        assert!(placeholder.is_placeholder());

        // Searching keeps the row only for matching children.
        let searched = OutlineOptions { query: "zzz".into(), ..opts() };
        let model = flatten(&spaces, &chats, &HashSet::new(), &searched);
        assert!(model.row(&row_key::space_manager("s1")).is_none());
        assert!(model.row(&row_key::space_manager("s2")).is_none());

        // A held row whose own chat needs the user stays under the
        // attention filter, and a search matching its chat's title keeps it,
        // even with no matching children.
        let mut needs_you = chats.clone();
        for chat in &mut needs_you {
            chat.visible = chat.id == "chat-sm";
        }
        let filtered = OutlineOptions { attention_only: true, ..opts() };
        let model = flatten(&spaces, &needs_you, &HashSet::new(), &filtered);
        assert!(model.row(&row_key::space_manager("s1")).is_some(), "its own chat needs you");
        assert!(model.row(&row_key::space_manager("s2")).is_none(), "the placeholder stays out");
        let title = chats.iter().find(|chat| chat.id == "chat-sm").unwrap().title.to_lowercase();
        let searched = OutlineOptions { query: title, ..opts() };
        let model = flatten(&spaces, &chats, &HashSet::new(), &searched);
        assert!(model.row(&row_key::space_manager("s1")).is_some(), "its chat's title matches");
        let mut quiet = chats.clone();
        for chat in &mut quiet {
            chat.visible = false;
        }
        let model = flatten(&spaces, &quiet, &HashSet::new(), &filtered);
        assert!(model.row(&row_key::space_manager("s1")).is_none(), "nothing needs you");

        // A single Space: the row is the first root.
        let spaces = [ready("s1", "Repo", held.clone())];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert_eq!(model.position(&row_key::space_manager("s1")), Some(0));
        assert_eq!(model.rows[0].depth, 0);

        // Off: no row, and the chat is ordinary again.
        held.standing_roles[0].disabled_at_ms = Some(1);
        let spaces = [ready("s1", "Repo", held)];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(model.row(&row_key::space_manager("s1")).is_none());
        assert!(model.row(&row_key::chat("chat-sm")).is_some_and(|row| row.chat().is_some()));
    }

    #[test]
    fn a_space_with_a_briefing_gets_a_briefing_row_first_under_it() {
        let (_, spaces, chats) = space_manager_fixture();
        let briefed = |asks: usize| OutlineOptions {
            briefing_spaces: [("s1".to_string(), asks)].into_iter().collect(),
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &briefed(2));
        let space_row = model.position(&row_key::space("s1")).unwrap();
        let row = model.position(&row_key::briefing("s1")).expect("s1 has a Briefing row");
        assert_eq!(row, space_row + 1, "first under its Space, ahead of the Space Manager");
        assert_eq!(model.rows[row].parent, Some(space_row));
        assert_eq!(model.rows[row].kind, OutlineRowKind::Briefing { space_id: "s1".into(), asks: 2 });
        assert!(model.rows[row].row_role().is_none(), "a plain row: no role stripe (D-68)");
        assert!(model.row(&row_key::briefing("s2")).is_none(), "only opted-in Spaces");

        // Search hides it; the attention filter keeps it only with open asks.
        let searched = OutlineOptions { query: "zzz".into(), ..briefed(2) };
        assert!(flatten(&spaces, &chats, &HashSet::new(), &searched).row(&row_key::briefing("s1")).is_none());
        let attention = |asks| OutlineOptions { attention_only: true, ..briefed(asks) };
        assert!(flatten(&spaces, &chats, &HashSet::new(), &attention(0)).row(&row_key::briefing("s1")).is_none());
        assert!(flatten(&spaces, &chats, &HashSet::new(), &attention(1)).row(&row_key::briefing("s1")).is_some());
    }

    #[test]
    fn project_shows_a_placeholder_manager_first_and_plain_items_show_none() {
        let spaces = [ready("s1", "Repo", project_snapshot(None))];
        let model = flatten(&spaces, &[], &HashSet::new(), &opts());
        let project = model.position(&row_key::item("s1", API)).unwrap();
        let manager = model.position(&row_key::manager("s1", API)).unwrap();
        assert_eq!(manager, project + 1, "pinned before the project's other children");
        assert_eq!(model.rows[manager].parent, Some(project));
        let row = model.rows[manager].role().unwrap();
        assert_eq!((row.chat_id.as_deref(), row.model.as_deref()), (None, None));
        let plain = model.row(&row_key::item("s1", LAUNCH)).unwrap();
        assert!(model.row(&row_key::manager("s1", LAUNCH)).is_none() && plain.item().is_some());
        assert_eq!(
            model.rows.iter().filter(|row| row.role().is_some()).count(),
            1
        );
    }

    #[test]
    fn vacant_manager_requires_manager_mode_and_hidden_holder_stays_occupied() {
        use mast_proto::ProjectCoordination;
        for mode in [None, Some(ProjectCoordination::Off), Some(ProjectCoordination::Coordinator)] {
            let mut snapshot = project_snapshot(None);
            snapshot.items.iter_mut().find(|item| item.id == API).unwrap().coordination = mode;
            let spaces = [ready("s1", "Repo", snapshot)];
            let model = flatten(&spaces, &[], &HashSet::new(), &opts());
            assert!(model.row(&row_key::manager("s1", API)).is_none());
        }
        let empty = project_snapshot(Some(manager_role(API, None, &[])));
        assert_eq!(empty.item(API).unwrap().effective_coordination(&empty), ProjectCoordination::Off);
        let stale = project_snapshot(Some(manager_role(API, None, &[CHAT_API])));
        assert_eq!(stale.item(API).unwrap().effective_coordination(&stale), ProjectCoordination::Manager { delegate: false });
        let mut explicit = stale.clone();
        explicit.items.iter_mut().find(|item| item.id == API).unwrap().coordination = Some(ProjectCoordination::Off);
        assert_eq!(explicit.item(API).unwrap().effective_coordination(&explicit), ProjectCoordination::Off);
        let role = manager_role(API, Some(CHAT_API), &[CHAT_API]);
        let spaces = [ready("s1", "Repo", project_snapshot(Some(role)))];
        let model = flatten(&spaces, &[], &HashSet::new(), &opts());
        let manager = model.row(&row_key::manager("s1", API)).unwrap().role().unwrap();
        assert_eq!(manager.chat_id.as_deref(), Some(CHAT_API));
    }

    #[test]
    fn manager_chat_is_shown_by_its_row_with_the_model_badge_and_not_twice() {
        let role = manager_role(API, Some(CHAT_API), &[CHAT_API]);
        let spaces = [ready("s1", "Repo", project_snapshot(Some(role)))];
        let mut chats = fixture_chats("s1");
        chats.iter_mut().find(|c| c.id == CHAT_API).unwrap().harness = Some("Opus 5.5".into());
        let options = OutlineOptions {
            compact_single_chat: true,
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        let manager = model.position(&row_key::manager("s1", API)).unwrap();
        let row = model.rows[manager].role().unwrap();
        assert_eq!(row.chat_id.as_deref(), Some(CHAT_API));
        assert_eq!(row.model.as_deref(), Some("Opus 5.5"));
        let chat_title = chats.iter().find(|c| c.id == CHAT_API).unwrap().title.clone();
        assert_eq!(row.label(), chat_title.trim());
        assert_eq!(
            model.position(&row_key::chat(CHAT_API)),
            Some(manager),
            "the chat key resolves to the row, so an open chat highlights it"
        );
        assert!(model.rows.iter().all(|row| row.chat().is_none_or(|c| c.chat.id != CHAT_API)));
        assert!(
            model.row(&row_key::item("s1", API)).unwrap().compact_chat().is_none(),
            "the Manager chat is never folded into the project row"
        );
    }

    #[test]
    fn a_reassigned_manager_chat_shows_only_in_its_row() {
        let mut snapshot = project_snapshot(Some(manager_role(API, Some(CHAT_API), &[CHAT_API])));
        // The user moved the Manager chat to another item of the Space.
        snapshot.assignments.iter_mut().find(|a| a.chat_id == CHAT_API).unwrap().work_item_id = Some(UI.into());
        snapshot.items.iter_mut().find(|i| i.id == API).unwrap().chat_ids.retain(|id| id != CHAT_API);
        snapshot.items.iter_mut().find(|i| i.id == UI).unwrap().chat_ids.push(CHAT_API.into());
        let spaces = [ready("s1", "Repo", snapshot)];
        let model = flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &opts());
        let manager = model.position(&row_key::manager("s1", API)).unwrap();
        assert_eq!(model.rows[manager].role().unwrap().chat_id.as_deref(), Some(CHAT_API));
        let shown: Vec<_> = model.rows.iter().filter(|r| r.chat().is_some_and(|c| c.chat.id == CHAT_API)).collect();
        assert!(shown.is_empty(), "never also an ordinary chat under another item");
    }

    /// A Chat holding a Reviewer or Verifier is labelled by that role first;
    /// the role it was launched in is the fallback.
    #[test]
    fn a_check_role_chat_takes_its_row_role_from_the_standing_role() {
        let mut snapshot = project_snapshot(Some(manager_role(API, Some(CHAT_API), &[CHAT_API])));
        let mut reviewer = manager_role(API_AUTH, Some(CHAT_AUTH), &[CHAT_AUTH]);
        reviewer.role = StandingRoleKind::Reviewer;
        reviewer.id = mast_proto::standing_role_id(StandingRoleKind::Reviewer, API_AUTH);
        snapshot.standing_roles.push(reviewer);
        let mut chats = fixture_chats("s1");
        for chat in &mut chats {
            if chat.id == CHAT_AUTH {
                // Launched as a Worker, then made the item's Reviewer.
                chat.launch_role = Some(mast_proto::LaunchRole::Worker);
            } else if chat.id == CHAT_UI {
                chat.launch_role = Some(mast_proto::LaunchRole::of_standing_role(StandingRoleKind::Verifier));
            }
        }
        let spaces = [ready("s1", "Repo", snapshot)];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let row_role = |id: &str| model.rows.iter().find(|r| r.chat().is_some_and(|c| c.chat.id == id)).and_then(OutlineRow::row_role);
        assert_eq!(row_role(CHAT_AUTH), Some(RowRole::Reviewer));
        assert_eq!(row_role(CHAT_UI), Some(RowRole::Verifier), "no standing role: the launch role");
    }

    #[test]
    fn an_archived_check_role_holder_shows_no_rail() {
        let mut snapshot = project_snapshot(Some(manager_role(API, Some(CHAT_API), &[CHAT_API])));
        let mut reviewer = manager_role(API_AUTH, Some(CHAT_AUTH), &[CHAT_AUTH]);
        reviewer.role = StandingRoleKind::Reviewer;
        reviewer.id = mast_proto::standing_role_id(StandingRoleKind::Reviewer, API_AUTH);
        snapshot.standing_roles.push(reviewer);
        let mut chats = fixture_chats("s1");
        for chat in &mut chats {
            if chat.id == CHAT_AUTH {
                // Still the registry's holder, but archived: the role is vacated.
                chat.archived = true;
                chat.launch_role = Some(mast_proto::LaunchRole::Reviewer);
            } else if chat.id == CHAT_UI {
                chat.archived = true;
                chat.launch_role = Some(mast_proto::LaunchRole::Verifier);
            }
        }
        let spaces = [ready("s1", "Repo", snapshot)];
        let mut options = opts();
        options.show_archived = true;
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        let row_role = |id: &str| model.rows.iter().find(|r| r.chat().is_some_and(|c| c.chat.id == id)).and_then(OutlineRow::row_role);
        for id in [CHAT_AUTH, CHAT_UI] {
            assert!(model.rows.iter().any(|r| r.chat().is_some_and(|c| c.chat.id == id)), "{id} is listed");
            assert_eq!(row_role(id), Some(RowRole::Worker), "{id}: archived, so no Reviewer or Verifier rail");
        }
    }

    #[test]
    fn manager_row_key_and_place_survive_a_hand_off() {
        let before = [ready(
            "s1",
            "Repo",
            project_snapshot(Some(manager_role(API, Some(CHAT_API), &[CHAT_API]))),
        )];
        // The role now points at a successor assigned to the same project;
        // the superseded chat is archived and hidden, so it is not listed.
        let mut after_snapshot = project_snapshot(Some(manager_role(
            API,
            Some("successor"),
            &[CHAT_API, "successor"],
        )));
        after_snapshot
            .items
            .iter_mut()
            .find(|i| i.id == API)
            .unwrap()
            .chat_ids = vec!["successor".into()];
        let mut assignment = after_snapshot
            .assignments
            .iter()
            .find(|a| a.chat_id == CHAT_API)
            .unwrap()
            .clone();
        assignment.chat_id = "successor".into();
        after_snapshot.assignments.retain(|a| a.chat_id != CHAT_API);
        after_snapshot.assignments.push(assignment);
        let after = [ready("s1", "Repo", after_snapshot)];
        let mut chats = fixture_chats("s1");
        let first = flatten(&before, &chats, &HashSet::new(), &opts());
        chats.retain(|c| c.id != CHAT_API);
        let mut successor = chat("successor", Some("s1"));
        successor.harness = Some("Sonnet 5.5".into());
        chats.push(successor);
        let second = flatten(&after, &chats, &HashSet::new(), &opts());

        let key = row_key::manager("s1", API);
        let at = |model: &OutlineModel| model.position(&key).unwrap();
        assert_eq!(at(&first), at(&second), "same place");
        assert_eq!(second.rows[at(&second)].role().unwrap().chat_id.as_deref(), Some("successor"));
        assert_eq!(second.rows[at(&second)].role().unwrap().model.as_deref(), Some("Sonnet 5.5"));
    }

    /// Give `item` extra ordinary chats (`ids`), each assigned to it.
    fn add_chats(snapshot: &mut WorkOutlineSnapshot, item: &str, ids: &[&str]) {
        let template = snapshot.assignments.iter().find(|a| a.chat_id == CHAT_API).unwrap().clone();
        for id in ids {
            let mut assignment = template.clone();
            assignment.chat_id = (*id).into();
            assignment.work_item_id = Some(item.into());
            snapshot.assignments.push(assignment);
            snapshot.items.iter_mut().find(|i| i.id == item).unwrap().chat_ids.push((*id).into());
        }
    }

    /// REQ-23: the engine's item roles (a Lead
    /// and a Coordinator) each get a role row of their own kind.
    #[test]
    fn item_roles_get_rows() {
        for (kind, row_kind) in [
            (StandingRoleKind::Lead, RoleRowKind::Lead),
            (StandingRoleKind::Coordinator, RoleRowKind::ItemCoordinator),
        ] {
            let mut snapshot = project_snapshot(Some(manager_role(API, Some(CHAT_API), &[CHAT_API])));
            let mut role = manager_role(API_AUTH, Some(CHAT_AUTH), &[CHAT_AUTH]);
            role.role = kind;
            role.id = mast_proto::standing_role_id(kind, API_AUTH);
            snapshot.standing_roles.push(role);
            let spaces = [ready("s1", "Repo", snapshot)];
            let chats = fixture_chats("s1");
            let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
            let row = model
                .row(&row_key::role(row_kind, "s1", API_AUTH))
                .unwrap_or_else(|| panic!("no {row_kind:?} row"));
            let role = row.role().unwrap();
            assert_eq!(role.kind, row_kind);
            assert_eq!(role.chat_id.as_deref(), Some(CHAT_AUTH));
            assert_eq!(row_kind.color_key(), match row_kind {
                RoleRowKind::Lead => mast_theme::RoleColorKey::Lead,
                _ => mast_theme::RoleColorKey::Coordinator,
            });
        }
    }

    /// A1's coordination gate on A3's role rows: a vacant project Manager row
    /// shows only in Manager mode, and a vacant project Coordinator row only
    /// in Coordinator mode.
    #[test]
    fn placeholder_follows_the_project_coordination_mode() {
        use mast_proto::ProjectCoordination;
        for (mode, manager, coordinator) in [
            (Some(ProjectCoordination::Manager { delegate: true }), true, false),
            (Some(ProjectCoordination::Off), false, false),
            (Some(ProjectCoordination::Coordinator), false, true),
            (None, false, false),
        ] {
            let mut snapshot = project_snapshot(None);
            snapshot.items.iter_mut().find(|item| item.id == API).unwrap().coordination = mode;
            let spaces = [ready("s1", "Repo", snapshot)];
            let model = flatten(&spaces, &[], &HashSet::new(), &opts());
            assert_eq!(model.row(&row_key::manager("s1", API)).is_some(), manager, "{mode:?}");
            let row = model.row(&row_key::role(RoleRowKind::ProjectCoordinator, "s1", API));
            assert_eq!(row.is_some(), coordinator, "{mode:?}");
            if let Some(row) = row {
                assert!(row.role().unwrap().is_placeholder());
            }
        }
    }

    fn combined(options: OutlineOptions) -> OutlineOptions {
        OutlineOptions { combine_role_with_item: true, ..options }
    }

    /// API is a project with a live Manager (`CHAT_API`), a Manager sub-chat,
    /// a pinned chat and a plain chat; `API_AUTH` is its child item.
    fn combined_fixture() -> ([OutlineSpace; 1], Vec<OutlineChat>) {
        let mut snapshot = project_snapshot(Some(manager_role(API, Some(CHAT_API), &[CHAT_API])));
        add_chats(&mut snapshot, API, &["pinned", "plain", "sub"]);
        let mut chats = fixture_chats("s1");
        for id in ["pinned", "plain", "sub"] {
            chats.push(chat(id, Some("s1")));
        }
        chats.iter_mut().find(|c| c.id == "sub").unwrap().parent_chat_id = Some(CHAT_API.into());
        ([ready("s1", "Repo", snapshot)], chats)
    }

    fn keys_under(model: &OutlineModel, parent: usize) -> Vec<String> {
        model.rows.iter().filter(|r| r.parent == Some(parent)).map(|r| r.key.clone()).collect()
    }

    #[test]
    fn combined_role_folds_into_the_item_row_in_child_order() {
        let (spaces, chats) = combined_fixture();
        let options = combined(OutlineOptions {
            pinned_chats: ["pinned".to_string()].into_iter().collect(),
            ..opts()
        });
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        assert_unique_rows(&model);
        let project = model.position(&row_key::item("s1", API)).unwrap();
        let item = model.rows[project].item().unwrap();
        assert_eq!(item.combined_role.as_ref().unwrap().chat_id.as_deref(), Some(CHAT_API));
        assert_eq!(item.combined_chat.as_ref().map(|c| c.chat.id.as_str()), Some(CHAT_API));
        assert!(model.rows.iter().all(|r| r.role().is_none()), "no separate role row");
        // Pinned chat, the role's sub-chat, the child item, then other chats.
        assert_eq!(
            keys_under(&model, project)[..4],
            [
                row_key::chat("pinned"),
                row_key::chat("sub"),
                row_key::item("s1", API_AUTH),
                row_key::chat("plain"),
            ]
        );
    }

    #[test]
    fn combined_row_keys_all_resolve_to_the_item_row() {
        let (spaces, chats) = combined_fixture();
        let model = flatten(&spaces, &chats, &HashSet::new(), &combined(opts()));
        let project = model.position(&row_key::item("s1", API)).unwrap();
        assert_eq!(model.position(&row_key::chat(CHAT_API)), Some(project));
        assert_eq!(model.position(&row_key::manager("s1", API)), Some(project));
    }

    #[test]
    fn a_placeholder_role_never_combines() {
        let spaces = [ready("s1", "Repo", project_snapshot(None))];
        let model = flatten(&spaces, &[], &HashSet::new(), &combined(opts()));
        let project = model.position(&row_key::item("s1", API)).unwrap();
        assert!(model.rows[project].item().unwrap().combined_role.is_none());
        let role = model.position(&row_key::manager("s1", API)).unwrap();
        assert_eq!(role, project + 1);
        assert!(model.rows[role].role().unwrap().is_placeholder());
    }

    #[test]
    fn setting_off_gives_separate_role_row() {
        let (spaces, chats) = combined_fixture();
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let project = model.position(&row_key::item("s1", API)).unwrap();
        let item = model.rows[project].item().unwrap();
        assert!(item.combined_role.is_none() && item.combined_chat.is_none());
        assert!(item.combined_kid_keys.is_empty());
        let role = model.position(&row_key::manager("s1", API)).unwrap();
        assert_eq!(role, project + 1);
        assert_eq!(model.rows[role].role().unwrap().chat_id.as_deref(), Some(CHAT_API));
        // The role's sub-chat stays under the role row, as before the setting existed.
        assert_eq!(model.rows[model.position(&row_key::chat("sub")).unwrap()].parent, Some(role));
    }

    #[test]
    fn single_chat_compaction_never_applies_to_an_item_with_a_role() {
        let mut snapshot = project_snapshot(Some(manager_role(API, Some(CHAT_API), &[CHAT_API])));
        add_chats(&mut snapshot, API, &["plain"]);
        let mut chats = fixture_chats("s1");
        chats.push(chat("plain", Some("s1")));
        let spaces = [ready("s1", "Repo", snapshot)];
        let options = combined(OutlineOptions { compact_single_chat: true, ..opts() });
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        let item = model.row(&row_key::item("s1", API)).unwrap().item().unwrap();
        assert!(item.compact_chat.is_none());
        assert!(model.position(&row_key::chat("plain")).is_some(), "the plain chat keeps its row");
    }

    #[test]
    fn an_item_with_a_manager_gets_a_role_row_and_no_placeholder_without_one() {
        let mut snapshot = fixture_snapshot("s1");
        snapshot.standing_roles.push(manager_role(API_AUTH, Some(CHAT_AUTH), &[CHAT_AUTH]));
        let spaces = [ready("s1", "Repo", snapshot)];
        let model = flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &opts());
        let item = model.position(&row_key::item("s1", API_AUTH)).unwrap();
        let role = model.position(&row_key::manager("s1", API_AUTH)).unwrap();
        assert_eq!(role, item + 1, "the role row comes first among the children");
        assert_eq!(model.rows[role].role().unwrap().kind, RoleRowKind::Lead);
        assert!(model.row(&row_key::manager("s1", UI)).is_none(), "no placeholder for a plain item");
    }

    #[test]
    fn a_pinned_item_manager_folded_into_its_item_stays_under_a_collapsed_ancestor() {
        let mut snapshot = fixture_snapshot("s1");
        snapshot.standing_roles.push(manager_role(API_AUTH, Some(CHAT_AUTH), &[CHAT_AUTH]));
        let spaces = [ready("s1", "Repo", snapshot)];
        let chats = fixture_chats("s1");
        let collapsed: HashSet<String> = [row_key::item("s1", API)].into();
        let item = row_key::item("s1", API_AUTH);

        let unpinned = flatten(&spaces, &chats, &collapsed, &combined(opts()));
        assert!(unpinned.position(&item).is_none());

        let options = combined(OutlineOptions {
            pinned_chats: [CHAT_AUTH.to_string()].into_iter().collect(),
            ..opts()
        });
        let model = flatten(&spaces, &chats, &collapsed, &options);
        assert_unique_rows(&model);
        let at = model.position(&item).expect("the pinned combined row stays visible");
        assert!(model.rows[at].item().unwrap().combined_role.is_some());
        assert_eq!(model.position(&row_key::chat(CHAT_AUTH)), Some(at));
    }

    /// A pinned combined row kept under a collapsed ancestor brings only its
    /// role's sub-chats, not the rest of the item's subtree, with or without
    /// "Pinned items are always visible".
    #[test]
    fn a_kept_pinned_combined_row_brings_only_its_role_sub_chats() {
        let mut snapshot = fixture_snapshot("s1");
        snapshot.standing_roles.push(manager_role(API_AUTH, Some(CHAT_AUTH), &[CHAT_AUTH]));
        add_chats(&mut snapshot, API_AUTH, &["other"]);
        let spaces = [ready("s1", "Repo", snapshot)];
        let mut chats = fixture_chats("s1");
        chats.push(chat("other", Some("s1")));
        let mut sub = chat("sub", Some("s1"));
        sub.parent_chat_id = Some(CHAT_AUTH.into());
        chats.push(sub);
        let collapsed: HashSet<String> = [row_key::item("s1", API)].into();
        let item = row_key::item("s1", API_AUTH);
        for always_visible in [false, true] {
            let options = combined(OutlineOptions {
                pinned_chats: [CHAT_AUTH.to_string()].into_iter().collect(),
                pinned_always_visible: always_visible,
                ..opts()
            });
            let open = flatten(&spaces, &chats, &HashSet::new(), &options);
            assert!(open.position(&row_key::chat("other")).is_some(), "the item's own chat shows when open");
            let model = flatten(&spaces, &chats, &collapsed, &options);
            assert_unique_rows(&model);
            let at = model.position(&item).expect("the pinned combined row stays visible");
            assert!(model.rows[at].item().unwrap().combined_role.is_some());
            let sub = model.position(&row_key::chat("sub")).expect("the role's sub-chat comes along");
            assert_eq!(model.rows[sub].parent, Some(at), "{always_visible}");
            assert!(model.position(&row_key::chat("other")).is_none(), "{always_visible}");
        }
    }

    #[test]
    fn the_combined_row_follows_a_successor_and_the_pin_carries() {
        let mut role = manager_role(API, Some("successor"), &[CHAT_API, "successor"]);
        role.state = mast_proto::StandingRoleState::HandingOff;
        let mut snapshot = project_snapshot(Some(role));
        add_chats(&mut snapshot, API, &["successor"]);
        snapshot.items.iter_mut().find(|i| i.id == API).unwrap().chat_ids.retain(|id| id != CHAT_API);
        let spaces = [ready("s1", "Repo", snapshot)];
        let mut chats = fixture_chats("s1");
        chats.push(chat("successor", Some("s1")));
        // The shell moves the pin from the superseded chat to the successor.
        let options = combined(OutlineOptions {
            pinned_chats: ["successor".to_string()].into_iter().collect(),
            ..opts()
        });
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        let item = model.row(&row_key::item("s1", API)).unwrap().item().unwrap();
        let folded = item.combined_role.as_ref().unwrap();
        assert_eq!(folded.chat_id.as_deref(), Some("successor"));
        assert!(folded.handing_off, "a hand-off in flight shows its chip");
        assert_eq!(model.position(&row_key::chat("successor")), model.position(&row_key::item("s1", API)));
    }

    /// Every shown row key appears once.
    fn assert_unique_rows(model: &OutlineModel) {
        let mut seen = HashSet::new();
        for row in &model.rows {
            assert!(seen.insert(row.key.as_str()), "{} is shown twice", row.key);
        }
    }

    #[test]
    fn collapsing_a_group_keeps_its_pinned_session_until_an_ancestor_collapses() {
        // Project LAUNCH > group API > pinned session CHAT_API.
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let chats = fixture_chats("s1");
        let pinned = OutlineOptions {
            pinned_chats: [CHAT_API.to_string()].into_iter().collect(),
            ..opts()
        };
        let group = row_key::item("s1", API);
        let project = row_key::item("s1", LAUNCH);
        let session = row_key::chat(CHAT_API);

        let model = flatten(&spaces, &chats, &[group.clone()].into(), &pinned);
        assert_unique_rows(&model);
        let group_ix = model.position(&group).unwrap();
        assert!(model.rows[group_ix].collapsed);
        let at = model.position(&session).expect("the pin stays visible");
        assert_eq!(model.rows[at].parent, Some(group_ix));
        assert_eq!(model.rows[at].depth, model.rows[group_ix].depth + 1);
        assert!(model.position(&row_key::item("s1", API_AUTH)).is_none());
        assert!(model.position(&row_key::chat(CHAT_AUTH)).is_none());

        // Collapsing the project hides the whole branch, pin included.
        let both: HashSet<String> = [group.clone(), project.clone()].into();
        let model = flatten(&spaces, &chats, &both, &pinned);
        assert!(model.position(&group).is_none());
        assert!(model.position(&session).is_none());

        // Reopening the project reveals the pin while the group stays shut.
        let model = flatten(&spaces, &chats, &[group.clone()].into(), &pinned);
        assert_unique_rows(&model);
        assert!(model.row(&group).unwrap().collapsed);
        assert!(model.position(&session).is_some());

        // Unpinned, the session follows the group's collapse again.
        let model = flatten(&spaces, &chats, &[group.clone()].into(), &opts());
        assert!(model.position(&session).is_none());
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert_unique_rows(&model);
        assert_eq!(
            model.rows[model.position(&session).unwrap()].parent,
            model.position(&group)
        );
    }

    #[test]
    fn pinned_always_visible_lists_deep_pins_under_the_collapsed_ancestor() {
        // Project LAUNCH > group API > session CHAT_API > child session.
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = fixture_chats("s1");
        let mut child = chat("child", Some("s1"));
        child.parent_chat_id = Some(CHAT_API.into());
        chats.push(child);
        let off = OutlineOptions {
            pinned_chats: ["child".to_string()].into_iter().collect(),
            ..opts()
        };
        let on = OutlineOptions {
            pinned_always_visible: true,
            ..off.clone()
        };
        let project = row_key::item("s1", LAUNCH);
        let group = row_key::item("s1", API);
        let parent = row_key::chat(CHAT_API);
        let nested = row_key::chat("child");
        let all_collapsed: HashSet<String> =
            [project.clone(), group.clone(), parent.clone()].into();

        // Off: the pin disappears with its collapsed ancestors.
        let model = flatten(&spaces, &chats, &all_collapsed, &off);
        assert!(model.position(&nested).is_none());

        // On: it is listed directly under the outermost collapsed row.
        let model = flatten(&spaces, &chats, &all_collapsed, &on);
        assert_unique_rows(&model);
        let project_ix = model.position(&project).unwrap();
        assert!(model.rows[project_ix].collapsed);
        let at = model.position(&nested).expect("pin stays visible");
        assert_eq!(model.rows[at].parent, Some(project_ix));
        assert_eq!(model.rows[at].depth, model.rows[project_ix].depth + 1);
        assert!(model.position(&group).is_none() && model.position(&parent).is_none());

        // Expanded rows are untouched by the setting.
        let open = flatten(&spaces, &chats, &HashSet::new(), &on);
        assert_eq!(keys(&open), keys(&flatten(&spaces, &chats, &HashSet::new(), &off)));

        // Search shows everything regardless of collapse state.
        let search = |pinned_always_visible| OutlineOptions {
            query: "child".into(),
            pinned_always_visible,
            ..off.clone()
        };
        let searched = flatten(&spaces, &chats, &all_collapsed, &search(true));
        assert_unique_rows(&searched);
        assert_eq!(
            keys(&searched),
            keys(&flatten(&spaces, &chats, &all_collapsed, &search(false)))
        );
    }

    #[test]
    fn pinned_always_visible_keeps_a_pins_subtree_and_ignores_unpinned_rows() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = fixture_chats("s1");
        let mut child = chat("child", Some("s1"));
        child.parent_chat_id = Some(CHAT_API.into());
        chats.push(child);
        let on = OutlineOptions {
            pinned_chats: [CHAT_API.to_string(), "child".to_string()].into(),
            pinned_always_visible: true,
            ..opts()
        };
        let project = row_key::item("s1", LAUNCH);
        let model = flatten(&spaces, &chats, &[project.clone()].into(), &on);
        assert_unique_rows(&model);
        let project_ix = model.position(&project).unwrap();
        let parent_ix = model.position(&row_key::chat(CHAT_API)).unwrap();
        let child_ix = model.position(&row_key::chat("child")).unwrap();
        assert_eq!(model.rows[parent_ix].parent, Some(project_ix));
        assert_eq!(model.rows[child_ix].parent, Some(parent_ix));
        assert!(model.position(&row_key::chat(CHAT_AUTH)).is_none());
    }

    #[test]
    fn a_pinned_child_session_follows_its_parent_session_level() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = fixture_chats("s1");
        let mut child = chat("child", Some("s1"));
        child.parent_chat_id = Some(CHAT_API.into());
        chats.push(child);
        let options = OutlineOptions {
            pinned_chats: ["child".to_string()].into_iter().collect(),
            ..opts()
        };
        let parent = row_key::chat(CHAT_API);
        let nested = row_key::chat("child");

        let model = flatten(&spaces, &chats, &[parent.clone()].into(), &options);
        assert_unique_rows(&model);
        assert_eq!(
            model.rows[model.position(&nested).unwrap()].parent,
            model.position(&parent)
        );

        // The parent session's group is an ancestor above the pin's level.
        let model = flatten(
            &spaces,
            &chats,
            &[row_key::item("s1", API)].into(),
            &options,
        );
        assert!(model.position(&parent).is_none() && model.position(&nested).is_none());
    }

    #[test]
    fn a_pinned_manager_stays_visible_under_its_collapsed_project() {
        let role = manager_role(API, Some(CHAT_API), &[CHAT_API]);
        let spaces = [ready("s1", "Repo", project_snapshot(Some(role)))];
        let chats = fixture_chats("s1");
        let project: HashSet<String> = [row_key::item("s1", API)].into();
        let manager = row_key::manager("s1", API);

        let unpinned = flatten(&spaces, &chats, &project, &opts());
        assert!(unpinned.position(&manager).is_none());

        let options = OutlineOptions {
            pinned_chats: [CHAT_API.to_string()].into_iter().collect(),
            ..opts()
        };
        let model = flatten(&spaces, &chats, &project, &options);
        assert_unique_rows(&model);
        let at = model
            .position(&manager)
            .expect("pinned Manager stays visible");
        assert_eq!(
            model.position(&row_key::chat(CHAT_API)),
            Some(at),
            "one row, not a duplicate"
        );
        assert!(model.position(&row_key::item("s1", API_AUTH)).is_none());
    }

    #[test]
    fn manager_placeholder_stays_out_of_filtered_searched_and_archived_views() {
        let spaces = [ready("s1", "Repo", project_snapshot(None))];
        let attention = OutlineOptions {
            attention_only: true,
            ..opts()
        };
        assert!(
            flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &attention)
                .rows
                .iter()
                .all(|row| row.role().is_none())
        );
        let search = OutlineOptions {
            query: "api".into(),
            ..opts()
        };
        assert!(
            flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &search)
                .rows
                .iter()
                .all(|row| row.role().is_none())
        );
        let mut archived = project_snapshot(None);
        archived
            .items
            .iter_mut()
            .find(|i| i.id == API)
            .unwrap()
            .archived_at = Some(1);
        let spaces = [ready("s1", "Repo", archived)];
        let show = OutlineOptions {
            show_archived: true,
            ..opts()
        };
        assert!(
            flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &show)
                .rows
                .iter()
                .all(|row| row.role().is_none())
        );
    }

    #[test]
    fn assigned_hidden_chat_is_not_reported_missing() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = fixture_chats("s1");
        let mut side = chat(CHAT_GHOST, Some("s1"));
        side.visible = false;
        chats.push(side);
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(model.row(&row_key::chat(CHAT_GHOST)).is_none());
    }

    #[test]
    fn single_space_flattens_three_levels_with_chats_dangling_and_unassociated() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let model = flatten(&spaces, &fixture_chats("s1"), &HashSet::new(), &opts());
        let item = |id: &str| row_key::item("s1", id);
        let chat = |id: &str| row_key::chat(id);
        assert!(!model.multi_space);
        assert_eq!(
            keys(&model),
            vec![
                (0, item(LAUNCH)),
                (1, item(API)),
                (2, item(API_AUTH)),
                (3, chat(CHAT_AUTH)),
                (2, chat(CHAT_API)),
                (2, chat(CHAT_GHOST)),
                (1, item(UI)),
                (2, chat(CHAT_UI)),
                (0, item(HOUSEKEEPING)),
                (0, row_key::unassociated(Some("s1"))),
                (1, chat(CHAT_LOOSE_A)),
                (1, chat(CHAT_LOOSE_B)),
                (1, chat(CHAT_ORPHAN)),
            ],
            "archived `Retired experiments` is excluded by default"
        );
        let ghost = model.row(&chat(CHAT_GHOST)).unwrap().chat().unwrap();
        assert!(ghost.dangling, "a missing chat stays inspectable");
        let ui = model.row(&item(UI)).unwrap().item().unwrap();
        assert!(ui.needs_user_action());
        assert_eq!(ui.chat_count, 1);
        let api = model.row(&item(API)).unwrap().item().unwrap();
        assert!(api.has_references);
        // Parent links point at the right rows.
        let auth = model.position(&chat(CHAT_AUTH)).unwrap();
        assert_eq!(
            model.ancestor_keys(auth),
            vec![
                item(API_AUTH).as_str(),
                item(API).as_str(),
                item(LAUNCH).as_str()
            ]
        );
    }

    #[test]
    fn an_assigned_older_scheduled_run_stays_hidden_under_its_item() {
        let mut snapshot = fixture_snapshot("s1");
        let ui = snapshot.items.iter_mut().find(|i| i.id == UI).unwrap();
        ui.chat_ids.push("older-run".into());
        ui.chat_ids.sort();
        snapshot.hidden_run_chat_ids = vec!["older-run".into()];
        let spaces = [ready("s1", "Repo", snapshot)];
        let mut chats = fixture_chats("s1");
        chats.push(OutlineChat {
            visible: false,
            ..chat("older-run", Some("s1"))
        });
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(
            model.row(&row_key::chat("older-run")).is_none(),
            "neither under its item nor in Unassociated Chats"
        );
        let ui = model.row(&row_key::item("s1", UI)).unwrap().item().unwrap();
        assert_eq!(ui.chat_count, 1);
    }

    #[test]
    fn multi_space_renders_one_collapsible_root_per_space_and_projectless_group() {
        let mut chats = fixture_chats("s1");
        chats.push(chat("b-chat", Some("s2")));
        chats.push(chat("loose", None));
        let spaces = [
            ready("s1", "Alpha", fixture_snapshot("s1")),
            OutlineSpace {
                id: "s2".into(),
                label: "Beta".into(),
                load: WorkOutlineLoad::Loading,
                hidden: false,
            },
        ];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(model.multi_space);
        let roots: Vec<&str> = model
            .rows
            .iter()
            .filter(|row| row.depth == 0)
            .map(|row| row.key.as_str())
            .collect();
        assert_eq!(roots, ["space:s1", "space:s2", PROJECTLESS_GROUP_KEY]);
        // An unloaded Space still shows its chats, unassociated, with a notice.
        let s2 = model.position("space:s2").unwrap();
        assert_eq!(model.rows[s2 + 1].key, row_key::notice("s2"));
        assert_eq!(model.rows[s2 + 2].key, row_key::unassociated(Some("s2")));
        assert_eq!(model.rows[s2 + 3].key, row_key::chat("b-chat"));
        assert_eq!(model.rows[s2 + 3].depth, 2);
        // Projectless only in the All-spaces view.
        assert!(model.row(&row_key::chat("loose")).is_some());
        let scoped = flatten(&spaces, &chats, &HashSet::new(), &OutlineOptions::default());
        assert!(scoped.row(&row_key::chat("loose")).is_none());
        assert!(scoped.row(PROJECTLESS_GROUP_KEY).is_none());

        // Collapsing a Space root hides its rows but keeps the root.
        let collapsed: HashSet<String> = ["space:s1".to_string()].into();
        let folded = flatten(&spaces, &chats, &collapsed, &opts());
        let root = folded.row("space:s1").unwrap();
        assert!(root.collapsed && root.has_children);
        assert!(folded.row(&row_key::item("s1", LAUNCH)).is_none());
        assert!(folded.row("space:s2").is_some());
    }

    #[test]
    fn hidden_spaces_render_nothing_unless_revealed_and_never_leak_chats() {
        let mut chats = fixture_chats("s1");
        let mut b_child = chat("b-child", Some("s2"));
        b_child.parent_chat_id = Some(CHAT_API.into());
        chats.push(chat("b-chat", Some("s2")));
        chats.push(b_child);
        chats.push(chat("loose", None));
        let mut s1 = ready("s1", "Alpha", fixture_snapshot("s1"));
        s1.hidden = true;
        let spaces = [s1.clone(), ready("s2", "Beta", fixture_snapshot("s2"))];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(model.multi_space, "a hidden Space still counts");
        assert_eq!(model.hidden_spaces, 1);
        assert!(model.row("space:s1").is_none());
        assert!(model.row(&row_key::item("s1", LAUNCH)).is_none());
        // s1's Chats are gone from the Outline, not moved to the projectless
        // group; a child Chat of a hidden parent falls back to its own home.
        assert!(model.row(&row_key::chat(CHAT_API)).is_none());
        assert!(model.row(&row_key::chat(CHAT_LOOSE_A)).is_none());
        let child = model.position(&row_key::chat("b-child")).unwrap();
        assert_eq!(
            model.rows[model.rows[child].parent.unwrap()].key,
            row_key::unassociated(Some("s2"))
        );
        assert!(model.row(&row_key::chat("loose")).is_some());
        assert!(model.row("space:s2").is_some());

        // Revealed: a bare, childless, flagged root row.
        let revealed = OutlineOptions {
            show_hidden_spaces: true,
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &revealed);
        let row = model.row("space:s1").unwrap();
        assert!(!row.has_children);
        assert!(matches!(
            row.kind,
            OutlineRowKind::Space { hidden: true, .. }
        ));
        assert!(model.row(&row_key::chat(CHAT_API)).is_none());

        // One Space: hiding does not apply (there is no root row).
        let model = flatten(&[s1], &fixture_chats("s1"), &HashSet::new(), &opts());
        assert_eq!(model.hidden_spaces, 0);
        assert!(model.row(&row_key::item("s1", LAUNCH)).is_some());
    }

    #[test]
    fn single_space_folds_projectless_chats_into_its_unassociated_group() {
        let mut chats = fixture_chats("s1");
        chats.push(chat("loose", None));
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let loose = model.position(&row_key::chat("loose")).unwrap();
        assert_eq!(
            model.rows[model.rows[loose].parent.unwrap()].key,
            row_key::unassociated(Some("s1"))
        );
        // No spaces at all: a lone projectless group.
        let model = flatten(&[], &[chat("loose", None)], &HashSet::new(), &opts());
        assert_eq!(
            keys(&model),
            vec![
                (0, PROJECTLESS_GROUP_KEY.to_string()),
                (1, row_key::chat("loose"))
            ]
        );
    }

    #[test]
    fn a_child_started_on_another_item_lives_under_that_item() {
        let mut chats = fixture_chats("s1");
        // A coordinator's child: parent on w-api, the child itself on w-ui.
        chats
            .iter_mut()
            .find(|c| c.id == CHAT_UI)
            .unwrap()
            .parent_chat_id = Some(CHAT_API.into());
        // A subagent on its parent's own item still nests under the parent.
        let mut same_item = chat(CHAT_GHOST, Some("s1"));
        same_item.parent_chat_id = Some(CHAT_API.into());
        chats.push(same_item);
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let parent_of = |key: String| {
            let ix = model.position(&key).unwrap();
            model.rows[model.rows[ix].parent.unwrap()].key.clone()
        };
        assert_eq!(parent_of(row_key::chat(CHAT_UI)), row_key::item("s1", UI));
        assert_eq!(
            parent_of(row_key::chat(CHAT_GHOST)),
            row_key::chat(CHAT_API)
        );
    }

    #[test]
    fn child_chats_nest_under_a_shown_parent_otherwise_under_their_own_home() {
        let mut chats = fixture_chats("s1");
        let mut child = chat("child", Some("s1"));
        child.parent_chat_id = Some(CHAT_API.into());
        chats.push(child);
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let ix = model.position(&row_key::chat("child")).unwrap();
        assert_eq!(
            model.rows[model.rows[ix].parent.unwrap()].key,
            row_key::chat(CHAT_API)
        );
        assert!(model.row(&row_key::chat(CHAT_API)).unwrap().has_children);

        // Parent hidden (archived + filtered): the child falls back to
        // Unassociated rather than vanishing.
        chats.iter_mut().find(|c| c.id == CHAT_API).unwrap().visible = false;
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let ix = model.position(&row_key::chat("child")).unwrap();
        assert_eq!(
            model.rows[model.rows[ix].parent.unwrap()].key,
            row_key::unassociated(Some("s1"))
        );
        // A filtered (not missing) chat is not shown as dangling.
        assert!(model.row(&row_key::chat(CHAT_API)).is_none());
    }

    #[test]
    fn hide_completed_hides_leaf_completed_items_and_counts_them_but_keeps_ones_with_chats() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let mut chats = fixture_chats("s1");
        let options = OutlineOptions {
            hide_completed: true,
            ..opts()
        };
        // `Auth endpoints` is completed but has a visible chat: kept.
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        let auth = model.row(&row_key::item("s1", API_AUTH)).unwrap();
        assert!(auth.item().unwrap().kept_for_descendants);
        assert_eq!(model.hidden_completed, 0);
        // Its chat filtered out (stale): the completed item hides and counts.
        chats
            .iter_mut()
            .find(|c| c.id == CHAT_AUTH)
            .unwrap()
            .visible = false;
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        assert!(model.row(&row_key::item("s1", API_AUTH)).is_none());
        assert_eq!(model.hidden_completed, 1);
        // Reveal: shown again.
        let revealed = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(revealed.row(&row_key::item("s1", API_AUTH)).is_some());
        // Archived items appear only with show_archived.
        let archived = flatten(
            &spaces,
            &chats,
            &HashSet::new(),
            &OutlineOptions {
                show_archived: true,
                ..opts()
            },
        );
        let retired = archived.row(&row_key::item("s1", RETIRED)).unwrap();
        assert!(retired.item().unwrap().archived);
    }

    /// The fixture with `RETIRED` (archived) acting as a synced PR item that
    /// the sync archived, with `CHAT_PR` assigned to it.
    fn archived_synced_pr_spaces() -> ([OutlineSpace; 1], Vec<OutlineChat>) {
        let mut snapshot = fixture_snapshot("s1");
        let retired = snapshot
            .items
            .iter_mut()
            .find(|item| item.id == RETIRED)
            .unwrap();
        retired.chat_ids = vec![CHAT_PR.into()];
        retired.external_sync_state = Some(mast_proto::WorkItemExternalSyncState {
            provider: "github".into(),
            external_id: "acme/launch#42".into(),
            round: 1,
            request_state: mast_proto::PrReviewRequestState::Merged,
            archived_by_sync: Some(mast_proto::PrReviewRequestState::Merged),
            marker: None,
            archived_by_linear_sync: false,
            ..Default::default()
        });
        let mut chats = fixture_chats("s1");
        chats.push(chat(CHAT_PR, Some("s1")));
        ([ready("s1", "Repo", snapshot)], chats)
    }

    const CHAT_PR: &str = "chat-pr";

    #[test]
    fn attention_filter_keeps_archived_ancestors_and_omits_empty_spaces() {
        let (spaces, mut chats) = archived_synced_pr_spaces();
        for chat in &mut chats {
            chat.visible = chat.id == CHAT_PR;
        }
        let spaces = [
            spaces[0].clone(),
            ready("s2", "Empty", fixture_snapshot("s2")),
        ];
        let options = OutlineOptions {
            attention_only: true,
            ..opts()
        };
        let model = flatten(&spaces, &chats, &HashSet::new(), &options);
        assert!(model.row(&row_key::space("s2")).is_none());
        let chat = model.row(&row_key::chat(CHAT_PR)).unwrap();
        assert_eq!(
            model.rows[chat.parent.unwrap()].key,
            row_key::item("s1", RETIRED)
        );
        assert!(model.row(&row_key::chat(CHAT_GHOST)).is_none());
        let searched = flatten(
            &spaces,
            &chats,
            &HashSet::new(),
            &OutlineOptions {
                query: "no matching title".into(),
                ..options
            },
        );
        assert!(searched.rows.is_empty());
    }

    #[test]
    fn an_archived_synced_pr_item_with_a_live_chat_is_hidden_and_its_chat_stays_reachable() {
        let (spaces, chats) = archived_synced_pr_spaces();
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(
            model.row(&row_key::item("s1", RETIRED)).is_none(),
            "the live chat no longer pins the archived item in view"
        );
        let chat_row = model.row(&row_key::chat(CHAT_PR)).expect("chat not lost");
        assert!(!chat_row.chat().unwrap().dangling);
        let parent = &model.rows[chat_row.parent.unwrap()];
        assert_eq!(parent.key, row_key::unassociated(Some("s1")));
        assert!(chat_row.chat().unwrap().work_item.is_none());
    }

    #[test]
    fn showing_archived_items_brings_the_synced_pr_item_back_with_its_chat() {
        let (spaces, chats) = archived_synced_pr_spaces();
        let model = flatten(
            &spaces,
            &chats,
            &HashSet::new(),
            &OutlineOptions {
                show_archived: true,
                ..opts()
            },
        );
        let item = model.row(&row_key::item("s1", RETIRED)).unwrap();
        assert!(item.item().unwrap().archived);
        let chat_row = model.row(&row_key::chat(CHAT_PR)).unwrap();
        assert_eq!(model.rows[chat_row.parent.unwrap()].key, item.key);
    }

    #[test]
    fn a_hidden_archived_item_drops_its_missing_chat_rows_and_keeps_search_working() {
        let (spaces, mut chats) = archived_synced_pr_spaces();
        chats.retain(|c| c.id != CHAT_PR);
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        assert!(model.row(&row_key::item("s1", RETIRED)).is_none());
        assert!(model.row(&row_key::chat(CHAT_PR)).is_none());
        // A search that matches the chat finds it under Unassociated Chats.
        let (spaces, chats) = archived_synced_pr_spaces();
        let model = flatten(
            &spaces,
            &chats,
            &HashSet::new(),
            &OutlineOptions {
                query: "chat chat-pr".into(),
                ..opts()
            },
        );
        assert!(model.row(&row_key::chat(CHAT_PR)).is_some());
        assert!(model.row(&row_key::item("s1", RETIRED)).is_none());
    }

    #[test]
    fn an_archived_item_with_a_visible_child_item_stays_with_its_chats() {
        let (spaces, chats) = archived_synced_pr_spaces();
        let WorkOutlineLoad::Ready(snapshot) = &spaces[0].load else {
            unreachable!()
        };
        let mut snapshot = (**snapshot).clone();
        let retired = snapshot
            .items
            .iter_mut()
            .find(|item| item.id == RETIRED)
            .unwrap();
        retired.child_ids = vec![HOUSEKEEPING.into()];
        snapshot
            .items
            .iter_mut()
            .find(|item| item.id == HOUSEKEEPING)
            .unwrap()
            .parent_work_item_id = Some(RETIRED.into());
        snapshot.root_work_item_ids.retain(|id| id != HOUSEKEEPING);
        let spaces = [ready("s1", "Repo", snapshot)];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let retired = model.row(&row_key::item("s1", RETIRED)).unwrap();
        assert!(retired.item().unwrap().kept_for_descendants);
        let chat_row = model.row(&row_key::chat(CHAT_PR)).unwrap();
        assert_eq!(model.rows[chat_row.parent.unwrap()].key, retired.key);
    }

    #[test]
    fn search_keeps_matches_with_ancestors_and_subtrees_and_ignores_collapse() {
        let spaces = [ready("s1", "Repo", fixture_snapshot("s1"))];
        let collapsed: HashSet<String> = [row_key::item("s1", LAUNCH)].into();
        let model = flatten(
            &spaces,
            &fixture_chats("s1"),
            &collapsed,
            &OutlineOptions {
                query: "auth".into(),
                ..opts()
            },
        );
        assert_eq!(
            keys(&model),
            vec![
                (0, row_key::item("s1", LAUNCH)),
                (1, row_key::item("s1", API)),
                (2, row_key::item("s1", API_AUTH)),
                (3, row_key::chat(CHAT_AUTH)),
            ]
        );
    }

    #[test]
    fn dangling_work_item_and_space_mismatch_chats_land_unassociated() {
        let mut snapshot = fixture_snapshot("s1");
        // A chat the snapshot lists on an item but which belongs to another Space.
        snapshot.items[1].chat_ids.push("foreign".into());
        snapshot
            .assignments
            .push(mast_proto::WorkItemChatAssignmentView {
                chat_id: "foreign".into(),
                space_id: "s1".into(),
                work_item_id: Some(API.into()),
                assigned_by: None,
                assigned_at: 0,
                generation: None,
                state: WorkItemChatAssignmentState::SpaceMismatch,
            });
        let mut chats = fixture_chats("s1");
        chats.push(chat("foreign", Some("s2")));
        let spaces = [
            ready("s1", "A", snapshot),
            ready(
                "s2",
                "B",
                WorkOutlineSnapshot {
                    space_id: "s2".into(),
                    available: true,
                    synced: true,
                    ..Default::default()
                },
            ),
        ];
        let model = flatten(&spaces, &chats, &HashSet::new(), &opts());
        let ix = model.position(&row_key::chat("foreign")).unwrap();
        assert_eq!(
            model.rows[model.rows[ix].parent.unwrap()].key,
            row_key::unassociated(Some("s2"))
        );
        let orphan = model.position(&row_key::chat(CHAT_ORPHAN)).unwrap();
        assert_eq!(
            model.rows[model.rows[orphan].parent.unwrap()].key,
            row_key::unassociated(Some("s1"))
        );
    }

    #[test]
    fn paths_descendants_and_move_destinations() {
        let snapshot = fixture_snapshot("s1");
        let path: Vec<&str> = item_path(&snapshot, API_AUTH)
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(path, ["Launch v2", "API", "Auth endpoints"]);
        assert_eq!(
            path_label(path.iter().copied()),
            "Launch v2 › API › Auth endpoints"
        );
        assert_eq!(
            descendants(&snapshot, LAUNCH),
            [API, API_AUTH, UI]
                .iter()
                .map(|s| s.to_string())
                .collect::<HashSet<String>>()
        );
        let dests = destinations(&snapshot, Some(API));
        let ids: Vec<Option<&str>> = dests.iter().map(|d| d.item_id.as_deref()).collect();
        // Not itself, not its descendant, not the archived item.
        assert_eq!(ids, [None, Some(LAUNCH), Some(UI), Some(HOUSEKEEPING)]);
    }

    /// A synthetic outline of `roots × per_root` items, each with one chat.
    pub(crate) fn large_snapshot(
        space: &str,
        roots: usize,
        per_root: usize,
    ) -> (WorkOutlineSnapshot, Vec<OutlineChat>) {
        let mut items = Vec::new();
        let mut root_ids = Vec::new();
        let mut chats = Vec::new();
        let base = fixture_snapshot(space).items[0].clone();
        for r in 0..roots {
            let root_id = format!("r{r}");
            let child_ids: Vec<String> = (0..per_root).map(|c| format!("r{r}c{c}")).collect();
            let mut root = base.clone();
            root.id = root_id.clone();
            root.title = format!("Root {r}");
            root.parent_work_item_id = None;
            root.child_ids = child_ids.clone();
            root.chat_ids = Vec::new();
            root.depth = 0;
            items.push(root);
            root_ids.push(root_id.clone());
            for child_id in child_ids {
                let mut child = base.clone();
                child.id = child_id.clone();
                child.title = format!("Item {child_id}");
                child.parent_work_item_id = Some(root_id.clone());
                child.child_ids = Vec::new();
                let chat_id = format!("chat-{child_id}");
                child.chat_ids = vec![chat_id.clone()];
                child.depth = 1;
                items.push(child);
                chats.push(chat(&chat_id, Some(space)));
            }
        }
        (
            WorkOutlineSnapshot {
                space_id: space.into(),
                available: true,
                synced: true,
                revision: 1,
                root_work_item_ids: root_ids,
                items,
                ..Default::default()
            },
            chats,
        )
    }
}

#[cfg(test)]
mod compact_tests {
    use std::collections::HashSet;

    use super::super::nav::{NavCommand, navigate, reconcile_selection};
    use super::super::store::fixture_ids::*;
    use super::super::store::fixture_snapshot;
    use super::tests::{fixture_chats, ready};
    use super::*;

    fn options(compact: bool) -> OutlineOptions {
        OutlineOptions {
            all_spaces: true,
            compact_single_chat: compact,
            ..Default::default()
        }
    }

    fn build(
        snapshot: WorkOutlineSnapshot,
        chats: &[OutlineChat],
        options: &OutlineOptions,
    ) -> OutlineModel {
        flatten(
            &[ready("s1", "Repo", snapshot)],
            chats,
            &HashSet::new(),
            options,
        )
    }

    fn item(id: &str) -> String {
        row_key::item("s1", id)
    }

    fn chat_key(id: &str) -> String {
        row_key::chat(id)
    }

    fn compact_of<'a>(model: &'a OutlineModel, id: &str) -> Option<&'a ChatRow> {
        model.row(&item(id)).and_then(OutlineRow::compact_chat)
    }

    #[test]
    fn a_lone_live_chat_is_folded_into_its_item_row() {
        let model = build(fixture_snapshot("s1"), &fixture_chats("s1"), &options(true));
        assert!(model.position(&chat_key(CHAT_AUTH)).is_some());
        // Its row is gone; its key resolves to the item's row.
        let auth = model.position(&item(API_AUTH)).unwrap();
        assert_eq!(model.position(&chat_key(CHAT_AUTH)), Some(auth));
        assert_eq!(
            model.canonical_key(&chat_key(CHAT_AUTH)),
            Some(item(API_AUTH).as_str())
        );
        assert!(
            !model
                .rows
                .iter()
                .any(|row| row.key == chat_key(CHAT_AUTH) || row.key == chat_key(CHAT_UI))
        );
        assert_eq!(compact_of(&model, API_AUTH).unwrap().chat.id, CHAT_AUTH);
        assert_eq!(compact_of(&model, UI).unwrap().chat.id, CHAT_UI);
        let row = &model.rows[auth];
        assert!(!row.has_children && row.child_count == 0);
        assert_eq!(row.open_chat().unwrap().chat.id, CHAT_AUTH);
        // One row fewer per folded Chat than the expanded outline.
        let expanded = build(
            fixture_snapshot("s1"),
            &fixture_chats("s1"),
            &options(false),
        );
        assert_eq!(model.len() + 2, expanded.len());
    }

    #[test]
    fn items_that_need_their_own_chat_rows_stay_expanded() {
        // Two chats (w-api: one live, one dangling), and child items.
        let model = build(fixture_snapshot("s1"), &fixture_chats("s1"), &options(true));
        assert!(compact_of(&model, API).is_none());
        assert!(model.row(&chat_key(CHAT_API)).unwrap().chat().is_some());
        assert!(model.row(&chat_key(CHAT_GHOST)).unwrap().chat().is_some());
        // Items without chats are untouched.
        assert!(compact_of(&model, LAUNCH).is_none());
    }

    #[test]
    fn a_dangling_lone_chat_keeps_its_row() {
        let mut snapshot = fixture_snapshot("s1");
        // w-api: drop the live chat, leaving only the ghost.
        let api = snapshot.items.iter_mut().find(|i| i.id == API).unwrap();
        api.chat_ids.retain(|id| id != CHAT_API);
        let chats: Vec<_> = fixture_chats("s1")
            .into_iter()
            .filter(|c| c.id != CHAT_API)
            .collect();
        let model = build(snapshot, &chats, &options(true));
        assert!(compact_of(&model, API).is_none());
        assert!(
            model
                .row(&chat_key(CHAT_GHOST))
                .unwrap()
                .chat()
                .unwrap()
                .dangling
        );
    }

    #[test]
    fn a_second_chat_expands_the_row_and_selection_stays_on_the_item() {
        let snapshot = fixture_snapshot("s1");
        let before = build(snapshot.clone(), &fixture_chats("s1"), &options(true));
        assert!(compact_of(&before, UI).is_some());

        let mut snapshot = snapshot;
        let ui = snapshot.items.iter_mut().find(|i| i.id == UI).unwrap();
        ui.chat_ids.push(CHAT_LOOSE_A.into());
        let after = build(snapshot, &fixture_chats("s1"), &options(true));
        assert!(compact_of(&after, UI).is_none());
        let ui_ix = after.position(&item(UI)).unwrap();
        let mut below = [CHAT_UI, CHAT_LOOSE_A].map(|id| after.position(&chat_key(id)).unwrap());
        below.sort_unstable();
        assert_eq!(below, [ui_ix + 1, ui_ix + 2]);

        // Selecting the compact row keeps it (the item) once it expands.
        assert_eq!(
            reconcile_selection(&before, &after, &item(UI)),
            Some(item(UI))
        );
    }

    #[test]
    fn a_child_item_or_a_sub_chat_expands_the_row() {
        let mut snapshot = fixture_snapshot("s1");
        // Move w-housekeeping under w-ui.
        snapshot.root_work_item_ids.retain(|id| id != HOUSEKEEPING);
        snapshot
            .items
            .iter_mut()
            .find(|i| i.id == UI)
            .unwrap()
            .child_ids
            .push(HOUSEKEEPING.into());
        let model = build(snapshot, &fixture_chats("s1"), &options(true));
        assert!(compact_of(&model, UI).is_none());
        assert!(model.row(&chat_key(CHAT_UI)).unwrap().chat().is_some());

        // A sub-chat nested under the item's chat.
        let mut chats = fixture_chats("s1");
        chats
            .iter_mut()
            .find(|c| c.id == CHAT_LOOSE_A)
            .unwrap()
            .parent_chat_id = Some(CHAT_UI.into());
        let model = build(fixture_snapshot("s1"), &chats, &options(true));
        assert!(compact_of(&model, UI).is_none());
        let ui = model.position(&chat_key(CHAT_UI)).unwrap();
        assert_eq!(model.rows[ui + 1].key, chat_key(CHAT_LOOSE_A));
    }

    #[test]
    fn an_archived_chat_keeps_its_own_row() {
        let mut chats = fixture_chats("s1");
        chats.iter_mut().find(|c| c.id == CHAT_UI).unwrap().archived = true;
        let model = build(fixture_snapshot("s1"), &chats, &options(true));
        assert!(compact_of(&model, UI).is_none());
        assert!(
            model
                .row(&chat_key(CHAT_UI))
                .unwrap()
                .chat()
                .unwrap()
                .chat
                .archived
        );
    }

    #[test]
    fn selection_survives_compact_and_expanded_in_both_directions() {
        let chats = fixture_chats("s1");
        let expanded = build(fixture_snapshot("s1"), &chats, &options(false));
        let compact = build(fixture_snapshot("s1"), &chats, &options(true));
        // The Chat row was selected, then folded: the item row takes it.
        assert_eq!(
            reconcile_selection(&expanded, &compact, &chat_key(CHAT_UI)),
            Some(item(UI))
        );
        // The item row was selected, then expanded: still the item.
        assert_eq!(
            reconcile_selection(&compact, &expanded, &item(UI)),
            Some(item(UI))
        );
    }

    #[test]
    fn keyboard_navigation_treats_the_compact_row_as_one_row() {
        let model = build(fixture_snapshot("s1"), &fixture_chats("s1"), &options(true));
        let step = |from: &str, command| navigate(&model, Some(from), command).select;
        // Down from w-api-auth lands on the next row, not a Chat row below it.
        assert_eq!(
            step(&item(API_AUTH), NavCommand::Next),
            Some(chat_key(CHAT_API))
        );
        assert_eq!(
            step(&chat_key(CHAT_API), NavCommand::Previous),
            Some(item(API_AUTH))
        );
        // No child to descend into.
        assert_eq!(step(&item(UI), NavCommand::Child), None);
        assert_eq!(step(&item(UI), NavCommand::Parent), Some(item(LAUNCH)));
    }
}
