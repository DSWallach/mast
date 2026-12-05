//! The app shell (zeron `__root.tsx`): sidebar column + main panel + optional
//! right "Changes" pane, plus the boot splash and the connection gate.
//!
//! Layout is zeron's: collapsible drag-resizable sidebar (224–400px, default
//! 256) with a 200ms ease-out width transition; main panel with an h-11 header,
//! content outlet, and a reserved h-6 status strip so later content never
//! shifts; right pane scaffold (360px floor, default 520), hidden by default.
//! Widths/collapsed state persist to `ui-settings.json` (debounced).
//!
//! Resize handles use gpui's drag-and-drop pattern (an `on_drag` with an empty
//! ghost view + `on_drag_move::<Marker>` on the root), the same idiom as Zed's
//! dock. Double-clicking a handle resets that pane to its default width.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::Utc;
use gpui::{
    Action, AnyElement, App, ClipboardItem, Context, Empty, Entity, FocusHandle, Focusable as _,
    IntoElement, KeyBinding, Keystroke, ModifiersChangedEvent, MouseButton, MouseDownEvent,
    MouseUpEvent, Pixels, Point, Render, SharedString, Subscription, Task, Window,
    WindowControlArea, actions, div, prelude::*, px,
};

use gpui_tokio::Tokio;
use mast_engine::{InstanceLock, pr_ticket_cache::ChatLinkStatus};
use mast_proto::{AuthState, WorkspaceScope};
use mast_rpc::methods;

use crate::changes::{Changes, ChangesEvent};
#[cfg(test)]
use crate::components::shell_parts::chat_row_height;
use crate::components::shell_parts::{
    header_icon_button, linux_caption_button, nav_history_button, sidebar_faded_label,
    sidebar_row_height, window_control_button,
};
use crate::composer::{Composer, ComposerEvent, ComposerInput, ComposerInputEvent};
use crate::files::{FilesCloseDisposition, FilesEvent, FilesSurface, WorkspacePathDrag};
use crate::icons::{self, icon};
use crate::loaders;
use crate::motion::{self, AnimationExt as _, MotionSpec, RESIZE, SPLASH_OUT, TAB_SLIDE};
use crate::popover::{self, Loadable};
use crate::rail;
use crate::settings::accounts::AccountsPage;
use crate::settings::appearance::{AppearancePage, AppearanceSettingsEvent};
use crate::settings::archived::ArchivedPage;
use crate::settings::devices::DevicesPage;
use crate::settings::files::{FilesSettingsEvent, FilesSettingsPage};
use crate::settings::harnesses::HarnessesPage;
use crate::settings::notifications::{NotificationsEvent, NotificationsPage};
use crate::settings::shortcuts::{ShortcutsEvent, ShortcutsPage};
use crate::settings::{
    self, CHAT_PANEL_MIN, ComposerSendBehavior, JUMP_SLOTS, KeymapConfig, RIGHT_PANE_DEFAULT,
    RIGHT_PANE_MIN, SIDEBAR_MAX, SIDEBAR_MIN, SavePolicy, ShortcutId,
    SidebarOrganization, SidebarSort, TERMINAL_DEFAULT_HEIGHT, TERMINAL_MAX_VH,
    TERMINAL_MIN_HEIGHT, UiSettings, badge_combo, jump_hints_visible, modifier_send_hint_visible,
    platform_combo, sidebar_pin_profile_key,
};
use crate::state::{
    AppState, ConnectionStatus, EngineBootConfig, EngineMode, GatePhase, Indicator, OrgRow,
    format_time_ago, org_name_valid, parse_orgs, sort_memberships,
};
use crate::terminal::panel::{TerminalPanel, ToggleTerminal, clamp_terminal_height};
use crate::theme::Theme;
use crate::transcript::{self, Transcript, TranscriptEvent};
use crate::workspace_links::resolve_workspace_file_link;

mod action_bindings;
mod frame_state;
use frame_state::ShellFrame;
mod account_synchronization;
mod actions_ui;
mod code_ref;
mod local_merge;
#[cfg(test)]
use account_synchronization::{
    AccountMenuAction, account_menu_action, import_summary_outcome, local_work_phrase,
};
use account_synchronization::{
    ShellEscapeOutcome, SyncFlow, UpdateFlow, resolve_shell_escape, sync_flow_after_auth,
};
#[cfg(test)]
use account_synchronization::{stop_synced_runtime, wait_for_remote_engine_shutdown};
#[cfg(test)]
mod admin_tests;
pub(crate) mod artifacts_ui;
mod branch_review_ui;
#[cfg(test)]
mod chat_item_tests;
mod chat_item_ui;
mod closeout_ui;
mod command_palette;
mod create_item_ui;
#[cfg(test)]
mod details_tab_tests;
mod details_tab_ui;
mod file_navigation;
mod files_panel;
mod github_ui;
mod hand_off_directives;
mod hand_off_ui;
mod set_role_ui;
mod notice;
mod instructions_ui;
mod key_routing;
mod linear_ui;
mod menu_bar_ui;
pub use key_routing::apply_keymap;
mod main_content;
mod navigation;
pub use navigation::{ChatPanels, NavEntry, NavHistory, Route, SessionPanels, SettingsSection};
mod outside_file_ui;
mod overlays;
mod pane_geometry;
use pane_geometry::{
    DragGhost, PaneResizeKind, RightPaneResize, SidebarResize, TerminalResize, WidthTween,
    sidebar_width_for_viewport,
};
use pane_geometry::{
    conversation_width, right_pane_max_width, right_pane_takeover_width, stable_panel_content_width,
};
#[cfg(test)]
use pane_geometry::{right_panel_content_width, sidebar_drag_sample};
#[cfg(test)]
mod perf_tests;
#[cfg(test)]
mod sidebar_settings_tests;
mod pr_review_ui;
mod right_tab_strip;
use right_tab_strip::{RightTabDrag, RightTabDragState, SurfaceTabTooltip};
mod project_icon;
mod quota_ui;
mod required_actions_ui;
mod review_ui;
mod right_surfaces;
mod running_ui;
mod status_bar_ui;
mod settings_tab_ui;
mod side_chat_ui;
mod work_item_tab_ui;
mod workspace_search;
#[cfg(feature = "snapshot")]
pub(crate) use side_chat_ui::fixture_side_chat_state;
mod admin_ui;
mod overview_ui;
mod sidebar_pins;
mod sidebar_resort;
#[cfg(test)]
use sidebar_resort::SIDEBAR_SESSION_SLOT;
use sidebar_resort::{sidebar_key_order_changed, SIDEBAR_GLASS_FADE_BAND};
use sidebar_resort::{
    PinnedSessionDragState, SidebarKeyedRow, SidebarSessionDrag, SidebarSessionDrop,
    SidebarSessionGap, SidebarSessionReturn, SidebarSessionRows, SidebarSessionSlide,
    SidebarSessionTransfer,
};
pub use sidebar_resort::{RESORT, resort_offsets};
use sidebar_resort::{
    SIDEBAR_ACTIVE_HARNESS_ICON_SIZE, SIDEBAR_ACTIVE_HARNESS_TITLE_GAP, SIDEBAR_DRAG_SCROLL_BAND,
    SIDEBAR_DRAG_SCROLL_FRAME_MS, SIDEBAR_DRAG_SCROLL_MAX, SIDEBAR_LIST_GAP, SIDEBAR_LIST_PAD_TOP,
};
mod sidebar_chat_rows;
#[cfg(test)]
pub(crate) use sidebar_chat_rows::perf_counts;
use sidebar_chat_rows::{ChatRowArgs, ChatRowView, SidebarPane};
mod popout_host;
mod sidebar_sections;
pub(crate) mod spaces;
mod start_chat_prefill;
mod start_chat_ui;
pub(crate) use start_chat_ui::check_project_role_start;
mod tabs;
mod titlebar;
pub use titlebar::{
    CLUSTER_BUTTONS_WIDTH, TITLEBAR_ACTION_EDGE_INSET, TITLEBAR_ACTION_SLOT_WIDTH,
    TITLEBAR_CONTROL_GAP, TITLEBAR_GROUP_GAP, TITLEBAR_IDENTITY_GAP, TITLEBAR_TRAILING_SLOTS_WIDTH,
    caption_buttons_width, cluster_buttons_start, cluster_clearance, titlebar_cluster_start,
    titlebar_spacer_width,
};
#[cfg(test)]
use titlebar::{
    TITLEBAR_CLUSTER_PAD, titlebar_island_vertical_geometry, titlebar_new_session_alpha,
    titlebar_right_padding,
};
mod team_ui;
mod wake_ui;
mod work_outline_menu_ui;
pub(crate) mod work_outline_ui;
pub(crate) use tabs::chat_identity_for;

use spaces::{AddSpaceFlow, RenameSpaceDialog};

const CHAT_HEADER_LINK_REFRESH: Duration = Duration::from_secs(15);
/// Link status replies landing within this window share one Tracker rebuild.
const BOARD_LINKS_BATCH: Duration = Duration::from_millis(200);
const CHAT_HEADER_METADATA_CLEARANCE: f32 = 52.0;

struct ChatHeaderLinkCache {
    checkout: Option<(String, String, Option<String>)>,
    status: Option<ChatLinkStatus>,
    fetched_at: Instant,
}

actions!(
    shell,
    [
        SaveFile,
        ToggleSidebar,
        ToggleChanges,
        ToggleFiles,
        OpenMyPrs,
        QuickOpen,
        QuickOpenSymbols,
        GoToDefinition,
        ToggleBlameGutter,
        FileNavigationBack,
        FileNavigationForward,
        AddCodeToChat,
        SearchWorkspaceContent,
        GoToLine,
        AddSpacePalette,
        ToggleCommandPalette,
        OpenModelPicker,
        NewSession,
        OpenSettings,
        OpenGeneralSettings,
        NextSession,
        PrevSession,
        ArchiveSession,
        OpenOverview,
        FocusOverviewSearch,
        OpenPrReviewChats,
        OpenItemTab,
        OpenTeamTab,
        OpenTeamTabFromPanel,
        PopOutSurface,
        ToggleItemCard,
        ToggleRunningChats
    ]
);

/// Find (⌘F / Ctrl+F): focus the Overview's search field and select its text.
/// Bound with no context so it works from an unfocused Overview; deeper
/// contexts that own Find themselves (the file editor's `Search`) still win,
/// and every other route ignores it.
pub(crate) const FOCUS_OVERVIEW_SEARCH_COMBO: &str = "mod-f";
pub(crate) const OPEN_PR_REVIEW_CHATS_COMBO: &str = "mod-shift-p";
#[cfg(test)]
pub(crate) use running_ui::TOGGLE_RUNNING_CHATS_COMBO;
/// Open the side panel's Item tab (fixed, listed in the `?` reference).
pub(crate) const OPEN_ITEM_TAB_COMBO: &str = "mod-alt-;";
/// Open the side panel's Team tab. ⌘T is the browser's New tab inside the side
/// panel (`Browser` context), so the Team tab takes ⌥⌘T, next to ⌥⌘; for Item.
#[cfg(test)]
pub(crate) const OPEN_TEAM_TAB_COMBO: &str = "mod-alt-t";
/// Pin the header's context card open / release it.
pub(crate) const TOGGLE_ITEM_CARD_COMBO: &str = "mod-alt-i";

/// Restore a default focus only after an in-flight handoff has had a frame to
/// claim the window. A synchronous focus-lost fallback can otherwise steal
/// focus from controls that are mounting in response to the same input event.
#[cfg(test)]
pub(crate) fn restore_focus_if_empty_on_next_frame<T: 'static>(
    focus: FocusHandle,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    window.on_next_frame(move |window, cx| {
        if window.focused(cx).is_none() {
            window.focus(&focus, cx);
        }
    });
    cx.notify();
}

/// Check the completed dispatch tree, not just the lifetime of the focused
/// handle: a hidden editor can stay alive after its element has unmounted.
pub(crate) fn restore_mounted_focus(
    root: &FocusHandle,
    preferred: &FocusHandle,
    unfocused: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) {
    let preferred_mounted = root.contains(preferred, window);
    if !root.contains_focused(window, cx) || (root.is_focused(window) && preferred_mounted) {
        // Explicit blur keeps shortcuts active without returning the caret to
        // an input. The root remains the temporary fallback for stale handles.
        let target = if window.focused(cx).is_none() {
            unfocused
        } else if preferred_mounted {
            preferred
        } else {
            root
        };
        window.focus(target, cx);
    }
}

#[derive(Clone, Copy)]
enum ChatMenuPage {
    Root,
    Copy,
}

#[derive(Clone)]
struct ChatMenuState {
    chat_id: String,
    position: Point<Pixels>,
    page: ChatMenuPage,
    /// The chat's cwd cheaply looks like a linked worktree — offer "Close out
    /// worktree…" and let the engine plan make the authoritative eligibility
    /// decision. Checked once at open, not per frame.
    closeable: bool,
}

/// Interruptible height tween for the sidebar's device/archive disclosures.
/// The rendered element owns the frame clock; this state preserves the current
/// interpolated height when a second click reverses an in-flight transition.
#[derive(Clone, Copy)]
pub(super) struct SidebarDisclosureMotion {
    pub(super) epoch: u64,
    pub(super) from: f32,
    pub(super) to: f32,
    started: std::time::Instant,
}

impl SidebarDisclosureMotion {
    fn new(epoch: u64, from: f32, to: f32) -> Self {
        Self {
            epoch,
            from,
            to,
            started: std::time::Instant::now(),
        }
    }

    fn current(self) -> f32 {
        let total = motion::COLLAPSE.total().as_secs_f32();
        let raw = if total > 0.0 {
            self.started.elapsed().as_secs_f32() / total
        } else {
            1.0
        };
        motion::lerp(self.from, self.to, motion::COLLAPSE.progress(raw))
    }

    fn animating(self) -> bool {
        self.started.elapsed() < motion::COLLAPSE.total() + spaces::SIDEBAR_DISCLOSURE_TWEEN_GRACE
    }
}

/// Vertical pane resize hitboxes yield the global titlebar. Keeping this in
/// the shared constructor makes left/right seams mirror each other and avoids
/// relying on paint order when chrome crosses an animated pane boundary.
const PANE_RESIZE_HITBOX_HALF_WIDTH: f32 = 10.0;
const PANE_RESIZE_HITBOX_TOP: f32 = Theme::TITLEBAR_HEIGHT;
/// Corner radius of the floating Linux CSD window (macOS gets its native
/// curve from the platform; maximized/tiled Linux windows go square).
/// Chrome layers that paint full-bleed at a window edge round their own
/// backgrounds with it — see [`Shell::window_corner_radius`].
pub(crate) const LINUX_WINDOW_CORNER_RADIUS: f32 = 10.0;
const TERMINAL_RESIZE_HITBOX_HEIGHT: f32 = 10.0;

/// Open the session at `slot` (zero-based) of the sidebar's active list. One
/// action carrying the slot, rather than nine near-identical action types.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = shell, no_json)]
pub struct JumpSession(pub usize);

/// One right-pane surface tab: a workspace browser, an individual workspace
/// file editor, a Git diff or history page, an embedded terminal, or a
/// subagent transcript. `Picker` is the empty surface chooser.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RightSurface {
    #[default]
    Picker,
    File(u64),
    Browser(u64),
    Diff(u64),
    Review,
    Terminal(u64),
    /// A subagent's transcript, read-only (per-subagent viz) — the handle
    /// keys [`Shell::subagent_tabs`].
    Subagent(u64),
    /// A planning artifact (`mast-artifact:` links) — keys
    /// `Shell::artifact_tabs`.
    Artifact(u64),
    /// A side chat ("Ask on the side") with its own composer — keys
    /// `Shell::side_chats`. Closing it archives the side chat.
    SideChat(u64),
    /// The sticky "Details" tab (roles A4): the item's full Details beside a
    /// role chat. Present while the chat holds a role on an item and roles
    /// combine with items; leads the strip, never stored in `right_tabs`,
    /// never closed. The Item tab reads "Chat" while it is present.
    Details,
    /// The sticky "Item" tab: what the chat is for (work item, instructions,
    /// where it runs, model, account, open asks). Always first in the strip,
    /// never stored in `right_tabs`, never closed.
    Item,
    /// The sticky "Team" tab, right after Item: one row per worker of an
    /// orchestrating chat. Present only while the chat has workers; never
    /// stored in `right_tabs`, never closed.
    Team,
    /// The chat's settings: the Manager's settings on a project's Manager
    /// chat, else the chat's own model, sandbox and approvals. Opened from
    /// the `+` menu; one per chat, stored and closable like a terminal.
    Settings,
    /// Full work-item view (`WorkItemDetails`) opened in a right-pane tab —
    /// keys [`Shell::work_item_tabs`].
    WorkItem(u64),
}

fn push_unique_right_surface(tabs: &mut Vec<RightSurface>, surface: RightSurface) -> bool {
    if tabs.contains(&surface) {
        false
    } else {
        tabs.push(surface);
        true
    }
}

fn workspace_file_title(path: &str) -> SharedString {
    path.rsplit('/').next().unwrap_or(path).to_string().into()
}

/// New-thread controls float over the tail of a top-anchored image hero. The
/// hero reaches below the composer, giving its lower mask room to dissolve
/// gradually into the otherwise empty lower canvas.
const NEW_THREAD_BACKGROUND_FROSTED_OPACITY: f32 = 0.84;
const NEW_THREAD_BACKGROUND_VIEWPORT_RATIO: f32 = 0.72;
const NEW_THREAD_BACKGROUND_MAX_HEIGHT: f32 = 760.0;

fn bottom_stack_measurement_matches(
    measured_has_composer: bool,
    expected_has_composer: bool,
) -> bool {
    measured_has_composer == expected_has_composer
}

fn new_thread_background_opacity(is_frost: bool) -> f32 {
    if is_frost {
        NEW_THREAD_BACKGROUND_FROSTED_OPACITY
    } else {
        1.0
    }
}

fn new_thread_background_height(viewport_height: f32) -> f32 {
    (viewport_height.max(0.0) * NEW_THREAD_BACKGROUND_VIEWPORT_RATIO)
        .min(NEW_THREAD_BACKGROUND_MAX_HEIGHT)
}

fn new_thread_background(
    artwork: Option<std::sync::Arc<gpui::RenderImage>>,
    viewport_height: f32,
    hero_width: f32,
    composer_bounds: crate::new_thread_background_mask::SurfaceBounds,
    dissolve: f32,
    opacity: f32,
) -> AnyElement {
    let Some(artwork) = artwork else {
        return Empty.into_any_element();
    };
    let hero_height = new_thread_background_height(viewport_height);
    let dissolve = dissolve.clamp(0.0, 1.0);
    // Image and treatment share a fixed crop and fade together in place.
    // The hero uses the full conversation canvas even while the destination
    // right pane clips it. Navigation must never rescale the artwork.
    div()
        .absolute()
        .top_0()
        .left_0()
        .w(px(hero_width))
        .h(px(hero_height))
        .overflow_hidden()
        .opacity((1.0 - dissolve) * opacity)
        // Alpha resolves into the real canvas, including translucent themes;
        // no theme-colored overlay bleaches or darkens the source pixels.
        .children([false, true].into_iter().map(|cutout| {
            let artwork = artwork.clone();
            let composer_bounds = composer_bounds.clone();
            div()
                .absolute()
                .inset_0()
                .opacity(if cutout {
                    1.0
                } else {
                    crate::new_thread_background_mask::CUTOUT_REVEAL_OPACITY
                })
                .child(
                    gpui::canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _cx| {
                            if let Some(composer) = composer_bounds.get() {
                                crate::new_thread_background_mask::paint(
                                    artwork.clone(),
                                    bounds,
                                    composer,
                                    cutout,
                                    window,
                                );
                            }
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
        }))
        .into_any_element()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplashPhase {
    Visible,
    FadingOut,
    Gone,
}

/// The chat-row Rename dialog.
struct RenameChatDialog {
    chat_id: String,
    input: Entity<ComposerInput>,
    /// Focus the input on the dialog's first paint (opened without window access).
    focus_pending: bool,
    _events: Subscription,
}

/// The "Create your workspace" gate (feature-inventory §1.2 OrgGate).
struct OrgGateUi {
    name_input: Entity<ComposerInput>,
    orgs: Loadable<Vec<OrgRow>>,
    submitting: bool,
    error: Option<SharedString>,
    task: Option<Task<()>>,
    _events: Subscription,
}

/// One right-pane subagent tab: the doc it shows, its strip title, and the
/// read-only transcript entity whose drop tears the view down.
struct SubagentTab {
    doc_id: String,
    title: SharedString,
    transcript: Entity<Transcript>,
    /// Spawn chips INSIDE the subagent transcript open their own tabs.
    _events: Subscription,
}

#[derive(Debug, Clone)]
enum PendingExit {
    CloseWindow,
    Quit,
    RuntimeChange,
    InstallUpdate(PathBuf),
    Relaunch,
}

pub struct Shell {
    state: Entity<AppState>,
    sidebar_pane: Entity<SidebarPane>,
    transcript: Entity<Transcript>,
    composer: Entity<Composer>,
    /// Measured height of the bottom chrome stack (status strip + composer +
    /// terminal dock) the full-height transcript scrolls under. Paint-time
    /// measurement schedules another frame whenever this value changes.
    bottom_stack: std::rc::Rc<std::cell::Cell<f32>>,
    /// Whether `bottom_stack` was measured with the session composer present.
    /// A newly selected transcript stays hidden until this matches its route,
    /// preventing one frame at the blank canvas's stale bottom clearance.
    bottom_stack_has_composer: std::rc::Rc<std::cell::Cell<bool>>,
    /// Shared route clock and measured prepaint geometry for the persistent composer.
    composer_dock: crate::composer_dock::SharedDock,
    new_thread_artwork_ready: crate::new_thread_background_effects::Readiness,
    /// Session-transient disclosure state, matching the Archived shelf.
    pub(super) pinned_open: bool,
    pub(super) sessions_open: bool,
    /// The sidebar's archived accordion (t3code Sidebar): OPEN by default
    /// (user request), session-transient. `archived_shown` pages the
    /// expanded list ("Show more" reveals another page).
    pub(super) archived_open: bool,
    pub(super) archived_shown: usize,
    /// The Scheduled tasks group: closed by default, session-transient.
    pub(super) scheduled_tasks_open: bool,
    /// The fixed Scheduled section (latest run per task): open by default.
    pub(super) scheduled_section_open: bool,
    /// Ephemeral collapsed project/device sections, keyed by organization + id.
    pub(super) sidebar_collapsed_groups: std::collections::HashSet<String>,
    /// In-flight disclosure tweens, shared by device groups, Pinned and Archived.
    pub(super) sidebar_disclosure_motion:
        std::collections::HashMap<String, SidebarDisclosureMotion>,
    /// The jump-hint overlay: true while the held modifiers exactly match a
    /// jump shortcut, which swaps the first nine rows' time-ago for their
    /// key-cap chip (t3code's `showJumpHints`). Frame-transient — window
    /// deactivation clears it, so a chip cannot stick after an app switch
    /// swallows the key-up.
    pub(super) jump_hints: bool,
    /// Lazy panes: no entity (and no RPC) until first opened.
    terminal: Option<Entity<TerminalPanel>>,
    /// Embedded terminal host for right-pane Terminal surfaces — a SEPARATE
    /// entity from the bottom drawer's (own PTYs, own grid geometry; one
    /// panel can only size one visible grid at a time).
    right_terminal: Option<Entity<TerminalPanel>>,
    /// The surface-tab strip's `+` menu (Browser / Terminal / Diffs / History rows).
    right_plus: popover::Popup<()>,
    /// The surface-tab context menu (Open in new window / Close tab).
    right_tab_menu: popover::Popup<RightSurface>,
    /// Host-owned project Actions cached per (device, space).
    project_actions: crate::project_actions::ProjectActionsController,
    /// Diff surfaces by id — each tab its own [`Changes`] viewer with its own
    /// scope/base pick and diff watch (multiple diff panels, user request).
    diffs: std::collections::HashMap<u64, Entity<Changes>>,
    review_hosts: std::collections::HashMap<
        String,
        (String, u32, Entity<crate::changes::walkthrough::ReviewHost>),
    >,
    /// One workspace browser per chat/panel key. Dropping the entity closes
    /// its file watcher and every in-flight workspace request.
    files: std::collections::HashMap<String, Entity<FilesSurface>>,
    files_subs: std::collections::HashMap<String, Subscription>,
    /// One independent editor per opened workspace file. IDs are global
    /// while the lookup key keeps a file tab scoped to its chat panel.
    file_surfaces: std::collections::HashMap<u64, Entity<FilesSurface>>,
    file_surface_paths: std::collections::HashMap<u64, String>,
    file_surface_keys: std::collections::HashMap<(String, String), u64>,
    file_surface_subs: std::collections::HashMap<u64, Subscription>,
    file_surface_seq: u64,
    pending_file_closes: std::collections::HashSet<RightSurface>,
    pending_exit: Option<PendingExit>,
    /// Pop-out navigation waiting for its owner chat to show.
    pending_popout_nav: Vec<(String, popout_host::PopoutNav)>,
    /// Event hookups for [`Self::diffs`] (History rows opening commit tabs).
    diff_subs: std::collections::HashMap<u64, Subscription>,
    diff_seq: u64,
    /// Subagent transcript surfaces by id — each tab a read-only
    /// [`Transcript`] pinned to its subagent doc.
    subagent_tabs: std::collections::HashMap<u64, SubagentTab>,
    subagent_seq: u64,
    /// Planning artifact tabs (`shell/artifacts_ui.rs`).
    pub(crate) artifact_tabs: artifacts_ui::ArtifactTabs,
    /// Full work-item tabs (`shell/work_item_tab_ui.rs`).
    work_item_tabs: std::collections::HashMap<u64, work_item_tab_ui::WorkItemTab>,
    work_item_tab_seq: u64,
    /// "Ask on the side" panes (`shell/side_chat_ui.rs`).
    side_chats: side_chat_ui::SideChatTabs,
    side_chats_task: Option<Task<()>>,
    browsers: std::collections::HashMap<u64, Entity<crate::browser::BrowserSurface>>,
    browser_subs: std::collections::HashMap<u64, Subscription>,
    browser_seq: u64,
    browser_context: crate::browser::BrowserContext,
    browser_profile: Option<String>,
    /// Ordered surface tabs per panel key (drag-reorderable; stale entries —
    /// closed terminals/diffs — are skipped at read time).
    right_tabs: std::collections::HashMap<String, Vec<RightSurface>>,
    /// In-flight surface-tab drag (slide animation state).
    right_tab_drag: Option<RightTabDragState>,
    /// Surface-tab strip scroll (the strip overflows horizontally, t3
    /// ScrollArea-style; drag drop-math reads the offset back out).
    right_tab_scroll: gpui::ScrollHandle,
    /// Chat outlet vs settings pages.
    route: Route,
    /// Route history behind the titlebar back/forward buttons (§ nav history).
    nav: NavHistory,
    devices_page: Option<Entity<DevicesPage>>,
    general_page: Option<Entity<crate::settings::general::GeneralPage>>,
    general_sub: Option<Subscription>,
    overview_page: Option<Entity<crate::overview::Overview>>,
    overview_navigation: Option<Entity<crate::overview::OverviewNavigation>>,
    #[cfg(test)]
    archived_section_builds: usize,
    overview_overlay_dismissed: bool,
    /// Manager settings clicked and not yet confirmed by a watch frame.
    manager_pending: crate::manager_pending::ManagerPending,
    /// Model catalogs the Manager settings offer, and the harness each shows.
    manager_models: crate::manager_models::ManagerModels,
    overview_visible_chat_ids: Option<std::collections::HashSet<String>>,
    scheduled_tasks_page: Option<Entity<crate::scheduled_tasks::ScheduledTasksPage>>,
    scheduled_tasks_events: Option<Subscription>,
    pr_review_chats_page: Option<Entity<crate::chat_type_view::ChatTypeView>>,
    /// `StartPrReview` operation ids (one per PR + action + agent).
    pr_review_ops: crate::pr_review_launch::PrReviewOperations,
    branch_review_ops: crate::branch_review_launch::BranchReviewOperations,
    branch_review_targets: std::collections::HashMap<String, mast_proto::ReviewTarget>,
    branch_review_range_ids: std::collections::HashMap<String, String>,
    branch_review_loads: std::collections::HashMap<String, uuid::Uuid>,
    branch_review_chats: std::collections::HashMap<String, String>,
    #[cfg(test)]
    branch_review_script: Option<pr_review_ui::PrReviewScript>,
    /// Tests: answer `StartPrReview` here instead of the engine.
    #[cfg(test)]
    pr_review_script: Option<pr_review_ui::PrReviewScript>,
    /// Tests: answer `PrDashboard` here instead of the engine.
    #[cfg(test)]
    pub(crate) pr_dash_script: Option<crate::pr_page::PrDashScript>,
    archived_page: Option<Entity<ArchivedPage>>,
    workflow_pack_page: Option<Entity<crate::settings::workflow_pack::WorkflowPackPage>>,
    token_usage_page: Option<Entity<crate::settings::token_usage::TokenUsagePage>>,
    token_usage_sub: Option<Subscription>,
    linear_settings_page: Option<Entity<crate::linear::settings_page::LinearSettingsPage>>,
    appearance_page: Option<Entity<AppearancePage>>,
    design_page: Option<Entity<crate::settings::design_panel::DesignPanel>>,
    files_settings_page: Option<Entity<FilesSettingsPage>>,
    notifications_page: Option<Entity<NotificationsPage>>,
    shortcuts_page: Option<Entity<ShortcutsPage>>,
    accounts_page: Option<Entity<AccountsPage>>,
    harnesses_page: Option<Entity<HarnessesPage>>,
    shortcuts_sub: Option<Subscription>,
    notifications_sub: Option<Subscription>,
    files_settings_sub: Option<Subscription>,
    appearance_settings_sub: Option<Subscription>,
    /// Session-row context menu, including the Copy submenu.
    chat_menu: popover::Popup<ChatMenuState>,
    rename_dialog: Option<RenameChatDialog>,
    /// Chat id awaiting delete confirmation.
    delete_confirm: Option<String>,
    /// Work Outline confirmation modal (`work_outline_ui`), `Some` while open.
    work_outline_modal: Option<work_outline_ui::WorkOutlineModal>,
    /// The transient notice strip (see `notice.rs`) and the counter that keeps a late timer from dismissing a newer one.
    notice: Option<notice::ShellNotice>,
    notice_serial: u64,
    /// Modals replaced by a newer request; their cancel is delivered at the
    /// next render, when a window is at hand.
    work_outline_superseded: Vec<work_outline_ui::WorkOutlineModal>,
    /// Focus target of the Work Outline modal, claimed at the next render
    /// after it opens so keys cannot reach the outline underneath.
    work_outline_modal_focus: FocusHandle,
    /// Claim `work_outline_modal_focus` at the next render.
    work_outline_modal_focus_pending: bool,
    /// What had focus before the modal opened; restored when it closes.
    work_outline_prior_focus: Option<FocusHandle>,
    /// Outline row context menu (`work_outline_menu_ui`).
    work_outline_menu: popover::Popup<work_outline_menu_ui::WorkOutlineMenu>,
    /// Per-Chat "Apply updated instructions" progress (`instructions_ui`).
    instruction_apply: std::collections::HashMap<String, instructions_ui::ApplyState>,
    /// The chat close-out dialog (`closeout_ui`), `Some` while open.
    closeout_dialog: Option<closeout_ui::CloseoutDialog>,
    /// Monotonic id per close-out dialog open (stale-reply guard).
    closeout_seq: u64,
    /// Space-row context menu (dropdown rows): (space id, window position).
    space_menu: popover::Popup<(String, Point<Pixels>)>,
    rename_space_dialog: Option<RenameSpaceDialog>,
    group_menu: Option<(spaces::SidebarGroupTarget, Point<Pixels>)>,
    group_menu_focus: FocusHandle,
    /// Per-project agent account picker / add-account sign-in.
    account_flow: Option<Entity<crate::managed_accounts::AccountFlow>>,
    account_flow_sub: Option<Subscription>,
    sidebar_section_migration: Option<(String, crate::state::EngineHandle)>,
    section_dialog: Option<sidebar_sections::SectionDialog>,
    section_menu: Option<(String, Point<Pixels>)>,
    section_header_hover: Option<String>,
    section_menu_focus: FocusHandle,
    section_menu_active: Option<usize>,
    /// Space id awaiting delete confirmation (hard delete + session cascade).
    delete_space_confirm: Option<String>,
    /// The add-space palette (device tabs + folder search), `Some`
    /// while open.
    add_space: Option<AddSpaceFlow>,
    command_palette: Option<command_palette::CommandPalette>,
    workspace_search: Option<workspace_search::WorkspaceSearch>,
    workspace_file_recents: std::collections::HashMap<String, Vec<String>>,
    file_navigation: std::collections::HashMap<String, file_navigation::FileNavigation>,
    replaying_file_navigation: bool,
    /// Blame gutter in the code viewer (session-only, off by default).
    blame_gutter: bool,
    /// Keeps the open-chat-at-turn retries alive.
    turn_scroll_task: Option<Task<()>>,
    workspace_search_indexes:
        std::collections::HashMap<String, std::sync::Arc<Vec<workspace_search::IndexedPath>>>,
    workspace_search_index_key: Option<String>,
    workspace_search_index_engine: Option<crate::state::EngineHandle>,
    workspace_search_index_error: Option<(String, String)>,
    workspace_search_index_task: Option<Task<()>>,
    workspace_symbol_key: Option<String>,
    workspace_symbol_engine: Option<crate::state::EngineHandle>,
    workspace_symbol_index: Option<()>,
    workspace_symbol_truncated: bool,
    workspace_symbol_updating: bool,
    workspace_symbol_error: Option<String>,
    workspace_symbol_task: Option<Task<()>>,
    /// The sidebar's space-filter dropdown.
    spaces_menu: popover::Popup<spaces::SpacesMenu>,
    /// Hover/drag + scroll-linger state of the dropdown's floating rail.
    spaces_menu_bar: popover::MenuScrollbarState,
    /// Persisted organization/sort/metadata controls beside the project filter.
    sidebar_view_menu: popover::Popup<spaces::SidebarViewMenu>,
    /// Natural-tab-order focus target for the icon-only view-options button.
    sidebar_view_trigger_focus: gpui::FocusHandle,
    /// Current pinned-row metrics shared by hit testing and displacement animations.
    sidebar_pinned_heights: Vec<f32>,
    project_icons:
        std::cell::RefCell<std::collections::HashMap<String, Entity<project_icon::ProjectIcon>>>,
    /// Hovered row whose status is replaced by the archive control.
    chat_status_hover: Option<String>,
    /// Scroll position of the sidebar lists region (drives its edge fades).
    sidebar_scroll: gpui::ScrollHandle,
    sidebar_row_extents: spaces::SidebarRowExtents,
    /// One cached view per visible sidebar chat row, so a spinner tick (or any
    /// change confined to one row) re-renders that row alone.
    sidebar_row_views: std::collections::HashMap<String, Entity<ChatRowView>>,
    sidebar_row_views_seen: std::collections::HashSet<String>,
    /// In-flight reorder for the pinned section only.
    pinned_session_drag: Option<PinnedSessionDragState>,
    pinned_session_drag_generation: u64,
    sidebar_session_transfer: Option<SidebarSessionTransfer>,
    sidebar_session_return: Option<SidebarSessionReturn>,
    /// Pending pin intents are scoped to the active profile and engine attachment.
    sidebar_pin_write: Option<sidebar_pins::PendingSidebarPins>,
    local_pin_handoffs_revision: u64,
    unobserved_local_handoff_pins: std::collections::HashSet<String>,
    sidebar_pin_write_generation: u64,
    sidebar_pin_write_notice: Option<SharedString>,
    #[cfg(feature = "ui-driver")]
    sidebar_pin_restart_error: Option<SharedString>,
    #[cfg(feature = "ui-driver")]
    sidebar_pin_restart_frozen: bool,
    /// `settings.last_space_id` applied once after the first spaces frame.
    space_boot_applied: bool,
    /// Last seen session status per chat — the chime trigger compares against
    /// it (a row's FIRST appearance never chimes, so boot stays silent).
    sound_prev: std::collections::HashMap<String, crate::sound::SessionNotificationState>,
    /// Work Outline user action requests (Milestone 4): the per-work-item
    /// zero-to-nonzero detector, fed every watched Space's snapshot.
    user_action_notifier: crate::work_outline::required_actions::UserActionNotifier,
    /// The status light the in-app logo shows; `None` while "Live app icon" is off.
    status_light: Option<crate::status_light::LightSummary>,
    dock_sync: crate::status_light::DockSync,
    menu_bar: menu_bar_ui::MenuBarUi,
    quota: quota_ui::QuotaUi,
    /// Spaces this Shell asked `AppState` to watch (so notifications and
    /// Required Actions work before the Overview exists).
    user_action_watch: Option<Vec<String>>,
    /// Startup-aware durable connectivity notification baseline.
    connectivity_notifications: crate::sound::ConnectivityNotificationState,
    /// Persistent across AppState observer callbacks so simultaneous session
    /// failures and connectivity degradation produce one attention sound.
    attention_sound_gate: crate::sound::AttentionSoundGate,
    user_menu: popover::Popup<()>,
    /// Inline sidebar error strip (mutation failures); click dismisses.
    sidebar_notice: Option<SharedString>,
    /// `AppState::shell_fingerprint` as of the last observed change.
    state_fingerprint: Option<u64>,
    /// A `sidebar_notice` text that was raised as an explicit failure (so it
    /// renders as the copyable error card even when its wording is unusual).
    sidebar_error_text: Option<SharedString>,
    /// Inline "outside the Space" strip for a clicked local file path.
    outside_file_prompt: Option<outside_file_ui::OutsideFilePrompt>,
    /// Chat whose header copy-identity button is showing its transient
    /// "copied" check; cleared by `copied_chat_identity_clear` after ~1.2s.
    copied_chat_identity: Option<String>,
    copied_chat_identity_clear: Option<Task<()>>,
    /// Presentation cache for the full-chat metadata strip. The durable
    /// values remain owned by the workspace doc and are read through the
    /// existing multi-PR `CHAT_LINK_STATUS` endpoint.
    chat_header_links: std::collections::HashMap<String, ChatHeaderLinkCache>,
    board_links_revision: u64,
    #[allow(dead_code)] // the board-links request path has no caller yet
    board_links_generation: u64,
    board_link_versions: std::collections::HashMap<String, u64>,
    /// Chats whose link status changed since the last Tracker rebuild; one
    /// debounced flush bumps the revision for the whole batch.
    board_links_dirty: std::collections::HashSet<String>,
    /// Chats still owed a link status fetch, and those fetched from that set.
    board_links_owed: std::collections::HashSet<String>,
    board_links_requested: std::collections::HashSet<String>,
    board_links_flush: Option<Task<()>>,
    chat_header_links_pending: std::collections::HashSet<String>,
    /// The header's hover context card (show / hide / ⌥⌘I pin) and the chat
    /// it belongs to.
    chat_item_card: crate::chat_item::CardState,
    session_activity_menu: popover::Popup<String>,
    running: running_ui::RunningUi,
    chat_item_card_chat: String,
    /// The Item tab's open accordion rows, its embedded Needs-you list, and
    /// the Team tab's focus target (plain `t` acts only while it is focused).
    item_tab_open: std::collections::HashSet<&'static str>,
    item_needs: Option<chat_item_ui::ItemNeeds>,
    /// The Details tab's item Details, created on first use and dropped when
    /// the chat (or its role) changes.
    details_tab: Option<details_tab_ui::DetailsTab>,
    team_panel_focus: Option<FocusHandle>,
    tracker: team_ui::TrackerState,
    /// Orchestrator wakes: per-chat status cache and refresh loops.
    wakes: wake_ui::WakeUi,
    /// Admin chats: the grant dialog.
    admin_ui: admin_ui::AdminUi,
    /// What the full-chat header adds below the metadata line (the work-context
    /// strip's line), so the transcript's top fade clears it.
    chat_header_extra_clearance: f32,
    /// Local lifecycle of an in-app update (macOS bundle swap) — the engine's
    /// UpdateStatus stream says WHETHER one exists; this says how far the
    /// download/stage of it has come in this process.
    update_flow: UpdateFlow,
    update_task: Option<Task<()>>,
    /// Version whose update strip the user dismissed (advisory installs only —
    /// a newer release shows the strip again).
    update_dismissed: Option<String>,
    /// How this binary was installed — decides the strip's click behavior.
    /// Cached: `detect_install` stats `current_exe` and this renders per frame.
    install: mast_update::InstallKind,
    org: Option<OrgGateUi>,
    sync_flow: SyncFlow,
    mutate_task: Option<Task<()>>,
    /// The one-time session_canvas bulk-import migration stream, if running —
    /// a dedicated field rather than reusing `mutate_task`/`import_task`
    /// (those belong to unrelated single-call actions and the local→synced
    /// wizard respectively) since this is its own long-running stream.
    bulk_import_task: Option<Task<()>>,
    auth_task: Option<Task<()>>,
    runtime_change_task: Option<Task<()>>,
    runtime_change_error: Option<SharedString>,
    /// The one-time local→synced import stream (switch wizard progress step).
    import_task: Option<Task<()>>,
    /// Title of the chat the import stream is copying right now.
    import_current: Option<SharedString>,
    /// Kept for the failed-gate "Retry" action.
    boot: EngineBootConfig,
    data_dir: PathBuf,
    settings: UiSettings,
    // The legacy list stays available to its focused rendering tests.
    // Production always opens Overview.
    #[cfg(test)]
    legacy_sessions_for_test: bool,
    /// Session-scoped panel open flags (terminal / changes per chat; §1.10-1.11
    /// parity — heights stay in [`UiSettings`]).
    panels: SessionPanels,
    /// The panel key of the chat currently shown ("" = new-chat canvas).
    active_chat: String,
    /// Last selected session survives opening the blank Appshot destination.
    last_appshot_chat: Option<String>,
    /// Last rendered sidebar order (key + estimated height) — the FLIP baseline
    /// for the §1.6 resort glide.
    sidebar_prev_order: Vec<(String, f32)>,
    /// Per-key paint offsets of the resort in flight, keyed elements restart on
    /// `resort_epoch` bumps.
    sidebar_resort: std::collections::HashMap<String, f32>,
    /// Keys that just appeared in a live list (fade in, no glide).
    sidebar_new_keys: std::collections::HashSet<String>,
    resort_epoch: usize,
    /// Last observed `window.is_window_active()` — rising edge fires a
    /// ProbeSync so a broadcast-deaf room heals as the user looks at the app.
    was_window_active: bool,
    /// Dev/testing knobs (`MAST_OPEN_DIALOG`, `MAST_FORCE_GATE`,
    /// `MAST_DEMO_UPLOAD`) — see [`Shell::new`].
    debug_dialog: Option<String>,
    debug_gate: Option<GatePhase>,
    debug_upload: Option<String>,
    sidebar_tween: Option<WidthTween>,
    files_tween: Option<WidthTween>,
    sidebar_edge_bounce: Option<motion::ResizeEdgeBounce>,
    /// Boundary currently held during a sidebar drag. Cleared on re-entry or
    /// release so the next genuine edge crossing can acknowledge the limit.
    sidebar_resize_edge: Option<motion::ResizeEdge>,
    /// Gesture-owned resize feedback. Unlike hover, this stays active while
    /// the seam moves away from the pointer and clears only on release or when
    /// a constrained edge takes over with its bounce cue.
    pane_resize_active: Option<PaneResizeKind>,
    pane_resize_dragging: Option<PaneResizeKind>,
    right_tween: Option<WidthTween>,
    right_edge_bounce: Option<motion::ResizeEdgeBounce>,
    right_resize_edge: Option<motion::ResizeEdge>,
    /// Mirrors `right_tween` only for takeover entry/exit, allowing the visible
    /// right-panel contents to resize with their outer frame in that mode.
    right_takeover_content_tween: Option<WidthTween>,
    /// Conversation-width tween used only while entering/leaving right-pane
    /// takeover. Normal right-pane open/close keeps the upstream flex behavior.
    main_takeover_tween: Option<WidthTween>,
    /// Changes-panel takeover (the header's expand button): the panel fills
    /// everything right of the sidebar and the conversation column collapses
    /// to zero. Session-local view state — never persisted, reset on close.
    right_pane_expanded: bool,
    /// Compact's pane dock (R7, D-70): whether ⌘J expanded the docked chat,
    /// plus the route, chat and surface it last saw, so navigating or
    /// switching tab collapses it again.
    pane_dock: crate::pane_dock::PaneDock,
    /// Last frame's (docking layout?, route, chat, active pane surface).
    pane_dock_seen: Option<(bool, Route, String, RightSurface)>,
    /// The status bar as last derived, with the inputs it came from.
    status_bar_cache: std::cell::RefCell<Option<status_bar_ui::StatusBarCache>>,
    /// Viewport width stamped each frame at render — the expanded panel's
    /// width target and the physical ceiling for free-form resizing
    /// ([`Self::right_target`] has no `Window`).
    viewport_width: f32,
    viewport_height: f32,
    terminal_tween: Option<WidthTween>,
    /// Last observed `window.is_fullscreen()` (`None` before first paint) —
    /// flips key the traffic-light inset tween.
    fullscreen: Option<bool>,
    /// 200ms ease-out tween of the cluster start on fullscreen toggles.
    titlebar_tween: Option<WidthTween>,
    titlebar_island: Option<WidthTween>,
    /// Armed by mouse-down on a titlebar strip; the next mouse-move hands the
    /// drag to the compositor (zed's platform-titlebar pattern).
    titlebar_should_move: bool,
    /// The caption buttons zeron itself draws on Linux under client-side
    /// decorations, per side, already filtered to what the compositor
    /// supports — `None` off Linux or under server decorations (where the WM
    /// draws real buttons). Re-resolved every frame at the top of `render`.
    linux_captions: Option<gpui::WindowButtonLayout>,
    /// Re-renders when the desktop's button layout changes (GNOME
    /// `button-layout` gsetting). Registered on first paint — [`Shell::new`]
    /// has no window.
    button_layout_sub: Option<Subscription>,
    /// Clears the height tween once it completes (so a closed panel unmounts).
    terminal_tween_task: Option<Task<()>>,
    /// Height-drag anchor: (pointer y, height) at mouse-down on the handle.
    terminal_drag_anchor: Option<(f32, f32)>,
    /// `motion::reduced_motion` snapshot, refreshed at the top of each render
    /// pass so [`Shell::eval_tween`] (called from `&self` render helpers) can
    /// snap without a `cx`.
    reduced_motion: bool,
    /// Set by [`Shell::eval_tween`] when any tween is mid-flight this frame;
    /// render schedules the next animation frame off it.
    motion_active: std::cell::Cell<bool>,
    /// All pane masks and chrome evaluate animation at the same frame time.
    /// A slow render must not give the native page and its titlebar different widths.
    render_time: Option<std::time::Instant>,
    splash: SplashPhase,
    splash_task: Option<Task<()>>,
    /// Focus fallback (registered on first paint — [`Shell::new`] has no
    /// window): keyboard shortcuts dispatch through the window focus chain, so
    /// with missing or unmounted focus they go dead. Recover after handoffs
    /// settle, preserving focus on mounted controls.
    focus_sub: Option<Subscription>,
    shortcut_focus: FocusHandle,
    /// Every `MUTATE` request, in order (tests read what was asked for).
    #[cfg(test)]
    pub(crate) mutations: Vec<serde_json::Value>,
    /// Neutral shortcut target after clicking away from an input.
    unfocused: FocusHandle,
    /// Clears the jump hints when the window deactivates: a Cmd+Tab away
    /// swallows the key-up, so without this the chips stay on screen for good.
    activation_sub: Option<Subscription>,
    /// 1s heartbeat re-rendering the working indicator (elapsed + flavour word).
    _ticker: Task<()>,
    _state_observation: Subscription,
    _composer_events: Subscription,
    /// The primary transcript's spawn-chip events (subagent tabs).
    _transcript_events: Subscription,
    _transcript_invalidation: Subscription,
}

impl Shell {
    pub fn new(state: Entity<AppState>, boot: EngineBootConfig, cx: &mut Context<Self>) -> Self {
        let observation = cx.observe(&state, |this: &mut Shell, state, cx| {
            // The reconcile always runs; the repaint (which cascades to the
            // transcript, sidebar and every other child the shell renders)
            // only when the state the shell reads, or the shell's own
            // outcome of reconciling it, changed. Streaming frames for the
            // transcript and composer reach those views directly.
            let fingerprint = state.read(cx).shell_fingerprint(Utc::now());
            let before = this.reconcile_signature();
            this.on_state_changed(&state, cx);
            if this.state_fingerprint != Some(fingerprint) || before != this.reconcile_signature() {
                this.state_fingerprint = Some(fingerprint);
                cx.notify();
            }
        });
        let transcript = cx.new(|cx| Transcript::new(state.clone(), cx));
        transcript.update(cx, |transcript, _| transcript.retain_for_route_exit());
        let composer = cx.new(|cx| Composer::new(state.clone(), cx));
        let links = Self::session_links(None, cx);
        transcript.update(cx, |transcript, _| {
            transcript.set_workspace_link_handler(links)
        });
        // Every send glides the prompt to the viewport top and reserves the
        // reply's space below it (notes-app parity).
        let composer_events = cx.subscribe(&composer, {
            let transcript = transcript.clone();
            move |this: &mut Shell, _, event: &ComposerEvent, cx| match event {
                ComposerEvent::SignIn {
                    device,
                    harness,
                    account,
                    snapshot,
                } => {
                    let label = account
                        .as_ref()
                        .and_then(|id| snapshot.accounts.iter().find(|a| &a.id == id))
                        .map(|a| a.label.clone());
                    this.open_settings(SettingsSection::Agents, cx);
                    if this.accounts_page.is_none() {
                        let state = this.state.clone();
                        this.accounts_page = Some(cx.new(|cx| AccountsPage::new(state, cx)));
                    }
                    this.accounts_page.as_ref().unwrap().update(cx, |page, cx| {
                        page.sign_in_for_chat(
                            device.clone(),
                            *harness,
                            account.clone(),
                            label,
                            snapshot.clone(),
                            cx,
                        )
                    });
                }
                ComposerEvent::NewThreadTransitionStarted => {
                    // Route observation drives the dock once selection commits.
                    cx.notify();
                }
                ComposerEvent::Sent {
                    chat_id,
                    message_id,
                } => {
                    transcript.update(cx, |t, cx| {
                        t.on_own_send(chat_id.clone(), message_id.clone(), cx)
                    });
                }
                ComposerEvent::WorktreeSetup {
                    chat_id,
                    setup_action,
                    setup_error,
                    target_device_id,
                } => this.attach_worktree_setup(
                    chat_id.clone(),
                    setup_action.clone(),
                    setup_error.clone(),
                    target_device_id.clone(),
                    cx,
                ),
                ComposerEvent::Queued {
                    chat_id,
                    message_id,
                } => {
                    transcript.update(cx, |t, cx| {
                        t.on_own_queued_send(chat_id.clone(), message_id.clone(), cx)
                    });
                }
                ComposerEvent::AskOnSide { chat_id, question } => {
                    this.ask_on_side(chat_id.clone(), question.clone(), cx)
                }
            }
        });
        // Spawn chips open their subagent's transcript as a right-pane tab.
        let transcript_events = cx.subscribe(&transcript, Self::on_transcript_event);
        // Working-indicator heartbeat: notify once a second while a session is
        // live so elapsed time and the flavour word stay fresh.
        let ticker = cx.spawn(async move |this, cx| {
            let mut displayed_minute = Utc::now().timestamp().div_euclid(60);
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let minute = Utc::now().timestamp().div_euclid(60);
                let minute_changed = minute != displayed_minute;
                displayed_minute = minute;
                let alive = this.update(cx, |shell: &mut Shell, cx| {
                    shell.refresh_heartbeat(Utc::now(), minute_changed, cx);
                    // Staleness ages sessions out with no state change, and the
                    // Dock debounce needs a clock: a once-a-second check does both.
                    shell.sync_status_light(cx);
                    shell.running_tick(cx);
                    shell.admin_tick(cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let data_dir = boot.data_dir.clone();
        let settings = settings::current(cx);
        state.update(cx, |state, cx| {
            state.set_sidebar_outline_sections(cfg!(test) && settings.sidebar_outline_groups, cx)
        });
        state.update(cx, |state, cx| {
            state.set_change_requests_visible(settings.sidebar_show_pull_request, cx)
        });
        crate::appshots::set_enabled(settings.appshots_enabled);
        crate::appshots::set_capture_sound_enabled(settings.appshot_sound_enabled);
        // Bind the customizable shortcuts from the persisted keymap.
        tracing::info_span!("startup_apply_keymap")
            .in_scope(|| apply_keymap(cx, &settings.keymap, settings.composer_send_behavior));
        // Dev/testing knob: `MAST_OPEN_ROUTE=settings[/<section>]` boots
        // straight into a settings section — these pages have no deep link and
        // synthetic input can't reach them on headless compositors.
        let route = match mast_proto::env::var("MAST_OPEN_ROUTE").ok().as_deref() {
            Some("settings") | Some("settings/devices") => {
                Route::Settings(SettingsSection::Devices)
            }
            Some("settings/general") => Route::Settings(SettingsSection::General),
            Some("settings/agents") => Route::Settings(SettingsSection::Agents),
            Some("settings/harnesses") => Route::Settings(SettingsSection::Harnesses),
            Some("settings/appearance") => Route::Settings(SettingsSection::Appearance),
            Some("settings/notifications") => Route::Settings(SettingsSection::Notifications),
            Some("settings/linear") => Route::Settings(SettingsSection::Linear),
            Some("settings/shortcuts") => Route::Settings(SettingsSection::Shortcuts),
            Some("settings/appshots") => Route::Settings(SettingsSection::Appshots),
            Some("settings/archived") => Route::Settings(SettingsSection::Archived),
            Some("settings/token-usage") => Route::Settings(SettingsSection::TokenUsage),
            Some("settings/workflow-pack") => Route::Settings(SettingsSection::WorkflowPack),
            Some("pr-reviews") | Some("pr-review-chats") => Route::PrReviewChats,
            // `new` pins the new-chat canvas (suppresses boot auto-select).
            Some("new") => {
                state.update(cx, |s, _| s.auto_selected = true);
                Route::Chat
            }
            _ => Route::Chat,
        };
        // More capture knobs of the same kind: `MAST_OPEN_DIALOG=rename|delete`
        // opens that dialog for the first chat once chats land; `=model` pops
        // the combined harness/model menu once the shell is Ready;
        // `MAST_FORCE_GATE=signin|org|failed` renders that gate regardless of
        // real auth state (display-only — for styling passes).
        let debug_dialog = mast_proto::env::var("MAST_OPEN_DIALOG").ok();
        // `MAST_DEMO_UPLOAD=<pct>:<image path>` fabricates an in-flight image
        // send on the selected chat (echo bubble + frozen thumbnail progress
        // ring) — display-only; a real upload can't be paused for a capture.
        let debug_upload = mast_proto::env::var("MAST_DEMO_UPLOAD").ok();
        let debug_gate = match mast_proto::env::var("MAST_FORCE_GATE").ok().as_deref() {
            Some("signin") => Some(GatePhase::SignIn),
            Some("org") => Some(GatePhase::OrgGate),
            Some("failed") => Some(GatePhase::Failed(
                "Could not reach the Mast engine on port 27901".into(),
            )),
            _ => None,
        };
        let nav = NavHistory::new(match route {
            Route::Chat => NavEntry::Chat(String::new()),
            Route::Settings(section) => NavEntry::Settings(section),
            Route::Overview => NavEntry::Overview,
            Route::ScheduledTasks => NavEntry::ScheduledTasks,
            Route::PrReviewChats => NavEntry::PrReviewChats,
            Route::Review => NavEntry::Chat(String::new()),
        });
        // Parent notifications carry presentation changes (session status,
        // elapsed labels, menus); sibling animation/caret ticks do not.
        let transcript_invalidation = cx.observe_self(|shell, cx| {
            shell.transcript.update(cx, |_, cx| cx.notify());
        });
        // Closing the main window releases its subagent tabs' holds on their
        // docs; a pop-out showing the same doc keeps the feed.
        cx.on_release(|shell: &mut Shell, cx| {
            for tab in shell.subagent_tabs.values() {
                shell
                    .state
                    .update(cx, |state, _| state.unwatch_subagent_doc(&tab.doc_id));
            }
        })
        .detach();
        let shell = cx.entity();
        let sidebar_pane = cx.new(|cx| SidebarPane {
            #[cfg(test)]
            renders: 0,
            shell: shell.downgrade(),
            _observation: cx.observe(&shell, |_, _, cx| cx.notify()),
            _overview_observation: None,
        });
        let install = mast_update::detect_install();
        Self {
            state,
            sidebar_pane,
            transcript,
            composer,
            // Seed with the compact composer stack's rough height so the
            // first frame's clearance isn't zero (the measure corrects it).
            bottom_stack: std::rc::Rc::new(std::cell::Cell::new(120.0)),
            bottom_stack_has_composer: std::rc::Rc::new(std::cell::Cell::new(false)),
            composer_dock: Default::default(),
            new_thread_artwork_ready: Default::default(),
            archived_open: true,
            scheduled_tasks_open: false,
            scheduled_section_open: true,
            pinned_open: true,
            sessions_open: true,
            archived_shown: 0,
            sidebar_collapsed_groups: std::collections::HashSet::new(),
            sidebar_disclosure_motion: std::collections::HashMap::new(),
            jump_hints: false,
            terminal: None,
            right_terminal: None,
            right_plus: popover::Popup::default(),
            right_tab_menu: popover::Popup::default(),
            project_actions: crate::project_actions::ProjectActionsController::default(),
            diffs: std::collections::HashMap::new(),
            files: std::collections::HashMap::new(),
            files_subs: std::collections::HashMap::new(),
            file_surfaces: std::collections::HashMap::new(),
            file_surface_paths: std::collections::HashMap::new(),
            file_surface_keys: std::collections::HashMap::new(),
            file_surface_subs: std::collections::HashMap::new(),
            file_surface_seq: 0,
            pending_file_closes: std::collections::HashSet::new(),
            pending_exit: None,
            pending_popout_nav: Vec::new(),
            diff_subs: std::collections::HashMap::new(),
            diff_seq: 0,
            subagent_tabs: std::collections::HashMap::new(),
            artifact_tabs: Default::default(),
            work_item_tabs: std::collections::HashMap::new(),
            work_item_tab_seq: 0,
            side_chats: Default::default(),
            side_chats_task: None,
            subagent_seq: 0,
            browsers: std::collections::HashMap::new(),
            browser_subs: std::collections::HashMap::new(),
            browser_seq: 0,
            browser_context: crate::browser::BrowserContext::default(),
            browser_profile: None,
            right_tabs: std::collections::HashMap::new(),
            right_tab_drag: None,
            right_tab_scroll: gpui::ScrollHandle::new(),
            route,
            nav,
            devices_page: None,
            general_page: None,
            general_sub: None,
            overview_page: None,
            overview_navigation: None,
            #[cfg(test)]
            archived_section_builds: 0,
            overview_overlay_dismissed: true,
            manager_pending: Default::default(),
            manager_models: Default::default(),
            overview_visible_chat_ids: None,
            scheduled_tasks_page: None,
            scheduled_tasks_events: None,
            pr_review_chats_page: None,
            review_hosts: Default::default(),
            pr_review_ops: Default::default(),
            branch_review_ops: Default::default(),
            branch_review_targets: Default::default(),
            branch_review_range_ids: Default::default(),
            branch_review_loads: Default::default(),
            branch_review_chats: Default::default(),
            #[cfg(test)]
            branch_review_script: None,
            #[cfg(test)]
            pr_review_script: None,
            #[cfg(test)]
            pr_dash_script: None,
            archived_page: None,
            workflow_pack_page: None,
            token_usage_page: None,
            token_usage_sub: None,
            linear_settings_page: None,
            appearance_page: None,
            design_page: None,
            files_settings_page: None,
            notifications_page: None,
            shortcuts_page: None,
            accounts_page: None,
            harnesses_page: None,
            shortcuts_sub: None,
            notifications_sub: None,
            files_settings_sub: None,
            appearance_settings_sub: None,
            chat_menu: popover::Popup::default(),
            rename_dialog: None,
            delete_confirm: None,
            work_outline_modal: None,
            notice: None,
            notice_serial: 0,
            work_outline_superseded: Vec::new(),
            work_outline_modal_focus: cx.focus_handle(),
            work_outline_modal_focus_pending: false,
            work_outline_prior_focus: None,
            work_outline_menu: popover::Popup::default(),
            instruction_apply: std::collections::HashMap::new(),
            closeout_dialog: None,
            closeout_seq: 0,
            space_menu: popover::Popup::default(),
            rename_space_dialog: None,
            group_menu: None,
            group_menu_focus: cx.focus_handle(),
            account_flow: None,
            account_flow_sub: None,
            sidebar_section_migration: None,
            section_dialog: None,
            section_menu: None,
            section_header_hover: None,
            section_menu_focus: cx.focus_handle(),
            section_menu_active: None,
            delete_space_confirm: None,
            add_space: None,
            command_palette: None,
            workspace_search: None,
            workspace_file_recents: std::collections::HashMap::new(),
            file_navigation: std::collections::HashMap::new(),
            replaying_file_navigation: false,
            blame_gutter: false,
            turn_scroll_task: None,
            workspace_search_indexes: std::collections::HashMap::new(),
            workspace_search_index_key: None,
            workspace_search_index_engine: None,
            workspace_search_index_error: None,
            workspace_search_index_task: None,
            workspace_symbol_key: None,
            workspace_symbol_engine: None,
            workspace_symbol_index: None,
            workspace_symbol_truncated: false,
            workspace_symbol_updating: false,
            workspace_symbol_error: None,
            workspace_symbol_task: None,
            spaces_menu: popover::Popup::default(),
            spaces_menu_bar: popover::MenuScrollbarState::default(),
            sidebar_view_menu: popover::Popup::default(),
            sidebar_view_trigger_focus: cx.focus_handle().tab_stop(true),
            sidebar_pinned_heights: Vec::new(),
            project_icons: Default::default(),
            chat_status_hover: None,
            sidebar_scroll: gpui::ScrollHandle::new(),
            sidebar_row_extents: Default::default(),
            sidebar_row_views: Default::default(),
            sidebar_row_views_seen: Default::default(),
            pinned_session_drag: None,
            pinned_session_drag_generation: 0,
            sidebar_session_transfer: None,
            sidebar_session_return: None,
            sidebar_pin_write: None,
            local_pin_handoffs_revision: 0,
            unobserved_local_handoff_pins: std::collections::HashSet::new(),
            sidebar_pin_write_generation: 0,
            sidebar_pin_write_notice: None,
            #[cfg(feature = "ui-driver")]
            sidebar_pin_restart_error: None,
            #[cfg(feature = "ui-driver")]
            sidebar_pin_restart_frozen: false,
            space_boot_applied: false,
            sound_prev: std::collections::HashMap::new(),
            user_action_notifier: Default::default(),
            status_light: None,
            dock_sync: Default::default(),
            menu_bar: Default::default(),
            quota: Default::default(),
            user_action_watch: None,
            connectivity_notifications: Default::default(),
            attention_sound_gate: Default::default(),
            user_menu: popover::Popup::default(),
            sidebar_notice: None,
            state_fingerprint: None,
            sidebar_error_text: None,
            outside_file_prompt: None,
            copied_chat_identity: None,
            copied_chat_identity_clear: None,
            chat_header_links: Default::default(),
            board_links_revision: 0,
            board_links_generation: 0,
            board_link_versions: Default::default(),
            board_links_dirty: Default::default(),
            board_links_owed: Default::default(),
            board_links_requested: Default::default(),
            board_links_flush: None,
            chat_header_links_pending: Default::default(),
            chat_item_card: Default::default(),
            session_activity_menu: Default::default(),
            running: running_ui::RunningUi::new(
                matches!(install, mast_update::InstallKind::MacApp { .. })
                    || cfg!(target_os = "linux"),
                cx,
            ),
            chat_item_card_chat: String::new(),
            item_tab_open: Default::default(),
            item_needs: None,
            details_tab: None,
            team_panel_focus: None,
            tracker: Default::default(),
            wakes: Default::default(),
            admin_ui: Default::default(),
            chat_header_extra_clearance: 0.0,
            update_flow: UpdateFlow::Idle,
            update_task: None,
            update_dismissed: None,
            install,
            org: None,
            sync_flow: SyncFlow::Idle,
            mutate_task: None,
            bulk_import_task: None,
            auth_task: None,
            runtime_change_task: None,
            runtime_change_error: None,
            import_task: None,
            import_current: None,
            boot,
            data_dir,
            settings,
            #[cfg(test)]
            legacy_sessions_for_test: false,
            panels: SessionPanels::default(),
            active_chat: String::new(),
            last_appshot_chat: None,
            sidebar_prev_order: Vec::new(),
            sidebar_resort: std::collections::HashMap::new(),
            sidebar_new_keys: std::collections::HashSet::new(),
            resort_epoch: 0,
            was_window_active: false,
            debug_dialog,
            debug_gate,
            debug_upload,
            sidebar_tween: None,
            files_tween: None,
            sidebar_edge_bounce: None,
            sidebar_resize_edge: None,
            pane_resize_active: None,
            pane_resize_dragging: None,
            right_tween: None,
            right_edge_bounce: None,
            right_resize_edge: None,
            right_takeover_content_tween: None,
            main_takeover_tween: None,
            right_pane_expanded: false,
            pane_dock: crate::pane_dock::PaneDock::default(),
            pane_dock_seen: None,
            status_bar_cache: Default::default(),
            viewport_width: 1280.0,
            viewport_height: 880.0,
            terminal_tween: None,
            fullscreen: None,
            titlebar_tween: None,
            titlebar_island: None,
            titlebar_should_move: false,
            linux_captions: None,
            button_layout_sub: None,
            terminal_tween_task: None,
            terminal_drag_anchor: None,
            reduced_motion: false,
            motion_active: std::cell::Cell::new(false),
            render_time: None,
            splash: SplashPhase::Visible,
            splash_task: None,
            focus_sub: None,
            shortcut_focus: cx.focus_handle(),
            #[cfg(test)]
            mutations: Vec::new(),
            unfocused: cx.focus_handle(),
            activation_sub: None,
            _ticker: ticker,
            _state_observation: observation,
            _composer_events: composer_events,
            _transcript_events: transcript_events,
            _transcript_invalidation: transcript_invalidation,
        }
    }

    fn refresh_heartbeat(
        &mut self,
        now: chrono::DateTime<Utc>,
        minute_changed: bool,
        cx: &mut Context<Self>,
    ) {
        let (live, degraded, fingerprint) = {
            let state = self.state.read(cx);
            (
                state
                    .selected_chat
                    .as_deref()
                    .is_some_and(|id| state.indicator_for(id, now) != Indicator::None),
                matches!(
                    state.connectivity.state,
                    mast_proto::ConnectivityState::Offline
                        | mast_proto::ConnectivityState::Reconnecting
                ),
                state.shell_fingerprint(now),
            )
        };
        let state_changed = self.state_fingerprint != Some(fingerprint);
        self.state_fingerprint = Some(fingerprint);
        // Time alone can expire a session or a pending-send overlay. The
        // fingerprint catches those transitions, while relative sidebar times
        // and the connection retry countdown keep their existing cadence.
        if state_changed || minute_changed || degraded || (live && self.running.open) {
            cx.notify();
        } else if live {
            self.transcript.update(cx, |_, cx| cx.notify());
        }
    }

    /// Route a completed viewer-side capture only after its source window is
    /// safely captured. The explicit target key avoids relying on the
    /// state-observation/draft-swap effect ordering when opening the canvas.
    pub fn receive_appshot(
        &mut self,
        appshot: crate::appshots::CapturedAppshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::appshots::AppshotDestination;

        let selected = self.state.read(cx).selected_chat.clone();
        let target = match self.settings.appshot_destination {
            AppshotDestination::Automatic if selected.is_some() => selected,
            AppshotDestination::LastSession if selected.is_some() => selected,
            AppshotDestination::LastSession => self
                .last_appshot_chat
                .clone()
                .filter(|id| self.state.read(cx).chats.iter().any(|chat| &chat.id == id)),
            AppshotDestination::Automatic | AppshotDestination::NewSession => None,
        };
        if let Some(chat_id) = &target {
            self.open_chat(chat_id.clone(), cx);
        } else if self.settings.appshot_destination == AppshotDestination::NewSession
            || self.state.read(cx).selected_chat.is_some()
        {
            // Reuse upstream's project-filter and device defaults for a new
            // canvas. Automatic capture on an existing canvas keeps its pick.
            self.open_new_session(cx);
        } else {
            self.route = Route::Chat;
        }
        let key = target.unwrap_or_default();
        self.composer.update(cx, |composer, cx| {
            composer.stage_appshot_for(key, appshot, cx)
        });
        window.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn show_appshot_error(
        &mut self,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.route = Route::Chat;
        self.composer
            .update(cx, |composer, cx| composer.show_appshot_error(message, cx));
        window.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    /// Raise `message` as a failure: the sidebar shows it as the persistent,
    /// copyable error card until dismissed.
    pub(crate) fn set_sidebar_error(&mut self, message: impl Into<SharedString>) {
        let message = message.into();
        self.sidebar_error_text = Some(message.clone());
        self.sidebar_notice = Some(message);
    }

    /// Whether the sidebar notice is a failure (explicit, or worded like one).
    pub(crate) fn sidebar_notice_is_error(&self, notice: &SharedString) -> bool {
        self.sidebar_error_text.as_ref() == Some(notice)
            || crate::error_notice::text_reports_failure(notice)
    }

    // ---- splash ----

    /// The shell-owned fields `on_state_changed` can change.
    fn reconcile_signature(&self) -> (Route, Option<SharedString>, SyncFlow, SplashPhase) {
        (
            self.route,
            self.sidebar_notice.clone(),
            self.sync_flow,
            self.splash,
        )
    }

    fn on_state_changed(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        self.prune_file_explorers(cx);
        self.reconcile_side_chats(cx);
        self.sync_status_light(cx);
        if let Some(notice) = state.update(cx, |state, _| state.take_deep_link_notice()) {
            self.sidebar_notice = Some(notice.into());
        }
        let next_sync_flow = {
            let state = state.read(cx);
            sync_flow_after_auth(self.sync_flow, state.workspace_scope, state.auth.as_ref())
        };
        if next_sync_flow != self.sync_flow {
            self.sync_flow = next_sync_flow;
            if matches!(
                self.sync_flow,
                SyncFlow::RestartPending { .. } | SyncFlow::SwitchOffer { .. }
            ) {
                self.org = None;
            }
        }
        // The in-place local→synced switch: once the replacement runtime is
        // attached and Ready, kick the import (or finish) from here.
        self.drive_sync_switch(cx);
        let signed_out_synced = {
            let state = state.read(cx);
            state.workspace_scope == Some(WorkspaceScope::Synced)
                && matches!(state.auth, Some(AuthState::SignedOut))
        };
        // AuthStatus is shared by every viewport. Whichever viewport owns the
        // embedded runtime drains it; remote viewports request daemon shutdown
        // and all of them independently reattach to the new local runtime.
        if signed_out_synced && self.runtime_change_task.is_none() {
            self.start_local_runtime_transition(false, cx);
        }
        // Capture knob: the add-space palette needs only the device registry.
        if self.debug_dialog.as_deref() == Some("add-space") && !state.read(cx).devices.is_empty() {
            self.debug_dialog = None;
            self.open_add_space(cx);
        }
        // Capture knob: pop the requested dialog once chats have landed.
        if let Some(which) = self.debug_dialog.clone()
            && let Some(first) = state.read(cx).chats.first().map(|c| c.id.clone())
        {
            self.debug_dialog = None;
            match which.as_str() {
                "rename" => self.open_rename_chat(first, cx),
                "delete" => {
                    self.delete_confirm = Some(first);
                }
                _ => {}
            }
        }
        // Capture knob: `MAST_DEMO_UPLOAD=<pct>:<image path>` — once a chat
        // is selected, push a fake sending echo carrying that image as a
        // pending attachment and freeze upload progress at <pct>, so the
        // thumbnail progress ring can be styled/screenshotted (a real upload
        // is too fast to pause).
        if let Some(spec) = self.debug_upload.clone()
            && let Some(chat_id) = state.read(cx).selected_chat.clone()
        {
            self.debug_upload = None;
            if let Some((pct, img_path)) = spec.split_once(':')
                && let Ok(pct) = pct.parse::<u64>()
                && let Ok(att) = crate::attachments::stage_file(std::path::Path::new(img_path))
            {
                let pending_path = format!("pending/{}/{}", att.id, att.name);
                let device_ids: Vec<String> = {
                    let s = state.read(cx);
                    s.selected_chat_row()
                        .map(|c| c.device_id.clone())
                        .into_iter()
                        .chain(s.local_device_id.clone())
                        .chain(Some("local".to_string()))
                        .collect()
                };
                for device_id in &device_ids {
                    crate::attachments::seed_attachment(
                        device_id,
                        &pending_path,
                        &att.name,
                        att.image.clone(),
                    );
                }
                let text = crate::attachments::with_attachments(
                    "Here is the screenshot of the bug.",
                    std::slice::from_ref(&pending_path),
                );
                let echo = mast_doc::SessionMessageEntry {
                    id: "demo-upload-echo".into(),
                    role: mast_doc::MessageRole::User,
                    parts: vec![mast_doc::MessagePart::Text {
                        id: "t0".into(),
                        text,
                    }],
                    created_at: chrono::Utc::now().timestamp_millis(),
                    device_id: "local".into(),
                    status: None,
                    continuation_of: None,
                };
                state.update(cx, |s, cx| {
                    s.push_echo(&chat_id, echo);
                    s.begin_upload_progress(
                        100,
                        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(pct)),
                    );
                    cx.notify();
                });
            }
        }
        // Banners and chimes share one session detector. Completion markers survive
        // queue handoffs and never advance for interrupts or stale activity.
        // A row's first appearance seeds the baseline silently (boot/replay).
        // Pending sends consume completion changes silently, while questions
        // still ring immediately. Output settings do not affect the baseline.
        {
            let now = Utc::now();
            type Ping = (
                String,
                crate::sound::SessionNotificationState,
                bool,
                Option<String>,
            );
            let (sessions, connectivity, connectivity_observed) = {
                let state = state.read(cx);
                let sessions: Vec<Ping> = state
                    .sessions
                    .iter()
                    .map(|s| {
                        let status = crate::sound::SessionNotificationState::new(s, now);
                        let send_pending = state.send_pending(&s.chat_id, now);
                        let title = state
                            .chats
                            .iter()
                            .find(|c| c.id == s.chat_id)
                            .and_then(|c| c.title.clone());
                        (s.chat_id.clone(), status, send_pending, title)
                    })
                    .collect();
                (
                    sessions,
                    state.connectivity.state,
                    state.connectivity_observed,
                )
            };
            // Background-only banners: `active_window()` is app-level (any
            // Mast window being key), so a ping for a *background chat* in a
            // focused app still stays a chime — you're already looking at
            // Mast; the sidebar dot carries the rest.
            let app_focused = cx.active_window().is_some();
            for (chat_id, status, send_pending, title) in sessions {
                let prev = self.sound_prev.insert(chat_id.clone(), status.clone());
                if let Some(prev) = prev
                    && let Some(sound) = status.sound_since(&prev, send_pending)
                {
                    if self.settings.session_sound_enabled(sound) {
                        let should_play = sound != crate::sound::Sound::Attention
                            || self
                                .attention_sound_gate
                                .should_play(std::time::Instant::now());
                        if should_play {
                            crate::sound::play(sound);
                        }
                    }
                    if self.settings.notifications_enabled
                        && !(self.settings.notifications_background_only && app_focused)
                    {
                        let title = title.unwrap_or_else(|| "New session".into());
                        let body = match sound {
                            crate::sound::Sound::Done => "Run finished",
                            crate::sound::Sound::Request => "Waiting on your input",
                            crate::sound::Sound::Attention => "Run failed",
                        };
                        crate::notify::post(&title, body, Some(&chat_id));
                    }
                }
            }
            self.notify_user_actions(state, app_focused, cx);
            if let Some(sound) = self.connectivity_notifications.update(
                connectivity,
                connectivity_observed,
                std::time::Instant::now(),
            ) {
                if self.settings.session_sound_enabled(sound)
                    && self
                        .attention_sound_gate
                        .should_play(std::time::Instant::now())
                {
                    crate::sound::play(sound);
                }
                if self.settings.notifications_enabled
                    && !(self.settings.notifications_background_only && app_focused)
                {
                    let body = match connectivity {
                        mast_proto::ConnectivityState::Offline => "Your device is offline",
                        _ => "Mast is trying to reconnect",
                    };
                    crate::notify::post("Connection unavailable", body, None);
                }
            }
        }
        // An explicit projectless canvas must be visible in the sidebar:
        // retaining a project filter would hide the session on its first send.
        if state.read(cx).no_project
            && state.read(cx).selected_chat.is_none()
            && self.settings.space_filter.take().is_some()
        {
            self.schedule_save(cx);
        }
        // Boot: restore the last selected space once the first spaces frame
        // lands (a still-existing row wins over the auto-selected first one;
        // the boot-auto-selected chat's own space wins over both — selecting a
        // chat implies its space, which `select_chat` already applied).
        if !self.space_boot_applied && !state.read(cx).spaces.is_empty() {
            self.space_boot_applied = true;
            if state.read(cx).selected_chat.is_none() {
                // A set sidebar filter is an explicit standing choice — the
                // canvas defaults (project AND its device) follow it, even
                // over a remembered "no Space" opt-out. Otherwise the last
                // selected project stands, unless opted out.
                let exists = |id: &String| state.read(cx).space_row(id).is_some();
                let filter = self.settings.space_filter.clone().filter(&exists);
                let target = match filter {
                    Some(filter) => Some(filter),
                    None if !state.read(cx).no_project => {
                        self.settings.last_space_id.clone().filter(&exists)
                    }
                    None => None,
                };
                if target.is_some() {
                    state.update(cx, |s, cx| s.select_space(target, cx));
                }
            }
        }
        // Persist the selected space (the new-tab fallback under "All").
        {
            let selected_space = state.read(cx).selected_space.clone();
            if selected_space != self.settings.last_space_id && selected_space.is_some() {
                self.settings.last_space_id = selected_space;
                self.schedule_save(cx);
            }
        }
        // Boot landing: the most recent session once the first chats frame
        // syncs (manual selection wins).
        self.boot_select_chat(cx);
        // Heal a dangling sidebar filter (space deleted, possibly elsewhere):
        // fall back to "All" rather than filtering everything out.
        if state.read(cx).spaces_synced
            && let Some(filter) = self.settings.space_filter.clone()
            && state.read(cx).space_row(&filter).is_none()
        {
            self.settings.space_filter = None;
            self.schedule_save(cx);
        }
        self.reconcile_sidebar_pins(cx);
        if !self.pinned_session_drag_is_valid(cx) {
            self.cancel_pinned_session_drag(cx);
        }
        // Chat switch: restore THAT chat's panel state (per-session open flags;
        // snap, no tween — the panels belong to the destination chat).
        let selected = state.read(cx).selected_chat.clone().unwrap_or_default();
        if !selected.is_empty() {
            self.last_appshot_chat = Some(selected.clone());
        }
        // An unsaved Details edit holds back only the switch itself; the
        // tracker refresh, search prewarm and splash below still run.
        if selected != self.active_chat && !self.guard_switching_chat(&selected, cx) {
            // The tab's Details belong to the chat just left.
            self.details_tab = None;
            self.suspend_file_images(cx);
            self.active_chat = selected;
            // Route history: a chat switch is a navigation. The very first
            // selection off the untouched boot canvas REPLACES that entry —
            // zeron's `/` route redirected into the last-used chat, leaving no
            // dead Back target. Walking history lands here too, but the
            // destination already equals `current()`, so the push dedups.
            if matches!(self.route, Route::Chat) {
                let entry = NavEntry::Chat(self.active_chat.clone());
                if self.nav.len() == 1 && *self.nav.current() == NavEntry::Chat(String::new()) {
                    self.nav.replace(entry);
                } else {
                    self.nav.push(entry);
                }
            }
            self.files_tween = None;
            self.right_tween = None;
            self.right_takeover_content_tween = None;
            self.main_takeover_tween = None;
            self.terminal_tween = None;
            let panels = self.panels.get(&self.panel_key(cx));
            if let Some(panel) = self.terminal.clone() {
                panel.update(cx, |panel, cx| panel.set_open(panels.terminal_open, cx));
            }
            if panels.changes_open
                && let RightSurface::Diff(id) = self.resolved_right_active(cx)
                && let Some(changes) = self.diffs.get(&id).cloned()
            {
                changes.update(cx, |changes, cx| changes.ensure_content(cx));
            }
            if panels.changes_open && self.resolved_right_active(cx) == RightSurface::Team {
                let chat_id = self.active_chat.clone();
                self.load_tracker_project(&chat_id, false, cx);
                self.watch_tracker_sync(&chat_id, cx);
            } else {
                self.stop_tracker_sync();
            }
        }
        self.refresh_tracker_source_if_changed(cx);
        self.prewarm_workspace_search(cx);
        match state.read(cx).connection {
            ConnectionStatus::Ready => {
                if self.splash == SplashPhase::Visible {
                    self.splash = SplashPhase::FadingOut;
                    self.splash_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(SPLASH_OUT.total() + Duration::from_millis(30))
                            .await;
                        this.update(cx, |shell, cx| {
                            shell.splash = SplashPhase::Gone;
                            cx.notify();
                        })
                        .ok();
                    }));
                }
            }
            // Reveal the gate card immediately; the splash never returns mid-session.
            ConnectionStatus::Failed(_) => self.splash = SplashPhase::Gone,
            ConnectionStatus::Connecting => {}
        }
    }

    // ---- layout state ----

    fn sidebar_target(&self) -> f32 {
        if self.settings.sidebar_collapsed || self.sidebar_is_overlay() {
            0.0
        } else {
            self.sidebar_shown_width()
        }
    }

    /// The saved sidebar width clamped so the conversation column keeps
    /// `CHAT_PANEL_MIN` in this window. The saved preference is untouched,
    /// so widening the window restores it.
    fn sidebar_shown_width(&self) -> f32 {
        if self.sidebar_is_overlay() {
            self.settings
                .rail_width()
                .min((self.viewport_width - 24.0).max(0.0))
        } else {
            sidebar_width_for_viewport(self.settings.rail_width(), self.viewport_width)
        }
    }

    /// Does the selected space's folder have git? Owner-stamped and synced —
    /// gates the Changes pane, its toggle, and Cmd-B with zero RPCs.
    fn space_git_detected(&self, cx: &App) -> bool {
        self.state.read(cx).selected_space_git()
    }

    /// The current chat's changes-pane flag (per-session, in-memory), gated on
    /// the space having git at all: a stale per-chat open flag must not reopen
    /// the pane after switching into a non-git space.
    /// The per-session panel key. The new-chat canvas (no selection) keys per
    /// SPACE — one shared "" key made a canvas toggle read as global state
    /// (user report).
    fn panel_key(&self, cx: &App) -> String {
        if self.active_chat.is_empty() {
            let space = self
                .state
                .read(cx)
                .selected_space
                .clone()
                .unwrap_or_default();
            format!("space-canvas:{space}")
        } else {
            self.active_chat.clone()
        }
    }

    /// Whether the right pane shows. NOT gated on git any more: the pane is
    /// a surface HOST now (terminals work in any space), so only the Git
    /// surface rows check `space_git_detected`. Still hidden on the
    /// new-session canvas, where the titlebar carries no toggle to close it
    /// again (an earlier user request).
    fn right_pane_open(&self, cx: &App) -> bool {
        !self.active_chat.is_empty() && self.panels.get(&self.panel_key(cx)).changes_open
    }

    /// Compact (D-70): the open right pane is the main window and the chat
    /// docks along the bottom. `Full` everywhere else.
    fn dock_layout(&self, cx: &App) -> crate::pane_dock::DockLayout {
        let open = matches!(self.route, Route::Chat) && self.right_pane_open(cx);
        self.pane_dock
            .layout(crate::ui_style::current(cx).behavior.pane_dock, open)
    }

    /// The right pane fills everything right of the sidebar: the header's
    /// expand button, or Compact's docked layout.
    fn pane_takeover(&self, cx: &App) -> bool {
        self.right_pane_expanded || self.dock_layout(cx).is_docked()
    }

    /// Whether ⌘J and esc belong to the dock (Compact with a pane open).
    fn dock_owns_keys(&self, cx: &App) -> bool {
        crate::pane_dock::owns_keys(
            crate::ui_style::current(cx).behavior.pane_dock,
            matches!(self.route, Route::Chat) && self.right_pane_open(cx),
        )
    }

    /// Collapse the dock when the route, the chat or the pane's tab changed
    /// since the last frame.
    fn sync_pane_dock(&mut self, cx: &App) {
        let seen = (
            crate::ui_style::current(cx).behavior.pane_dock,
            self.route,
            self.active_chat.clone(),
            self.resolved_right_active(cx),
        );
        let event = self.pane_dock_seen.as_ref().and_then(|(docks, route, chat, surface)| {
            crate::pane_dock::change_event(
                *docks != seen.0,
                *route != seen.1 || *chat != seen.2,
                *surface != seen.3,
            )
        });
        if let Some(event) = event {
            let open = matches!(self.route, Route::Chat) && self.right_pane_open(cx);
            self.pane_dock.apply(event, open);
        }
        self.pane_dock_seen = Some(seen);
    }

    /// ⌘J and the dock header's control.
    fn toggle_dock_expand(&mut self, cx: &mut Context<Self>) {
        let open = matches!(self.route, Route::Chat) && self.right_pane_open(cx);
        if self
            .pane_dock
            .apply(crate::pane_dock::DockEvent::ToggleExpand, open)
        {
            cx.notify();
        }
    }

    /// The current chat's terminal flag (per-session, in-memory).
    fn terminal_open(&self, cx: &App) -> bool {
        self.panels.get(&self.panel_key(cx)).terminal_open
    }

    fn right_target(&self, cx: &App) -> f32 {
        if !self.right_pane_open(cx) {
            0.0
        } else {
            // Manual sizing preserves a usable conversation column. Takeover
            // intentionally consumes it completely. Both ride the sidebar
            // tween so toggling it remains seamless.
            let sidebar_now = self.sidebar_now();
            if self.pane_takeover(cx) {
                right_pane_takeover_width(
                    self.viewport_width - self.files_reserved_width(cx),
                    sidebar_now,
                )
            } else {
                self.settings
                    .right_pane_width
                    .min(self.surface_max_width(cx))
            }
        }
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_is_overlay() {
            if self.settings.sidebar_collapsed || self.overview_overlay_dismissed {
                self.settings.sidebar_collapsed = false;
                self.overview_overlay_dismissed = false;
                self.schedule_save(cx);
            } else {
                self.overview_overlay_dismissed = true;
            }
            cx.notify();
            return;
        }
        let from = self.sidebar_now();
        self.sidebar_edge_bounce = None;
        self.sidebar_resize_edge = None;
        self.pane_resize_active = None;
        self.pane_resize_dragging = None;
        self.settings.sidebar_collapsed = !self.settings.sidebar_collapsed;
        self.sidebar_tween = Some(WidthTween::new(from, self.sidebar_target()));
        self.schedule_save(cx);
        cx.notify();
    }

    /// The user's pane toggle (titlebar button, keyboard). It drives only the
    /// surface host portion of the right pane: with just the explorer docked
    /// it opens the surface host beside it, and it never hides the explorer —
    /// only the explorer's own toggle undocks that portion.
    fn toggle_right_pane(&mut self, cx: &mut Context<Self>) {
        self.set_surfaces_open(!self.right_pane_open(cx), cx);
    }

    /// Close (esc) in Compact's docked layout: the pane shuts and the chat
    /// gets the window back, with the composer focused.
    fn close_docked_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_surfaces_open(false, cx);
        window.focus(&self.composer.focus_handle(cx), cx);
    }






















    /// An artifact id for a bare file-name link (`plan.md`) that names no file
    /// in the chat's checkout but exactly one registered artifact. Agents link
    /// artifacts by name, yet the files live under `.mast/artifacts/<folder>/`
    /// rather than the checkout root, so the file viewer would say "not found".
    fn artifact_for_bare_file_link(&self, target: &str, cx: &App) -> Option<String> {
        let (root, local) = self.active_checkout(cx)?;
        let link = resolve_workspace_file_link(target, &root)?;
        if link.path.contains('/') {
            return None;
        }
        // A real checkout file of that name wins (checked only where we can).
        if local && std::path::Path::new(&root).join(&link.path).is_file() {
            return None;
        }
        let state = self.state.read(cx);
        let space_id = state
            .chats
            .iter()
            .find(|chat| chat.id == self.active_chat)
            .and_then(|chat| chat.space_id.clone());
        state
            .artifacts()
            .artifact_by_file_name(&link.path, space_id.as_deref())
            .map(|artifact| artifact.id.clone())
    }



    /// The picker's Diffs card / the `+` menu's Diff row: every click opens a
    /// FRESH diff tab with its own scope/base selection (multiple diff
    /// panels, user request).
    #[allow(dead_code)] // no caller yet
    pub(crate) fn open_chat_changes(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.open_chat(chat_id, cx);
        // `open_chat` changes AppState selection immediately, while the
        // Shell's `active_chat`/panel key follows through its state observer.
        // Wait until that observer has reconciled so the new diff belongs to
        // the destination chat instead of the previously active one.
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| {
                this.set_surfaces_open(true, cx);
                this.add_diff_surface(cx);
            })
            .ok();
        });
    }
















    /// Fetch a finished subagent's frozen transcript blob
    /// (`{chat_id}/{doc_id}`); on ANY failure fall back to watching the doc
    /// — the blob upload is best-effort engine-side.
    #[allow(dead_code)] // no caller yet
    fn spawn_subagent_snapshot_fetch(
        &self,
        chat_id: &str,
        doc_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Task<()>> {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.state
                .update(cx, |s, cx| s.watch_subagent_doc(doc_id.to_string(), cx));
            return None;
        };
        let blob_ref = format!("{chat_id}/{doc_id}");
        let state = self.state.clone();
        let doc_id = doc_id.to_string();
        Some(cx.spawn(async move |_, cx| {
            let reply = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                methods::FETCH_TOOL_BLOB,
                serde_json::json!({ "blobRef": blob_ref }),
                Duration::from_secs(20),
            )
            .await;
            let snapshot = cx
                .background_executor()
                .spawn(async move {
                    let value = reply.ok()?;
                    let entries: Vec<mast_doc::SessionMessageEntry> =
                        serde_json::from_str(value.get("text")?.as_str()?).ok()?;
                    let update = mast_doc::TranscriptUpdate {
                        replay_baseline: Some(mast_doc::TranscriptBaseline::capture(&entries)),
                        frame: mast_doc::TranscriptFrame::Reset { reset: entries },
                        context_usage: None,
                    };
                    let prepared = crate::transcript::TranscriptPreparation::default()
                        .prepare(&update)
                        .ok()?;
                    let mast_doc::TranscriptFrame::Reset { reset } = update.frame else {
                        unreachable!()
                    };
                    Some((reset, prepared))
                })
                .await;
            state.update(cx, |s, cx| {
                match snapshot {
                    Some((entries, prepared)) => {
                        s.set_prepared_subagent_snapshot(doc_id, entries, prepared);
                    }
                    None => s.watch_subagent_doc(doc_id, cx),
                }
                cx.notify();
            });
        }))
    }




















    /// Publish this view's working copy to the central settings store. The
    /// store owns the single debounce task and the only production writer.
    /// Recompute the status light: the in-app logo follows it at once, the
    /// Dock icon and badge only after the target holds for a second and only for
    /// what changed. With "Live app icon" off the logo is plain and the Dock is
    /// restored immediately.
    fn sync_status_light(&mut self, cx: &mut Context<Self>) {
        let shown = self
            .settings
            .live_app_icon
            .then(|| crate::status_light::summarize_state(self.state.read(cx), Utc::now()));
        if self.status_light != shown {
            self.status_light = shown;
            cx.notify();
        }
        let target = shown.map_or(
            crate::status_light::DockTarget::Default,
            crate::status_light::DockTarget::Live,
        );
        let now = std::time::Instant::now();
        if let Some(ops) = self
            .dock_sync
            .observe(target, now)
            .or_else(|| self.dock_sync.take_due(now))
        {
            crate::status_light::apply(ops);
        }
        self.sync_menu_bar(false, cx);
        self.check_quota_and_override(cx);
    }

    /// The Mast logo, lit by the status light unless "Live app icon" is off.
    fn logo(&self, appearance: crate::theme::Appearance) -> gpui::Img {
        icons::logo_lit(appearance, self.status_light.map(|summary| summary.light))
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.settings.appearance = crate::appearance::mode(cx);
        self.settings.git_history_columns = crate::history::configured_columns(cx);
        self.settings.git_history_column_widths = crate::history::configured_column_widths(cx);
        self.settings.git_history_column_order = crate::history::configured_column_order(cx);
        self.settings.git_history_author_display = crate::history::configured_author_display(cx);
        self.settings.theme_selection = crate::appearance::themes(cx);
        self.settings.accent = crate::appearance::accent(cx);
        self.settings.surface = crate::appearance::surface(cx);
        self.sync_independent_settings(cx);
        settings::replace(self.settings.clone(), SavePolicy::Debounced, cx);
    }

    /// Controls outside the Shell mutate these choices directly. A geometry
    /// save must never publish the Shell's older values over those selections.
    /// The typography globals own the font choices but persist every change
    /// immediately, so the central store is an equally canonical read and
    /// keeps this block on a single source.
    fn sync_independent_settings(&mut self, cx: &App) {
        let current = settings::current(cx);
        self.settings.window_geometry = current.window_geometry;
        self.settings.new_thread_composer_background = current.new_thread_composer_background;
        self.settings.new_thread_background_effect = current.new_thread_background_effect;
        self.settings.open_web_links_in_mast = current.open_web_links_in_mast;
        self.settings.ui_font_family = current.ui_font_family;
        self.settings.ui_font_size = current.ui_font_size;
        self.settings.ui_style = current.ui_style;
        self.settings.ui_layout = current.ui_layout;
        self.settings.dismissed_help_cards = current.dismissed_help_cards.clone();
        self.settings.terminal_font_family = current.terminal_font_family;
        self.settings.terminal_font_size = current.terminal_font_size;
        self.settings.code_font_family = current.code_font_family;
        self.settings.code_font_size = current.code_font_size;
        self.settings.transcript_width = current.transcript_width;
    }

    fn retry_engine(&mut self, cx: &mut Context<Self>) {
        AppState::bootstrap(self.state.clone(), self.boot.clone(), cx);
    }

    // ---- routes / settings ----

    /// Close the user menu through the exit animation (no-op when closed).
    fn close_user_menu(&mut self, cx: &mut Context<Self>) {
        if self.user_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.user_menu);
            cx.notify();
        }
    }

    /// Reuse the sidebar menu on overview rows and its fixed session cards.
    pub(crate) fn open_overview_chat_menu(
        &mut self,
        chat_id: String,
        position: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let closeable = crate::chat_closeout::is_closeout_candidate(
            self.state
                .read(cx)
                .chats
                .iter()
                .find(|chat| chat.id == chat_id)
                .and_then(|chat| chat.cwd.as_deref()),
        );
        self.chat_menu.open(ChatMenuState {
            chat_id: chat_id.clone(),
            position,
            page: ChatMenuPage::Root,
            closeable,
        });
        self.load_branch_review_target(chat_id, cx);
        cx.notify();
    }

    /// Close the session-row context menu through the exit animation.
    fn close_chat_menu(&mut self, cx: &mut Context<Self>) {
        if self.chat_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.chat_menu);
            cx.notify();
        }
    }

    fn open_chat_copy_menu(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.chat_menu.open_mut() {
            menu.page = ChatMenuPage::Copy;
            cx.notify();
        }
    }

    fn copy_mast_conversation_link(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let link = {
            let state = self.state.read(cx);
            crate::links::workspace_locator(
                state.workspace_scope,
                state.auth.as_ref(),
                state.local_device_id.as_deref(),
            )
            .map(|workspace| crate::links::mast_conversation_link(chat_id, &workspace))
        };
        if let Some(link) = link {
            cx.write_to_clipboard(ClipboardItem::new_string(link));
            self.sidebar_notice = Some("Mast conversation link copied".into());
        } else {
            self.sidebar_notice = Some("Conversation link is not ready yet".into());
        }
        self.close_chat_menu(cx);
        cx.notify();
    }

    fn copy_harness_conversation_link(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let link = self
            .state
            .read(cx)
            .chats
            .iter()
            .find(|chat| chat.id == chat_id)
            .and_then(crate::links::harness_conversation_link);
        if let Some(link) = link {
            cx.write_to_clipboard(ClipboardItem::new_string(link.url));
            self.sidebar_notice = Some(format!("{} copied", link.label).into());
        }
        self.close_chat_menu(cx);
        cx.notify();
    }

    fn copy_harness_session_id(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let id = self
            .state
            .read(cx)
            .chats
            .iter()
            .find(|chat| chat.id == chat_id)
            .and_then(|chat| chat.harness_session_id.clone());
        if let Some(id) = id.filter(|id| !id.trim().is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(id));
            self.sidebar_notice = Some("Harness session ID copied".into());
        }
        self.close_chat_menu(cx);
        cx.notify();
    }

    /// Copy `<title> — chat <id> — session <harness session id>` for
    /// debugging ([`tabs::chat_identity_string`]). From the sidebar menu the
    /// feedback is the sidebar notice (like its sibling copy rows); from the
    /// header button the icon flips to a check for ~1.2s (the code-block
    /// "Copied" idiom).
    pub(crate) fn copy_chat_identity(
        &mut self,
        chat_id: &str,
        from_menu: bool,
        cx: &mut Context<Self>,
    ) {
        let text = self
            .state
            .read(cx)
            .chats
            .iter()
            .find(|chat| chat.id == chat_id)
            .map(tabs::chat_identity_for);
        let Some(text) = text else {
            if from_menu {
                self.close_chat_menu(cx);
            }
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        if from_menu {
            self.sidebar_notice = Some("Chat name + IDs copied".into());
            self.close_chat_menu(cx);
        } else {
            self.copied_chat_identity = Some(chat_id.to_string());
            self.copied_chat_identity_clear = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                this.update(cx, |this, cx| {
                    this.copied_chat_identity = None;
                    this.copied_chat_identity_clear = None;
                    cx.notify();
                })
                .ok();
            }));
        }
        cx.notify();
    }

    fn ensure_chat_header_links(&mut self, chat_id: String, cx: &mut Context<Self>) {
        let checkout = self.state.read(cx).selected_checkout_key(&chat_id);
        if self.chat_header_links.get(&chat_id).is_some_and(|entry| {
            entry.checkout == checkout && entry.fetched_at.elapsed() < CHAT_HEADER_LINK_REFRESH
        }) || self.chat_header_links_pending.contains(&chat_id)
        {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.chat_header_links_pending.insert(chat_id.clone());
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::CHAT_LINK_STATUS,
                    serde_json::json!({ "chatId": chat_id }),
                )
                .await;
            this.update(cx, |this, cx| {
                this.chat_header_links_pending.remove(&chat_id);
                let owed_fetch = this.board_links_requested.remove(&chat_id);
                if this.state.read(cx).selected_checkout_key(&chat_id) != checkout {
                    if owed_fetch { this.top_up_board_links(cx); }
                    cx.notify();
                    return;
                }
                if let Some(status) = result
                    .ok()
                    .and_then(|value| serde_json::from_value::<ChatLinkStatus>(value).ok())
                {
                    crate::review_chats::note_chat_links(
                        cx,
                        &chat_id,
                        &crate::review_chats::links_of_status(&status),
                    );
                    let changed = this.chat_header_links.get(&chat_id)
                        .is_none_or(|entry| entry.checkout != checkout || entry.status.as_ref() != Some(&status));
                    this.chat_header_links.insert(
                        chat_id.clone(),
                        ChatHeaderLinkCache {
                            checkout,
                            status: Some(status),
                            fetched_at: Instant::now(),
                        },
                    );
                    if changed { this.mark_board_links_dirty(chat_id, cx); }
                }
                if owed_fetch { this.top_up_board_links(cx); }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Read an already cached PR head; never starts a request.
    pub(crate) fn cached_review_head(
        &self,
        chat_id: &str,
        pr: &mast_proto::ReviewPullRequest,
    ) -> Option<String> {
        let status = self.chat_header_links.get(chat_id)?.status.as_ref()?;
        crate::artifacts::model::cached_review_head(status, pr).map(str::to_owned)
    }

    /// Make the link statuses a PR cache update touched due for a refetch,
    /// without dropping what is shown meanwhile. `None` (an update that does
    /// not say what changed) expires everything.
    pub(crate) fn expire_chat_header_links(&mut self, update: Option<&mast_engine::pr_ticket_cache::PrCacheUpdate>, cx: &App) {
        let Some(stale) = Instant::now().checked_sub(CHAT_HEADER_LINK_REFRESH + Duration::from_secs(1)) else { return; };
        let state = self.state.read(cx);
        for (id, entry) in self.chat_header_links.iter_mut() {
            let touched = match (update, entry.status.as_ref()) {
                (None, _) | (_, None) => true,
                (Some(update), Some(status)) => {
                    let urls = status.pr_links.iter().map(|link| link.url.as_str()).chain(status.pr.iter().filter_map(|pr| pr.url.as_deref()));
                    urls.clone().any(|url| update.urls.iter().any(|changed| changed.eq_ignore_ascii_case(url)))
                        || (!update.branches.is_empty() && {
                            let chat = state.chats.iter().find(|chat| &chat.id == id);
                            let on_changed = |cwd: &str, branch: &str| update.branches.iter().any(|key| key.cwd == cwd && key.branch == branch);
                            chat.is_some_and(|chat| chat.cwd.as_deref().zip(chat.branch.as_deref()).is_some_and(|(cwd, branch)| on_changed(cwd, branch)))
                                || entry.checkout.as_ref().is_some_and(|(path, _, branch)| branch.as_deref().is_some_and(|branch| on_changed(path, branch)))
                        })
                }
            };
            if touched { entry.fetched_at = stale; self.board_links_owed.insert(id.clone()); }
        }
    }

    /// A chat's link status changed: rebuild the Tracker once for the whole
    /// batch of replies that land in the next moment.
    fn mark_board_links_dirty(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.board_links_dirty.insert(chat_id);
        if self.board_links_flush.is_some() { return; }
        self.board_links_flush = Some(cx.spawn(async move |shell, cx| {
            cx.background_executor().timer(BOARD_LINKS_BATCH).await;
            let _ = shell.update(cx, |shell, cx| {
                shell.board_links_flush = None;
                shell.flush_board_links(cx);
            });
        }));
    }

    fn flush_board_links(&mut self, cx: &mut Context<Self>) {
        if self.board_links_dirty.is_empty() { return; }
        self.board_links_revision = self.board_links_revision.wrapping_add(1);
        for id in std::mem::take(&mut self.board_links_dirty) {
            self.board_link_versions.insert(id, self.board_links_revision);
        }
        if self.right_pane_open(cx) && self.resolved_right_active(cx) == RightSurface::Team {
            let active_chat = self.active_chat.clone();
            self.load_tracker_health(&active_chat, cx);
        }
        cx.notify();
    }

    pub(crate) fn invalidate_chat_header_links(&mut self, chat_id: &str) {
        self.chat_header_links.remove(chat_id);
        self.board_links_revision = self.board_links_revision.wrapping_add(1);
        self.board_link_versions
            .insert(chat_id.to_owned(), self.board_links_revision);
    }









    /// The Scheduled tasks page at one task's run history on its host device.
    pub(crate) fn open_scheduled_task_history(
        &mut self,
        task_id: String,
        device: String,
        cx: &mut Context<Self>,
    ) {
        self.route = Route::ScheduledTasks;
        self.nav.push(NavEntry::ScheduledTasks);
        let page = self.ensure_scheduled_tasks_page(cx);
        page.update(cx, |p, cx| p.show_task(task_id, Some(device), cx));
        cx.notify();
    }










    // ---- back/forward (route history) ----




    /// Lazily create the entity for a settings section and return it renderable.
    fn settings_outlet(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match section {
            SettingsSection::General => {
                if self.general_page.is_none() {
                    let state = self.state.clone();
                    let page =
                        cx.new(|cx| crate::settings::general::GeneralPage::new(state, cx));
                    self.general_sub = Some(cx.subscribe(
                        &page,
                        |this, _, event: &crate::settings::general::GeneralEvent, cx| match event {
                            crate::settings::general::GeneralEvent::OpenChat(chat_id) => {
                                this.state.update(cx, |state, cx| {
                                    state.select_chat(Some(chat_id.clone()), cx)
                                });
                                this.route = Route::Chat;
                                cx.notify();
                            }
                        },
                    ));
                    self.general_page = Some(page);
                }
                self.general_page
                    .as_ref()
                    .map(|p| p.clone().into_any_element())
                    .unwrap_or_else(|| Empty.into_any_element())
            }
            SettingsSection::TokenUsage => {
                if self.token_usage_page.is_none() {
                    let state = self.state.clone();
                    let page =
                        cx.new(|cx| crate::settings::token_usage::TokenUsagePage::new(state, cx));
                    self.token_usage_sub = Some(cx.subscribe(
                        &page,
                        |this, _, event: &crate::settings::token_usage::OpenUsageChat, cx| {
                            this.state.update(cx, |state, cx| {
                                state.select_chat(Some(event.0.clone()), cx)
                            });
                            this.route = Route::Chat;
                            cx.notify();
                        },
                    ));
                    self.token_usage_page = Some(page);
                }
                self.token_usage_page
                    .as_ref()
                    .map(|p| p.clone().into_any_element())
                    .unwrap_or_else(|| Empty.into_any_element())
            }
            SettingsSection::Devices => {
                if self.devices_page.is_none() {
                    let state = self.state.clone();
                    self.devices_page = Some(cx.new(|cx| DevicesPage::new(state, cx)));
                }
                match &self.devices_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Harnesses => {
                if self.harnesses_page.is_none() {
                    let state = self.state.clone();
                    self.harnesses_page = Some(cx.new(|cx| HarnessesPage::new(state, cx)));
                }
                match &self.harnesses_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Agents => {
                if self.accounts_page.is_none() {
                    let state = self.state.clone();
                    self.accounts_page = Some(cx.new(|cx| AccountsPage::new(state, cx)));
                }
                match &self.accounts_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Appearance => {
                if self.appearance_page.is_none() {
                    let page = cx.new(AppearancePage::new);
                    self.appearance_settings_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &AppearanceSettingsEvent, cx| match *event {
                            AppearanceSettingsEvent::LayoutChanged(layout) => {
                                this.settings.ui_layout = layout;
                                cx.notify();
                            }
                            AppearanceSettingsEvent::CompactSingleChatChanged(value) => {
                                this.settings.compact_single_chat = value;
                                if let Some(overview) = &this.overview_page {
                                    overview.update(cx, |overview, cx| {
                                        overview.set_compact_single_chat(value, cx)
                                    });
                                }
                                this.schedule_save(cx);
                                cx.notify();
                            }
                            AppearanceSettingsEvent::PinnedAlwaysVisibleChanged(value) => {
                                this.settings.pinned_always_visible = value;
                                if let Some(overview) = &this.overview_page {
                                    overview.update(cx, |overview, cx| {
                                        overview.set_pinned_always_visible(value, cx)
                                    });
                                }
                                this.schedule_save(cx);
                                cx.notify();
                            }
                            AppearanceSettingsEvent::CombineRoleWithItemChanged(value) => {
                                this.settings.combine_role_with_item = value;
                                if let Some(overview) = &this.overview_page {
                                    overview.update(cx, |overview, cx| {
                                        overview.set_combine_role_with_item(value, cx)
                                    });
                                }
                                this.schedule_save(cx);
                                cx.notify();
                            }
                            AppearanceSettingsEvent::ScheduledTasksInOverviewChanged(value) => {
                                this.settings.show_scheduled_tasks_in_overview = value;
                                this.schedule_save(cx);
                                cx.notify();
                            }
                            AppearanceSettingsEvent::TeamTabVisibilityChanged(value) => {
                                this.settings.team_tab_visibility = value;
                                if value == crate::settings::TeamTabVisibility::Hide
                                    && this.resolved_right_active(cx) == RightSurface::Team
                                {
                                    this.set_right_active(RightSurface::Item, cx);
                                }
                                this.schedule_save(cx);
                                cx.notify();
                            }
                            AppearanceSettingsEvent::CodeFontSizeChanged(size) => {
                                this.set_code_font_size(size, cx);
                            }
                            AppearanceSettingsEvent::LiveAppIconChanged(value) => {
                                this.settings.live_app_icon = value;
                                // The Notifications page holds its own copy.
                                this.notifications_page = None;
                                this.sync_status_light(cx);
                                this.schedule_save(cx);
                                cx.notify();
                            }
                        },
                    ));
                    self.appearance_page = Some(page);
                }
                match &self.appearance_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Developer => {
                let page = self
                    .design_page
                    .get_or_insert_with(|| cx.new(crate::settings::design_panel::DesignPanel::new));
                page.clone().into_any_element()
            }
            SettingsSection::Files => {
                if self.files_settings_page.is_none() {
                    let page = cx.new(|cx| {
                        FilesSettingsPage::new(
                            self.settings.files_autosave_enabled,
                            self.settings.files_autosave_delay_ms,
                            self.settings.files_word_wrap,
                            self.settings.files_show_all,
                            cx,
                        )
                    });
                    self.files_settings_sub = Some(cx.subscribe_in(
                        &page,
                        window,
                        |this: &mut Shell, _, event: &FilesSettingsEvent, window, cx| match *event {
                            FilesSettingsEvent::AutosaveChanged(autosave_enabled) => {
                                this.settings.files_autosave_enabled = autosave_enabled;
                                for surface in
                                    this.files.values().chain(this.file_surfaces.values())
                                {
                                    surface.update(cx, |surface, cx| {
                                        surface.set_autosave_enabled(autosave_enabled, cx)
                                    });
                                }
                                this.schedule_save(cx);
                                cx.notify();
                            }
                            FilesSettingsEvent::AutosaveDelayChanged(autosave_delay_ms) => {
                                this.settings.files_autosave_delay_ms = autosave_delay_ms;
                                for surface in
                                    this.files.values().chain(this.file_surfaces.values())
                                {
                                    surface.update(cx, |surface, cx| {
                                        surface.set_autosave_delay_ms(autosave_delay_ms, cx)
                                    });
                                }
                                this.schedule_save(cx);
                                cx.notify();
                            }
                            FilesSettingsEvent::WordWrapChanged(word_wrap) => {
                                this.set_files_word_wrap(word_wrap, window, cx);
                            }
                            FilesSettingsEvent::ShowAllFilesChanged(show_all_files) => {
                                this.set_files_show_all(show_all_files, cx);
                            }
                        },
                    ));
                    self.files_settings_page = Some(page);
                }
                match &self.files_settings_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Notifications => {
                if self.notifications_page.is_none() {
                    let page = cx.new(|cx| {
                        NotificationsPage::new(
                            self.settings.sound_enabled,
                            self.settings.sound_completion_enabled,
                            self.settings.sound_input_enabled,
                            self.settings.sound_attention_enabled,
                            self.settings.notifications_enabled,
                            self.settings.notifications_background_only,
                            self.settings.live_app_icon,
                            self.settings.show_menu_bar_item,
                            self.settings.menu_bar_needs_you,
                            cx,
                        )
                    });
                    // Persist the flags whenever the page flips one.
                    self.notifications_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &NotificationsEvent, cx| {
                            let NotificationsEvent::Changed {
                                sound,
                                completion_sound,
                                input_sound,
                                attention_sound,
                                desktop,
                                background_only,
                                live_app_icon,
                                menu_bar_item,
                                menu_bar_needs_you,
                            } = *event;
                            this.settings.sound_enabled = sound;
                            this.settings.sound_completion_enabled = completion_sound;
                            this.settings.sound_input_enabled = input_sound;
                            this.settings.sound_attention_enabled = attention_sound;
                            this.settings.notifications_enabled = desktop;
                            this.settings.notifications_background_only = background_only;
                            this.settings.live_app_icon = live_app_icon;
                            this.settings.show_menu_bar_item = menu_bar_item;
                            this.settings.menu_bar_needs_you = menu_bar_needs_you;
                            this.sync_status_light(cx);
                            this.sync_menu_bar(true, cx);
                            this.schedule_save(cx);
                            cx.notify();
                        },
                    ));
                    self.notifications_page = Some(page);
                }
                match &self.notifications_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Shortcuts | SettingsSection::Appshots => {
                if self.shortcuts_page.is_none() {
                    let state = self.state.clone();
                    let keymap = self.settings.keymap.clone();
                    let escape_stops_active_agent = self.settings.escape_stops_active_agent;
                    let composer_send_behavior = self.settings.composer_send_behavior;
                    let appshots_enabled = self.settings.appshots_enabled;
                    let appshot_sound_enabled = self.settings.appshot_sound_enabled;
                    let appshot_destination = self.settings.appshot_destination;
                    let page = cx.new(|cx| {
                        ShortcutsPage::new(
                            state,
                            keymap,
                            escape_stops_active_agent,
                            composer_send_behavior,
                            appshots_enabled,
                            appshot_sound_enabled,
                            appshot_destination,
                            cx,
                        )
                    });
                    // Persist + re-apply shortcut preferences whenever the page changes them.
                    self.shortcuts_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &ShortcutsEvent, cx| {
                            match event {
                                ShortcutsEvent::KeymapChanged(keymap) => {
                                    this.settings.keymap = keymap.clone();
                                }
                                ShortcutsEvent::EscapeStopsActiveAgentChanged(enabled) => {
                                    this.settings.escape_stops_active_agent = *enabled;
                                }
                                ShortcutsEvent::ComposerSendBehaviorChanged(behavior) => {
                                    this.settings.composer_send_behavior = *behavior;
                                }
                                ShortcutsEvent::AppshotsChanged {
                                    enabled,
                                    sound_enabled,
                                    destination,
                                } => {
                                    this.settings.appshots_enabled = *enabled;
                                    this.settings.appshot_sound_enabled = *sound_enabled;
                                    crate::appshots::set_capture_sound_enabled(*sound_enabled);
                                    this.settings.appshot_destination = *destination;
                                    crate::appshots::set_enabled(*enabled);
                                }
                            }
                            apply_keymap(
                                cx,
                                &this.settings.keymap,
                                this.settings.composer_send_behavior,
                            );
                            this.schedule_save(cx);
                            cx.notify();
                        },
                    ));
                    self.shortcuts_page = Some(page);
                }
                match &self.shortcuts_page {
                    Some(page) => {
                        page.update(cx, |page, _| {
                            page.show_appshots(section == SettingsSection::Appshots)
                        });
                        page.clone().into_any_element()
                    }
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Linear => self.linear_settings_outlet(cx),
            SettingsSection::Archived => {
                if self.archived_page.is_none() {
                    let state = self.state.clone();
                    self.archived_page = Some(cx.new(|cx| ArchivedPage::new(state, cx)));
                }
                match &self.archived_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::WorkflowPack => {
                if self.workflow_pack_page.is_none() {
                    let state = self.state.clone();
                    self.workflow_pack_page = Some(cx.new(|cx| {
                        crate::settings::workflow_pack::WorkflowPackPage::new(state, cx)
                    }));
                }
                match &self.workflow_pack_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
        }
    }

    // ---- sidebar mutations ----

    /// Fire a Mutate op; failures surface in the sidebar notice strip.
    fn mutate(&mut self, params: serde_json::Value, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.mutations.push(params.clone());
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.sidebar_notice = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        self.mutate_task = Some(cx.spawn(async move |this, cx| {
            if let Err(err) = engine.client().call(methods::MUTATE, params).await {
                this.update(cx, |shell, cx| {
                    shell.sidebar_notice = Some(format!("{err}").into());
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    pub(crate) fn open_rename_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.close_chat_menu(cx);
        let current = self
            .state
            .read(cx)
            .chats
            .iter()
            .find(|c| c.id == chat_id)
            .and_then(|c| c.title.clone())
            .unwrap_or_default();
        let input = cx.new(|cx| {
            ComposerInput::new("Session title", cx).with_accessibility_role(gpui::Role::TextInput)
        });
        input.update(cx, |input, cx| input.set_text(current, cx));
        let events = cx.subscribe(&input, |this: &mut Shell, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.submit_rename_chat(cx);
            }
        });
        self.rename_dialog = Some(RenameChatDialog {
            chat_id,
            input,
            focus_pending: true,
            _events: events,
        });
        cx.notify();
    }

    fn submit_rename_chat(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.rename_dialog.take() else {
            return;
        };
        let title = dialog.input.read(cx).text().trim().to_string();
        if !title.is_empty() {
            self.persist_chat_title(dialog.chat_id, title, cx);
        }
        cx.notify();
    }

    /// Rename through the single durable `renameChat` mutation while updating
    /// the shared chat row optimistically. Sidebar, full-chat titlebar, Overview,
    /// and every other title consumer repaint from that same row immediately.
    fn persist_chat_title(&mut self, chat_id: String, title: String, cx: &mut Context<Self>) {
        let previous = self
            .state
            .update(cx, |state, cx| {
                let previous = state.replace_chat_title(&chat_id, Some(title.clone()));
                cx.notify();
                previous
            })
            .flatten();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.state.update(cx, |state, cx| {
                state.replace_chat_title(&chat_id, previous);
                cx.notify();
            });
            self.sidebar_notice = Some("Engine not connected".into());
            return;
        };
        self.mutate_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::MUTATE,
                    serde_json::json!({ "op": "renameChat", "chatId": chat_id, "title": title }),
                )
                .await;
            if let Err(err) = result {
                this.update(cx, |shell, cx| {
                    // Do not roll a newer local/remote rename backward.
                    shell.state.update(cx, |state, cx| {
                        let still_optimistic = state
                            .chats
                            .iter()
                            .find(|chat| chat.id == chat_id)
                            .and_then(|chat| chat.title.as_deref())
                            == Some(title.as_str());
                        if still_optimistic {
                            state.replace_chat_title(&chat_id, previous);
                            cx.notify();
                        }
                    });
                    shell.sidebar_notice = Some(format!("Couldn’t rename chat: {err}").into());
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    pub(crate) fn archive_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.set_chat_archived(chat_id, true, cx);
    }

    /// Catch an imported chat up on new messages its source session
    /// accumulated since the last import/sync (`SyncExternalSession`).
    /// Only meaningful for a chat that came from the external-session import
    /// flow — for any other chat the RPC just fails server-side (no import
    /// cursor recorded), which we surface as a plain notice rather than
    /// trying to predict client-side which chats qualify.
    fn sync_external_session(&mut self, chat_id: String, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.sidebar_notice = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        self.sidebar_notice = Some("Syncing…".into());
        cx.notify();
        self.mutate_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::SYNC_EXTERNAL_SESSION,
                    serde_json::json!({ "chatId": chat_id }),
                )
                .await;
            this.update(cx, |shell, cx| {
                shell.sidebar_notice = Some(match result {
                    Ok(value) => {
                        let new_count = value
                            .get("newMessageCount")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                        if new_count == 0 {
                            "No new messages".into()
                        } else if new_count == 1 {
                            "Synced — 1 new message".into()
                        } else {
                            format!("Synced — {new_count} new messages").into()
                        }
                    }
                    Err(err) => format!("Sync failed: {err}").into(),
                });
                cx.notify();
            })
            .ok();
        }));
    }

    /// One-time migration: import every Claude Code session `session_canvas`
    /// (the `agent-mode-tools` stopgap tool this overview effort replaces)
    /// still has on disk, carrying over its archive state so already-dead
    /// sessions don't flood the new overview as active chats
    /// (`BulkImportSessionCanvasSessions`). Streamed — this can process
    /// hundreds of files — progress rides `sidebar_notice` rather than a
    /// dedicated progress surface, matching `sync_external_session`'s
    /// transient-feedback convention.
    pub(crate) fn bulk_import_session_canvas_sessions(&mut self, cx: &mut Context<Self>) {
        if self.bulk_import_task.is_some() {
            return; // one run at a time
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.sidebar_notice = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        self.sidebar_notice = Some("Importing session_canvas sessions…".into());
        cx.notify();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let stream = Tokio::spawn(cx, async move {
            let mut items = engine
                .client()
                .subscribe(
                    methods::BULK_IMPORT_SESSION_CANVAS_SESSIONS,
                    serde_json::json!({}),
                )
                .await
                .map_err(|error| error.to_string())?;
            while let Some(item) = items.recv().await {
                let _ = tx.send(item);
            }
            Ok::<(), String>(())
        });
        self.bulk_import_task = Some(cx.spawn(async move |this, cx| {
            let _stream = stream; // keep the subscribing task alive until the loop below ends
            loop {
                let Some(item) = rx.recv().await else {
                    this.update(cx, |shell, cx| {
                        shell.bulk_import_task = None;
                        // A stream that ends without a summary item (dropped
                        // connection, engine restart mid-run) is a failure —
                        // idempotent, so just say so; re-running picks up
                        // wherever it left off.
                        shell.sidebar_notice =
                            Some("Bulk import stream ended before finishing.".into());
                        cx.notify();
                    })
                    .ok();
                    return;
                };
                let is_summary =
                    item.get("kind").and_then(serde_json::Value::as_str) == Some("summary");
                let ended = this
                    .update(cx, |shell, cx| {
                        match item.get("kind").and_then(serde_json::Value::as_str) {
                            Some("item") => {
                                let index = item
                                    .get("index")
                                    .and_then(serde_json::Value::as_u64)
                                    .unwrap_or(0)
                                    + 1;
                                let total = item
                                    .get("total")
                                    .and_then(serde_json::Value::as_u64)
                                    .unwrap_or(0);
                                shell.sidebar_notice =
                                    Some(format!("Importing {index} of {total}…").into());
                            }
                            Some("summary") => {
                                let get_u64 = |k: &str| {
                                    item.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0)
                                };
                                let imported = get_u64("imported");
                                let archived = get_u64("archived");
                                let failed = get_u64("failed");
                                shell.sidebar_notice = Some(
                                    format!(
                                        "Imported {imported} ({archived} archived, {failed} failed)"
                                    )
                                    .into(),
                                );
                                shell.bulk_import_task = None;
                            }
                            _ => {}
                        }
                        cx.notify();
                    })
                    .is_err();
                if ended || is_summary {
                    return;
                }
            }
        }));
    }

    fn reconcile_sidebar_pins(&mut self, cx: &mut Context<Self>) {
        self.discard_stale_sidebar_pin_writes(cx);
        if !self.sidebar_shows_overview() {
            self.migrate_sidebar_sections(cx);
        }
        let Some(profile_key) = self.active_sidebar_pin_profile_key(cx) else {
            return;
        };
        let state = self.state.read(cx);
        if state.workspace_scope == Some(WorkspaceScope::Local) {
            self.reconcile_local_pin_handoffs(&profile_key, cx);
            let state = self.state.read(cx);
            if !state.chats_synced {
                return;
            }
            let mut known: std::collections::HashSet<_> =
                state.chats.iter().map(|chat| chat.id.clone()).collect();
            self.unobserved_local_handoff_pins
                .retain(|id| !known.contains(id));
            known.extend(self.unobserved_local_handoff_pins.iter().cloned());
            let changed = self
                .settings
                .sidebar_pinned_session_ids_by_profile
                .get_mut(&profile_key)
                .is_some_and(|pins| spaces::retain_known_pins(pins, &known));
            if changed {
                self.schedule_save(cx);
            }
        }
        // Remote pins come exclusively from per-pin registry records.
    }

    fn active_sidebar_pin_profile_key(&self, cx: &App) -> Option<String> {
        let state = self.state.read(cx);
        sidebar_pin_profile_key(
            state.workspace_scope,
            state.auth.as_ref(),
            self.boot.org_id.as_deref(),
        )
    }

    fn active_sidebar_pins(&self, cx: &App) -> Vec<String> {
        let pins = self.raw_sidebar_pins(cx);
        #[cfg(test)]
        if self.legacy_sessions_for_test {
            let sections = self.active_sidebar_sections(cx);
            return pins
                .into_iter()
                .filter(|id| !sections.iter().any(|section| section.session_ids.contains(id)))
                .collect();
        }
        pins
    }

    fn raw_sidebar_pins(&self, cx: &App) -> Vec<String> {
        if let Some(pins) = self.optimistic_sidebar_pins(cx) {
            return pins;
        }
        let state = self.state.read(cx);
        match state.workspace_scope {
            Some(WorkspaceScope::Local) => self
                .active_sidebar_pin_profile_key(cx)
                .map(|key| self.settings.sidebar_pins(&key).to_vec())
                .unwrap_or_default(),
            Some(WorkspaceScope::Synced | WorkspaceScope::Development) => {
                state.sidebar_preferences.pinned_session_ids.clone()
            }
            None => Vec::new(),
        }
    }

    fn sidebar_pins_for_profile(&self, profile_key: &str, cx: &App) -> Vec<String> {
        if self.active_sidebar_pin_profile_key(cx).as_deref() != Some(profile_key) {
            return Vec::new();
        }
        self.active_sidebar_pins(cx)
    }

    fn validate_sidebar_pin_change(
        &mut self,
        profile_key: &str,
        pins: &[String],
        cx: &mut Context<Self>,
    ) -> bool {
        if self.active_sidebar_pin_profile_key(cx).as_deref() != Some(profile_key) {
            return false;
        }
        let state = self.state.read(cx);
        let remote = matches!(
            state.workspace_scope,
            Some(WorkspaceScope::Synced | WorkspaceScope::Development)
        );
        let result = if remote && !state.sidebar_preferences.can_edit() {
            Err("Pins are still syncing")
        } else {
            let current = self.active_sidebar_pins(cx);
            mast_proto::validate_sidebar_pin_update(&current, pins)
        };
        if let Err(message) = result {
            self.sidebar_notice = Some(message.into());
            cx.notify();
            return false;
        }
        true
    }

    fn apply_sidebar_pin_change(
        &mut self,
        profile_key: String,
        change: mast_proto::SidebarPinChange,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut pinned_session_ids = self.raw_sidebar_pins(cx);
        change.project(&mut pinned_session_ids);
        if !self.validate_sidebar_pin_change(&profile_key, &pinned_session_ids, cx)
            || self.raw_sidebar_pins(cx) == pinned_session_ids
        {
            return false;
        }
        match self.state.read(cx).workspace_scope {
            Some(WorkspaceScope::Local) => {
                let save_pin_now = self.note_local_pin_handoff_edit(change.session_id());
                if pinned_session_ids.is_empty() {
                    self.settings
                        .sidebar_pinned_session_ids_by_profile
                        .remove(&profile_key);
                } else {
                    self.settings
                        .sidebar_pinned_session_ids_by_profile
                        .insert(profile_key, pinned_session_ids);
                }
                self.schedule_save(cx);
                if save_pin_now {
                    settings::flush(cx);
                }
            }
            Some(WorkspaceScope::Synced | WorkspaceScope::Development) => {
                return self.queue_sidebar_pin_write(profile_key, change, cx);
            }
            None => return false,
        }
        true
    }

    pub(crate) fn set_chat_pinned(
        &mut self,
        chat_id: String,
        pinned: bool,
        cx: &mut Context<Self>,
    ) {
        // A native scheduled run pins its task, so every menu and shortcut that
        // pins a chat keeps those runs out of Pinned.
        if let Some(task) = self.scheduled_task_of_chat(&chat_id, cx) {
            self.set_scheduled_task_pinned(&task, pinned, cx);
            return;
        }
        self.close_chat_menu(cx);
        self.cancel_pinned_session_drag(cx);
        let Some(profile_key) = self.active_sidebar_pin_profile_key(cx) else {
            return;
        };
        if !self
            .state
            .read(cx)
            .chats
            .iter()
            .any(|chat| chat.id == chat_id)
        {
            return;
        }
        let pins = self.active_sidebar_pins(cx);
        if pins.contains(&chat_id) == pinned {
            return;
        }
        #[cfg(test)]
        if self.legacy_sessions_for_test && pinned && self.raw_sidebar_pins(cx).contains(&chat_id) {
            self.assign_sidebar_section(&chat_id, None, cx);
            cx.notify();
            return;
        }
        let change = if pinned {
            mast_proto::SidebarPinChange::Pin {
                session_id: chat_id.clone(),
                after: pins.last().cloned(),
                before: None,
            }
        } else {
            mast_proto::SidebarPinChange::Unpin {
                session_id: chat_id.clone(),
            }
        };
        if self.apply_sidebar_pin_change(profile_key, change, cx)
            && !self.sidebar_shows_overview()
            && pinned
            && self.state.read(cx).workspace_scope == Some(WorkspaceScope::Local)
        {
            self.assign_sidebar_section(&chat_id, None, cx);
        }
        cx.notify();
    }

    /// The Archive session shortcut. With no chat open, or with an already
    /// archived one, it does nothing — the shortcut archives, it never
    /// unarchives.
    fn archive_selected_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self
            .state
            .read(cx)
            .archivable_selected_chat()
            .map(str::to_string)
        else {
            return;
        };
        self.archive_chat(chat_id, cx);
    }

    pub(super) fn set_chat_archived(
        &mut self,
        chat_id: String,
        archived: bool,
        cx: &mut Context<Self>,
    ) {
        self.close_chat_menu(cx);
        self.mutate(
            serde_json::json!({ "op": "setChatArchived", "chatId": chat_id, "archived": archived }),
            cx,
        );
        cx.notify();
    }

    /// Open the chat at this keyboard slot in sidebar order.
    fn jump_to_session(&mut self, slot: usize, cx: &mut Context<Self>) {
        let Some(chat_id) = self.sidebar_chat_navigation_order(cx).into_iter().nth(slot) else {
            return;
        };
        self.open_chat(chat_id, cx);
    }

    /// Whether an overlay that owns the keyboard is up — the add-space
    /// palette or a composer picker popover (model selector, traits, repo,
    /// branch…). Session-nav shortcuts (cycle/jump/archive) go quiet
    /// underneath one: gpui runs a matched binding before any `on_key_down`,
    /// so an unguarded jump would switch sessions UNDER the open popover,
    /// stranding it over a session the user never picked.
    pub(super) fn overlay_owns_keyboard(&self, cx: &App) -> bool {
        self.command_palette.is_some()
            || self.workspace_search.is_some()
            || self.section_dialog.is_some()
            || self.section_menu.is_some()
            || self.group_menu.is_some()
            || self.space_menu.is_open()
            || self.running.open
            || self.add_space.is_some()
            || self.work_outline_modal_open()
            || self.work_outline_menu.is_open()
            || self.composer.read(cx).pickers().read(cx).is_open()
    }

    /// Track held modifiers for sidebar jump hints and the queue's submit hint.
    /// Only a visibility change repaints; modifier traffic is otherwise constant.
    fn on_modifiers_changed(&mut self, event: &ModifiersChangedEvent, cx: &mut Context<Self>) {
        self.update_jump_hints(&event.modifiers, cx);
    }

    fn update_jump_hints(&mut self, mods: &gpui::Modifiers, cx: &mut Context<Self>) {
        let primary = if cfg!(target_os = "macos") {
            mods.platform
        } else {
            mods.control
        };
        // No hints while an overlay owns the keyboard — the jumps they
        // advertise are suppressed there.
        let visible = matches!(self.route, Route::Chat)
            && !self.overlay_owns_keyboard(cx)
            && jump_hints_visible(&self.settings.keymap, primary, mods.alt, mods.shift);
        self.set_jump_hints(visible, cx);
        let queue_shortcut_revealed = matches!(self.route, Route::Chat)
            && !self.overlay_owns_keyboard(cx)
            && modifier_send_hint_visible(primary, mods.alt, mods.shift);
        self.composer.update(cx, |composer, cx| {
            composer.set_queue_shortcut_revealed(queue_shortcut_revealed, cx)
        });
    }

    pub(super) fn set_jump_hints(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.jump_hints != visible {
            self.jump_hints = visible;
            cx.notify();
        }
    }

    /// Whether `chat_id` is the chat a standing role (a project's Manager)
    /// currently points at, in any loaded Space.
    fn holds_standing_role(&self, chat_id: &str, cx: &Context<Self>) -> bool {
        let state = self.state.read(cx);
        state.spaces.iter().any(|space| {
            state
                .work_outline(&space.id)
                .snapshot()
                .is_some_and(|snapshot| {
                    snapshot
                        .standing_roles
                        .iter()
                        .any(|role| role.current_chat_id.as_deref() == Some(chat_id))
                })
        })
    }

    fn delete_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.delete_confirm = None;
        if self.holds_standing_role(&chat_id, cx) {
            self.set_sidebar_error("A project's Manager chat can't be deleted");
            cx.notify();
            return;
        }
        self.drop_side_chats_of(&chat_id, cx);
        if let Some(tabs) = self.right_tabs.get(&chat_id) {
            for surface in tabs {
                if let RightSurface::Browser(id) = surface {
                    if let Some(browser) = self.browsers.remove(id) {
                        browser.update(cx, |browser, cx| browser.close(cx));
                    }
                    self.browser_subs.remove(id);
                }
            }
            let artifacts: Vec<u64> = tabs
                .iter()
                .filter_map(|surface| match surface {
                    RightSurface::Artifact(id) => Some(*id),
                    _ => None,
                })
                .collect();
            let work_items: Vec<u64> = tabs
                .iter()
                .filter_map(|surface| match surface {
                    RightSurface::WorkItem(id) => Some(*id),
                    _ => None,
                })
                .collect();
            for id in artifacts {
                self.close_artifact_tab(id, cx);
            }
            for id in work_items {
                self.work_item_tabs.remove(&id);
            }
        }
        if self.state.read(cx).selected_chat.as_deref() == Some(chat_id.as_str()) {
            self.state.update(cx, |s, cx| s.select_chat(None, cx));
        }
        self.composer
            .update(cx, |composer, cx| composer.purge_chat(&chat_id, cx));
        self.mutate(
            serde_json::json!({ "op": "deleteChat", "chatId": chat_id }),
            cx,
        );
        cx.notify();
    }













    // ---- org gate ----





    // ---- render pieces ----































    /// Settings-mode sidebar (zeron settings-sidebar.tsx): window-control
    /// strip, "Settings" heading, icon section rows styled like session rows,
    /// and a Back row pinned to the bottom.
    fn render_settings_nav(
        &mut self,
        section: SettingsSection,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let section_icon = |item: SettingsSection| match item {
            SettingsSection::General => icons::SETTINGS_MINIMALISTIC,
            SettingsSection::TokenUsage => icons::TOKEN_USAGE,
            SettingsSection::Devices => icons::MONITOR,
            SettingsSection::Harnesses => icons::WIDGET,
            SettingsSection::Agents => icons::KEY_MINIMALISTIC,
            SettingsSection::Appearance => icons::TUNING,
            SettingsSection::Developer => icons::TUNING,
            SettingsSection::Files => icons::FOLDER,
            SettingsSection::Notifications => icons::BELL,
            SettingsSection::Linear => icons::CHECKLIST,
            SettingsSection::Shortcuts => icons::KEYBOARD,
            SettingsSection::Appshots => icons::MONITOR,
            SettingsSection::Archived => icons::ARCHIVE_MINIMALISTIC,
            SettingsSection::WorkflowPack => icons::DOCUMENT_ADD,
        };
        // Match the user's dragged sidebar width — the pane container clips to
        // it, so a hardcoded default here left hover washes stopping short of
        // the sidebar's right edge (user-reported). Device identity lives on
        // the Accounts page now — the one surface where the device matters.
        // Settings navigation is not the Overview rail: it covers the rail
        // tone with the page background and keeps the 1 px seam (D-61).
        div()
            .w(px(self.sidebar_shown_width()))
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.page_bg())
            .border_r_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .px(px(Theme::SPACE_SM))
                    .flex()
                    .flex_col()
                    .child(crate::components::shell_parts::settings_sidebar_heading(
                        theme,
                    ))
                    .child(
                        div().flex().flex_col().gap(px(2.0)).children(
                            SettingsSection::ALL
                                .into_iter()
                                .filter(|item| {
                                    *item != SettingsSection::Appshots
                                        || crate::appshots::is_desktop()
                                })
                                .map(|item| {
                                    let selected = item == section;
                                    crate::components::shell_parts::settings_sidebar_row(
                                        theme,
                                        SharedString::from(format!(
                                            "settings-nav-{}",
                                            item.label()
                                        )),
                                        selected,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_settings(item, cx)
                                    }))
                                    .child(
                                        icon(section_icon(item))
                                            .size(px(16.0))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(SharedString::from(item.label()))
                                }),
                        ),
                    ),
            )
            // Back pinned to the bottom (zeron settings-sidebar.tsx).
            .child(
                div().px(px(Theme::SPACE_SM)).pb(px(12.0)).child(
                    crate::components::shell_parts::settings_sidebar_back(theme)
                        .on_click(cx.listener(|this, _, _, cx| this.close_settings(cx)))
                        .child(
                            // AltArrowLeft chevron (zeron settings-sidebar.tsx),
                            // not the straight history arrow.
                            icon(icons::ALT_ARROW_LEFT)
                                .size(px(16.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Back")),
                ),
            )
            .into_any_element()
    }



    /// Chat-mode sidebar (spaces overhaul): window-control strip, the Spaces
    /// section (folder + device rows, add-space), the global Active sessions
    /// list, the notice strip, and the UserMenu (§1.6).
    /// The global connection line. `None` while healthy (`Connected`) or on
    /// local profiles (`Disabled`) — and the engine's degrade grace means it
    /// only exists during REAL outages, never join/wake blips. No surface,
    /// no border (v0.2.12 feedback): a bare spinner + faint caption while
    /// reconnecting; an amber dot only when the OS says offline. The
    /// transport error belongs in logs, not the sidebar.
    fn render_connection_pill(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        use mast_proto::ConnectivityState as S;
        let conn = self.state.read(cx).connectivity.clone();
        let (label, glyph): (SharedString, AnyElement) = match conn.state {
            S::Disabled | S::Connected => return None,
            S::Offline => (
                "Offline — sends are saved".into(),
                crate::components::shell_parts::offline_indicator(theme),
            ),
            S::Reconnecting => (
                "Reconnecting…".into(),
                loaders::mini_mono_spinner(
                    "connection-spinner",
                    2.0,
                    theme.text_muted,
                    self.sidebar_pane.entity_id(),
                    cx,
                )
                .into_any_element(),
            ),
        };
        Some(crate::components::shell_parts::connection_line(
            theme, label, glyph,
        ))
    }

    /// Build the Sessions surface only when it is mounted. Overview changes
    /// frequently; preparing hidden session rows and archived chats here would
    /// clone every chat and advance list animations on each of those frames.
    fn render_session_sidebar_lists(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Keyed rows: (stable key, estimated height, element) — the key + height
        // list drives the §1.6 resort FLIP diff below (attention-bucket
        // promotions glide; cleared rows just go).
        let session_rows = self.render_active_rows(theme, cx);
        let moving_row = session_rows
            .moving_row
            .map(|(row, height)| self.render_moving_sidebar_session(row, height, theme));
        let pinned_count = session_rows.pinned_count;
        let custom_count = session_rows.custom_count;
        let regular_start = pinned_count + custom_count;
        let keyed = session_rows.rows;
        let regular_count = session_rows.regular_count;
        let ungrouped = self.settings.sidebar_organization == SidebarOrganization::InOneList;
        let regular_body_height = spaces::SIDEBAR_DISCLOSURE_BODY_INSET
            + keyed
                .iter()
                .skip(regular_start)
                .map(|(_, height, _)| height)
                .sum::<f32>()
            + SIDEBAR_LIST_GAP * keyed.len().saturating_sub(regular_start + 1) as f32;
        let regular_body_height =
            if keyed.len() == regular_start && self.sidebar_session_transfer.is_some() {
                spaces::SIDEBAR_DISCLOSURE_BODY_INSET
                    + 48.0
                    + self.sidebar_transfer_extra_gap("regular")
            } else {
                regular_body_height
            };
        let pinned_body_height = spaces::SIDEBAR_DISCLOSURE_BODY_INSET
            + self.sidebar_transfer_extra_gap("pinned")
            + keyed
                .iter()
                .take(pinned_count)
                .map(|(_, height, _)| height)
                .sum::<f32>()
            + SIDEBAR_LIST_GAP * pinned_count.saturating_sub(1) as f32;

        // Resort glide (§1.6 View Transitions parity): when the ORDER of a live
        // list changes (new activity resort, grouping flip), surviving rows
        // glide from their old y to the new one — layout is already at the new
        // position; the offset is a paint-only relative inset animated to 0
        // over 260ms cubic-bezier(0.22,1,0.36,1). New rows fade in; removals
        // just go (matching the original). First fill and chat switches (which
        // don't reorder) never animate.
        let mut order: Vec<(String, f32)> = Vec::with_capacity(keyed.len() + 2);
        let show_pinned_section = pinned_count > 0 || self.sidebar_session_transfer.is_some();
        if show_pinned_section {
            order.push((
                "sidebar-pinned-header".to_string(),
                spaces::SIDEBAR_DISCLOSURE_HEADER_HEIGHT
                    + if self.pinned_open {
                        spaces::SIDEBAR_DISCLOSURE_BODY_INSET - SIDEBAR_LIST_GAP
                    } else {
                        0.0
                    },
            ));
        }
        for (ix, (key, height, _)) in keyed.iter().enumerate() {
            if ungrouped && ix == regular_start {
                order.push((
                    "sidebar-sessions-header".into(),
                    spaces::SIDEBAR_DISCLOSURE_HEADER_HEIGHT
                        + if show_pinned_section || custom_count > 0 {
                            12.0
                        } else {
                            0.0
                        }
                        + if self.sessions_open {
                            spaces::SIDEBAR_DISCLOSURE_BODY_INSET - SIDEBAR_LIST_GAP
                        } else {
                            0.0
                        },
                ));
            }
            if ungrouped && ix >= regular_start && !self.sessions_open {
                continue;
            }
            if ix < pinned_count && !self.pinned_open {
                continue;
            }
            order.push((key.clone(), *height));
        }
        if self.pinned_session_drag.is_none()
            && self.sidebar_session_transfer.is_none()
            && self.sidebar_prev_order != order
        {
            let key_order_changed = sidebar_key_order_changed(&self.sidebar_prev_order, &order);
            if !self.sidebar_prev_order.is_empty() {
                // A disclosure already animates its own body height. Applying
                // FLIP offsets when only keyed heights change double-counts
                // that movement, leaving gaps and momentary overlaps between
                // the first group, following groups, and Archived.
                let offsets = if key_order_changed {
                    resort_offsets(&self.sidebar_prev_order, &order, SIDEBAR_LIST_GAP)
                } else {
                    std::collections::HashMap::new()
                };
                let prev_keys: std::collections::HashSet<&str> = self
                    .sidebar_prev_order
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect();
                let new_keys: std::collections::HashSet<String> = order
                    .iter()
                    .filter(|(k, _)| !prev_keys.contains(k.as_str()))
                    .map(|(k, _)| k.clone())
                    .collect();
                if key_order_changed && (!offsets.is_empty() || !new_keys.is_empty()) {
                    self.resort_epoch += 1;
                    self.sidebar_resort = offsets;
                    self.sidebar_new_keys = new_keys;
                }
            }
            self.sidebar_prev_order = order;
        }
        let epoch = self.resort_epoch;
        let pinned_drag = self
            .pinned_session_drag
            .as_ref()
            .filter(|_| {
                self.sidebar_session_transfer
                    .as_ref()
                    .is_none_or(|drag| drag.preview.as_ref().is_none_or(|gap| gap.pinned))
            })
            .map(|drag| (drag.from, drag.over, drag.prev_over, drag.epoch));
        let list_items: Vec<AnyElement> = keyed
            .into_iter()
            .enumerate()
            .map(|(ix, (key, _, element))| {
                if ix < pinned_count
                    && let Some((from, over, prev_over, drag_epoch)) = pinned_drag
                {
                    // Its actual row is drawn once in the sidebar's movement layer.
                    if ix == from {
                        return element;
                    }
                    let start = crate::terminal::panel::slide_offset(ix, from, prev_over)
                        * (self
                            .sidebar_pinned_heights
                            .get(from)
                            .copied()
                            .unwrap_or(61.0)
                            + SIDEBAR_LIST_GAP);
                    let target = crate::terminal::panel::slide_offset(ix, from, over)
                        * (self
                            .sidebar_pinned_heights
                            .get(from)
                            .copied()
                            .unwrap_or(61.0)
                            + SIDEBAR_LIST_GAP);
                    if self.reduced_motion {
                        return div()
                            .relative()
                            .top(px(target))
                            .child(element)
                            .into_any_element();
                    }
                    return div()
                        .child(element)
                        .with_animation(
                            (
                                "pinned-session-slide",
                                (ix as u64) | ((drag_epoch as u64) << 32),
                            ),
                            TAB_SLIDE.animation(),
                            move |el, t| el.relative().top(px(motion::lerp(start, target, t))),
                        )
                        .into_any_element();
                }
                if self.sidebar_session_transfer.is_some() {
                    return element;
                }
                if let Some(dy) = self.sidebar_resort.get(&key).copied() {
                    let id = SharedString::from(format!("resort-{epoch}-{key}"));
                    div()
                        .child(element)
                        .with_animation(id, RESORT.animation(), move |el, t| {
                            el.relative().top(px(dy * (1.0 - t)))
                        })
                        .into_any_element()
                } else if self.sidebar_new_keys.contains(&key) {
                    let id = SharedString::from(format!("row-in-{epoch}-{key}"));
                    motion::fade_quick(id, div().child(element)).into_any_element()
                } else {
                    element
                }
            })
            .collect();

        // t3code's archived accordion, below the active list.
        let scheduled_section = self.render_scheduled_section(theme, cx);
        let archived_section = self.render_archived_section(theme, cx);
        let active_list = if !list_items.is_empty() {
            let mut pinned_items = list_items;
            let mut custom_items = pinned_items.split_off(pinned_count);
            let regular_items = custom_items.split_off(custom_count);
            let regular_empty = regular_items.is_empty();
            let pinned_group = show_pinned_section
                .then(|| self.render_pinned_section(pinned_items, pinned_body_height, theme, cx));
            div()
                .id("sidebar-active-sessions")
                .flex()
                .flex_col()
                .gap(px(SIDEBAR_LIST_GAP))
                .pb(px(Theme::SPACE_SM))
                .when_some(pinned_group, |el, group| el.child(group))
                .children(custom_items)
                .when(
                    !regular_items.is_empty() || self.sidebar_session_transfer.is_some(),
                    |el| {
                        el.child(
                            self.render_sessions_section(
                                div()
                                    .id("sidebar-regular-sessions")
                                    .debug_selector(|| "sidebar-regular-sessions".into())
                                    .on_drag_move::<SidebarSessionDrag>(cx.listener(
                                        move |this,
                                              event: &gpui::DragMoveEvent<SidebarSessionDrag>,
                                              _,
                                              _| {
                                            if regular_empty
                                                && event.bounds.contains(&event.event.position)
                                            {
                                                let top = f32::from(
                                                    event.bounds.top()
                                                        - this.sidebar_scroll.bounds().top()
                                                        - this.sidebar_scroll.offset().y,
                                                );
                                                if let Some(drag) =
                                                    this.sidebar_session_transfer.as_mut()
                                                {
                                                    drag.preview = Some(SidebarSessionGap {
                                                        group: "regular".into(),
                                                        index: 0,
                                                        pinned: false,
                                                        top,
                                                    });
                                                }
                                                return;
                                            }
                                            if event.bounds.contains(&event.event.position)
                                                && let Some(drag) =
                                                    this.sidebar_session_transfer.as_mut()
                                                && drag
                                                    .preview
                                                    .as_ref()
                                                    .is_some_and(|gap| gap.pinned)
                                            {
                                                drag.preview = None;
                                            }
                                        },
                                    ))
                                    .on_drop::<SidebarSessionDrag>(cx.listener(
                                        |this, payload, _, cx| {
                                            this.finish_sidebar_session_transfer(
                                                payload,
                                                SidebarSessionDrop::Regular,
                                                cx,
                                            );
                                        },
                                    ))
                                    .flex()
                                    .flex_col()
                                    .gap(px(SIDEBAR_LIST_GAP))
                                    .when(regular_items.is_empty(), |el| {
                                        el.h(px(48.0 + self.sidebar_transfer_extra_gap("regular")))
                                            .justify_center()
                                            .px(px(10.0))
                                            .text_color(theme.text_muted)
                                            .text_size(crate::typography::ui_rems(12.0))
                                            .child("Drop here to unpin")
                                    })
                                    .children(regular_items)
                                    .into_any_element(),
                                regular_body_height,
                                regular_count,
                                show_pinned_section || custom_count > 0,
                                theme,
                                cx,
                            ),
                        )
                    },
                )
                .into_any_element()
        } else {
            div()
                .px(px(Theme::SPACE_SM))
                .pb(px(Theme::SPACE_SM))
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text_faint)
                .child("No sessions yet")
                .into_any_element()
        };

        // The (filtered) Sessions list scrolls inside an EdgeFade scope —
        // a true per-glyph gradient at active overflow edges. Glass-safe
        // (no painted overlay can fade content over see-through blur) and
        // equivalent on opaque themes: alpha→0 reveals the surface tone
        // underneath, same as the gradient overlays it replaced. Overflow
        // is read at PAINT time via the scroll handle — render-time gating
        // rode the previous frame's offset, so the last frame of a content
        // shrink (row archived while scrolled) left a phantom fade stuck
        // over an unscrollable list (user report).
        crate::edge_fade::edge_faded(
            SIDEBAR_GLASS_FADE_BAND,
            true,
            true,
            div()
                .relative()
                .debug_selector(|| "sidebar-session-lists".into())
                .min_h_0()
                .flex_1()
                .child(
                    div()
                        .id("sidebar-lists")
                        .relative()
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.sidebar_scroll)
                        .on_drag_move::<SidebarSessionDrag>(cx.listener(
                            move |this, event: &gpui::DragMoveEvent<SidebarSessionDrag>, _, cx| {
                                if let Some(transfer) = this.sidebar_session_transfer.as_mut() {
                                    transfer.viewport = Some(event.bounds);
                                }
                                if !event.bounds.contains(&event.event.position) {
                                    if let Some(transfer) = this.sidebar_session_transfer.as_mut() {
                                        transfer.preview = None;
                                    }
                                    return;
                                }
                                let payload = event.drag(cx).clone();
                                this.track_pinned_session_drag_pointer(
                                    payload,
                                    f32::from(event.event.position.y),
                                    f32::from(event.bounds.top()),
                                    f32::from(event.bounds.bottom()),
                                    cx,
                                );
                            },
                        ))
                        // Empty space and Archived are not transfer targets.
                        .on_drop::<SidebarSessionDrag>(cx.listener(
                            |this, _: &SidebarSessionDrag, _, cx| {
                                this.cancel_sidebar_session_transfer(cx);
                            },
                        ))
                        .px(px(Theme::SPACE_SM))
                        .flex()
                        .flex_col()
                        // No "Sessions" header (user request) — the list
                        // is the whole column; a little air stands in.
                        .pt(px(SIDEBAR_LIST_PAD_TOP))
                        .child(active_list)
                        .children(scheduled_section)
                        .children(archived_section)
                        .children(moving_row),
                ),
        )
        .fade_overflow_y(&self.sidebar_scroll)
        .into_any_element()
    }


    /// Update strip: shown above the user menu whenever the engine's
    /// UpdateStatus stream reports a newer release. On a macOS bundle install
    /// it drives the whole flow — click to download, then click to restart into
    /// the staged bundle. Elsewhere (managed/source installs) it is advisory
    /// (`zeron update`); click dismisses it for that version.
    fn render_update_strip(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let status = self.state.read(cx).update.clone()?;
        if !status.update_available {
            return None;
        }
        let latest = status.latest_version.clone()?;
        if self.update_dismissed.as_deref() == Some(latest.as_str()) {
            return None;
        }
        let desktop_update = self.install.supports_desktop_update();

        let (label, clickable): (SharedString, bool) = if desktop_update {
            match &self.update_flow {
                UpdateFlow::Idle => (format!("Update available — v{latest}").into(), true),
                UpdateFlow::Downloading => (format!("Downloading v{latest}…").into(), false),
                UpdateFlow::Ready(_) => ("Update ready — restart to apply".into(), true),
                UpdateFlow::Failed(message) => (format!("Update failed: {message}").into(), true),
            }
        } else {
            (
                format!("Update available — v{latest} · run `zeron update`").into(),
                true,
            )
        };
        let failed = matches!(self.update_flow, UpdateFlow::Failed(_));
        let mut strip =
            crate::components::shell_parts::update_strip(theme, label, failed, clickable);
        if clickable {
            strip =
                strip.on_click(cx.listener(move |this, _, _, cx| this.on_update_strip_click(cx)));
        }
        Some(strip.into_any_element())
    }

    /// Idle → download; Ready → swap + relaunch; Failed → retry; advisory
    /// installs → dismiss for this version.
    fn on_update_strip_click(&mut self, cx: &mut Context<Self>) {
        if !self.install.supports_desktop_update() {
            self.update_dismissed = self
                .state
                .read(cx)
                .update
                .as_ref()
                .and_then(|s| s.latest_version.clone());
            cx.notify();
            return;
        }
        match std::mem::replace(&mut self.update_flow, UpdateFlow::Idle) {
            UpdateFlow::Idle | UpdateFlow::Failed(_) => self.begin_update_download(cx),
            UpdateFlow::Downloading => self.update_flow = UpdateFlow::Downloading,
            UpdateFlow::Ready(staged) => self.apply_staged_update(staged, cx),
        }
    }

    /// Fetch the manifest and stage the new Mast desktop bundle under the data dir
    /// (tokio — reqwest); the strip flips to "restart to apply" when done.
    fn begin_update_download(&mut self, cx: &mut Context<Self>) {
        let edge_url = self.boot.edge_url.clone();
        let data_dir = self.data_dir.clone();
        let install = self.install.clone();
        self.update_flow = UpdateFlow::Downloading;
        let download = Tokio::spawn(cx, async move {
            let manifest = mast_update::fetch_latest(&edge_url).await?;
            install.stage_desktop(&edge_url, &manifest, &data_dir).await
        });
        self.update_task = Some(cx.spawn(async move |this, cx| {
            let outcome = match download.await {
                Ok(Ok(staged)) => Ok(staged),
                Ok(Err(err)) => Err(format!("{err:#}")),
                Err(join_err) => Err(join_err.to_string()),
            };
            this.update(cx, |shell, cx| {
                shell.update_flow = match outcome {
                    Ok(staged) => UpdateFlow::Ready(staged),
                    Err(message) => {
                        tracing::warn!(%message, "update download failed");
                        UpdateFlow::Failed(message.into())
                    }
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Swap the staged bundle over the installed one, arm the detached
    /// relauncher, and quit — the relauncher `open`s the new bundle once this
    /// process (and its engine lock / IPC port) is gone.
    fn apply_staged_update(&mut self, staged: PathBuf, cx: &mut Context<Self>) {
        if !self.prepare_exit(PendingExit::InstallUpdate(staged.clone()), cx) {
            return;
        }
        match self.install.apply_desktop(&staged) {
            Ok(()) => {
                crate::app_menus::quit_after_save(cx);
            }
            Err(err) => {
                tracing::error!(error = %err, "update apply failed");
                self.update_flow = UpdateFlow::Failed(format!("{err:#}").into());
                cx.notify();
            }
        }
    }









}

/// The sign-in gate's faint grid backdrop (zeron styles.css `.bg-grid`):
/// 44px hairlines at white 3.5%, with the radial mask approximated by edge
/// gradients back into the page background (gpui has no mask-image).
fn grid_backdrop(theme: &Theme) -> AnyElement {
    let line = crate::theme::hairline(0.035);
    let bg = theme.bg;
    const STEP: f32 = 44.0;
    const SPAN: f32 = 2640.0;
    let verticals = (1..(SPAN / STEP) as usize).map(|i| {
        div()
            .absolute()
            .left(px(i as f32 * STEP))
            .top_0()
            .bottom_0()
            .w(px(1.0))
            .bg(line)
    });
    let horizontals = (1..((SPAN * 0.75) / STEP) as usize).map(|i| {
        div()
            .absolute()
            .top(px(i as f32 * STEP))
            .left_0()
            .right_0()
            .h(px(1.0))
            .bg(line)
    });
    div()
        .absolute()
        .inset_0()
        .overflow_hidden()
        .children(verticals)
        .children(horizontals)
        // Mask approximation: fade the grid back into the background toward
        // the window edges (the original masks to an ellipse at 50% / 40%).
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(120.0))
                .bg(gpui::linear_gradient(
                    180.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .right_0()
                .h(px(260.0))
                .bg(gpui::linear_gradient(
                    0.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(px(200.0))
                .bg(gpui::linear_gradient(
                    90.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .w(px(200.0))
                .bg(gpui::linear_gradient(
                    270.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .into_any_element()
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        perf_counts::SHELL_RENDERS.with(|c| c.set(c.get() + 1));
        self.ensure_diagram_observer(window, cx);
        #[cfg(feature = "startup-bench")]
        let _render_span = crate::startup_measurement::MeasurementSpan::new("shell");
        let ShellFrame {
            gate,
            restart_required,
            frost,
            text,
            font,
        } = self.reconcile_frame_state(window, cx);

        let root = div()
            .id("shell-root")
            .track_focus(&self.shortcut_focus)
            .child(div().track_focus(&self.unfocused))
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .bg(frost)
            // Linux CSD: a floating window rounds its corners against the
            // desktop (the window composites with alpha — see
            // `Theme::window_background_appearance`); tiled/maximized keeps
            // square edges flush with the screen. Everything, including the
            // splash and caption chrome, clips to the curve.
            .when(Self::linux_window_floating(window), |el| {
                el.rounded(px(LINUX_WINDOW_CORNER_RADIUS)).overflow_hidden()
            })
            .text_color(text)
            .font_family(font)
            .text_size(crate::typography::ui_rems(14.0));
        let root = self.bind_shell_actions(root, cx);

        let render_gate = if restart_required {
            GatePhase::Loading
        } else {
            gate.clone()
        };
        let root = match &render_gate {
            GatePhase::Ready => {
                // Focus is a sync signal: on the rising edge of window
                // activation, nudge every open room to verify liveness — a
                // broadcast-deaf socket (accepted writes, runtime pongs,
                // nothing delivered; 2026-08-04 incident) then heals within
                // seconds of the user looking at the app rather than waiting
                // out the background probe cadence.
                let window_active = window.is_window_active();
                if window_active && !self.was_window_active {
                    self.state.update(cx, |s, cx| s.probe_sync(cx));
                }
                self.was_window_active = window_active;
                // A run finishing while you're LOOKING at the session must not
                // badge "completed" until you leave and return — mark it seen
                // live while the window is active (idempotent guard inside;
                // one extra frame settles it).
                let viewing_selected_chat = matches!(self.route, Route::Chat)
                    || (matches!(self.route, Route::Overview)
                        && self
                            .overview_page
                            .as_ref()
                            .is_some_and(|o| o.read(cx).is_chat_panel_open()));
                if window_active && viewing_selected_chat {
                    let unseen_selected = {
                        let s = self.state.read(cx);
                        s.selected_chat_row()
                            .filter(|c| c.unseen())
                            .map(|c| c.id.clone())
                    };
                    if let Some(chat_id) = unseen_selected {
                        self.state
                            .update(cx, |s, cx| s.mark_chat_seen(&chat_id, cx));
                    }
                }
                // Capture knob: `MAST_OPEN_DIALOG=model` pops the combined
                // harness/model menu (needs `window`, so it fires here rather
                // than in `on_state_changed`).
                if self.debug_dialog.as_deref() == Some("model") {
                    self.debug_dialog = None;
                    self.composer
                        .update(cx, |c, cx| c.debug_open_model_menu(window, cx));
                }
                // MessageRail width gate: hide below 48rem of main-panel width.
                let viewport = f32::from(window.viewport_size().width);
                self.viewport_height = f32::from(window.viewport_size().height);
                // Stamped for `right_target` — the expanded changes panel
                // sizes itself to the viewport.
                self.viewport_width = viewport;
                let on_chat = matches!(self.route, Route::Chat);
                self.sync_pane_dock(cx);
                // Compact (D-70): the pane is the main window and the chat
                // docks below it, so the conversation keeps the column's
                // full width rather than sharing it with the pane.
                let dock_layout = self.dock_layout(cx);
                let docked = dock_layout.is_docked();
                let right_target_width = if on_chat && !docked {
                    self.right_visible_width(cx)
                } else {
                    0.0
                };
                let panel_handoff = self.composer_dock.borrow_mut().observe_pane(
                    self.state.read(cx).selected_chat.is_some(),
                    right_target_width,
                    on_chat && !self.reduced_motion,
                    self.render_time.unwrap_or_else(std::time::Instant::now),
                );
                if panel_handoff {
                    self.motion_active.set(true);
                }
                let main_target_width = conversation_width(
                    viewport - self.files_reserved_width(cx),
                    self.sidebar_target(),
                    right_target_width,
                );
                let main_transition = self.active_tween_endpoints(self.main_takeover_tween);
                let main_content_width =
                    stable_panel_content_width(main_target_width, main_transition);
                let transcript_width = self.composer_dock.borrow_mut().transcript_width(
                    main_content_width,
                    self.state.read(cx).selected_chat.is_some(),
                    panel_handoff,
                );
                let main_width = (transcript_width - 10.0).max(0.0);
                // Clearance excludes the terminal dock: the transcript
                // viewport ends at the dock's top (see the underlay in
                // `render_main`), so only the chrome above it overlaps.
                let term_h = self.eval_tween(self.terminal_tween, self.terminal_target(cx));
                let stack_h = (self.bottom_stack.get() - term_h).max(0.0);
                let expected_has_composer = {
                    let state = self.state.read(cx);
                    (!state.spaces.is_empty() || state.no_project) && state.selected_chat.is_some()
                };
                let bottom_stack_ready = bottom_stack_measurement_matches(
                    self.bottom_stack_has_composer.get(),
                    expected_has_composer,
                );
                let on_overview = matches!(self.route, Route::Overview);
                self.transcript.update(cx, |t, cx| {
                    if on_overview {
                        // The overview's chat panel: a narrow column with the
                        // composer BELOW the transcript, not overlaying it.
                        // Its header sits above the transcript (nothing
                        // overlays the top), so no titlebar inset either.
                        t.set_rail_enabled(false, cx);
                        t.set_bottom_clearance(0.0, cx);
                        t.set_top_inset(crate::overview::CHAT_PANEL_TRANSCRIPT_TOP_INSET, cx);
                    } else if docked {
                        // The dock has its own header and no titlebar above.
                        t.set_top_inset(crate::pane_dock::DOCK_TRANSCRIPT_TOP_INSET, cx);
                        t.set_rail_enabled(false, cx);
                        if bottom_stack_ready && expected_has_composer {
                            t.set_bottom_clearance(stack_h, cx);
                        }
                    } else {
                        t.set_top_inset(
                            crate::transcript::OWN_SEND_TOP_INSET_PX
                                + CHAT_HEADER_METADATA_CLEARANCE,
                            cx,
                        );
                        t.set_rail_enabled(rail::rail_visible(main_width), cx);
                        if bottom_stack_ready && expected_has_composer {
                            t.set_bottom_clearance(stack_h, cx);
                        }
                    }
                });

                let sidebar = self.render_sidebar(cx);
                let (sidebar, sidebar_overlay) = self.place_overview_sidebar(sidebar, cx);
                let sidebar_handle = self.resize_handle(
                    "sidebar-resize",
                    PaneResizeKind::Sidebar,
                    || SidebarResize,
                    |shell, _| {
                        shell.settings.reset_rail_width();
                        shell.sidebar_edge_bounce = None;
                    },
                    cx,
                );
                let main = self.render_main(window, main_content_width, transcript_width, cx);
                // The Changes pane is chat-scoped chrome: the Settings route
                // never renders it (zeron __root.tsx `!isSettings && activeChat`
                // around the diff column) — the per-session open flags stay
                // intact for the return trip.
                let right_open = on_chat && self.right_pane_open(cx);
                // Takeover mode derives its width from the viewport, so a
                // manual drag handle would fight the expanded target.
                let right_handle = (right_open
                    && !panel_handoff
                    && !self.pane_takeover(cx)
                    && !self.tween_active(self.right_tween))
                .then(|| {
                    self.resize_handle(
                        "right-pane-resize",
                        PaneResizeKind::Right,
                        || RightPaneResize,
                        |shell, _| {
                            shell.settings.right_pane_width = RIGHT_PANE_DEFAULT;
                            shell.right_edge_bounce = None;
                        },
                        cx,
                    )
                    // A forgiving transparent hit target centered on the
                    // seam; the panel's 1px border remains the visual divider.
                    .left(px(-PANE_RESIZE_HITBOX_HALF_WIDTH))
                });
                let right: AnyElement = if on_chat {
                    self.render_right_pane(window, cx)
                } else {
                    Empty.into_any_element()
                };
                let files_panel = self.render_files_panel(window, cx);
                let overlays = self.render_overlays(window.viewport_size(), window, cx);
                // Copied out (not held) — `render_title_bar` needs `cx` mutable.
                let theme = Theme::of(cx).clone();
                // No inset cards (user request): the conversation column sits
                // flush and unbordered, the transcript directly on the frost
                // glass; the changes pane is a flush left-bordered glass panel
                // (built inside `render_right_pane`).
                let main = if main_transition.is_some() {
                    div()
                        .h_full()
                        .w(px(main_content_width))
                        .flex_none()
                        .flex()
                        .child(main)
                        .into_any_element()
                } else {
                    main
                };
                let card = crate::components::shell_parts::main_panel(&theme, main);
                let status_bar = self.status_bar_model(cx).map(|bar| {
                    let account = self.render_status_bar_account(&theme, cx);
                    crate::components::dock_parts::status_bar(&theme, &bar).child(account)
                });
                let status_h = if status_bar.is_some() {
                    crate::components::dock_parts::STATUS_BAR_HEIGHT
                } else {
                    0.0
                };
                // Docked: the pane on top (its tab strip in the titlebar
                // band), the chat in a dock along the bottom. Otherwise the
                // pane keeps its column to the card's right.
                let (card, right) = if docked {
                    let column =
                        (self.viewport_height - status_h - Theme::TITLEBAR_HEIGHT).max(0.0);
                    // Header + the last few transcript lines + the composer
                    // as it is measured this frame.
                    let docked_h = crate::pane_dock::docked_height(
                        crate::transcript::USER_LINE_HEIGHT
                            * crate::ui_style::current(cx).tokens.type_scale,
                        stack_h,
                    );
                    let key: SharedString = crate::settings::display_combo(
                        self.settings.keymap.get(ShortcutId::ToggleTerminal),
                    )
                    .into();
                    let control = crate::components::dock_parts::dock_expand_control(
                        &theme,
                        "Chat",
                        key,
                        self.pane_dock.expanded(),
                    )
                    .on_click(cx.listener(|shell, _, _, cx| shell.toggle_dock_expand(cx)));
                    let title: SharedString = self
                        .state
                        .read(cx)
                        .selected_chat_row()
                        .and_then(|chat| chat.title.clone())
                        .filter(|title| !title.trim().is_empty())
                        .unwrap_or_else(|| "Chat".to_owned())
                        .into();
                    let column_el = div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .w_full()
                                .flex_none()
                                .h(px(Theme::TITLEBAR_HEIGHT + dock_layout.pane_height(column, docked_h)))
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                // Expanded: only the tab strip (in the
                                // titlebar band) is left of the pane.
                                .when(!self.pane_dock.expanded(), |el| el.child(right)),
                        )
                        .child(
                            div()
                                .id("pane-dock")
                                .debug_selector(|| "pane-dock".into())
                                .w_full()
                                .flex_none()
                                .h(px(dock_layout.dock_height(column, docked_h)))
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .child(crate::components::dock_parts::dock_header(
                                    &theme, control, title,
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .relative()
                                        .flex()
                                        .flex_row()
                                        .child(card),
                                ),
                        );
                    (column_el.into_any_element(), Empty.into_any_element())
                } else {
                    (card, right)
                };
                // The whole app page is one keyed `animate-in` entrance (zeron
                // App.tsx `<div key={phase} className="animate-in h-full">`):
                // arriving from the splash or any gate fades the page in; the
                // splash-out crossfades over it on boot.
                // The sidebar resize handle FLOATS over the sidebar/card seam
                // (zero layout width, same idiom as the changes-pane grabber)
                // so the sidebar's right gutter stays exactly as wide as its
                // left one — a 5px flex child here read as lopsided spacing.
                let sidebar_seam = div()
                    .w(px(0.0))
                    .h_full()
                    .flex_none()
                    .relative()
                    .child(sidebar_handle.left(px(-PANE_RESIZE_HITBOX_HALF_WIDTH)));
                // Keep the right resize target outside the pane's
                // overflow-hidden width container. This mirrors the sidebar
                // seam and lets the target straddle both adjacent panes.
                // Paint it after the page so page input cannot occlude the
                // inner half. A deferred draw would capture all native input.
                let right_seam: AnyElement = if let Some(handle) = right_handle {
                    div()
                        .w(px(0.0))
                        .h_full()
                        .flex_none()
                        .absolute()
                        .left_0()
                        .top_0()
                        .child(handle)
                        .into_any_element()
                } else {
                    Empty.into_any_element()
                };
                let title_bar = self.render_title_bar(window.viewport_size().height, cx);
                // Sidebar tone: a slightly lighter column behind the sidebar,
                // spanning the FULL window height (under the traffic lights,
                // through the titlebar, down to the bottom edge). Its width
                // rides the same tween as the sidebar, so the tone melts away
                // with the collapse instead of vanishing in a frame.
                let sidebar_now = self.sidebar_now();
                // Hairline on its right edge — full height like the tone,
                // so the sidebar column reads as its own surface.
                // The tone carries the window's left corners when the CSD
                // window floats — with one caveat: a corner radius is
                // clamped to the element's own size, and the COLLAPSED
                // sidebar is a ~1px border sliver (the grab affordance).
                // macOS trims that hairline with the window server's native
                // corner clip; we reproduce the same trim by insetting the
                // sliver vertically to where the curve begins, so its tips
                // never float over the transparent corner cutouts.
                let window_corner = Self::window_corner_radius(window);
                let sidebar_tone = crate::components::shell_parts::sidebar_tone(
                    &theme,
                    sidebar_now,
                    window_corner,
                );
                // The content row spans the FULL window height — the titlebar
                // overlays it (glass, no fill), so the transcript can scroll
                // under the header and fade out at its edge. Columns that
                // must NOT underlap (sidebar content, the changes panel,
                // settings) pad themselves down by the titlebar height.
                let page = div()
                    .size_full()
                    .relative()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_row()
                            .child(sidebar)
                            .when(!self.sidebar_is_overlay(), |el| el.child(sidebar_seam))
                            .child(card)
                            // The right pane is ONE container: the surface
                            // host column and the docked explorer column
                            // sit side by side under a shared titlebar
                            // strip; the resize seam straddles its left edge.
                            .child(
                                div()
                                    .h_full()
                                    .flex_none()
                                    .relative()
                                    .child(
                                        div()
                                            .h_full()
                                            .flex()
                                            .flex_row()
                                            .child(right)
                                            .child(files_panel),
                                    )
                                    .child(right_seam),
                            ),
                    )
                    .children(status_bar)
                    .children(sidebar_overlay)
                    .child(crate::components::shell_parts::titlebar_overlay(
                        &theme, title_bar,
                    ))
                    .child(self.render_titlebar_cluster(cx))
                    .children(overlays);
                root.child(sidebar_tone)
                    .child(motion::fade_in("phase-app", page))
            }
            GatePhase::Loading => root, // splash overlay covers boot
            GatePhase::OrgGate => {
                let card = self.render_org_gate(cx);
                root.child(card)
            }
            phase @ (GatePhase::Failed(_) | GatePhase::SignIn) => {
                let card = self.render_gate_card(phase, cx);
                root.child(card)
            }
        };
        let root = if restart_required {
            let restart = self.render_signed_out_restart(cx);
            root.child(restart)
        } else {
            root
        };

        // A manually-driven tween is mid-flight: keep frames coming (the same
        // scheduling `with_animation` would have requested). Hover color fades
        // ride the same clock; their once-per-frame tick lives here (this is
        // the window's root render — it runs exactly once per frame).
        if self.motion_active.get() | motion::hover_fades_active() {
            window.request_animation_frame();
        }

        // Boot splash overlay: visible → crossfades out on Ready → removed.
        let root = match self.splash {
            SplashPhase::Visible => {
                let theme = Theme::of(cx).clone();
                root.child(loaders::splash_overlay(&theme, false, cx.entity_id(), cx))
            }
            SplashPhase::FadingOut => {
                let theme = Theme::of(cx).clone();
                root.child(loaders::splash_overlay(&theme, true, cx.entity_id(), cx))
            }
            SplashPhase::Gone => root,
        };

        // Caption controls are shell-level chrome, not Ready-page content:
        // keep them above the splash and every auth/org/error gate as well as
        // the full application. Gate pages also need a drag surface because
        // they do not render the unified tabs/settings titlebar — on Linux the
        // explicit `start_window_move` strip (the control-area hit-test is
        // inert there); macOS drags gate windows natively.
        let root = if (!restart_required && matches!(gate, GatePhase::Ready))
            || cfg!(target_os = "macos")
        {
            root
        } else {
            root.child(
                self.titlebar_drag_region(
                    "gate-titlebar-drag",
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(Theme::TITLEBAR_HEIGHT)),
                    cx,
                ),
            )
        };
        let root = root
            .children(self.render_linux_caption_controls(window, cx))
            // Last so the invisible CSD resize strips sit above every other
            // element at the window edges.
            .children(Self::render_linux_resize_borders(window));
        self.render_time = None;
        root
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod exit_regressions;

/// Native browser regression fixture hooks are excluded from shipped builds.
#[cfg(feature = "browser-fixture")]
impl Shell {
    pub fn fixture_focus_mounted(&self, window: &Window, cx: &App) -> bool {
        self.shortcut_focus.contains_focused(window, cx)
    }
    pub fn fixture_active_browser(
        &self,
        cx: &App,
    ) -> Option<(u64, Entity<crate::browser::BrowserSurface>)> {
        let RightSurface::Browser(id) = self.resolved_right_active(cx) else {
            return None;
        };
        self.browsers.get(&id).cloned().map(|browser| (id, browser))
    }
    pub fn fixture_open_browser(
        &mut self,
        url: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (u64, Entity<crate::browser::BrowserSurface>) {
        self.set_surfaces_open(true, cx);
        // Hosted Macs can expose only a 1024px desktop. Use the app's
        // normal collapsed-sidebar layout to keep both conversation and
        // preview readable in that real window.
        if f32::from(window.viewport_size().width) < 1200.0 {
            self.settings.sidebar_collapsed = true;
        }
        self.add_browser_surface(url, window, cx);
        (self.browser_seq, self.browsers[&self.browser_seq].clone())
    }
    pub fn fixture_select_browser(&mut self, id: u64, cx: &mut Context<Self>) {
        self.set_right_active(RightSurface::Browser(id), cx);
    }
    pub fn fixture_close_browser(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.close_right_surface(RightSurface::Browser(id), window, cx);
    }
    pub fn fixture_browser_menu(&mut self, open: bool, cx: &mut Context<Self>) {
        if open {
            self.right_plus.open(());
            cx.notify();
        } else {
            self.close_right_plus(cx);
        }
    }
    pub fn fixture_browser_menu_mounted(&self) -> bool {
        self.right_plus.get().is_some()
    }
    pub fn fixture_expand_browser(&mut self, cx: &mut Context<Self>) {
        self.toggle_right_pane_expand(cx);
    }
    pub fn fixture_blur_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.route = Route::Settings(SettingsSection::Devices);
        window.blur();
        cx.notify();
    }
    pub fn fixture_toggle_sidebar(&mut self, right: bool, cx: &mut Context<Self>) {
        if right {
            // The fixtures drive the surface host only; the explorer stays put.
            self.set_surfaces_open(!self.right_pane_open(cx), cx);
        } else {
            self.toggle_sidebar(cx);
        }
    }
    pub fn fixture_resize_browser(&mut self, width: f32, cx: &mut Context<Self>) {
        self.settings.right_pane_width = width;
        cx.notify();
    }
}

#[cfg(test)]
mod right_tab_mouse_regressions;

#[cfg(test)]
mod popout_tests;

#[cfg(test)]
mod shortcut_focus_regressions;

#[cfg(feature = "snapshot")]
impl Shell {
    /// Skip the startup splash for deterministic offscreen fixtures.
    pub fn fixture_snapshot_ready(&mut self) {
        self.splash = SplashPhase::Gone;
    }

    /// Boot the real in-process engine behind a fixture shell. Call it only
    /// after the window has opened and drawn once: attaching fires the state
    /// observer, which cannot run while the window is still being created.
    pub(crate) fn fixture_boot_params(&self) -> (Entity<AppState>, EngineBootConfig) {
        (self.state.clone(), self.boot.clone())
    }

    /// One line of shell state for the driver's header and for diagnosing a
    /// blank tree.
    pub fn fixture_status(&self, cx: &App) -> String {
        let state = self.state.read(cx);
        format!(
            "connection={:?} chats={} selected={} splash={}",
            state.connection,
            state.chats.len(),
            state.selected_chat.as_deref().unwrap_or("-"),
            if matches!(self.splash, SplashPhase::Gone) {
                "gone"
            } else {
                "visible"
            },
        )
    }

    /// The engine is attached, the connection is up and its chats have arrived.
    pub fn fixture_engine_ready(&self, cx: &App) -> bool {
        let state = self.state.read(cx);
        state.engine().is_some()
            && matches!(state.connection, crate::state::ConnectionStatus::Ready)
            && !state.chats.is_empty()
    }

    pub fn fixture_snapshot_model_catalog(&mut self, cx: &mut Context<Self>) {
        self.composer
            .read(cx)
            .pickers()
            .clone()
            .update(cx, |pickers, cx| pickers.fixture_model_catalog(cx));
    }

    /// The `model-selector` preview: Claude's catalog with the combined
    /// harness/model menu open, and (`option`) one option's choices beside it.
    pub fn fixture_snapshot_model_selector(
        &mut self,
        option: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pickers = self.composer.read(cx).pickers().clone();
        pickers.update(cx, |pickers, cx| pickers.fixture_claude_catalog(cx));
        self.composer
            .update(cx, |composer, cx| composer.debug_open_model_menu(window, cx));
        if let Some(option) = option {
            pickers.update(cx, |pickers, cx| pickers.fixture_open_option(option, cx));
        }
    }

    pub fn fixture_snapshot_attachment(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, _| composer.fixture_attachment(bytes));
    }

    pub fn fixture_snapshot_type(&mut self, text: &str, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.fixture_type(text, cx));
    }

    pub fn fixture_snapshot_outline_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.open_overview(cx);
        self.open_outline_shortcuts(cx);
    }

    pub fn fixture_snapshot_create_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_overview(cx);
        self.open_create_work_item(None, None, window, cx);
    }

    pub fn fixture_snapshot_overview(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let pinned_variant = std::env::var("MAST_PREVIEW_PINNED").ok();
        let scheduled_variant = std::env::var("MAST_PREVIEW_SCHEDULED").ok();
        if std::env::var_os("MAST_PREVIEW_OUTSIDE_SPACE").is_some() {
            self.settings.space_filter = Some("fixture-space".into());
            self.state.update(cx, |state, cx| {
                state.spaces.push(serde_json::from_value(serde_json::json!({
                    "id": "fixture-other-space", "deviceId": "local",
                    "path": "/fixture/other-project", "createdAt": "2026-09-08T00:00:00Z"
                })).expect("other Space fixture"));
                for chat in state.chats.iter_mut().filter(|chat| {
                    chat.id == "fixture-chat" || chat.id.starts_with("fixture-assistant")
                }) {
                    chat.space_id = Some("fixture-other-space".into());
                }
                cx.notify();
            });
        }
        // Use the same width as Shell::render. Opening Overview reveals the
        // sidebar, including when it is an overlay on a narrow viewport.
        self.viewport_width = f32::from(window.viewport_size().width);
        self.open_overview(cx);
        if std::env::var("MAST_PREVIEW_MAST_MANAGER").is_ok_and(|value| value == "info")
            && let Some(page) = self.overview_page.clone()
        {
            page.update(cx, |page, cx| page.pin_mast_manager_digest(true, cx));
        }
        if std::env::var_os("MAST_PREVIEW_NATIVE_REQUESTS").is_some() {
            self.state.update(cx, |state, _| {
                let questions = [
                    ("fixture-tests", serde_json::json!({
                        "id":"verify-command", "header":"Approve command", "approvalScope":"visible",
                        "question":"Codex wants to run a Git merge. Allow it?",
                        "options":["Yes","No"],
                        "commandApproval":{
                            "command":["/bin/zsh","-lc","git merge --no-edit review-branch"],
                            "cwd":"/fixture/project/.worktrees/review",
                            "reason":"Git needs to write the linked worktree index.",
                            "sandboxPermissions":"require_escalated"
                        }
                    })),
                    ("fixture-design", serde_json::json!({
                        "id":"design-choice", "header":"Deployment target",
                        "question":"Which environment should the worker verify?",
                        "options":["Desktop","Laptop"]
                    })),
                ];
                for (chat, question) in questions {
                    state.sessions.push(serde_json::from_value(serde_json::json!({
                        "chatId": chat, "deviceId":"local", "status":"awaitingInput",
                        "updatedAt": chrono::Utc::now(),
                        "awaitingInput":{"requestId":format!("{chat}-request"),"questions":[question]}
                    })).expect("native request fixture"));
                }
            });
        }
        if std::env::var_os("MAST_PREVIEW_NATIVE_REQUESTS").is_some()
            || std::env::var_os("MAST_PREVIEW_INSTRUCTION_PROPOSALS").is_some()
        {
            self.ensure_overview_page(cx)
                .update(cx, |overview, cx| overview.open_required_actions(cx));
        }
        if pinned_variant.as_deref() == Some("overview")
            && let Some(key) = self.active_sidebar_pin_profile_key(cx)
        {
            *self.settings.sidebar_pins_mut(key) = vec!["fixture-design".into()];
        }
        if pinned_variant.as_deref() == Some("handoff") {
            self.settings.space_filter = None;
            let source = "fixture-design";
            let successor = "fixture-tests";
            if let Some(key) = self.active_sidebar_pin_profile_key(cx) {
                *self.settings.sidebar_pins_mut(key) = vec![source.into()];
            }
            self.state.update(cx, |state, _| {
                let previous = state.chats.iter_mut().find(|chat| chat.id == source).unwrap();
                previous.title = Some("Previous Manager".into());
                previous.archived = true;
                let next = state.chats.iter_mut().find(|chat| chat.id == successor).unwrap();
                next.title = Some("Manager successor".into());
                let mut preferences = state.sidebar_preferences.clone();
                preferences.local_handoffs = vec![mast_proto::CompletedSidebarHandoff {
                    source: source.into(),
                    successor: successor.into(),
                    retry_chat_ids: Vec::new(),
                    automatic: true,
                }];
                state.apply_sidebar_preferences(preferences);
            });
            self.reconcile_sidebar_pins(cx);
        }
        if let Some(scheduled) = &scheduled_variant {
            // `pinned`: Scheduled collapsed with "Pinned items are always
            // visible" on and the Weekly report pinned.
            let pinned_view = scheduled == "pinned";
            self.settings.space_filter = None;
            self.state.update(cx, |state, _| {
                let Some(base) = state.chats.first().cloned() else {
                    return;
                };
                // Three tasks: the saved order puts "Weekly report" first; the
                // nightly sync's latest run is Background and archived.
                for (ix, (task, name, background, archived)) in [
                    ("briefing", "Morning briefing", false, false),
                    ("weekly", "Weekly report", false, false),
                    ("sync", "Nightly sync", true, true),
                ]
                .into_iter()
                .enumerate()
                {
                    let mut chat = base.clone();
                    chat.id = format!("fixture-scheduled-{task}");
                    chat.archived = archived;
                    chat.parent_chat_id = None;
                    chat.scheduled_task = Some(name.into());
                    chat.scheduled_task_info = Some(mast_proto::ScheduledChat {
                        task_id: task.into(),
                        task_name: name.into(),
                        run_id: chat.id.clone(),
                        session_created_at: Some(1_000 + ix as i64),
                        output: if background {
                            mast_proto::ScheduledTaskOutput::Background
                        } else {
                            mast_proto::ScheduledTaskOutput::Interactive
                        },
                        ..Default::default()
                    });
                    state.chats.push(chat);
                }
                state.sidebar_preferences.scheduled_task_order =
                    vec!["weekly".into(), "briefing".into()];
                if pinned_view {
                    state.sidebar_preferences.scheduled_pinned_task_ids = vec!["weekly".into()];
                }
            });
            if pinned_view {
                self.settings.pinned_always_visible = true;
                self.scheduled_section_open = false;
            }
            self.reveal_overview_navigation(cx);
        }
        if std::env::var("MAST_PREVIEW_PINNED").is_ok_and(|view| view == "always-visible") {
            if let Some(key) = self.active_sidebar_pin_profile_key(cx) {
                *self.settings.sidebar_pins_mut(key) = vec!["fixture-design".into()];
            }
            self.settings.pinned_always_visible = true;
            self.ensure_overview_page(cx)
                .update(cx, |page, cx| page.show_snapshot_pinned_always_visible(cx));
        }
        if std::env::var_os("MAST_PREVIEW_ATTENTION_EMPTY").is_some() {
            self.ensure_overview_page(cx)
                .update(cx, |page, cx| page.show_snapshot_attention_empty(cx));
        }
        if let Ok(key) = std::env::var("MAST_PREVIEW_HOVER_ROW") {
            self.ensure_overview_page(cx)
                .update(cx, |page, cx| page.show_snapshot_hovered_row(key, cx));
        }
        if std::env::var_os("MAST_PREVIEW_VIEW_MENU").is_some() {
            self.show_snapshot_sidebar_view_menu(cx);
        }
        if let Ok(key) = std::env::var("MAST_PREVIEW_ROW_MENU") {
            let move_under = std::env::var_os("MAST_PREVIEW_MOVE_UNDER").is_some();
            self.show_snapshot_row_menu(&key, move_under, cx);
        }
        if let Ok(manager) = std::env::var("MAST_PREVIEW_MANAGER")
            && matches!(manager.as_str(), "placeholder" | "chat" | "pinned")
        {
            let pinned = manager == "pinned";
            if pinned && let Some(key) = self.active_sidebar_pin_profile_key(cx) {
                *self.settings.sidebar_pins_mut(key) =
                    vec!["fixture-design".into(), "fixture-tests".into()];
            }
            self.ensure_overview_page(cx).update(cx, |page, cx| {
                page.show_snapshot_manager(manager != "placeholder", pinned, cx)
            });
        }
        let sidebar_visible = !self.settings.sidebar_collapsed
            && !(self.sidebar_is_overlay() && self.overview_overlay_dismissed);
        anyhow::ensure!(sidebar_visible, "Overview sidebar is hidden in this preview");
        Ok(())
    }

    pub fn fixture_snapshot_item_panel(&mut self, cx: &mut Context<Self>) {
        self.active_chat = "fixture-chat".into();
        let key = self.panel_key(cx);
        self.panels.update(&key, |panel| {
            panel.changes_open = true;
            panel.right_active = RightSurface::Item;
        });
    }

    /// Open the Settings tab the way the `+` menu does.
    pub fn fixture_snapshot_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.add_settings_surface(cx);
    }

    pub fn fixture_snapshot_expand_tool_group(&mut self, cx: &mut Context<Self>) {
        self.transcript.update(cx, |transcript, cx| {
            transcript.fixture_expand_tool_group(cx)
        });
    }
}

/// Native visual QA uses the production shell with isolated fixture data.
#[cfg(feature = "appshots-fixture")]
impl Shell {
    pub fn fixture_appshots_settings(&mut self, open: bool, cx: &mut Context<Self>) {
        if open {
            self.open_settings(SettingsSection::Appshots, cx);
        } else {
            self.close_settings(cx);
        }
    }
    pub fn fixture_appshots_composer(&self) -> Entity<Composer> {
        self.composer.clone()
    }
    pub fn fixture_appshots_sidebar(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        self.settings.sidebar_collapsed = collapsed;
        cx.notify();
    }
    pub fn fixture_appshots_transcript_start(&self, cx: &mut Context<Self>) {
        self.transcript
            .update(cx, |t, cx| t.fixture_appshots_start(cx));
    }
}

#[cfg(test)]
mod titlebar_lamp_layout;
