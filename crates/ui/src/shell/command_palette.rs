//! Global action and conversation search, using the sidebar's conversation rows.
use super::*;
use crate::appearance::AppearanceMode;
use crate::ui_style::HintMode;
use crate::work_outline::WorkOutlineCommand;

const HISTORY_RESULT_LIMIT: usize = 30;
/// Matches listed in the Items & artifacts group (R19).
const ITEM_RESULT_LIMIT: usize = 8;
const RESULTS_FADE_BAND: f32 = 18.0;

pub(super) struct CommandPalette {
    search: Entity<ComposerInput>,
    focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    active: usize,
    enter_press: EnterPress,
    // Claim focus during mount so the shell does not restore the composer
    // while this input is still absent from the dispatch tree.
    focus_pending: bool,
    scroll: gpui::ScrollHandle,
    _search_events: Subscription,
}

// X11 suppresses synthetic repeat releases but sends repeated keydowns with
// is_held=false. Keep our own latch until the physical key is released.
#[derive(Default)]
struct EnterPress {
    down: bool,
}

impl EnterPress {
    fn press(&mut self, is_held: bool) -> bool {
        let was_down = std::mem::replace(&mut self.down, true);
        !was_down && !is_held
    }

    fn release(&mut self) {
        self.down = false;
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Entry {
    NewChat,
    NewProject,
    Settings,
    Overview,
    PrReviewChats,
    ReviewPr,
    MyPrs,
    ImportSessionCanvasSessions,
    Theme(AppearanceMode),
    /// A Work Outline command (all ten, Open Required Actions included).
    WorkOutline(WorkOutlineCommand),
    Chat(String),
    /// A work item: ↩ shows it in the Outline, ⌘↩ opens its details pane.
    Item {
        space_id: String,
        item_id: String,
    },
    /// An artifact: ↩ and ⌘↩ both show it in the right pane.
    Artifact(String),
}

/// The palette's three groups, in order (R19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Actions,
    Chats,
    ItemsAndArtifacts,
}

impl Group {
    fn label(self) -> &'static str {
        match self {
            Self::Actions => "Actions",
            Self::Chats => "Chats",
            Self::ItemsAndArtifacts => "Items & artifacts",
        }
    }
}

impl Entry {
    fn action(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::NewChat => Some(("New chat", icons::PEN_NEW_SQUARE)),
            Self::NewProject => Some(("New Space", icons::FOLDER)),
            Self::Settings => Some(("Open settings", icons::SETTINGS_MINIMALISTIC)),
            Self::Overview => Some(("Open overview", icons::WIDGET)),
            Self::PrReviewChats => Some(("Open PR review chats", icons::PULL_REQUEST)),
            Self::ReviewPr => Some(("Review PR…", icons::PULL_REQUEST)),
            Self::MyPrs => Some(("My PRs", icons::PULL_REQUEST)),
            Self::ImportSessionCanvasSessions => Some((
                "Import all sessions from session_canvas",
                icons::FOLDER_WITH_FILES,
            )),
            Self::Theme(mode) => Some((
                match mode {
                    AppearanceMode::System => "Switch to system theme",
                    AppearanceMode::Light => "Switch to light theme",
                    AppearanceMode::Dark => "Switch to dark theme",
                },
                mode.icon(),
            )),
            Self::WorkOutline(command) => Some((command.label(), command.icon())),
            Self::Chat(_) | Self::Item { .. } | Self::Artifact(_) => None,
        }
    }

    fn group(&self) -> Group {
        match self {
            Self::Chat(_) => Group::Chats,
            Self::Item { .. } | Self::Artifact(_) => Group::ItemsAndArtifacts,
            _ => Group::Actions,
        }
    }
}

/// One work item as the palette sees it.
#[derive(Debug, Clone, PartialEq)]
struct ItemCandidate<'a> {
    space_id: &'a str,
    item_id: &'a str,
    title: &'a str,
    archived: bool,
}

/// The Items & artifacts group: live work items, then artifacts, whose title
/// matches `query`. Empty for an empty query, so the palette opens on actions
/// and recent chats only.
fn item_and_artifact_entries<'a>(
    query: &str,
    items: impl IntoIterator<Item = ItemCandidate<'a>>,
    artifacts: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<Entry> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    items
        .into_iter()
        .filter(|item| !item.archived && matches_query(query, item.title))
        .map(|item| Entry::Item {
            space_id: item.space_id.to_owned(),
            item_id: item.item_id.to_owned(),
        })
        .chain(
            artifacts
                .into_iter()
                .filter(|(_, title)| matches_query(query, title))
                .map(|(id, _)| Entry::Artifact(id.to_owned())),
        )
        .take(ITEM_RESULT_LIMIT)
        .collect()
}

fn matches_query(query: &str, text: &str) -> bool {
    let text = text.to_lowercase();
    query.split_whitespace().all(|word| text.contains(word))
}

fn actions_for(query: &str, is_dark: bool) -> Vec<Entry> {
    [
        Entry::NewChat,
        Entry::NewProject,
        Entry::Settings,
        Entry::Overview,
        Entry::PrReviewChats,
        Entry::ReviewPr,
        Entry::MyPrs,
    ]
    .into_iter()
    .chain(
        WorkOutlineCommand::ALL
            .into_iter()
            .filter(|command| command.in_palette())
            .map(Entry::WorkOutline),
    )
    .chain([
        Entry::ImportSessionCanvasSessions,
        Entry::Theme(if is_dark {
            AppearanceMode::Light
        } else {
            AppearanceMode::Dark
        }),
    ])
    .filter(|entry| matches_query(query, entry.action().unwrap().0))
    .collect()
}

impl Shell {
    pub(super) fn reset_command_palette_key_state(&mut self) {
        if let Some(palette) = self.command_palette.as_mut() {
            palette.enter_press.release();
        }
    }

    /// Preview: the palette open on "review", so all three groups show.
    #[cfg(feature = "snapshot")]
    pub(crate) fn fixture_snapshot_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_command_palette(window, cx);
        if let Some(palette) = &self.command_palette {
            palette
                .search
                .update(cx, |search, cx| search.set_text("review", cx));
        }
    }

    pub(super) fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.command_palette.is_some() {
            self.close_command_palette(window, cx);
            return;
        }
        self.add_space = None;
        let search = cx.new(|cx| {
            ComposerInput::with_context("Search commands and chats…", "PaletteSearch", cx)
        });
        let events = cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, ComposerInputEvent::Edited) {
                if let Some(palette) = this.command_palette.as_mut() {
                    palette.active = 0;
                    palette.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
                }
                cx.notify();
            }
        });
        let previous_focus = window.focused(cx);
        self.command_palette = Some(CommandPalette {
            search,
            focus: cx.focus_handle(),
            previous_focus,
            active: 0,
            enter_press: EnterPress::default(),
            focus_pending: true,
            scroll: gpui::ScrollHandle::new(),
            _search_events: events,
        });
        cx.notify();
    }

    pub(super) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(palette) = self.command_palette.take() {
            if let Some(focus) = palette.previous_focus {
                window.focus(&focus, cx);
            }
            cx.notify();
        }
    }

    fn command_entries(&self, cx: &App) -> Vec<Entry> {
        let Some(palette) = &self.command_palette else {
            return Vec::new();
        };
        let query = palette.search.read(cx).text().trim().to_lowercase();
        let mut entries = actions_for(&query, Theme::of(cx).appearance.is_dark());
        let state = self.state.read(cx);
        // Toggle Linear Panel only while some Space has Linear on.
        if crate::linear::panel::palette_visible(state)
            && matches_query(&query, WorkOutlineCommand::OpenLinear.label())
        {
            let at = entries
                .iter()
                .rposition(|entry| matches!(entry, Entry::WorkOutline(_)))
                .map_or(entries.len(), |ix| ix + 1);
            entries.insert(at, Entry::WorkOutline(WorkOutlineCommand::OpenLinear));
        }
        // Global history deliberately ignores the sidebar's project filter and
        // collapsed groups. Archived conversations remain searchable too.
        let mut chats: Vec<_> = state
            .chats
            .iter()
            // A Manager's first start is hidden until its message is queued.
            .filter(|chat| chat.standing_role_provisional().is_none())
            .filter(|chat| {
                let project = state
                    .space_for_chat(chat)
                    .map(|s| s.display_name())
                    .unwrap_or("~");
                let device = state.device_name(&chat.device_id).unwrap_or("");
                let branch = state.display_chat_branch(chat).unwrap_or("");
                let pr = state
                    .change_request_for_chat(chat)
                    .map(|pr| {
                        format!(
                            "#{} {} {} {}",
                            pr.number, pr.title, pr.head_ref, pr.base_ref
                        )
                    })
                    .unwrap_or_default();
                matches_query(
                    &query,
                    &format!(
                        "{} {project} {device} {branch} {pr}",
                        chat.title.as_deref().unwrap_or("New session")
                    ),
                )
            })
            .collect();
        chats.sort_by(|a, b| spaces::compare_sidebar_chats(self.settings.sidebar_sort, a, b));
        // Limit after filtering and sorting so every chat remains searchable.
        entries.extend(
            chats
                .into_iter()
                .take(HISTORY_RESULT_LIMIT)
                .map(|chat| Entry::Chat(chat.id.clone())),
        );
        // Compact keeps the palette to actions and chats.
        if Theme::of(cx).ui_style.behavior.secondary_surfaces {
            let outlines: Vec<_> = state
                .spaces
                .iter()
                .filter_map(|space| state.work_outline(&space.id).snapshot().cloned())
                .collect();
            let artifact_sets: Vec<_> = state
                .spaces
                .iter()
                .filter_map(|space| state.artifacts().snapshot(&space.id).cloned())
                .collect();
            entries.extend(item_and_artifact_entries(
                &query,
                outlines.iter().flat_map(|outline| {
                    outline.items.iter().map(|item| ItemCandidate {
                        space_id: &item.space_id,
                        item_id: &item.id,
                        title: &item.title,
                        archived: item.archived_at.is_some(),
                    })
                }),
                artifact_sets.iter().flat_map(|set| {
                    set.artifacts
                        .iter()
                        .map(|artifact| (artifact.id.as_str(), artifact.title.as_str()))
                }),
            ));
            // Keep only rows that still resolve, so the rendered list, its
            // group headers and the ↩ target always agree.
            entries.retain(|entry| {
                !matches!(entry, Entry::Item { .. } | Entry::Artifact(_))
                    || self.item_or_artifact_row(entry, cx).is_some()
            });
        }
        entries
    }

    /// ⌘↩: open the entry beside what is open (R19, D-70). A chat opens in
    /// the right pane beside the main chat (Compact: as the main window over
    /// the dock), an item as its details page, an artifact in the right
    /// pane as ↩ does; actions run as with ↩.
    fn activate_command_in_pane(
        &mut self,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match entry {
            Entry::Chat(id) => {
                self.close_command_palette(window, cx);
                self.open_chat_in_overview_pane(id, cx);
            }
            Entry::Item { space_id, item_id } => {
                self.close_command_palette(window, cx);
                self.open_work_item_in_overview(space_id, item_id, cx);
            }
            entry => self.activate_command(entry, window, cx),
        }
    }

    /// Title, trailing detail (Space · Item, or the artifact kind) and glyph
    /// of an Items & artifacts row; `None` once the row's target is gone.
    fn item_or_artifact_row(
        &self,
        entry: &Entry,
        cx: &App,
    ) -> Option<(String, String, &'static str)> {
        let state = self.state.read(cx);
        let space_name = |space_id: &str| {
            state
                .spaces
                .iter()
                .find(|space| space.id == space_id)
                .map(|space| space.display_name().to_owned())
                .unwrap_or_default()
        };
        match entry {
            Entry::Item { space_id, item_id } => {
                let outline = state.work_outline(space_id).snapshot().cloned()?;
                let item = outline.items.iter().find(|item| &item.id == item_id)?;
                Some((
                    item.title.clone(),
                    format!("{} · Item", space_name(space_id)),
                    icons::LIST,
                ))
            }
            Entry::Artifact(id) => state.spaces.iter().find_map(|space| {
                let set = state.artifacts().snapshot(&space.id)?;
                let artifact = set.artifacts.iter().find(|a| &a.id == id)?;
                Some((
                    artifact.title.clone(),
                    format!("{} · Artifact", space.display_name()),
                    icons::DOCUMENT,
                ))
            }),
            _ => None,
        }
    }

    /// One Items & artifacts row: ↩ goes to it, ⌘-click opens it in the
    /// right pane (R19).
    fn render_item_or_artifact_row(
        &self,
        entry: &Entry,
        ix: usize,
        selected: bool,
        query: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (title, detail, glyph) = self.item_or_artifact_row(entry, cx)?;
        let entry = entry.clone();
        Some(
            popover::menu_row(theme, selected, format!("command-item-{ix}"))
                .id(("command-item", ix))
                .rounded(px(popover::PALETTE_ITEM_RADIUS))
                .role(gpui::Role::Button)
                .aria_label(SharedString::from(title.clone()))
                .min_h(px(30.0))
                .py(px(4.0))
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if event.modifiers().secondary() {
                            this.activate_command_in_pane(entry.clone(), window, cx)
                        } else {
                            this.activate_command(entry.clone(), window, cx)
                        }
                    }),
                )
                .child(
                    icon(glyph)
                        .size(px(16.0))
                        .flex_none()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(popover::search_highlight(title.into(), Some(query), theme)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                        .text_color(theme.text_faint)
                        .child(detail),
                )
                .into_any_element(),
        )
    }

    fn activate_command(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        if let Entry::Theme(mode) = entry {
            // Keep the palette open so this ordinary action updates to its next state.
            crate::appearance::set_mode(mode, cx);
            cx.notify();
            return;
        }
        self.close_command_palette(window, cx);
        match entry {
            Entry::NewChat => self.open_new_session(cx),
            Entry::NewProject => self.open_add_space(cx),
            Entry::Settings => self.open_settings(SettingsSection::Devices, cx),
            Entry::Overview => self.open_overview(cx),
            Entry::PrReviewChats => self.open_pr_review_chats_focused(window, cx),
            Entry::ReviewPr => self.open_review_pr_input(window, cx),
            Entry::MyPrs => self.open_pr_review_chats_focused(window, cx),
            Entry::ImportSessionCanvasSessions => self.bulk_import_session_canvas_sessions(cx),
            Entry::WorkOutline(command) => self.run_work_outline_command(command, window, cx),
            Entry::Theme(_) => unreachable!(),
            Entry::Chat(id) => self.open_chat(id, cx),
            Entry::Item { space_id, item_id } => {
                self.reveal_work_item_in_outline(&space_id, &item_id, window, cx)
            }
            Entry::Artifact(id) => self.open_artifact(id, window, cx),
        }
    }

    pub(super) fn render_command_palette(
        &mut self,
        viewport: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let entries = self.command_entries(cx);
        let palette = self.command_palette.as_mut()?;
        if std::mem::take(&mut palette.focus_pending) {
            window.focus(&palette.search.focus_handle(cx), cx);
        }
        palette.active = palette.active.min(entries.len().saturating_sub(1));
        let active = palette.active;
        let search = palette.search.clone();
        let query = search.read(cx).text().to_string();
        let focus = palette.focus.clone();
        let scroll = palette.scroll.clone();
        let theme = Theme::of(cx).for_popup();
        let behavior = theme.ui_style.behavior;
        let mut rows = Vec::new();
        for (ix, entry) in entries.iter().enumerate() {
            // End spacing belongs to the content, so it scrolls out of the
            // fade instead of leaving a permanent gutter beside the chrome.
            let mut row = div()
                .id(("command-result", ix))
                .flex_none()
                .when(ix == 0, |row| row.pt(px(8.0)))
                .when(ix + 1 == entries.len(), |row| row.pb(px(8.0)));
            // Each group opens on its header (R19): Actions, Chats, Items & artifacts.
            let group = entry.group();
            if ix == 0 || entries[ix - 1].group() != group {
                row = row.child(palette_group_header(&theme, group, ix > 0));
            }
            let content = if let Some((label, glyph)) = entry.action() {
                let shortcut = match entry {
                    Entry::NewChat | Entry::NewProject | Entry::MyPrs => {
                        let id = match entry {
                            Entry::NewChat => ShortcutId::NewSession,
                            Entry::NewProject => ShortcutId::NewProject,
                            Entry::MyPrs => ShortcutId::OpenMyPrs,
                            _ => unreachable!(),
                        };
                        let combo = self.settings.keymap.get(id);
                        let valid = Keystroke::parse(&platform_combo(combo)).is_ok();
                        Some(crate::settings::badge_combo(if valid {
                            combo
                        } else {
                            id.default_combo()
                        }))
                    }
                    Entry::WorkOutline(command) => {
                        let id = command.shortcut_id();
                        let combo = self.settings.keymap.get(id);
                        let usable = if combo.is_empty() {
                            None
                        } else if Keystroke::parse(&platform_combo(combo)).is_ok() {
                            Some(combo)
                        } else {
                            Some(id.default_combo()).filter(|default| !default.is_empty())
                        };
                        usable.map(crate::settings::badge_combo)
                    }
                    Entry::Settings => Some(crate::settings::badge_combo("mod-,")),
                    Entry::PrReviewChats => {
                        Some(crate::settings::badge_combo(OPEN_PR_REVIEW_CHATS_COMBO))
                    }
                    _ => None,
                };
                let entry = entry.clone();
                popover::menu_row(&theme, ix == active, format!("command-action-{ix}"))
                    .id(("command-action", ix))
                    .rounded(px(popover::PALETTE_ITEM_RADIUS))
                    .role(gpui::Role::Button)
                    .aria_label(label)
                    .min_h(px(30.0))
                    .py(px(4.0))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_command(entry.clone(), window, cx)
                    }))
                    .child(
                        icon(glyph)
                            .size(px(16.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                    )
                    .child(div().flex_1().min_w_0().child(popover::search_highlight(
                        label.into(),
                        Some(&query),
                        &theme,
                    )))
                    .when_some(shortcut, |row, shortcut| {
                        row.child(popover::kbd_hint(&theme, &shortcut))
                    })
                    .into_any_element()
            } else if let Entry::Chat(id) = entry {
                let state = self.state.read(cx);
                let chat = state.chats.iter().find(|chat| &chat.id == id)?;
                let project = match (state.space_for_chat(chat), chat.space_id.as_deref()) {
                    (Some(space), _) => space.display_name(),
                    (None, None) => "~",
                    _ => "?",
                };
                let folder = match state.device_name(&chat.device_id) {
                    Some(device) => format!("{project} @ {device}"),
                    None => project.to_string(),
                };
                let branch = self
                    .settings
                    .sidebar_show_branch
                    .then(|| state.display_chat_branch(chat))
                    .flatten()
                    .map(str::trim)
                    .filter(|branch| !branch.is_empty())
                    .map(SharedString::from);
                let pr = self
                    .settings
                    .sidebar_show_pull_request
                    .then(|| state.change_request_for_chat(chat).cloned())
                    .flatten();
                let harness = self
                    .settings
                    .sidebar_show_harness
                    .then(|| chat.config.as_ref().map(|c| c.harness))
                    .flatten();
                self.render_chat_row(
                    id.clone(),
                    None,
                    transcript::single_line(chat.title.as_deref().unwrap_or("New session")).into(),
                    format_time_ago(chat.last_message_at.unwrap_or(chat.created_at), Utc::now())
                        .into(),
                    folder.into(),
                    branch,
                    pr,
                    harness,
                    state.display_status_for(chat, Utc::now()),
                    ix == active,
                    chat.archived,
                    false,
                    None,
                    None,
                    Some(&query),
                    &theme,
                    cx,
                )
            } else if let Some(row) =
                self.render_item_or_artifact_row(entry, ix, ix == active, &query, &theme, cx)
            {
                row
            } else {
                // The item or artifact went away since the query ran.
                continue;
            };
            rows.push(row.child(div().px(px(8.0)).child(content)));
        }
        let height = (f32::from(viewport.height) - 180.0).clamp(100.0, 360.0);
        let body = div()
            .id("command-results")
            .min_h_0()
            .max_h(px(height))
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .flex()
            .flex_col()
            .gap(px(SIDEBAR_LIST_GAP))
            .children(rows)
            .when(entries.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .py(px(24.0))
                        .px(px(16.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(crate::typography::ui_rems(13.0))
                        .child("No results")
                        .child(
                            div()
                                .text_color(theme.text_muted)
                                .child("Try a command, chat title, Space, or device."),
                        ),
                )
            });
        let body = crate::edge_fade::edge_faded(RESULTS_FADE_BAND, true, true, body)
            .fade_overflow_y(&scroll);
        let card = div()
            .id("command-palette")
            .track_focus(&focus)
            .w(px(560.0_f32.min(f32::from(viewport.width) - 32.0)))
            .flex()
            .flex_col()
            .rounded(px(16.0))
            .border_1()
            .border_color(theme.border)
            .when(!theme.is_frost(), |el| el.shadow_lg())
            .bg(popover::surface_bg(&theme))
            .text_color(theme.text)
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "up" | "down" => {
                            let count = this.command_entries(cx).len();
                            if count > 0
                                && let Some(palette) = this.command_palette.as_mut()
                            {
                                palette.active = if event.keystroke.key == "down" {
                                    (palette.active + 1) % count
                                } else {
                                    (palette.active + count - 1) % count
                                };
                                palette.scroll.scroll_to_item(palette.active);
                                cx.notify();
                            }
                        }
                        "enter" => {
                            let activate = this
                                .command_palette
                                .as_mut()
                                .is_some_and(|palette| palette.enter_press.press(event.is_held));
                            if !activate {
                                cx.stop_propagation();
                                return;
                            }
                            let entries = this.command_entries(cx);
                            if let Some(entry) = this
                                .command_palette
                                .as_ref()
                                .and_then(|p| entries.get(p.active))
                                .cloned()
                            {
                                // ⌘↩ opens the entry in the right pane (R19).
                                if event.keystroke.modifiers.secondary() {
                                    this.activate_command_in_pane(entry, window, cx);
                                } else {
                                    this.activate_command(entry, window, cx);
                                }
                            }
                        }
                        "escape" => this.close_command_palette(window, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }),
            )
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                if event.keystroke.key == "enter" {
                    if let Some(palette) = this.command_palette.as_mut() {
                        palette.enter_press.release();
                    }
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(
                cx.listener(|this, _, window, cx| this.close_command_palette(window, cx)),
            )
            .child(
                div()
                    .min_h(px(44.0))
                    .flex_none()
                    .px(px(16.0))
                    .py(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .border_b_1()
                    .border_color(crate::theme::hairline(0.06))
                    .child(popover::palette_search_icon(&theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(crate::typography::ui_rems(14.0))
                            .child(search),
                    )
                    .child(popover::kbd_hint(
                        &theme,
                        &crate::settings::badge_combo("mod-k"),
                    )),
            )
            .children(
                crate::components::explainer(&crate::guided_help::PALETTE, &theme, cx)
                    .map(|explainer| div().flex_none().px(px(12.0)).pt(px(8.0)).child(explainer)),
            )
            .child(body)
            // The key legend is Guided's inline hint; Minimal and Compact rely
            // on the rows' own shortcut badges (R19).
            .when(behavior.hints == HintMode::Inline, |card| {
                card.child(
                    div()
                        .flex_none()
                        .px(px(16.0))
                        .py(px(7.0))
                        .border_t_1()
                        .border_color(crate::theme::hairline(0.06))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(12.0))
                        .child(command_key_hint(&theme, "↑ ↓", "navigate"))
                        .child(command_key_hint(&theme, "↵", "open"))
                        .child(command_key_hint(
                            &theme,
                            &crate::settings::badge_combo("mod-enter"),
                            "open chat in right pane",
                        ))
                        .child(command_key_hint(&theme, "Esc", "close")),
                )
            });
        // Match the composer's 16px backdrop blur, including its opaque fallback.
        let card = crate::frost::frosted(16.0, crate::frost::MENU_BLUR, card);
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(gpui::point(px(0.0), px(0.0)))
                    .child(
                        div()
                            .occlude()
                            .w(viewport.width)
                            .h(viewport.height)
                            // Match glass modals: quiet the background while
                            // preserving its color through the frosted palette.
                            .bg(popover::scrim_alpha(0.35))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(card),
                    ),
            )
            .priority(2)
            .into_any_element(),
        )
    }
}

/// A group's small caps header; groups after the first get a top gap.
fn palette_group_header(theme: &Theme, group: Group, gap: bool) -> gpui::Div {
    div()
        .debug_selector(move || format!("command-group-{}", group.label()))
        .px(px(16.0))
        .when(gap, |el| el.pt(px(10.0)))
        .pb(px(4.0))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text_faint)
        .child(group.label())
}

fn command_key_hint(theme: &Theme, keys: &str, label: &'static str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(px(5.0))
        .child(popover::kbd_hint(theme, keys))
        .child(
            div()
                .text_size(crate::typography::ui_rems(10.0))
                .text_color(theme.text_muted)
                .child(label),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::AppearanceMode;

    fn candidate<'a>(item_id: &'a str, title: &'a str, archived: bool) -> ItemCandidate<'a> {
        ItemCandidate {
            space_id: "s1",
            item_id,
            title,
            archived,
        }
    }

    #[test]
    fn items_and_artifacts_match_live_items_then_artifacts() {
        let items = [
            candidate("i1", "Roles strip-down", false),
            candidate("i2", "Old roles plan", true),
            candidate("i3", "Palette groups", false),
        ];
        let artifacts = [("a1", "Roles mockup"), ("a2", "Status sheet")];
        assert_eq!(
            item_and_artifact_entries("roles", items.clone(), artifacts),
            vec![
                Entry::Item {
                    space_id: "s1".into(),
                    item_id: "i1".into()
                },
                Entry::Artifact("a1".into()),
            ],
            "archived items drop out; items list before artifacts"
        );
        assert!(
            item_and_artifact_entries("  ", items.clone(), artifacts).is_empty(),
            "an empty query keeps the group closed"
        );
        let many: Vec<_> = (0..20).map(|_| candidate("i", "roles", false)).collect();
        assert_eq!(
            item_and_artifact_entries("roles", many, artifacts).len(),
            ITEM_RESULT_LIMIT
        );
    }

    #[test]
    fn palette_groups_follow_entry_kind() {
        assert_eq!(Entry::NewChat.group(), Group::Actions);
        assert_eq!(
            Entry::WorkOutline(WorkOutlineCommand::OpenLinear).group(),
            Group::Actions
        );
        assert_eq!(Entry::Chat("c".into()).group(), Group::Chats);
        assert_eq!(
            Entry::Artifact("a".into()).group(),
            Group::ItemsAndArtifacts
        );
        assert_eq!(Group::ItemsAndArtifacts.label(), "Items & artifacts");
    }

    #[test]
    fn x11_unflagged_enter_repeats_activate_once_until_release() {
        let mut enter = EnterPress::default();
        // The pinned X11 backend drops synthetic repeat releases and emits
        // every repeated KeyDownEvent with is_held=false.
        assert!(enter.press(false));
        for _ in 0..35 {
            assert!(!enter.press(false));
        }
        enter.release();
        assert!(enter.press(false));
    }

    #[test]
    fn flagged_enter_repeats_do_not_activate() {
        let mut enter = EnterPress::default();
        assert!(!enter.press(true));
        assert!(!enter.press(false));
        enter.release();
        assert!(enter.press(false));
        assert!(!enter.press(true));
    }

    #[test]
    fn action_search_hides_empty_section_and_preserves_order() {
        assert_eq!(
            actions_for("", true),
            vec![
                Entry::NewChat,
                Entry::NewProject,
                Entry::Settings,
                Entry::Overview,
                Entry::PrReviewChats,
                Entry::ReviewPr,
                Entry::MyPrs,
                Entry::WorkOutline(WorkOutlineCommand::OpenOutline),
                Entry::WorkOutline(WorkOutlineCommand::ToggleOutlineFocus),
                Entry::WorkOutline(WorkOutlineCommand::OpenFullChat),
                Entry::WorkOutline(WorkOutlineCommand::CreateWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::CreateChildWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::RenameWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::MoveWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::AssociateChatWithWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::OpenEffectiveInstructions),
                Entry::WorkOutline(WorkOutlineCommand::CreateInstructionFromChat),
                Entry::WorkOutline(WorkOutlineCommand::OpenRequiredActions),
                Entry::WorkOutline(WorkOutlineCommand::StartChatForWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::MoveWorkItemUp),
                Entry::WorkOutline(WorkOutlineCommand::MoveWorkItemDown),
                Entry::WorkOutline(WorkOutlineCommand::IndentWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::OutdentWorkItem),
                Entry::WorkOutline(WorkOutlineCommand::ShowOutlineShortcuts),
                Entry::ImportSessionCanvasSessions,
                Entry::Theme(AppearanceMode::Light)
            ]
        );
        assert_eq!(
            actions_for("new", true),
            vec![Entry::NewChat, Entry::NewProject]
        );
        assert_eq!(actions_for("settings", true), vec![Entry::Settings]);
        assert_eq!(actions_for("prs", true), vec![Entry::MyPrs]);
        assert_eq!(
            actions_for("review chats", true),
            vec![Entry::PrReviewChats]
        );
        assert_eq!(
            actions_for("review pr", true),
            vec![Entry::PrReviewChats, Entry::ReviewPr]
        );
        assert_eq!(actions_for("review pr…", true), vec![Entry::ReviewPr]);
        assert_eq!(
            actions_for("theme", true),
            vec![Entry::Theme(AppearanceMode::Light)]
        );
        assert!(actions_for("deployment", true).is_empty());
    }

    #[test]
    fn palette_lists_every_work_outline_command_including_required_actions() {
        let entries = actions_for("", true);
        let listed: Vec<_> = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::WorkOutline(command) => Some(*command),
                _ => None,
            })
            .collect();
        // The nine spec commands, Start Chat, restructuring, and the
        // shortcut reference; Toggle Linear Panel joins only with Linear on.
        assert_eq!(listed, WorkOutlineCommand::ALL[..17]);
        assert_eq!(
            actions_for("start chat", true),
            vec![Entry::WorkOutline(WorkOutlineCommand::StartChatForWorkItem)]
        );
        assert_eq!(
            actions_for("required actions", true),
            vec![Entry::WorkOutline(WorkOutlineCommand::OpenRequiredActions)]
        );
        assert_eq!(
            actions_for("effective instructions", true),
            vec![Entry::WorkOutline(
                WorkOutlineCommand::OpenEffectiveInstructions
            )]
        );
        assert_eq!(
            actions_for("instruction from chat", true),
            vec![Entry::WorkOutline(
                WorkOutlineCommand::CreateInstructionFromChat
            )]
        );
        assert_eq!(
            actions_for("rename work", true),
            vec![Entry::WorkOutline(WorkOutlineCommand::RenameWorkItem)]
        );
        assert_eq!(
            actions_for("outline", true),
            vec![
                Entry::WorkOutline(WorkOutlineCommand::OpenOutline),
                Entry::WorkOutline(WorkOutlineCommand::ToggleOutlineFocus),
                Entry::WorkOutline(WorkOutlineCommand::ShowOutlineShortcuts),
            ]
        );
        assert_eq!(
            actions_for("full chat", true),
            vec![Entry::WorkOutline(WorkOutlineCommand::OpenFullChat)]
        );
        assert_eq!(
            actions_for("toggle outline", true),
            vec![Entry::WorkOutline(WorkOutlineCommand::ToggleOutlineFocus)]
        );
        assert_eq!(
            actions_for("shortcuts", true),
            vec![Entry::WorkOutline(WorkOutlineCommand::ShowOutlineShortcuts)]
        );
    }

    #[test]
    fn theme_action_targets_the_opposite_resolved_appearance() {
        assert_eq!(
            actions_for("theme", true),
            vec![Entry::Theme(AppearanceMode::Light)]
        );
        assert_eq!(
            actions_for("theme", false),
            vec![Entry::Theme(AppearanceMode::Dark)]
        );
        assert_eq!(
            actions_for("light", true),
            vec![Entry::Theme(AppearanceMode::Light)]
        );
        assert_eq!(
            actions_for("dark", false),
            vec![Entry::Theme(AppearanceMode::Dark)]
        );
    }

    #[test]
    fn search_matches_words_across_chat_metadata() {
        assert!(matches_query(
            "mac auth",
            "Fix authentication Zeron @ MacBook main"
        ));
        assert!(matches_query("  ", "Any chat"));
        assert!(!matches_query("mac windows", "Zeron @ MacBook"));
    }
}
