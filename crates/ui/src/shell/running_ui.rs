//! The running-chats popover: the status lamp in the titlebar (and ⌥⌘R) opens
//! a keyboard-driven list of everything mid-turn, waiting on the user or
//! failed. Grouping and ordering are the pure `running_chats` module; this
//! gathers the inputs from state and renders.
//!
//! Keys while it is open: ↑/↓ move, ↩ opens the chat, ⌘↩ opens it in the
//! Overview's side pane, I interrupts, →/← unfold/fold, Esc closes.
use super::*;
use crate::components::shell_parts::{interrupted_label, running_button};
use gpui::{ScrollHandle, point};

use crate::build_watch::{self, BuildStamp, Pending, RestartAction, RestartPlan, RestartState};
use crate::running_chats::{self, Entry, Input, Row, RunState, Section, SectionKind, Snapshot};

/// Fixed shortcut, listed in the `?` reference.
pub(crate) const TOGGLE_RUNNING_CHATS_COMBO: &str = "mod-alt-r";
const CARD_WIDTH: f32 = 440.0;
/// The card never shrinks below this, even in a very short window.
const CARD_MIN_HEIGHT: f32 = 240.0;

/// Shell-local popover state.
pub(super) struct RunningUi {
    pub(super) open: bool,
    position: Point<Pixels>,
    selected: Option<String>,
    toggled: running_chats::Toggled,
    focus: FocusHandle,
    scroll: ScrollHandle,
    // --- pending build (see `build_watch`) ---
    /// Whether this install can be replaced and relaunched (a macOS bundle).
    restart_enabled: bool,
    exe: Option<PathBuf>,
    launch: Option<BuildStamp>,
    pending: Option<Pending>,
    plan: RestartPlan,
    ticks: u32,
    changes_task: Option<gpui::Task<()>>,
    /// The engine's interrupted-runs ledger (see `running_chats::interrupted_block`).
    interrupted: Vec<mast_proto::InterruptedRun>,
    interrupted_task: Option<gpui::Task<()>>,
    /// The Builds panel's expanded log tail (one job at a time).
    builds_log: Option<build_watch::panel::LogView>,
    /// The last Cancel that failed, shown under its job's row.
    builds_cancel_error: Option<build_watch::panel::CancelError>,
    /// The chat the last I-key interrupt targeted (the engine is absent in tests).
    #[cfg(test)]
    last_interrupt: Option<String>,
}

/// How often the installed executable is stat'ed, in heartbeat ticks.
const BUILD_CHECK_EVERY_TICKS: u32 = 5;
/// How often a non-empty interrupted ledger is re-read.
const INTERRUPTED_REFRESH_TICKS: u32 = 10;

fn clean_deleted_exe(path: PathBuf) -> PathBuf {
    if let Some(s) = path.to_str()
        && let Some(clean) = s.strip_suffix(" (deleted)") {
        return PathBuf::from(clean);
    }
    path
}

impl RunningUi {
    pub(super) fn new(restart_enabled: bool, cx: &mut Context<Shell>) -> Self {
        let exe = std::env::current_exe().ok().map(clean_deleted_exe);
        Self {
            open: false,
            position: point(px(12.0), px(Theme::TITLEBAR_HEIGHT + 4.0)),
            selected: None,
            toggled: Default::default(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            restart_enabled,
            launch: exe.as_deref().and_then(BuildStamp::of),
            exe,
            pending: None,
            plan: RestartPlan::default(),
            ticks: 0,
            changes_task: None,
            interrupted: Vec::new(),
            interrupted_task: None,
            builds_log: None,
            builds_cancel_error: None,
            #[cfg(test)]
            last_interrupt: None,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Relaunches requested under test (the real relaunch never runs).
    pub(super) static RELAUNCHES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn run_state(
    indicator: crate::state::Indicator,
    unseen: bool,
    background: u32,
    failed: bool,
) -> Option<RunState> {
    use crate::state::Indicator;
    match indicator {
        Indicator::Working => Some(RunState::Working),
        Indicator::AwaitingInput => Some(RunState::Awaiting),
        Indicator::Errored => Some(RunState::Errored),
        Indicator::None if failed => Some(RunState::ToolFailed),
        // A finished turn that still waits on a build is not finished yet, read or not.
        Indicator::None if background > 0 => Some(RunState::IdleBackground),
        Indicator::None if unseen => Some(RunState::Finished),
        Indicator::None => None,
    }
}

impl Shell {
    /// Every non-archived chat that is running, waiting, errored, or finished
    /// and not yet seen/dismissed.
    fn running_inputs(&self, cx: &App) -> Vec<Input> {
        let now = Utc::now();
        let state = self.state.read(cx);
        let mut inputs = Vec::new();
        let superseded = mast_proto::view::superseded_chat_ids(&state.chats);
        // The same list the lamp and the badge count (`attention_chats`).
        for (chat, indicator) in state.attention_chats(now) {
            // An idle chat waiting on a queued or running build counts it as background work.
            let background = state.build_jobs().active_for_chat(&chat.id);
            let session = state.session_for(&chat.id);
            // A chat a live successor carries on has nothing left for the user.
            let failed = session.is_some_and(|s| s.last_turn_tool_failures.is_some())
                && !superseded.contains(chat.id.as_str());
            let Some(run) = run_state(
                indicator,
                chat.unseen(),
                background,
                failed,
            ) else {
                continue;
            };
            let facts = self.chat_item_facts(&chat.id, cx);
            let item_path = facts
                .as_ref()
                .and_then(|facts| facts.item.as_ref())
                .map(|item| {
                    item.path
                        .iter()
                        .map(|segment| segment.title.as_str())
                        .collect::<Vec<_>>()
                        .join(" / ")
                })
                .filter(|path| !path.is_empty());
            inputs.push(Input {
                chat_id: chat.id.clone(),
                parent_id: chat.parent_chat_id.clone(),
                space_id: chat.space_id.clone(),
                title: facts
                    .as_ref()
                    .map(|facts| facts.title.clone())
                    .unwrap_or_else(|| "New session".to_owned()),
                state: run,
                since: session
                    .and_then(|s| s.started_at.or(Some(s.updated_at)))
                    .or(chat.last_message_at),
                activity: chat
                    .last_message_preview
                    .as_deref()
                    .map(|text| {
                        crate::transcript::single_line(&crate::message_source::preview(text))
                    })
                    .unwrap_or_default(),
                item_path,
                account: facts.as_ref().and_then(|facts| facts.account.clone()),
                model: facts.as_ref().and_then(|facts| facts.model.label.clone()),
                background,
                admin: state.admin.is_admin(&chat.id, crate::admin::now_ms()),
            });
        }
        inputs
    }

    pub(super) fn running_snapshot(&self, cx: &App) -> Snapshot {
        let state = self.state.read(cx);
        let spaces: Vec<(String, String)> = state
            .spaces
            .iter()
            .map(|space| {
                let name = space.name.clone().unwrap_or_else(|| {
                    std::path::Path::new(&space.path)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| space.path.clone())
                });
                (space.id.clone(), name)
            })
            .collect();
        running_chats::snapshot(
            &self.running_inputs(cx),
            &spaces,
            &self.running.toggled,
            Utc::now(),
        )
    }

    pub(crate) fn toggle_running_chats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.open {
            self.close_running_chats(window, cx);
            return;
        }
        let snapshot = self.running_snapshot(cx);
        self.running.selected = running_chats::reconcile(&snapshot, None);
        self.running.open = true;
        window.focus(&self.running.focus, cx);
        cx.notify();
    }

    pub(super) fn close_running_chats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.running.open) {
            return;
        }
        self.running.builds_log = None;
        self.running.builds_cancel_error = None;
        window.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    fn selected_running_row(&self, cx: &App) -> Option<Row> {
        let snapshot = self.running_snapshot(cx);
        match snapshot.find(self.running.selected.as_deref()?)? {
            Entry::Row(row) => Some(row.clone()),
            Entry::Fold { .. } => None,
        }
    }

    fn open_running_chat(&mut self, chat_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.running.open = false;
        self.open_chat(chat_id, cx);
        let _ = window;
    }

    fn open_running_chat_in_pane(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.running.open = false;
        self.open_chat_in_overview_pane(chat_id, cx);
    }

    fn toggle_running_fold(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.running.toggled.remove(key) {
            self.running.toggled.insert(key.to_owned());
        }
        cx.notify();
    }

    /// ↩ on a row opens it; on a fold line it folds or unfolds.
    fn activate_running(&mut self, new_pane: bool, window: &mut Window, cx: &mut Context<Self>) {
        let snapshot = self.running_snapshot(cx);
        let Some(entry) = self
            .running
            .selected
            .as_deref()
            .and_then(|key| snapshot.find(key))
            .cloned()
        else {
            return;
        };
        match entry {
            Entry::Row(row) if new_pane => self.open_running_chat_in_pane(row.chat_id, cx),
            Entry::Row(row) => self.open_running_chat(row.chat_id, window, cx),
            Entry::Fold { key, .. } => self.toggle_running_fold(&key, cx),
        }
    }

    fn interrupt_running_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_running_row(cx) {
            #[cfg(test)]
            {
                self.running.last_interrupt = Some(row.chat_id.clone());
            }
            self.composer
                .update(cx, |composer, cx| composer.interrupt_chat(row.chat_id, cx));
            cx.notify();
        }
    }

    pub(super) fn dismiss_finished_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| s.mark_chat_seen(&chat_id, cx));
        cx.notify();
    }

    fn dismiss_running_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_running_row(cx)
            && row.state == RunState::Finished
        {
            self.dismiss_finished_chat(row.chat_id, cx);
        }
    }

    /// → opens the fold under the highlight (or the coordinator's own); ← closes it.
    fn fold_running_selected(&mut self, open: bool, cx: &mut Context<Self>) {
        let snapshot = self.running_snapshot(cx);
        let Some(key) = self.running.selected.clone() else {
            return;
        };
        let fold_key = match snapshot.find(&key) {
            Some(Entry::Fold {
                key,
                open: now_open,
                ..
            }) if *now_open != open => key.clone(),
            Some(Entry::Row(row)) => {
                let folded_below = snapshot
                    .entries()
                    .any(|e| matches!(e, Entry::Fold { key, .. } if *key == row.chat_id));
                if open == folded_below {
                    row.chat_id.clone()
                } else {
                    return;
                }
            }
            _ => return,
        };
        self.toggle_running_fold(&fold_key, cx);
    }

    pub(super) fn handle_running_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        match key {
            "escape" => self.close_running_chats(window, cx),
            "up" | "down" => {
                let snapshot = self.running_snapshot(cx);
                self.running.selected = running_chats::step(
                    &snapshot,
                    self.running.selected.as_deref(),
                    if key == "up" { -1 } else { 1 },
                );
            }
            "enter" => self.activate_running(modifiers.secondary(), window, cx),
            "right" => self.fold_running_selected(true, cx),
            "left" => self.fold_running_selected(false, cx),
            "i" if !modifiers.platform && !modifiers.control && !modifiers.alt => {
                self.interrupt_running_selected(cx)
            }
            "d" | "backspace" | "delete"
                if !modifiers.platform && !modifiers.control && !modifiers.alt =>
            {
                self.dismiss_running_selected(cx)
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    // ----------------------------------------------------------------------
    // Pending build and restart
    // ----------------------------------------------------------------------

    /// Chats mid-turn right now (working, not waiting on the user).
    fn mid_turn_rows(&self, cx: &App) -> Vec<Row> {
        self.running_snapshot(cx)
            .entries()
            .filter_map(|entry| match entry {
                Entry::Row(row) if row.state == RunState::Working => Some(row.clone()),
                _ => None,
            })
            .collect()
    }

    /// The 1 s heartbeat: look for a newer installed build every few seconds
    /// and let an armed "restart when idle" fire.
    pub(super) fn running_tick(&mut self, cx: &mut Context<Self>) {
        // Boot once, then while entries remain (they clear when a turn completes).
        // (Not under test: shell tests with a fake engine count every request.)
        if cfg!(not(test))
            && self.running.ticks.is_multiple_of(INTERRUPTED_REFRESH_TICKS)
            && (self.running.ticks == 0 || !self.running.interrupted.is_empty())
        {
            self.refresh_interrupted(cx);
        }
        if !self.running.restart_enabled {
            self.running.ticks = self.running.ticks.wrapping_add(1);
            return;
        }
        self.running.ticks = self.running.ticks.wrapping_add(1);
        if self.running.ticks.is_multiple_of(BUILD_CHECK_EVERY_TICKS) {
            let installed = self.running.exe.as_deref().and_then(BuildStamp::of);
            self.observe_installed(installed, cx);
        }
        if self.running.plan.is_armed() {
            let mid_turn = self.mid_turn_rows(cx).len();
            if self.running.plan.tick(mid_turn) == RestartAction::Relaunch {
                self.relaunch_now(cx);
            }
        }
    }

    /// Record what the installed executable looks like now. A stamp unlike the
    /// launch stamp is a pending build; matching again (rolled back) clears it.
    pub(super) fn observe_installed(
        &mut self,
        installed: Option<BuildStamp>,
        cx: &mut Context<Self>,
    ) {
        let Some(launch) = self.running.launch else {
            return;
        };
        if build_watch::is_newer_installed(&launch, installed.as_ref()) {
            let stamp = installed.expect("newer implies a stamp");
            if self.running.pending.as_ref().map(|p| p.installed) == Some(stamp) {
                return;
            }
            self.running.pending = Some(Pending {
                installed: stamp,
                changes: None,
            });
            self.load_pending_changes(stamp, cx);
            cx.notify();
        } else if installed.is_some() && self.running.pending.take().is_some() {
            self.running.plan.build_gone();
            self.running.changes_task = None;
            cx.notify();
        }
    }

    fn load_pending_changes(&mut self, stamp: BuildStamp, cx: &mut Context<Self>) {
        let (Some(exe), Some(running)) = (self.running.exe.clone(), build_watch::running_build())
        else {
            return;
        };
        self.running.changes_task = Some(cx.spawn(async move |this, cx| {
            let changes = cx
                .background_executor()
                .spawn(async move { build_watch::changes_since(running, &exe) })
                .await;
            this.update(cx, |shell, cx| {
                if let Some(pending) = shell.running.pending.as_mut()
                    && pending.installed == stamp
                    && pending.changes != changes
                {
                    pending.changes = changes;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Re-read the engine's interrupted-runs ledger.
    pub(super) fn refresh_interrupted(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.running.interrupted_task = Some(cx.spawn(async move |this, cx| {
            let runs = engine
                .client()
                .call_as::<Vec<mast_proto::InterruptedRun>>(
                    methods::LIST_INTERRUPTED_RUNS,
                    serde_json::json!({}),
                )
                .await
                .unwrap_or_default();
            this.update(cx, |shell, cx| {
                if shell.running.interrupted != runs {
                    shell.running.interrupted = runs;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Resume (re-send the last message) or dismiss one ledger entry, or all.
    pub(super) fn handle_interrupted(
        &mut self,
        chat_ids: Vec<String>,
        resume: bool,
        cx: &mut Context<Self>,
    ) {
        // Optimistic: the entry is gone from the list at once; the engine's
        // answer (and the next refresh) is the truth.
        self.running
            .interrupted
            .retain(|run| !chat_ids.contains(&run.chat_id));
        cx.notify();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let method = if resume {
            methods::RESUME_INTERRUPTED_RUN
        } else {
            methods::DISMISS_INTERRUPTED_RUN
        };
        cx.spawn(async move |this, cx| {
            for chat_id in chat_ids {
                let _ = engine
                    .client()
                    .call(method, serde_json::json!({ "chatId": chat_id }))
                    .await;
            }
            this.update(cx, |shell, cx| shell.refresh_interrupted(cx))
                .ok();
        })
        .detach();
    }

    /// The newer installed build, for the menu bar item.
    pub(super) fn pending_build(&self) -> Option<crate::menu_bar::PendingBuild> {
        self.running
            .pending
            .as_ref()
            .map(|pending| crate::menu_bar::PendingBuild {
                changes: pending.changes.as_ref().map(Vec::len),
                armed: self.running.plan.is_armed(),
            })
    }

    pub(super) fn interrupted_block(&self, cx: &App) -> Option<running_chats::InterruptedBlock> {
        let state = self.state.read(cx);
        running_chats::interrupted_block(&self.running.interrupted, |chat_id| {
            state
                .chats
                .iter()
                .find(|chat| chat.id == chat_id && !chat.archived)
                .map(|chat| {
                    chat.title
                        .as_deref()
                        .map(crate::transcript::single_line)
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| "New session".to_owned())
                })
        })
    }

    pub(super) fn arm_restart_when_idle(&mut self, cx: &mut Context<Self>) {
        self.running.plan.arm();
        cx.notify();
    }

    fn request_restart_now(&mut self, cx: &mut Context<Self>) {
        let mid_turn = self.mid_turn_rows(cx).len();
        if self.running.plan.request_now(mid_turn) == RestartAction::Relaunch {
            self.relaunch_now(cx);
        }
        cx.notify();
    }

    fn confirm_restart(&mut self, cx: &mut Context<Self>) {
        if self.running.plan.confirm() == RestartAction::Relaunch {
            self.relaunch_now(cx);
        }
        cx.notify();
    }

    fn cancel_restart(&mut self, cx: &mut Context<Self>) {
        self.running.plan.cancel();
        cx.notify();
    }

    /// Save-guarded exit, then the detached relauncher and quit. Never
    /// relaunches under test.
    pub(super) fn relaunch_now(&mut self, cx: &mut Context<Self>) {
        if !self.prepare_exit(PendingExit::Relaunch, cx) {
            self.running.plan.cancel();
            return;
        }
        #[cfg(test)]
        {
            RELAUNCHES.with(|count| count.set(count.get() + 1));
        }
        #[cfg(not(test))]
        {
            if let mast_update::InstallKind::MacApp { bundle } = &self.install {
                mast_update::relaunch_app_after_exit(bundle);
                crate::app_menus::quit_after_save(cx);
            } else if cfg!(target_os = "linux") {
                if let Some(exe) = self.running.exe.as_deref() {
                    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
                    mast_update::relaunch_binary_after_exit(exe, &args);
                    crate::app_menus::quit_after_save(cx);
                } else {
                    self.running.plan.cancel();
                }
            } else {
                self.running.plan.cancel();
            }
        }
    }

    // ----------------------------------------------------------------------
    // Rendering
    // ----------------------------------------------------------------------

    /// The titlebar lamp: the lit mark, one click from the list.
    pub(super) fn render_running_lamp(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mark = self.logo(theme.appearance).w(px(12.0)).h(px(17.3));
        let open = self.running.open;
        div()
            .id("running-lamp")
            .debug_selector(|| "running-lamp".into())
            .flex_none()
            .ml(px(TITLEBAR_GROUP_GAP))
            .size(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .when(self.running.pending.is_some(), |el| {
                el.border_1().border_color(theme.accent)
            })
            .when(open, |el| el.bg(theme.glass_hover()))
            .hover(|el| el.bg(theme.glass_hover()))
            .occlude()
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                this.running.position = point(
                    (event.position().x - px(12.0)).max(px(8.0)),
                    event.position().y + px(18.0),
                );
                this.toggle_running_chats(window, cx);
            }))
            .child(mark)
            .into_any_element()
    }

    pub(super) fn render_running_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.running.open {
            return None;
        }
        let theme = Theme::of(cx).for_popup();
        let snapshot = self.running_snapshot(cx);
        self.running.selected =
            running_chats::reconcile(&snapshot, self.running.selected.as_deref());
        // The card fits the window below its anchor (8 px margin each side).
        // Everything between the headline and the key hints scrolls as one
        // body, so the Guided help never squeezes the chat list to nothing
        // and the strip is reached by scrolling rather than clipped.
        let card_max_height = (window.viewport_size().height
            - self.running.position.y
            - px(16.0))
        .max(px(CARD_MIN_HEIGHT));
        let selected = self.running.selected.clone();

        let mut list = div().id("running-list").flex().flex_col().flex_none();
        if snapshot.sections.is_empty() {
            list = list.child(
                div()
                    .px(px(10.0))
                    .py(px(14.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from("All idle")),
            );
        }
        for section in &snapshot.sections {
            list =
                list.child(self.render_running_section(section, selected.as_deref(), &theme, cx));
        }
        let builds = self.render_builds_block(&theme, cx);
        let has_builds = builds.is_some();
        let body = div()
            .id("running-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.running.scroll)
            .children(
                crate::components::explainer(&crate::guided_help::RUNNING, &theme, cx)
                    .map(|explainer| div().px(px(8.0)).child(explainer)),
            )
            // Builds come first (R10): the queue is the popover's busiest
            // question, then restarts, interruptions and the chat list.
            .children(builds)
            .children(self.render_restart_banner(&snapshot, &theme, cx))
            .children(self.render_interrupted_block(&theme, cx))
            .when(has_builds, |body| body.child(running_group_header(&theme, "Chats")))
            .child(list)
            // The Guided What / How / Use strip for the status surfaces.
            .children(crate::components::learn_strip(&crate::guided_help::STATUS, &theme, cx));
        let card = popover::popover_card(&theme)
            .w(px(CARD_WIDTH))
            .max_h(card_max_height)
            .flex()
            .flex_col()
            .track_focus(&self.running.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                this.handle_running_key(event, window, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                this.close_running_chats(window, cx);
            }))
            .child(
                div()
                    .flex_none()
                    .px(px(8.0))
                    .py(px(6.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text_muted)
                    .child(SharedString::from(snapshot.headline())),
            )
            .child(body)
            .child(div().flex_none().child(running_key_hints(&theme)));
        Some(popover::menu_at(
            "running-chats",
            self.running.position,
            card.into_any_element(),
            None,
        ))
    }

    /// The Space Builds panel: the device's build queue, with cancel, log and the owning chat.
    /// Absent while nothing has ever queued a build (no jobs, no quiet window).
    fn render_builds_block(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mut model = self.builds_model(cx)?;
        // Compact keeps the live queue only; finished builds stay in Minimal
        // and Guided.
        if !theme.ui_style.behavior.secondary_surfaces {
            model.recent.clear();
        }
        Some(build_watch::panel::render(
            &model,
            self.running.builds_log.as_ref(),
            self.running.builds_cancel_error.as_ref(),
            theme,
            cx,
            Self::handle_builds_action,
        ))
    }

    pub(super) fn builds_model(&self, cx: &App) -> Option<build_watch::jobs::PanelModel> {
        let now_ms = Utc::now().timestamp_millis();
        self.state.read(cx).build_jobs().panel(now_ms, &|chat_id| {
            self.chat_item_facts(chat_id, cx).map(|facts| facts.title.clone())
        })
    }

    fn handle_builds_action(
        &mut self,
        action: build_watch::panel::PanelAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use build_watch::panel::{LogBody, LogView, PanelAction};
        match action {
            PanelAction::OpenChat(chat_id) => self.open_running_chat(chat_id, window, cx),
            PanelAction::Cancel(job_id) => self.cancel_build(job_id, cx),
            PanelAction::ToggleLog(job_id) => {
                if self
                    .running
                    .builds_log
                    .as_ref()
                    .is_some_and(|log| log.job_id == job_id)
                {
                    self.running.builds_log = None;
                    cx.notify();
                    return;
                }
                let fetch = self
                    .state
                    .update(cx, |state, cx| state.fetch_build_log(&job_id, cx));
                let Some(fetch) = fetch else {
                    self.running.builds_log = Some(LogView {
                        job_id,
                        body: LogBody::Failed("Not connected to an engine.".to_owned()),
                    });
                    cx.notify();
                    return;
                };
                self.running.builds_log = Some(LogView {
                    job_id: job_id.clone(),
                    body: LogBody::Loading,
                });
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let body = match fetch.await {
                        Ok(tail) => LogBody::Text {
                            text: tail.text,
                            truncated: tail.truncated,
                        },
                        Err(error) => LogBody::Failed(error),
                    };
                    let _ = this.update(cx, |this, cx| {
                        if this
                            .running
                            .builds_log
                            .as_ref()
                            .is_some_and(|log| log.job_id == job_id)
                        {
                            this.running.builds_log = Some(LogView { job_id, body });
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
    }

    fn cancel_build(&mut self, job_id: String, cx: &mut Context<Self>) {
        self.running.builds_cancel_error = None;
        cx.notify();
        let cancel = self
            .state
            .update(cx, |state, cx| state.cancel_build_job(&job_id, cx));
        let Some(cancel) = cancel else {
            self.show_cancel_error(job_id, "Not connected to an engine.".to_owned(), cx);
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancel.await {
                let _ = this.update(cx, |this, cx| this.show_cancel_error(job_id, error, cx));
            }
        })
        .detach();
    }

    fn show_cancel_error(&mut self, job_id: String, error: String, cx: &mut Context<Self>) {
        self.running.builds_cancel_error =
            Some(build_watch::panel::CancelError { job_id, error });
        cx.notify();
    }

    /// Preview: the popover open with the failed build's log expanded.
    #[cfg(feature = "snapshot")]
    pub(crate) fn fixture_snapshot_builds(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use build_watch::panel::{LogBody, LogView};
        self.running.builds_log = Some(LogView {
            job_id: "job-5".to_owned(),
            body: LogBody::Text {
                text: "   Compiling mast-engine v0.3.0\nerror[E0308]: mismatched types\n  --> crates/engine/src/rpc.rs:3312:41\nerror: could not compile `mast-engine` (lib) due to 1 previous error".to_owned(),
                truncated: false,
            },
        });
        // Open beside the sidebar, not over it, so the rows' `queued #N` / `building` labels show.
        self.running.position = point(px(372.0), px(Theme::TITLEBAR_HEIGHT + 4.0));
        self.toggle_running_chats(window, cx);
    }

    /// Preview: the popover's body scrolled to its end, so the Guided Status
    /// strip below the chat list shows.
    #[cfg(feature = "snapshot")]
    pub(crate) fn fixture_snapshot_running_end(&mut self) {
        self.running.scroll.scroll_to_bottom();
    }

    /// "New build installed" with the restart controls. Only exists while a
    /// newer build is waiting; with none there is no restart UI at all.
    fn render_restart_banner(
        &self,
        snapshot: &Snapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pending = self.running.pending.as_ref()?;
        let mid_turn: Vec<&Row> = snapshot
            .entries()
            .filter_map(|entry| match entry {
                Entry::Row(row) if row.state == RunState::Working => Some(row),
                _ => None,
            })
            .collect();
        let clock = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(ms)
                .map(|at| at.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_default()
        };
        let summary = match pending.changes.as_deref() {
            Some(changes) if !changes.is_empty() => {
                let shown: Vec<&str> = changes.iter().take(6).map(|c| c.label.as_str()).collect();
                let more = changes.len().saturating_sub(shown.len());
                format!(
                    "Running the {} build. Missing: {}{} ({} change{}).",
                    self.running
                        .launch
                        .map(|l| clock(l.mtime_ms))
                        .unwrap_or_default(),
                    shown.join(", "),
                    if more > 0 {
                        format!(" +{more} more")
                    } else {
                        String::new()
                    },
                    changes.len(),
                    if changes.len() == 1 { "" } else { "s" },
                )
            }
            _ => format!(
                "Running the {} build.",
                self.running
                    .launch
                    .map(|l| clock(l.mtime_ms))
                    .unwrap_or_default()
            ),
        };
        let title = match pending.changes.as_deref() {
            Some(changes) if !changes.is_empty() => format!(
                "New build installed \u{b7} {} change{}",
                changes.len(),
                if changes.len() == 1 { "" } else { "s" }
            ),
            _ => "New build installed".to_owned(),
        };
        let mut banner =
            div()
                .mx(px(4.0))
                .mb(px(4.0))
                .px(px(10.0))
                .py(px(8.0))
                .gap(px(6.0))
                .flex()
                .flex_col()
                .rounded(px(popover::MENU_ITEM_RADIUS))
                .border_1()
                .border_color(theme.accent)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(SharedString::from(title)),
                        )
                        .child(div().text_color(theme.text_muted).child(SharedString::from(
                            format!("installed {}", clock(pending.installed.mtime_ms)),
                        ))),
                )
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(summary)),
                );
        let buttons = div().flex().flex_row().gap(px(6.0));
        banner = match self.running.plan.state {
            RestartState::Confirming => banner
                .child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(SharedString::from(format!(
                            "Restart now? {} chat{} mid-turn will be interrupted.",
                            mid_turn.len(),
                            if mid_turn.len() == 1 { " is" } else { "s are" }
                        ))),
                )
                .children(mid_turn.iter().take(6).map(|row| {
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .text_size(crate::typography::ui_rems(12.0))
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .child(SharedString::from(row.title.clone())),
                        )
                        .child(
                            div()
                                .text_color(theme.text_muted)
                                .child(SharedString::from(row.elapsed.clone())),
                        )
                }))
                .child(
                    buttons
                        .child(
                            running_button("restart-anyway", "Restart anyway", false, theme)
                                .on_click(cx.listener(|this, _, _, cx| this.confirm_restart(cx))),
                        )
                        .child(
                            running_button("restart-when-idle", "Restart when idle", true, theme)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.arm_restart_when_idle(cx)),
                                ),
                        )
                        .child(
                            running_button("restart-wait", "Wait", false, theme)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_restart(cx))),
                        ),
                ),
            RestartState::WhenIdle { .. } => banner
                .child(div().child(SharedString::from(format!(
                    "Restarting when idle \u{b7} {} working",
                    mid_turn.len()
                ))))
                .child(
                    buttons
                        .child(
                            running_button("restart-cancel", "Cancel", false, theme)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_restart(cx))),
                        )
                        .child(
                            running_button("restart-now", "Restart now\u{2026}", false, theme)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.request_restart_now(cx)),
                                ),
                        ),
                ),
            RestartState::Relaunching => banner.child(
                div()
                    .text_color(theme.text_muted)
                    .child(SharedString::from("Restarting\u{2026}")),
            ),
            RestartState::Idle if mid_turn.is_empty() => banner.child(
                buttons.child(
                    running_button("restart-now", "Restart", true, theme)
                        .on_click(cx.listener(|this, _, _, cx| this.request_restart_now(cx))),
                ),
            ),
            RestartState::Idle => banner.child(
                buttons
                    .child(
                        running_button("restart-when-idle", "Restart when idle", true, theme)
                            .on_click(cx.listener(|this, _, _, cx| this.arm_restart_when_idle(cx))),
                    )
                    .child(
                        running_button("restart-now", "Restart now\u{2026}", false, theme)
                            .on_click(cx.listener(|this, _, _, cx| this.request_restart_now(cx))),
                    ),
            ),
        };
        Some(banner.into_any_element())
    }

    /// "Restarted 09:41 · 4 interrupted": only exists while the ledger has
    /// entries for chats that still exist.
    fn render_interrupted_block(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let block = self.interrupted_block(cx)?;
        let at = chrono::DateTime::from_timestamp_millis(block.restarted_at_ms)
            .map(|at| at.with_timezone(&chrono::Local).format("%H:%M").to_string())
            .unwrap_or_default();
        let all_decide: Vec<String> = block
            .needs_decision
            .iter()
            .map(|r| r.chat_id.clone())
            .collect();
        let all: Vec<String> = block
            .resumed
            .iter()
            .chain(&block.needs_decision)
            .map(|r| r.chat_id.clone())
            .collect();
        let row = |r: &running_chats::InterruptedRow, decide: bool, cx: &mut Context<Self>| {
            let (resume_id, dismiss_id, open_id) =
                (r.chat_id.clone(), r.chat_id.clone(), r.chat_id.clone());
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(3.0))
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "interrupted-open-{}",
                            r.chat_id
                        )))
                        .flex_1()
                        .min_w_0()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_running_chat(open_id.clone(), window, cx)
                        }))
                        .child(
                            div()
                                .truncate()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child(SharedString::from(r.title.clone())),
                        )
                        .child(
                            div()
                                .text_size(crate::typography::ui_rems(11.0))
                                .text_color(theme.text_faint)
                                .child(SharedString::from(running_chats::outcome_label(r.outcome))),
                        ),
                )
                .children(decide.then(|| {
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(4.0))
                        .child(
                            running_button(
                                SharedString::from(format!("interrupted-resume-{}", r.chat_id)),
                                "Resume",
                                true,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.handle_interrupted(vec![resume_id.clone()], true, cx)
                                },
                            )),
                        )
                        .child(
                            running_button(
                                SharedString::from(format!("interrupted-dismiss-{}", r.chat_id)),
                                "Dismiss",
                                false,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.handle_interrupted(vec![dismiss_id.clone()], false, cx)
                                },
                            )),
                        )
                }))
        };
        let mut el = div()
            .mx(px(4.0))
            .mb(px(4.0))
            .py(px(6.0))
            .flex()
            .flex_col()
            .rounded(px(popover::MENU_ITEM_RADIUS))
            .border_1()
            .border_color(theme.warning)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .pb(px(2.0))
                    .child(
                        div()
                            .flex_1()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(SharedString::from(format!(
                                "Restarted {at} \u{b7} {} interrupted",
                                block.total()
                            ))),
                    )
                    .children((block.needs_decision.len() > 1).then(|| {
                        running_button(
                            SharedString::from("interrupted-resume-all"),
                            "Resume all",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.handle_interrupted(all_decide.clone(), true, cx)
                        }))
                    }))
                    .child(
                        running_button(
                            SharedString::from("interrupted-dismiss-all"),
                            "Dismiss",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.handle_interrupted(all.clone(), false, cx)
                        })),
                    ),
            );
        if !block.needs_decision.is_empty() {
            el = el.child(interrupted_label(
                "Needs a decision",
                block.needs_decision.len(),
                theme,
            ));
            for r in &block.needs_decision {
                el = el.child(row(r, true, cx));
            }
        }
        if !block.resumed.is_empty() {
            el = el.child(interrupted_label(
                "Resumed automatically",
                block.resumed.len(),
                theme,
            ));
            for r in &block.resumed {
                el = el.child(row(r, false, cx));
            }
        }
        Some(el.into_any_element())
    }

    fn render_running_section(
        &self,
        section: &Section,
        selected: Option<&str>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = format!("{} \u{b7} {}", section.label, section.count);
        let urgent = section.kind == SectionKind::NeedsYou;
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(8.0))
                    .pt(px(8.0))
                    .pb(px(2.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(if urgent {
                        crate::status_style::status_style(crate::status_style::Status::Waiting, theme.appearance).color
                    } else {
                        theme.text_faint
                    })
                    .child(SharedString::from(label)),
            )
            .children(section.entries.iter().map(|entry| {
                let active = selected == Some(entry.key().as_str());
                match entry {
                    Entry::Row(row) => self.render_running_row(row, active, theme, cx),
                    Entry::Fold { key, hidden, open } => {
                        let toggle = key.clone();
                        popover::menu_row_nav(theme, false, active, format!("running-fold-{key}"))
                            .id(SharedString::from(format!("running-fold-{key}")))
                            .pl(px(24.0))
                            .text_color(theme.text_muted)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_running_fold(&toggle, cx)
                            }))
                            .child(SharedString::from(format!(
                                "{} {hidden} more",
                                if *open { "\u{25be}" } else { "\u{25b8}" }
                            )))
                    }
                    .into_any_element(),
                }
            }))
            .into_any_element()
    }

    fn render_running_row(
        &self,
        row: &Row,
        active: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status = crate::status_style::Status::from(row.state);
        let indicator = crate::components::shell_parts::activity_indicator(status, format!("running-status-{}", row.chat_id), theme, cx.entity_id(), cx);
        let meta = [
            row.item_path.clone(),
            row.account.clone(),
            row.model.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" \u{b7} ");
        let activity = if row.state == RunState::IdleBackground {
            format!("idle \u{b7} {} background running", row.background)
        } else {
            row.activity.clone()
        };
        let chat_id = row.chat_id.clone();
        let pane_id = row.chat_id.clone();
        let changes_id = row.chat_id.clone();
        let dismiss_id = row.chat_id.clone();
        let finished = row.state == RunState::Finished;
        let changes_branch = self.state.read(cx).chats.iter()
            .find(|chat| chat.id == row.chat_id)
            .and_then(|chat| chat.branch.clone());
        let failed = self
            .state
            .read(cx)
            .session_for(&row.chat_id)
            .is_some_and(|s| s.last_turn_tool_failures.is_some());
        popover::menu_row_nav(theme, false, active, format!("running-row-{}", row.chat_id))
            .id(SharedString::from(format!("running-row-{}", row.chat_id)))
            .items_start()
            .pl(px(8.0 + 16.0 * f32::from(row.depth)))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.modifiers().secondary() {
                        this.open_running_chat_in_pane(pane_id.clone(), cx);
                    } else {
                        this.open_running_chat(chat_id.clone(), window, cx);
                    }
                }),
            )
            .child(
                div().mt(px(5.0)).child(indicator),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(SharedString::from(row.title.clone())),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("running-changes-{}", row.chat_id)))
                                    .text_color(theme.text_dim)
                                    .cursor_pointer()
                                    .child("Changes")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.close_running_chats(window, cx);
                                        this.open_request_diff(changes_id.clone(), changes_branch.clone(), cx);
                                    })),
                            )
                            .when(finished, |el| {
                                el.child(
                                    div()
                                        .debug_selector({
                                            let selector =
                                                format!("running-finished-{}", row.chat_id);
                                            move || selector.clone()
                                        })
                                        .text_color(
                                            crate::status_style::status_style(
                                                crate::status_style::Status::Done,
                                                theme.appearance,
                                            )
                                            .color,
                                        )
                                        .text_size(crate::typography::ui_rems(10.5))
                                        .child("finished"),
                                )
                                .child(
                                    running_button(
                                        SharedString::from(format!(
                                            "running-dismiss-{}",
                                            row.chat_id
                                        )),
                                        "Dismiss",
                                        false,
                                        theme,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.dismiss_finished_chat(dismiss_id.clone(), cx);
                                    })),
                                )
                            })
                            .when(row.state == RunState::Awaiting || failed, |el| {
                                let (label, color) = if row.state == RunState::Awaiting {
                                    ("waiting for input", crate::status_style::status_style(crate::status_style::Status::Waiting, theme.appearance).color)
                                } else {
                                    ("tool calls failed", crate::status_style::status_style(crate::status_style::Status::Errored, theme.appearance).color)
                                };
                                el.child(
                                    div()
                                        .debug_selector({
                                            let selector =
                                                format!("running-stalled-{}", row.chat_id);
                                            move || selector.clone()
                                        })
                                        .text_color(color)
                                        .text_size(crate::typography::ui_rems(10.5))
                                        .child(label),
                                )
                            })
                            .when(row.admin, |el| {
                                el.child(
                                    div()
                                        .debug_selector({
                                            let selector = format!("running-admin-{}", row.chat_id);
                                            move || selector.clone()
                                        })
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(3.0))
                                        .text_size(crate::typography::ui_rems(11.0))
                                        .text_color(theme.warning)
                                        .child(
                                            icon(icons::SHIELD)
                                                .size(px(11.0))
                                                .text_color(theme.warning),
                                        )
                                        .child("Admin"),
                                )
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(row.elapsed.clone())),
                            ),
                    )
                    .children((!activity.is_empty()).then(|| {
                        div()
                            .truncate()
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(activity))
                    }))
                    .children((!meta.is_empty()).then(|| {
                        div()
                            .truncate()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_faint)
                            .child(SharedString::from(meta))
                    })),
            )
            .into_any_element()
    }
}

fn running_key_hints(theme: &Theme) -> AnyElement {
    let hint = |keys: String, what: &'static str| {
        div()
            .flex()
            .flex_row()
            .gap(px(4.0))
            .child(div().text_color(theme.text_muted).child(keys))
            .child(div().child(what))
    };
    div()
        .flex()
        .flex_row()
        .gap(px(12.0))
        .px(px(8.0))
        .pt(px(6.0))
        .pb(px(2.0))
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(theme.text_faint)
        .child(hint("\u{2191}\u{2193}".into(), "move"))
        .child(hint(crate::settings::badge_combo("enter"), "open"))
        .child(hint(crate::settings::badge_combo("mod-enter"), "in pane"))
        .child(hint("I".into(), "interrupt"))
        .child(hint("D".into(), "dismiss"))
        .into_any_element()
}

/// A group header inside the running popover, matching the Builds block's
/// title (R10).
fn running_group_header(theme: &Theme, label: &'static str) -> gpui::Div {
    div()
        .debug_selector(move || format!("running-group-{label}"))
        .px(px(8.0))
        .pt(px(8.0))
        .pb(px(2.0))
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text_faint)
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_watch::BuildStamp;
    use mast_proto::{SessionStatus, WorkspaceScope};

    fn test_shell<'a>(
        cx: &'a mut gpui::TestAppContext,
        dir: &std::path::Path,
    ) -> (Entity<Shell>, &'a mut gpui::VisualTestContext) {
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::default());
            crate::app_menus::init(cx);
        });
        let data_dir = dir.to_path_buf();
        cx.add_window_view(move |_, cx| {
            let state = cx.new(|_| AppState::new());
            state.update(cx, |state, _| {
                state.connection = crate::state::ConnectionStatus::Ready;
                state.workspace_scope = Some(WorkspaceScope::Local);
                state.auth = Some(mast_proto::AuthState::SignedOut);
            });
            Shell::new(
                state,
                EngineBootConfig {
                    data_dir: data_dir.clone(),
                    ipc_port: 0,
                    edge_url: "http://127.0.0.1:1".into(),
                    edge_token: None,
                    org_id: None,
                    workos_client_id: None,
                    default_harness: mast_proto::HarnessId::Mock,
                },
                cx,
            )
        })
    }

    fn chat(id: &str, parent: Option<&str>) -> mast_proto::Chat {
        mast_proto::Chat {
            id: id.into(),
            device_id: "d".into(),
            title: Some(format!("Chat {id}")),
            archived: false,
            cwd: None,
            branch: None,
            checkout_id: None,
            source_context: None,
            config: None,
            last_message_preview: Some("cargo test".into()),
            last_message_at: None,
            created_at: chrono::Utc::now(),
            harness_session_id: None,
            harness_session_cwd: None,
            actual_model: None,
            scheduled_task: None,
            scheduled_task_info: None,
            standing_role_successor: None,
            launch_role: None,
            hand_off_from: None,
            parent_chat_id: parent.map(str::to_owned),
            side_of: None,
            followup_of: None,
            side_absorbed_through: None,
            space_id: None,
            last_seen_at: None,
            room_gen: None,
            linked_pr_url: None,
            linked_pr_source: None,
            linked_ticket_id: None,
            linked_ticket_source: None,
        }
    }

    fn session(id: &str, status: SessionStatus, mins_ago: i64) -> mast_proto::Session {
        mast_proto::Session {
            last_completed_turn: None,
            awaiting_input: None,
            last_turn_tool_failures: None, todo_progress: None, job_wait: None,
            chat_id: id.into(),
            device_id: "d".into(),
            status,
            started_at: Some(chrono::Utc::now() - chrono::Duration::minutes(mins_ago)),
            updated_at: chrono::Utc::now(),
        }
    }

    /// `n` chats: chat 0 awaits input, the rest work, chats 1.. hang under chat 1.
    fn seed(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, n: usize) {
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        state.update(cx, |state, _| {
            state.chats = (0..n)
                .map(|i| chat(&format!("c{i}"), (i > 1).then_some("c1")))
                .collect();
            state.sessions = (0..n)
                .map(|i| {
                    let status = if i == 0 {
                        SessionStatus::AwaitingInput
                    } else {
                        SessionStatus::Working
                    };
                    session(&format!("c{i}"), status, 5 + i as i64)
                })
                .collect();
        });
    }

    fn key(name: &str) -> gpui::KeyDownEvent {
        gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse(name).unwrap(),
            is_held: false,
            prefer_character_input: false,
        }
    }

    fn press(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, name: &str) {
        shell.update_in(cx, |shell, window, cx| {
            shell.handle_running_key(&key(name), window, cx)
        });
    }

    fn selected(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) -> Option<String> {
        shell.read_with(cx, |shell, _| shell.running.selected.clone())
    }

    fn redraw(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
    }

    fn build_job(id: &str, chat: &str, state: mast_proto::BuildJobState) -> mast_proto::BuildJobView {
        mast_proto::BuildJobView {
            job_id: id.into(),
            space_id: "space".into(),
            chat_id: chat.into(),
            argv: vec!["cargo".into(), "check".into()],
            state,
            created_at: chrono::Utc::now().timestamp_millis(),
            ..Default::default()
        }
    }

    fn set_build_jobs(
        shell: &Entity<Shell>,
        cx: &mut gpui::VisualTestContext,
        jobs: Vec<mast_proto::BuildJobView>,
    ) {
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        state.update(cx, |state, _| {
            state.set_test_build_jobs(mast_proto::BuildJobsSnapshot {
                space_id: "space".into(),
                jobs,
                quiet_window_active: false,
            })
        });
    }

    #[gpui::test]
    fn build_watch_panel_is_absent_until_a_build_job_exists(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 2);
        shell.update_in(cx, |shell, window, cx| shell.toggle_running_chats(window, cx));
        redraw(cx);
        assert!(cx.debug_bounds("builds-panel").is_none());
        shell.read_with(cx, |shell, cx| {
            assert!(shell.state.read(cx).build_jobs().is_empty());
        });
    }

    #[gpui::test]
    fn build_watch_panel_lists_jobs_and_an_idle_chat_waiting_on_one_counts_as_background(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 2);
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        // c1 finished its turn and waits on a build: idle, with one background process.
        state.update(cx, |state, _| state.sessions[1].status = SessionStatus::Idle);
        let mut queued = build_job("job-q", "c0", mast_proto::BuildJobState::Queued);
        queued.position = Some(2);
        set_build_jobs(
            &shell,
            cx,
            vec![build_job("job-r", "c1", mast_proto::BuildJobState::Running), queued],
        );
        shell.update_in(cx, |shell, window, cx| shell.toggle_running_chats(window, cx));
        redraw(cx);
        assert!(cx.debug_bounds("builds-panel").is_some());
        assert!(cx.debug_bounds("build-row-job-r").is_some());
        assert!(cx.debug_bounds("build-row-job-q").is_some());
        shell.read_with(cx, |shell, cx| {
            let snapshot = shell.running_snapshot(cx);
            let Some(Entry::Row(row)) = snapshot.find("c1") else {
                panic!("the idle chat is listed");
            };
            assert_eq!(row.state, RunState::IdleBackground);
            assert_eq!(row.background, 1);
            let badges = shell.state.read(cx).build_jobs();
            assert_eq!(badges.badge("c1").unwrap().label(), "building");
            assert_eq!(badges.badge("c0").unwrap().label(), "queued #2");
        });
    }

    #[gpui::test]
    fn build_watch_an_unread_finished_turn_waiting_on_a_build_is_not_finished_yet(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 2);
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        // c1 finished its turn and nobody has read it: it is never marked seen.
        state.update(cx, |state, _| {
            state.sessions[1].status = SessionStatus::Idle;
            state.chats[1].last_message_at = Some(chrono::Utc::now());
        });
        let row_state = |cx: &mut gpui::VisualTestContext| {
            shell.read_with(cx, |shell, cx| {
                let Some(Entry::Row(row)) = shell.running_snapshot(cx).find("c1").cloned() else {
                    panic!("the chat is listed");
                };
                row.state
            })
        };
        assert_eq!(row_state(cx), RunState::Finished);
        let mut queued = build_job("job-q", "c1", mast_proto::BuildJobState::Queued);
        queued.position = Some(2);
        set_build_jobs(&shell, cx, vec![queued]);
        assert_eq!(row_state(cx), RunState::IdleBackground);
        state.read_with(cx, |state, _| {
            let chat = &state.chats[1];
            assert!(chat.unseen());
            let status = state.display_status_for(chat, chrono::Utc::now());
            assert_eq!(status, mast_proto::ChatIndicator::Completed);
            let badge = state.build_jobs().row_badge(status, "c1");
            assert_eq!(badge.map(|badge| badge.label()), Some("queued #2"));
        });
        // The build ends: the unread turn reads finished again.
        set_build_jobs(
            &shell,
            cx,
            vec![build_job("job-q", "c1", mast_proto::BuildJobState::Succeeded)],
        );
        assert_eq!(row_state(cx), RunState::Finished);
    }

    #[gpui::test]
    fn build_watch_actions_toggle_the_log_open_the_chat_and_close_the_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::build_watch::panel::{LogBody, PanelAction};
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 2);
        set_build_jobs(
            &shell,
            cx,
            vec![build_job("job-r", "c1", mast_proto::BuildJobState::Running)],
        );
        shell.update_in(cx, |shell, window, cx| shell.toggle_running_chats(window, cx));
        // No engine in tests: the log says so instead of hanging on "Loading".
        shell.update_in(cx, |shell, window, cx| {
            shell.handle_builds_action(PanelAction::ToggleLog("job-r".into()), window, cx)
        });
        shell.read_with(cx, |shell, _| {
            let log = shell.running.builds_log.as_ref().expect("log open");
            assert_eq!(log.job_id, "job-r");
            assert!(matches!(log.body, LogBody::Failed(_)));
        });
        redraw(cx);
        assert!(cx.debug_bounds("build-log-body-job-r").is_some());
        shell.update_in(cx, |shell, window, cx| {
            shell.handle_builds_action(PanelAction::ToggleLog("job-r".into()), window, cx)
        });
        shell.read_with(cx, |shell, _| assert!(shell.running.builds_log.is_none()));
        // A Cancel that cannot be sent says so under the job's row.
        shell.update_in(cx, |shell, window, cx| {
            shell.handle_builds_action(PanelAction::Cancel("job-r".into()), window, cx)
        });
        shell.read_with(cx, |shell, _| {
            let failed = shell.running.builds_cancel_error.as_ref().expect("error shown");
            assert_eq!(failed.job_id, "job-r");
            assert!(!failed.error.is_empty());
        });
        redraw(cx);
        assert!(cx.debug_bounds("build-cancel-error-job-r").is_some());
        shell.update_in(cx, |shell, window, cx| {
            shell.handle_builds_action(PanelAction::OpenChat("c1".into()), window, cx)
        });
        shell.read_with(cx, |shell, _| assert!(!shell.running.open));
    }

    #[gpui::test]
    fn popover_marks_waiting_and_idle_failed_workers(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 2);
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        state.update(cx, |state, _| {
            state.sessions[1].status = SessionStatus::Idle;
            state.sessions[1].last_turn_tool_failures = Some(mast_proto::ToolFailures {
                count: 1,
                tools: vec!["bind_chat_worktree".into()],
            });
        });
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        assert!(cx.debug_bounds("running-stalled-c0").is_some());
        assert!(cx.debug_bounds("running-stalled-c1").is_some());
    }

    #[gpui::test]
    fn a_chat_its_successor_carries_on_stops_needing_you_in_the_popover_the_lamp_and_the_badge(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::status_light::{AppLight, summarize_state};
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        state.update(cx, |state, _| {
            // c0 hit a usage limit and was continued by c1, which works; c2 is errored on its own.
            let mut successor = chat("c1", None);
            successor.hand_off_from = Some("c0".into());
            state.chats = vec![chat("c0", None), successor, chat("c2", None)];
            state.sessions = vec![
                session("c0", SessionStatus::Errored, 30),
                session("c1", SessionStatus::Working, 5),
                session("c2", SessionStatus::Errored, 10),
            ];
        });
        let (needs_you, badge, light) = shell.read_with(cx, |shell, cx| {
            let snapshot = shell.running_snapshot(cx);
            let summary = summarize_state(shell.state.read(cx), chrono::Utc::now());
            (snapshot.needs_you, summary.badge, summary.light)
        });
        assert_eq!(needs_you, 1, "only the chat nobody carries on");
        assert_eq!(badge as usize, needs_you, "the badge and the pop-up count the same chats");
        assert_eq!(light, AppLight::Error);
        // Archiving the successor makes the stalled chat need the user again.
        state.update(cx, |state, _| state.chats[1].archived = true);
        let needs_you = shell.read_with(cx, |shell, cx| shell.running_snapshot(cx).needs_you);
        assert_eq!(needs_you, 2);
        // With the other chat settled too, nothing is left and the lamp is quiet.
        state.update(cx, |state, _| {
            state.sessions[0].status = SessionStatus::Idle;
            state.sessions[2].status = SessionStatus::Idle;
        });
        let (needs_you, summary) = shell.read_with(cx, |shell, cx| {
            (shell.running_snapshot(cx).needs_you, summarize_state(shell.state.read(cx), chrono::Utc::now()))
        });
        assert_eq!((needs_you, summary.badge), (0, 0));
    }

    #[gpui::test]
    fn zero_chats_opens_an_empty_list_with_no_restart_ui(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        shell.read_with(cx, |shell, cx| {
            assert!(shell.running.open);
            let snapshot = shell.running_snapshot(cx);
            assert_eq!(snapshot.headline(), "Nothing running");
            assert_eq!(shell.running.selected, None);
            assert!(
                shell.running.pending.is_none(),
                "no pending build, no banner"
            );
        });
        press(&shell, cx, "down");
        press(&shell, cx, "enter");
        press(&shell, cx, "i");
        press(&shell, cx, "escape");
        shell.read_with(cx, |shell, _| assert!(!shell.running.open));
    }

    #[gpui::test]
    fn three_chats_group_navigate_open_and_interrupt(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 3);
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        shell.read_with(cx, |shell, cx| {
            let snapshot = shell.running_snapshot(cx);
            assert_eq!(snapshot.headline(), "3 running \u{b7} 1 need you");
            assert_eq!(snapshot.sections[0].kind, SectionKind::NeedsYou);
            // The awaiting chat is first and selected; the rest follow in a
            // Space-less group with the child under its coordinator.
            assert_eq!(shell.running.selected.as_deref(), Some("c0"));
        });
        press(&shell, cx, "down");
        assert_eq!(selected(&shell, cx).as_deref(), Some("c1"));
        press(&shell, cx, "down");
        assert_eq!(selected(&shell, cx).as_deref(), Some("c2"));
        press(&shell, cx, "down");
        assert_eq!(selected(&shell, cx).as_deref(), Some("c0"), "wraps");
        press(&shell, cx, "up");
        assert_eq!(selected(&shell, cx).as_deref(), Some("c2"), "wraps back");

        press(&shell, cx, "i");
        let interrupted = shell.read_with(cx, |shell, _| shell.running.last_interrupt.clone());
        assert_eq!(
            interrupted.as_deref(),
            Some("c2"),
            "I interrupts the highlighted chat"
        );

        press(&shell, cx, "up");
        press(&shell, cx, "enter");
        shell.read_with(cx, |shell, cx| {
            assert!(!shell.running.open, "opening closes the popover");
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("c1"));
        });
    }

    #[gpui::test]
    fn mod_enter_opens_the_highlighted_chat(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 3);
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        press(&shell, cx, "down");
        assert_eq!(selected(&shell, cx).as_deref(), Some("c1"));
        // ⌘↩ on macOS, Ctrl+Enter elsewhere (`Modifiers::secondary`).
        press(&shell, cx, &crate::settings::platform_combo("mod-enter"));
        cx.run_until_parked();
        shell.read_with(cx, |shell, cx| {
            assert!(!shell.running.open, "opening closes the popover");
            // The Overview lives in the sidebar, so the chat opens on the
            // chat route rather than in an Overview chat panel.
            assert!(matches!(shell.route, Route::Chat));
            let page = shell
                .overview_page
                .as_ref()
                .expect("the overview page exists");
            assert!(!page.read(cx).is_chat_panel_open());
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("c1"));
        });
    }

    #[gpui::test]
    fn an_admin_chat_row_shows_the_admin_marker_and_others_do_not(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 3);
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        state.update(cx, |state, _| {
            state.admin.set_grants(vec![mast_proto::AdminGrant {
                chat_id: "c1".into(),
                space_id: "s1".into(),
                granted_at_ms: 0,
                expires_at_ms: None,
                skip_bulk_confirmation: false,
            }]);
        });
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        shell.read_with(cx, |shell, cx| {
            let snapshot = shell.running_snapshot(cx);
            let admin: Vec<(String, bool)> = snapshot
                .entries()
                .filter_map(|entry| match entry {
                    Entry::Row(row) => Some((row.chat_id.clone(), row.admin)),
                    _ => None,
                })
                .collect();
            assert!(admin.contains(&("c1".to_owned(), true)), "{admin:?}");
            assert!(admin.contains(&("c0".to_owned(), false)), "{admin:?}");
        });
        assert!(cx.debug_bounds("running-admin-c1").is_some());
        assert!(cx.debug_bounds("running-admin-c0").is_none());
        assert!(cx.debug_bounds("running-admin-c2").is_none());
    }

    #[gpui::test]
    fn fifteen_chats_fold_and_unfold_from_the_keyboard(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 15);
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        let count = |shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext| {
            shell.read_with(cx, |shell, cx| shell.running_snapshot(cx).entries().count())
        };
        // c0 (needs you), c1 with 13 children folded behind one line.
        assert_eq!(count(&shell, cx), 3);
        press(&shell, cx, "down"); // c1
        press(&shell, cx, "right");
        assert_eq!(
            count(&shell, cx),
            15,
            "→ unfolds the coordinator's children"
        );
        press(&shell, cx, "left");
        assert_eq!(count(&shell, cx), 3, "← folds them again");
        press(&shell, cx, "down"); // the fold line
        press(&shell, cx, "enter");
        assert_eq!(count(&shell, cx), 15, "↩ on the fold line toggles it");
        redraw(cx);
    }

    #[gpui::test]
    fn a_newer_installed_build_shows_restart_controls_and_nothing_else_does(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 3);
        let launch = BuildStamp {
            inode: 1,
            mtime_ms: 1_000,
            len: 10,
        };
        shell.update(cx, |shell, cx| {
            shell.running.launch = Some(launch);
            shell.observe_installed(Some(launch), cx);
            assert!(shell.running.pending.is_none(), "same build: no pending");
            shell.observe_installed(None, cx);
            assert!(shell.running.pending.is_none(), "unreadable: no pending");
        });
        let newer = BuildStamp {
            inode: 2,
            mtime_ms: 2_000,
            len: 11,
        };
        shell.update(cx, |shell, cx| shell.observe_installed(Some(newer), cx));
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        shell.read_with(cx, |shell, _| {
            assert_eq!(
                shell.running.pending.as_ref().map(|p| p.installed),
                Some(newer)
            );
        });
        // Rolled back to the launch build: the banner and any plan go away.
        shell.update(cx, |shell, cx| {
            shell.running.plan.arm();
            shell.observe_installed(Some(launch), cx);
            assert!(shell.running.pending.is_none());
            assert_eq!(shell.running.plan.state, RestartState::Idle);
        });
        redraw(cx);
    }

    #[gpui::test]
    fn restart_now_confirms_when_chats_are_mid_turn_and_never_really_relaunches(
        cx: &mut gpui::TestAppContext,
    ) {
        RELAUNCHES.with(|count| count.set(0));
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 3);
        shell.update(cx, |shell, cx| shell.request_restart_now(cx));
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.running.plan.state, RestartState::Confirming);
        });
        assert_eq!(RELAUNCHES.with(|count| count.get()), 0);
        shell.update(cx, |shell, cx| shell.cancel_restart(cx));
        shell.update(cx, |shell, cx| {
            shell.request_restart_now(cx);
            shell.confirm_restart(cx);
        });
        assert_eq!(RELAUNCHES.with(|count| count.get()), 1, "Restart anyway");
    }

    #[gpui::test]
    fn restart_when_idle_waits_for_the_last_turn_to_end(cx: &mut gpui::TestAppContext) {
        RELAUNCHES.with(|count| count.set(0));
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 3);
        shell.update(cx, |shell, cx| {
            shell.running.restart_enabled = true;
            shell.arm_restart_when_idle(cx);
            shell.running_tick(cx);
            shell.running_tick(cx);
        });
        assert_eq!(
            RELAUNCHES.with(|count| count.get()),
            0,
            "chats still working"
        );
        // Every chat finishes.
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        state.update(cx, |state, _| {
            for session in &mut state.sessions {
                session.status = SessionStatus::Idle;
            }
        });
        shell.update(cx, |shell, cx| shell.running_tick(cx));
        assert_eq!(
            RELAUNCHES.with(|count| count.get()),
            0,
            "one quiet tick is not enough"
        );
        shell.update(cx, |shell, cx| shell.running_tick(cx));
        assert_eq!(RELAUNCHES.with(|count| count.get()), 1);
    }

    #[gpui::test]
    fn restart_with_nothing_mid_turn_is_one_click(cx: &mut gpui::TestAppContext) {
        RELAUNCHES.with(|count| count.set(0));
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        shell.update(cx, |shell, cx| shell.request_restart_now(cx));
        assert_eq!(RELAUNCHES.with(|count| count.get()), 1);
    }

    #[gpui::test]
    fn the_interrupted_block_lists_existing_chats_and_clears_when_handled(
        cx: &mut gpui::TestAppContext,
    ) {
        use mast_proto::{InterruptedOutcome, InterruptedRun};
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, 3);
        let run = |id: &str, outcome| InterruptedRun {
            chat_id: id.into(),
            interrupted_at_ms: 1_000,
            outcome,
        };
        shell.update(cx, |shell, _| {
            shell.running.interrupted = vec![
                run("c1", InterruptedOutcome::Resumed),
                run("c2", InterruptedOutcome::Exhausted),
                run("deleted", InterruptedOutcome::Exhausted),
            ];
        });
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        shell.read_with(cx, |shell, cx| {
            let block = shell.interrupted_block(cx).unwrap();
            assert_eq!(block.total(), 2, "a deleted chat is not listed");
            assert_eq!(block.needs_decision[0].chat_id, "c2");
        });
        // No engine in tests: the click still clears the entry from the list.
        shell.update(cx, |shell, cx| {
            shell.handle_interrupted(vec!["c2".into()], true, cx)
        });
        shell.read_with(cx, |shell, cx| {
            let block = shell.interrupted_block(cx).unwrap();
            assert!(block.needs_decision.is_empty());
            assert_eq!(block.resumed.len(), 1);
        });
        shell.update(cx, |shell, cx| {
            shell.handle_interrupted(vec!["c1".into()], false, cx)
        });
        shell.read_with(cx, |shell, cx| {
            assert!(shell.interrupted_block(cx).is_none())
        });
        redraw(cx);
    }

    #[gpui::test]
    fn finished_chats_stay_until_dismissed_or_opened(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        state.update(cx, |state, _| {
            let mut c0 = chat("c0", None);
            c0.last_message_at = Some(chrono::Utc::now() - chrono::Duration::minutes(3));
            let mut c1 = chat("c1", None);
            c1.last_message_at = Some(chrono::Utc::now() - chrono::Duration::minutes(1));
            state.chats = vec![c0, c1];
            state.sessions = vec![
                session("c0", SessionStatus::Idle, 3),
                session("c1", SessionStatus::Idle, 1),
            ];
        });
        shell.update_in(cx, |shell, window, cx| {
            shell.toggle_running_chats(window, cx)
        });
        redraw(cx);
        assert!(cx.debug_bounds("running-finished-c0").is_some());
        assert!(cx.debug_bounds("running-finished-c1").is_some());
        shell.read_with(cx, |shell, cx| {
            let snapshot = shell.running_snapshot(cx);
            assert_eq!(snapshot.headline(), "2 finished");
            assert_eq!(shell.running.selected.as_deref(), Some("c0"));
        });

        // Dismiss c0 via keyboard (`d`).
        press(&shell, cx, "d");
        redraw(cx);
        assert!(cx.debug_bounds("running-finished-c0").is_none());
        assert!(cx.debug_bounds("running-finished-c1").is_some());
        shell.read_with(cx, |shell, cx| {
            let snapshot = shell.running_snapshot(cx);
            assert_eq!(snapshot.headline(), "1 finished");
            assert_eq!(shell.running.selected.as_deref(), Some("c1"));
        });

        // Open c1 via Enter: marks c1 seen and removes it from the list.
        press(&shell, cx, "enter");
        redraw(cx);
        shell.read_with(cx, |shell, cx| {
            assert!(!shell.running.open);
            let snapshot = shell.running_snapshot(cx);
            assert_eq!(snapshot.headline(), "Nothing running");
        });
    }

    #[test]
    fn clean_deleted_exe_strips_kernel_deleted_suffix() {
        assert_eq!(
            clean_deleted_exe(PathBuf::from("/home/user/target/installed/mast (deleted)")),
            PathBuf::from("/home/user/target/installed/mast")
        );
        assert_eq!(
            clean_deleted_exe(PathBuf::from("/home/user/target/installed/mast")),
            PathBuf::from("/home/user/target/installed/mast")
        );
    }
}
