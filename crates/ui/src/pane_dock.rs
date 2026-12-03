//! Compact's replacement for the right pane (R7, D-70).
//!
//! Layouts whose [`StyleBehavior::pane_dock`](crate::ui_style::StyleBehavior)
//! is set have no right pane. Opening a right-pane surface (Item, Team,
//! Changes, a file or artifact tab, Review) makes it the main window, and the
//! page's own content (the chat) shrinks to a dock along the bottom. ⌘J
//! expands the dock to the full column and back; esc or Close shuts the pane
//! and the page gets the window back.
//!
//! This module is the pure state machine; the shell owns one [`PaneDock`] and
//! asks it for the [`DockLayout`] each frame.

/// How many transcript lines the collapsed dock shows above the composer:
/// enough for the last turn (the mockup's header + last turn + composer).
pub const DOCK_TRANSCRIPT_LINES: f32 = 3.0;
/// Gap between the dock header and the first transcript line.
pub const DOCK_TRANSCRIPT_TOP_INSET: f32 = 8.0;

/// The collapsed dock's height: its header, [`DOCK_TRANSCRIPT_LINES`] lines
/// of transcript at `line_height` (the layout's scaled transcript line), and
/// the composer stack `composer` px tall. In Compact (12 px text, 20.3 px
/// lines) with the empty composer and its footer this comes to about 210 px.
pub fn docked_height(line_height: f32, composer: f32) -> f32 {
    crate::components::dock_parts::DOCK_HEADER_HEIGHT
        + DOCK_TRANSCRIPT_TOP_INSET
        + DOCK_TRANSCRIPT_LINES * line_height.max(0.0)
        + composer.max(0.0)
}

/// Something that changes what the dock shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockEvent {
    /// A right-pane surface opened.
    PaneOpened,
    /// Close, esc or the pane toggle shut the pane.
    PaneClosed,
    /// ⌘J.
    ToggleExpand,
    /// Another tab in the pane's strip became active.
    TabSwitched,
    /// Another chat or route took the window.
    NavigatedAway,
    /// The layout switched (for one, into or out of a docking layout).
    LayoutChanged,
}

/// What changed since the last frame, as one event: a layout switch first,
/// then navigation, then a tab switch.
pub fn change_event(
    layout_changed: bool,
    navigated: bool,
    tab_switched: bool,
) -> Option<DockEvent> {
    if layout_changed {
        Some(DockEvent::LayoutChanged)
    } else if navigated {
        Some(DockEvent::NavigatedAway)
    } else if tab_switched {
        Some(DockEvent::TabSwitched)
    } else {
        None
    }
}

/// How the shell splits the main column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockLayout {
    /// No pane open, or a layout with a right pane: the page fills the column.
    Full,
    /// The pane is the main window and the page docks below at [`docked_height`].
    Docked,
    /// ⌘J: the dock fills the column; the pane keeps only its tab strip.
    Expanded,
}

impl DockLayout {
    /// Whether the page's content sits in the dock (with its own header).
    pub fn is_docked(self) -> bool {
        !matches!(self, Self::Full)
    }

    /// The dock's height inside a column `available` px tall, when the
    /// collapsed dock wants `docked` px ([`docked_height`]).
    pub fn dock_height(self, available: f32, docked: f32) -> f32 {
        let available = available.max(0.0);
        match self {
            Self::Full | Self::Expanded => available,
            Self::Docked => docked.max(0.0).min(available),
        }
    }

    /// The pane's height above the dock in a column `available` px tall.
    pub fn pane_height(self, available: f32, docked: f32) -> f32 {
        match self {
            Self::Docked => (available.max(0.0) - docked.max(0.0)).max(0.0),
            Self::Full | Self::Expanded => 0.0,
        }
    }
}

/// The dock's own state: only whether ⌘J expanded it. Whether a pane is open
/// stays with the shell's per-chat panel flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PaneDock {
    expanded: bool,
}

impl PaneDock {
    pub fn expanded(self) -> bool {
        self.expanded
    }

    /// Apply `event`; returns whether anything changed. ⌘J with no pane open
    /// is not the dock's to handle (it stays the terminal toggle), so it
    /// changes nothing.
    pub fn apply(&mut self, event: DockEvent, pane_open: bool) -> bool {
        let expanded = match event {
            DockEvent::ToggleExpand if pane_open => !self.expanded,
            DockEvent::ToggleExpand => self.expanded,
            // A newly shown surface is what the user wants to see, so it
            // always arrives with the dock collapsed.
            DockEvent::PaneOpened
            | DockEvent::PaneClosed
            | DockEvent::TabSwitched
            | DockEvent::NavigatedAway
            | DockEvent::LayoutChanged => false,
        };
        let changed = expanded != self.expanded;
        self.expanded = expanded;
        changed
    }

    /// The split for this frame. `enabled` is the layout's `pane_dock` flag.
    pub fn layout(self, enabled: bool, pane_open: bool) -> DockLayout {
        match (enabled && pane_open, self.expanded) {
            (false, _) => DockLayout::Full,
            (true, false) => DockLayout::Docked,
            (true, true) => DockLayout::Expanded,
        }
    }
}

/// Whether ⌘J and esc belong to the dock rather than the terminal and the
/// agent stop: only while a docked layout has its pane open.
pub fn owns_keys(enabled: bool, pane_open: bool) -> bool {
    enabled && pane_open
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_switch_collapses_the_dock() {
        let mut dock = PaneDock::default();
        assert!(dock.apply(DockEvent::ToggleExpand, true));
        assert_eq!(dock.layout(true, true), DockLayout::Expanded);
        // Compact -> Minimal: no dock at all, and nothing left expanded.
        assert!(dock.apply(DockEvent::LayoutChanged, true));
        assert_eq!(dock.layout(false, true), DockLayout::Full);
        // Back to Compact with the pane still open: docked, not expanded.
        assert!(!dock.apply(DockEvent::LayoutChanged, true));
        assert_eq!(dock.layout(true, true), DockLayout::Docked);
    }

    #[test]
    fn a_layout_switch_outranks_navigation_and_tab_switches() {
        assert_eq!(
            change_event(true, true, true),
            Some(DockEvent::LayoutChanged)
        );
        assert_eq!(
            change_event(false, true, true),
            Some(DockEvent::NavigatedAway)
        );
        assert_eq!(
            change_event(false, false, true),
            Some(DockEvent::TabSwitched)
        );
        assert_eq!(change_event(false, false, false), None);
    }

    #[test]
    fn docked_height_fits_header_three_lines_and_the_composer() {
        let header = crate::components::dock_parts::DOCK_HEADER_HEIGHT;
        let compact_line =
            crate::transcript::USER_LINE_HEIGHT * crate::ui_style::COMPACT_TYPE_SCALE;
        let composer = 110.0;
        let docked = docked_height(compact_line, composer);
        assert_eq!(
            docked,
            header + DOCK_TRANSCRIPT_TOP_INSET + 3.0 * compact_line + composer
        );
        // Room for the last turn: three whole lines above the composer.
        assert!(docked - header - DOCK_TRANSCRIPT_TOP_INSET - composer >= 3.0 * compact_line);
        // A taller composer (a multi-line draft) grows the dock, not the
        // transcript's share.
        assert_eq!(docked_height(compact_line, composer + 40.0), docked + 40.0);
        assert_eq!(
            docked_height(-1.0, -1.0),
            header + DOCK_TRANSCRIPT_TOP_INSET
        );
    }

    #[test]
    fn opening_a_pane_docks_the_page() {
        let mut dock = PaneDock::default();
        assert_eq!(dock.layout(true, false), DockLayout::Full);
        assert!(!dock.apply(DockEvent::PaneOpened, true));
        assert_eq!(dock.layout(true, true), DockLayout::Docked);
        let docked = docked_height(20.0, 110.0);
        assert_eq!(DockLayout::Docked.dock_height(752.0, docked), docked);
        assert_eq!(
            DockLayout::Docked.pane_height(752.0, docked),
            752.0 - docked
        );
    }

    #[test]
    fn toggle_expands_and_collapses_while_a_pane_is_open() {
        let mut dock = PaneDock::default();
        assert!(dock.apply(DockEvent::ToggleExpand, true));
        assert_eq!(dock.layout(true, true), DockLayout::Expanded);
        assert_eq!(DockLayout::Expanded.dock_height(700.0, 200.0), 700.0);
        assert_eq!(DockLayout::Expanded.pane_height(700.0, 200.0), 0.0);
        assert!(dock.apply(DockEvent::ToggleExpand, true));
        assert_eq!(dock.layout(true, true), DockLayout::Docked);
    }

    #[test]
    fn toggle_without_a_pane_is_not_the_docks() {
        let mut dock = PaneDock::default();
        assert!(!dock.apply(DockEvent::ToggleExpand, false));
        assert!(!dock.expanded());
        assert!(!owns_keys(true, false));
        assert!(owns_keys(true, true));
    }

    #[test]
    fn close_returns_the_full_window_and_resets_expand() {
        let mut dock = PaneDock::default();
        dock.apply(DockEvent::ToggleExpand, true);
        assert!(dock.apply(DockEvent::PaneClosed, false));
        assert_eq!(dock.layout(true, false), DockLayout::Full);
        // Reopening starts docked, not expanded.
        dock.apply(DockEvent::PaneOpened, true);
        assert_eq!(dock.layout(true, true), DockLayout::Docked);
    }

    #[test]
    fn switching_tab_shows_the_new_surface() {
        let mut dock = PaneDock::default();
        dock.apply(DockEvent::ToggleExpand, true);
        assert!(dock.apply(DockEvent::TabSwitched, true));
        assert_eq!(dock.layout(true, true), DockLayout::Docked);
    }

    #[test]
    fn navigating_away_resets_the_dock() {
        let mut dock = PaneDock::default();
        dock.apply(DockEvent::ToggleExpand, true);
        assert!(dock.apply(DockEvent::NavigatedAway, true));
        assert!(!dock.expanded());
    }

    #[test]
    fn layouts_with_a_right_pane_never_dock() {
        let mut dock = PaneDock::default();
        dock.apply(DockEvent::ToggleExpand, true);
        assert_eq!(dock.layout(false, true), DockLayout::Full);
        assert!(!owns_keys(false, true));
        assert!(!DockLayout::Full.is_docked());
    }

    #[test]
    fn a_short_column_gives_the_dock_what_there_is() {
        assert_eq!(DockLayout::Docked.dock_height(120.0, 200.0), 120.0);
        assert_eq!(DockLayout::Docked.pane_height(120.0, 200.0), 0.0);
        assert_eq!(DockLayout::Docked.dock_height(-5.0, 200.0), 0.0);
    }
}
