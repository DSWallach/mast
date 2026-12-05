//! The Scheduled page's task table, the next-24-hours strip, and the
//! definition pane with its run history (R16, mockup 07-scheduled).
//!
//! Minimal and Guided put the definition pane on the right on the pane fill
//! (D-70). Compact has no right pane: the definition is the main window and
//! the task table docks below it (`StyleBehavior::pane_dock`), with ⌘J to
//! expand the dock and esc or Close to shut the definition.
use super::{ScheduledTasksPage, next_run_label};
use crate::components::table_parts as table;
use crate::{popover, theme::Theme};
use gpui::{AnyElement, Context, Div, SharedString, Stateful, div, prelude::*, px};
use mast_proto::*;

pub(crate) const DAY_MS: i64 = 86_400_000;
/// The definition pane's width beside the table (mockup `.rp`, 400 px).
const PANE_WIDTH: f32 = 400.0;
/// The docked task table's height in Compact (mockup `.main.dock`).
pub(crate) const DOCK_HEIGHT: f32 = 188.0;

/// The segmented filter in the top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TaskFilter {
    #[default]
    All,
    /// Enabled, with its next run within 24 hours.
    Due,
    /// The newest run failed or was interrupted.
    Failing,
    Paused,
}

impl TaskFilter {
    pub(crate) const ALL: [Self; 4] = [Self::All, Self::Due, Self::Failing, Self::Paused];
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Due => "Due",
            Self::Failing => "Failing",
            Self::Paused => "Paused",
        }
    }
    pub(crate) fn matches(self, task: &ScheduledTask, runs: &[ScheduledRun], now: i64) -> bool {
        match self {
            Self::All => true,
            Self::Due => is_due(task, now),
            Self::Failing => is_failing(runs, &task.id),
            Self::Paused => !task.draft.enabled,
        }
    }
}

/// How many tasks each filter keeps, in [`TaskFilter::ALL`] order.
pub(crate) fn filter_counts(
    tasks: &[ScheduledTask],
    runs: &[ScheduledRun],
    now: i64,
) -> [usize; 4] {
    TaskFilter::ALL.map(|f| tasks.iter().filter(|t| f.matches(t, runs, now)).count())
}

/// The task's newest run (`runs` come newest first).
pub(crate) fn last_run<'a>(runs: &'a [ScheduledRun], task_id: &str) -> Option<&'a ScheduledRun> {
    runs.iter().find(|r| r.task_id == task_id)
}

pub(crate) fn is_due(task: &ScheduledTask, now: i64) -> bool {
    task.draft.enabled && task.next_due.is_some_and(|at| at - now <= DAY_MS)
}

pub(crate) fn is_failing(runs: &[ScheduledRun], task_id: &str) -> bool {
    last_run(runs, task_id).is_some_and(|r| {
        matches!(
            r.state,
            ScheduledRunState::Failed | ScheduledRunState::Interrupted
        )
    })
}

/// The short state word in the Last run column.
pub(crate) fn run_word(state: ScheduledRunState) -> &'static str {
    match state {
        ScheduledRunState::Completed => "ok",
        ScheduledRunState::Failed => "failed",
        ScheduledRunState::Interrupted => "interrupted",
        ScheduledRunState::Cancelled => "cancelled",
        ScheduledRunState::Skipped => "skipped",
        ScheduledRunState::AwaitingInput => "waiting",
        ScheduledRunState::Launching | ScheduledRunState::Queued => "starting",
        ScheduledRunState::Running => "running",
    }
}

/// `12m`, `6h`, `3d`: the distance between two instants, coarsest unit.
pub(crate) fn span_label(ms: i64) -> String {
    let minutes = ms.abs() / 60_000;
    match minutes {
        0 => "now".into(),
        1..=59 => format!("{minutes}m"),
        60..=2879 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    }
}

/// `2m 10s`, `40s`, `1h 05m`.
pub(crate) fn duration_label(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// The Last run cell: `ok · 6h · 2m 10s`, `failed · exit 101 · 9h`,
/// `running · 40s`. Without `words` (Minimal, Compact) the state word is
/// left to the dot.
pub(crate) fn last_run_label(run: &ScheduledRun, now: i64, words: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if words {
        parts.push(run_word(run.state).into());
    }
    if run.state.active() {
        parts.push(duration_label(now - run.created_at));
        return parts.join(" · ");
    }
    if let Some(detail) = run.detail.as_ref().filter(|_| {
        matches!(
            run.state,
            ScheduledRunState::Failed | ScheduledRunState::Interrupted
        )
    }) {
        parts.push(detail.clone());
    }
    let ended = run.finished_at.unwrap_or(run.created_at);
    parts.push(span_label(now - ended));
    if let Some(finished) = run
        .finished_at
        .filter(|_| run.state == ScheduledRunState::Completed)
    {
        parts.push(duration_label(finished - run.created_at));
    }
    parts.join(" · ")
}

/// The Next run cell: `in 12m` within the hour, the schedule's own clock
/// time otherwise, `paused` for a paused task.
pub(crate) fn next_label(task: &ScheduledTask, now: i64) -> String {
    if !task.draft.enabled {
        return "paused".into();
    }
    match task.next_due {
        Some(at) if at - now < 3_600_000 => format!("in {}", span_label(at - now)),
        Some(_) => next_run_label(task)
            .map(|l| l.trim_start_matches("Next: ").to_owned())
            .unwrap_or_default(),
        None => "—".into(),
    }
}

/// One task's mark on the next-24-hours strip.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StripMark {
    pub name: String,
    /// The first run in the window.
    pub at: i64,
    /// Runs in the window (`×48` for every 30 minutes).
    pub count: usize,
    /// Where `at` falls across the 24 hours, 0..1.
    pub fraction: f32,
    /// `at` on the schedule's own clock (`07:00 EST`), not the viewer's.
    pub time: String,
}

/// The enabled tasks' runs over the next 24 hours, soonest first.
pub(crate) fn day_strip(tasks: &[ScheduledTask], now: i64) -> Vec<StripMark> {
    let end = now + DAY_MS;
    let mut marks: Vec<StripMark> = tasks
        .iter()
        .filter(|t| t.draft.enabled)
        .filter_map(|task| {
            let first = task.next_due.filter(|at| *at <= end)?;
            let mut count = 1;
            let mut cursor = first;
            // A per-minute task tops out at 1440 runs; stop well before.
            while count < 1440 {
                match mast_engine::scheduled_tasks::evaluator::next(&task.draft.schedule, cursor) {
                    Ok(Some(at)) if at <= end && at > cursor => {
                        count += 1;
                        cursor = at;
                    }
                    _ => break,
                }
            }
            Some(StripMark {
                name: task.draft.name.clone(),
                at: first,
                count,
                fraction: ((first - now) as f32 / DAY_MS as f32).clamp(0.0, 1.0),
                time: mast_engine::scheduled_tasks::evaluator::clock_time(
                    &task.draft.schedule,
                    first,
                ),
            })
        })
        .collect();
    marks.sort_by_key(|m| m.at);
    marks
}

/// Fixed column widths (mockup 07 `.tbl`); Task takes what is left.
const DOT_WIDTH: f32 = 8.0;
const SCHEDULE_WIDTH: f32 = 120.0;
const NEXT_WIDTH: f32 = 120.0;
const LAST_WIDTH: f32 = 170.0;
const AGENT_WIDTH: f32 = 120.0;
const WORK_ITEM_WIDTH: f32 = 110.0;
const ACTION_WIDTH: f32 = 56.0;
const SWITCH_WIDTH: f32 = 36.0;
/// The narrowest Task column before another column is dropped.
const TASK_MIN_WIDTH: f32 = 160.0;
/// Between cells and at each side of a row, inside the table's 1 px border.
const CELL_GAP: f32 = table::CELL_GAP;

/// The columns the task table shows besides the state dot, Task, Next run
/// and the switch, which are always there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TableColumns {
    pub schedule: bool,
    pub last: bool,
    pub agent: bool,
    pub work_item: bool,
    pub action: bool,
}

impl TableColumns {
    /// The width the row needs with Task at its minimum.
    fn needed(self) -> f32 {
        let widths = [
            (true, DOT_WIDTH),
            (true, TASK_MIN_WIDTH),
            (self.schedule, SCHEDULE_WIDTH),
            (true, NEXT_WIDTH),
            (self.last, LAST_WIDTH),
            (self.agent, AGENT_WIDTH),
            (self.work_item, WORK_ITEM_WIDTH),
            (self.action, ACTION_WIDTH),
            (true, SWITCH_WIDTH),
        ];
        let shown: Vec<f32> = widths
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, w)| *w)
            .collect();
        shown.iter().sum::<f32>() + CELL_GAP * (shown.len() as f32 + 1.0) + 2.0
    }
}

/// The columns that fit `width` (the table's measured width; `None` before
/// the first paint). The layout's own columns come first; as the table
/// narrows (the sidebar and the definition pane beside it) Work item, Agent,
/// the Run/Open action, Schedule and Last run drop in that order, so Task,
/// Next run and the switch always fit.
pub(crate) fn table_columns(
    width: Option<f32>,
    behavior: crate::ui_style::StyleBehavior,
) -> TableColumns {
    let mut columns = TableColumns {
        schedule: true,
        last: true,
        agent: behavior.secondary_columns,
        work_item: behavior.detail_columns,
        action: behavior.secondary_columns,
    };
    let Some(width) = width else {
        return columns;
    };
    let drops: [fn(&mut TableColumns); 5] = [
        |c| c.work_item = false,
        |c| c.agent = false,
        |c| c.action = false,
        |c| c.schedule = false,
        |c| c.last = false,
    ];
    for drop in drops {
        if columns.needed() <= width {
            break;
        }
        drop(&mut columns);
    }
    columns
}

/// Where a click or key wants to take the definition pane; held while the
/// unsaved-edits guard asks.
#[derive(Debug, Clone)]
pub(crate) enum Leave {
    /// Open another task's definition.
    Open(Box<ScheduledTask>),
    /// Start a new task.
    New,
    /// Close the definition (esc, Close).
    Close,
}

/// The filter the table applies in a layout: Compact has no Paused
/// segment, so a Paused choice reads as All there.
pub(crate) fn shown_filter(
    filter: TaskFilter,
    behavior: crate::ui_style::StyleBehavior,
) -> TaskFilter {
    if filter == TaskFilter::Paused && !behavior.secondary_columns {
        TaskFilter::All
    } else {
        filter
    }
}

/// Which definition-pane sections are open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaneSections {
    pub definition: bool,
    pub result: bool,
}

impl Default for PaneSections {
    fn default() -> Self {
        Self {
            definition: true,
            result: true,
        }
    }
}

/// How many run rows the pane lists before "Show all".
pub(crate) fn history_limit(theme: &Theme, show_all: bool) -> usize {
    let behavior = theme.ui_style.behavior;
    if show_all {
        usize::MAX
    } else if behavior.pane_dock {
        3
    } else {
        5
    }
}

impl ScheduledTasksPage {
    /// Whether the definition pane shows: a task is open in the editor, or
    /// a retired task's history was requested.
    pub(super) fn pane_open(&self) -> bool {
        self.editor.is_some() || self.requested_task.is_some()
    }

    #[cfg(feature = "snapshot")]
    /// Five tasks in every state, their runs, and the first open in the
    /// definition pane: the `scheduled` preview and the ui-driver scenario.
    pub(crate) fn offline_table_fixture(
        state: gpui::Entity<crate::state::AppState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut page = Self::new(state, cx);
        page.target = Some("local".into());
        let now = chrono::Utc::now().timestamp_millis();
        let hour = 3_600_000;
        let task = |id: &str,
                    name: &str,
                    cron: &str,
                    enabled: bool,
                    next: i64,
                    output: &str|
         -> ScheduledTask {
            let mut task: ScheduledTask = serde_json::from_value(serde_json::json!({
                "id": id, "revision": 1, "deviceId": "local",
                "draft": {
                    "name": name, "prompt": "Read the procedure and publish the results.", "cwd": "/home/you/Work/mast",
                    "spaceId": null,
                    "config": {"harness": "claude-code", "model": "claude-sonnet-5-5", "sandbox": "workspace-write"},
                    "schedule": {"type": "cron", "expression": cron, "timezone": "UTC"},
                    "graceMinutes": 60, "enabled": enabled, "output": output,
                },
                "createdAt": 0, "updatedAt": 0, "nextDue": next,
            }))
            .expect("fixture task");
            // The engine's next run lands on the schedule; keep the
            // fixture's on it too so the day strip counts real runs.
            if enabled {
                task.next_due =
                    mast_engine::scheduled_tasks::evaluator::next(&task.draft.schedule, now)
                        .ok()
                        .flatten()
                        .or(Some(next));
            }
            task
        };
        let tasks = vec![
            task(
                "morning",
                "Morning briefing",
                "0 7 * * *",
                true,
                now + 5 * hour,
                "background",
            ),
            task(
                "triage",
                "Bug triage",
                "*/30 * * * *",
                true,
                now + 12 * 60_000,
                "background",
            ),
            task(
                "deps",
                "Dependency audit",
                "0 9 * * 1",
                true,
                now + 3 * DAY_MS,
                "background",
            ),
            task(
                "nightly",
                "Nightly e2e",
                "0 2 * * *",
                true,
                now + 14 * hour,
                "interactive",
            ),
            task(
                "digest",
                "Release digest",
                "0 17 * * 5",
                false,
                now + 2 * DAY_MS,
                "background",
            ),
        ];
        let run = |task: &ScheduledTask,
                   n: i64,
                   state: &str,
                   ago: i64,
                   took: Option<i64>,
                   detail: Option<&str>|
         -> ScheduledRun {
            let created = now - ago;
            serde_json::from_value(serde_json::json!({
                "id": format!("{}-{n}", task.id), "taskId": task.id, "scheduledFor": created,
                "createdAt": created, "finishedAt": took.map(|t| created + t), "manual": false,
                "state": state, "detail": detail, "chatId": format!("{}-{n}", task.id),
                "taskRevision": 1, "snapshot": task.draft,
            }))
            .expect("fixture run")
        };
        let mut runs = vec![
            run(&tasks[1], 9, "running", 40_000, None, None),
            run(&tasks[0], 6, "completed", 19 * hour, Some(130_000), None),
            run(
                &tasks[3],
                3,
                "failed",
                22 * hour,
                Some(400_000),
                Some("exit 101"),
            ),
            run(&tasks[2], 2, "completed", 4 * DAY_MS, Some(610_000), None),
        ];
        for n in 1..=5 {
            runs.push(run(
                &tasks[0],
                6 - n,
                if n == 3 { "failed" } else { "completed" },
                (19 + 24 * n) * hour,
                Some(120_000),
                None,
            ));
        }
        runs.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        page.snapshot = ScheduledTasksSnapshot {
            device_id: "local".into(),
            tasks: tasks.clone(),
            runs,
            ..Default::default()
        };
        // The catalog the engine would return, so the Agent column reads the
        // model's name rather than its id.
        page.catalogs.insert(
            HarnessId::ClaudeCode,
            vec![
                serde_json::from_value(serde_json::json!({
                    "id": "claude-sonnet-5-5", "label": "Sonnet 5.5"
                }))
                .expect("fixture model"),
            ],
        );
        page.edit(Some(tasks[0].clone()), cx);
        page.error = None;
        page
    }

    /// Whether ⌘J and esc belong to the page's dock (Compact, pane open).
    pub(crate) fn dock_owns_keys(&self, cx: &gpui::App) -> bool {
        crate::pane_dock::owns_keys(
            crate::ui_style::current(cx).behavior.pane_dock,
            self.pane_open(),
        )
    }

    /// Whether esc belongs to the definition pane: it is open, in any
    /// layout (Minimal and Guided show it beside the table, Compact docks).
    pub(crate) fn esc_closes_pane(&self) -> bool {
        self.pane_open()
    }

    pub(super) fn run_now(&mut self, id: &str, cx: &mut Context<Self>) {
        self.call(
            ScheduledTasksRequest::RunNow {
                id: id.to_owned(),
                operation_id: uuid::Uuid::new_v4().to_string(),
            },
            cx,
        )
    }

    /// Pause or enable a saved task: the row switch and the pane's Pause or
    /// Enable. Saves the stored definition with only `enabled` changed; when
    /// the task is open, the reply updates the editor's revision and enabled
    /// state in place (see [`Self::finish_toggle`]) so unsaved edits stay.
    /// The stored state is the one source of truth: the editor has no
    /// enabled toggle of its own once the task is saved.
    pub(super) fn set_enabled(
        &mut self,
        task: &ScheduledTask,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let mut draft = task.draft.clone();
        draft.enabled = enabled;
        self.toggling = Some(task.id.clone());
        self.toggled_from = Some(task.draft.clone());
        self.call(
            ScheduledTasksRequest::Save {
                id: task.id.clone(),
                expected_revision: task.revision,
                draft,
                operation_id: uuid::Uuid::new_v4().to_string(),
            },
            cx,
        );
        if !self.busy {
            // The request was refused before it was sent.
            self.toggling = None;
            self.toggled_from = None;
        }
    }

    /// A Pause or Enable reply for `id`: when that task is open, take the
    /// new revision and enabled state without rebuilding the editor.
    /// Returns false when the reply was not a toggle.
    pub(super) fn finish_toggle(&mut self, id: &str) -> bool {
        if self.toggling.as_deref() != Some(id) {
            return false;
        }
        self.toggling = None;
        let base = self.toggled_from.take();
        let Some(task) = self.snapshot.tasks.iter().find(|t| t.id == id) else {
            return true;
        };
        let enabled = task.draft.enabled;
        let revision = task.revision;
        let stored = task.draft.clone();
        if let Some(editor) = self.editor.as_mut().filter(|e| e.id == id) {
            editor.revision = revision;
            // Settings the user hasn't touched take the stored values, so a
            // field the host normalised on the toggle isn't an edit.
            if base.is_some_and(|base| same_settings(&editor.draft, &base)) {
                editor.draft = stored;
            } else {
                editor.draft.enabled = enabled;
            }
        }
        self.message = Some(if enabled {
            "Scheduled runs enabled.".into()
        } else {
            "Task paused. It keeps its definition and history.".into()
        });
        true
    }

    pub(super) fn delete_task(&mut self, task: &ScheduledTask, cx: &mut Context<Self>) {
        self.call(
            ScheduledTasksRequest::Delete {
                id: task.id.clone(),
                expected_revision: task.revision,
                operation_id: uuid::Uuid::new_v4().to_string(),
            },
            cx,
        );
        self.go(Leave::Close, cx);
    }

    /// Whether the open editor holds changes its saved task does not: any
    /// field differs from the stored definition, a field does not parse, or
    /// a new task has a name or instructions.
    pub(crate) fn editor_dirty(&self, cx: &gpui::App) -> bool {
        let Some(editor) = &self.editor else {
            return false;
        };
        let Ok(draft) = self.editor_draft(cx) else {
            return true;
        };
        match self.snapshot.tasks.iter().find(|t| t.id == editor.id) {
            // The editor trims what it reads, so the stored text is trimmed
            // too: trailing spaces in a stored name are not an edit.
            Some(saved) => draft != trimmed(&saved.draft),
            None => !draft.name.is_empty() || !draft.prompt.trim().is_empty(),
        }
    }

    /// Leave the open definition for `to`, asking first when it holds
    /// unsaved edits. Opening the task that is already open keeps it.
    pub(crate) fn leave(&mut self, to: Leave, cx: &mut Context<Self>) {
        if let Leave::Open(task) = &to
            && self.editor.as_ref().is_some_and(|e| e.id == task.id)
        {
            self.dock
                .apply(crate::pane_dock::DockEvent::PaneOpened, true);
            cx.notify();
            return;
        }
        if self.editor_dirty(cx) {
            self.leaving = Some(to);
            cx.notify();
            return;
        }
        self.go(to, cx);
    }

    /// Go without asking: the guard's Discard, or nothing to lose.
    pub(crate) fn go(&mut self, to: Leave, cx: &mut Context<Self>) {
        self.leaving = None;
        match to {
            Leave::Open(task) => {
                self.dock
                    .apply(crate::pane_dock::DockEvent::PaneOpened, true);
                self.edit(Some(*task), cx);
            }
            Leave::New => {
                self.dock
                    .apply(crate::pane_dock::DockEvent::PaneOpened, true);
                self.edit(None, cx);
            }
            Leave::Close => {
                self.dock
                    .apply(crate::pane_dock::DockEvent::PaneClosed, false);
                self.show_tasks(cx);
            }
        }
    }

    /// The filter the table applies: Compact has no Paused segment, so a
    /// Paused choice made in another layout reads as All there.
    pub(super) fn shown_filter(&self, behavior: crate::ui_style::StyleBehavior) -> TaskFilter {
        shown_filter(self.filter, behavior)
    }

    /// The Agent cell: the model's catalog name when a catalog lists it,
    /// else the stored id; the harness when the task keeps its default.
    pub(super) fn agent_label(&self, config: &ChatConfig) -> String {
        let Some(id) = config.model.as_deref() else {
            return crate::manager_models::harness_name(config.harness);
        };
        self.catalogs
            .get(&config.harness)
            .into_iter()
            .chain((self.catalog_harness == config.harness).then_some(&self.models))
            .flatten()
            .find(|m| m.id == id)
            .map(|m| m.label.clone())
            .unwrap_or_else(|| id.to_owned())
    }

    /// An invisible layer that records the task table's width while it
    /// paints and repaints the page when it changes, so columns can drop.
    fn table_width_probe(&self, cx: &mut Context<Self>) -> AnyElement {
        let measured = self.table_width.clone();
        let view = cx.entity_id();
        gpui::canvas(
            move |bounds, _, cx| {
                let width = f32::from(bounds.size.width);
                if (measured.get() - width).abs() >= 1.0 {
                    measured.set(width);
                    cx.notify(view);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    /// The unsaved-edits guard over the definition: Discard goes where the
    /// click or key asked; Keep editing (or esc) stays.
    fn render_leave_guard(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let to = self.leaving.as_ref()?;
        let question = match to {
            Leave::Open(task) => format!("Discard unsaved changes and open {}?", task.draft.name),
            Leave::New => "Discard unsaved changes and start a new task?".into(),
            Leave::Close => "Discard unsaved changes and close the definition?".into(),
        };
        Some(
            div()
                .id("task-leave-guard")
                .debug_selector(|| "task-leave-guard".into())
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .p(px(8.0))
                .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
                .bg(theme.inset_bg())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.warning)
                        .child(question),
                )
                .child(
                    popover::btn_ghost(theme, "Keep editing", "task-keep-editing")
                        .id("task-keep-editing")
                        .debug_selector(|| "task-keep-editing".into())
                        .on_click(cx.listener(|p, _, _, cx| {
                            p.leaving = None;
                            cx.notify();
                        })),
                )
                .child(
                    popover::btn_ghost(theme, "Discard", "task-discard")
                        .id("task-discard")
                        .debug_selector(|| "task-discard".into())
                        .text_color(theme.danger)
                        .on_click(cx.listener(|p, _, _, cx| {
                            if let Some(to) = p.leaving.take() {
                                p.go(to, cx);
                            }
                        })),
                ),
        )
    }

    /// The definition's Run now, Pause or Enable, and Delete, once the
    /// task is saved.
    pub(super) fn render_task_actions(
        &self,
        id: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(task) = self.snapshot.tasks.iter().find(|t| t.id == id).cloned() else {
            return Vec::new();
        };
        let run_id = task.id.clone();
        let toggle = task.clone();
        let delete = task.clone();
        vec![
            popover::btn_ghost(theme, "Run now", "task-run-now")
                .id("task-run-now")
                .debug_selector(|| "task-run-now".into())
                .on_click(cx.listener(move |p, _, _, cx| p.run_now(&run_id, cx)))
                .into_any_element(),
            popover::btn_ghost(
                theme,
                if task.draft.enabled {
                    "Pause"
                } else {
                    "Enable"
                },
                "task-pause",
            )
            .id("task-pause")
            .debug_selector(|| "task-pause".into())
            .on_click(
                cx.listener(move |p, _, _, cx| p.set_enabled(&toggle, !toggle.draft.enabled, cx)),
            )
            .into_any_element(),
            popover::btn_ghost(theme, "Delete", "task-delete")
                .id("task-delete")
                .debug_selector(|| "task-delete".into())
                .text_color(theme.danger)
                .on_click(cx.listener(move |p, _, _, cx| p.delete_task(&delete, cx)))
                .into_any_element(),
        ]
    }

    /// ⌘J and the dock header's control.
    pub(crate) fn toggle_dock(&mut self, cx: &mut Context<Self>) {
        if self
            .dock
            .apply(crate::pane_dock::DockEvent::ToggleExpand, self.pane_open())
        {
            cx.notify();
        }
    }

    /// esc and Close: shut the definition and give the table the window,
    /// asking first when it holds unsaved edits. esc while that question
    /// shows keeps editing.
    pub(crate) fn close_pane(&mut self, cx: &mut Context<Self>) {
        if self.leaving.take().is_some() {
            cx.notify();
            return;
        }
        self.leave(Leave::Close, cx);
    }

    pub(super) fn render_topbar(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let behavior = theme.ui_style.behavior;
        let now = chrono::Utc::now().timestamp_millis();
        let counts = filter_counts(&self.snapshot.tasks, &self.snapshot.runs, now);
        let devices = self.state.read(cx).devices.clone();
        let local = self.state.read(cx).local_device_id.clone();
        let current = self.target.clone().or(local);
        let mut hosts = table::segmented(theme);
        for d in devices {
            let id = d.id.clone();
            let on = current.as_deref() == Some(d.id.as_str());
            hosts = hosts.child(
                table::segment(theme, d.name.clone(), on)
                    .id(SharedString::from(format!("task-host-{}", d.id)))
                    .debug_selector({
                        let id = d.id.clone();
                        move || format!("task-host-{id}")
                    })
                    .on_click(cx.listener(move |p, _, _, cx| {
                        if !p.busy {
                            p.target = Some(id.clone());
                            p.editor = None;
                            p.requested_task = None;
                            p.snapshot = Default::default();
                            p.cleanup = None;
                            p.models.clear();
                            p.catalogs.clear();
                            p.harnesses.clear();
                            p.refresh(cx)
                        }
                    })),
            );
        }
        let mut filters = table::segmented(theme);
        for (filter, count) in TaskFilter::ALL.into_iter().zip(counts) {
            // Compact keeps All, Due and Failing (mockup `.mg` on Paused).
            if filter == TaskFilter::Paused && !behavior.secondary_columns {
                continue;
            }
            filters = filters.child(
                table::segment(
                    theme,
                    format!("{} {count}", filter.label()),
                    self.shown_filter(behavior) == filter,
                )
                .id(SharedString::from(format!(
                    "tasks-filter-{}",
                    filter.label().to_lowercase()
                )))
                .debug_selector(move || format!("tasks-filter-{}", filter.label().to_lowercase()))
                .on_click(cx.listener(move |p, _, _, cx| {
                    p.filter = filter;
                    cx.notify();
                })),
            );
        }
        let new_label = if matches!(behavior.labels, crate::ui_style::LabelMode::All) {
            "New task"
        } else {
            "New"
        };
        table::page_topbar(theme)
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Scheduled tasks"),
            )
            .child(hosts)
            .child(filters)
            .child(div().flex_1())
            .child(
                popover::btn_ghost(theme, "Refresh", "tasks-refresh")
                    .id("tasks-refresh")
                    .on_click(cx.listener(|p, _, _, cx| p.refresh(cx))),
            )
            .child(
                popover::btn_primary(theme, new_label)
                    .id("tasks-new")
                    .debug_selector(|| "tasks-new".into())
                    .on_click(cx.listener(|p, _, _, cx| {
                        if !p.busy {
                            p.leave(Leave::New, cx)
                        }
                    })),
            )
    }

    pub(super) fn render_task_table(&self, theme: &Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        let behavior = theme.ui_style.behavior;
        let words = behavior.status_words;
        let now = chrono::Utc::now().timestamp_millis();
        let selected = self.editor.as_ref().map(|e| e.id.clone());
        let measured = self.table_width.get();
        let columns = table_columns((measured > 0.0).then_some(measured), behavior);
        let filter = self.shown_filter(behavior);
        let mut header = table::table_header(theme)
            .child(table::cell(Some(DOT_WIDTH)))
            .child(table::cell(None).child("Task"));
        if columns.schedule {
            header = header.child(table::cell(Some(SCHEDULE_WIDTH)).child("Schedule"));
        }
        header = header.child(table::cell(Some(NEXT_WIDTH)).child("Next run"));
        if columns.last {
            header = header.child(table::cell(Some(LAST_WIDTH)).child("Last run"));
        }
        if columns.agent {
            header = header.child(table::cell(Some(AGENT_WIDTH)).child("Agent"));
        }
        if columns.work_item {
            header = header.child(table::cell(Some(WORK_ITEM_WIDTH)).child("Work item"));
        }
        if columns.action {
            header = header.child(table::cell(Some(ACTION_WIDTH)));
        }
        header = header.child(table::cell(Some(SWITCH_WIDTH)));
        let mut rows = table::data_table(theme)
            .relative()
            .id("scheduled-task-table")
            .debug_selector(|| "scheduled-task-table".into())
            .child(self.table_width_probe(cx))
            .child(header);
        let tasks: Vec<ScheduledTask> = self
            .snapshot
            .tasks
            .iter()
            .filter(|t| filter.matches(t, &self.snapshot.runs, now))
            .cloned()
            .collect();
        if tasks.is_empty() {
            rows = rows.child(div().p(px(12.0)).text_color(theme.text_muted).child(
                if self.snapshot.tasks.is_empty() {
                    "No scheduled tasks yet. Create a task or preview your Claude schedules."
                } else {
                    "No tasks match this filter."
                },
            ));
        }
        for task in tasks {
            let run = last_run(&self.snapshot.runs, &task.id);
            let dot = if !task.draft.enabled {
                theme.text_faint
            } else {
                match run.map(|r| r.state) {
                    Some(ScheduledRunState::Failed | ScheduledRunState::Interrupted) => {
                        theme.danger
                    }
                    Some(s) if s.active() => theme.accent,
                    Some(ScheduledRunState::Completed) => theme.success,
                    _ => theme.text_faint,
                }
            };
            let last = run
                .map(|r| last_run_label(r, now, words))
                .unwrap_or_else(|| "never".into());
            let interactive = task.draft.output == ScheduledTaskOutput::Interactive;
            let agent = self.agent_label(&task.draft.config);
            let work_item = task.draft.work_item_id.as_deref().and_then(|id| {
                let space = task.draft.space_id.as_deref()?;
                self.state
                    .read(cx)
                    .work_outline(space)
                    .snapshot()
                    .and_then(|s| s.item(id).map(|i| i.title.clone()))
                    .or_else(|| Some(id.to_owned()))
            });
            let latest_chat = run
                .filter(|r| r.state.active())
                .and_then(|r| r.chat_id.clone());
            let edit = task.clone();
            let toggle = task.clone();
            let run_id = task.id.clone();
            let id = task.id.clone();
            let mut name = table::cell(None)
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(div().min_w_0().truncate().child(task.draft.name.clone()));
            if behavior.detail_columns && interactive {
                name = name.child(table::chip(theme, "interactive", None));
            }
            let mut row = table::table_row(theme, selected.as_deref() == Some(task.id.as_str()))
                .id(SharedString::from(format!("task-row-{id}")))
                .debug_selector({
                    let id = id.clone();
                    move || format!("task-row-{id}")
                })
                .cursor_pointer()
                .on_click(cx.listener(move |p, _, _, cx| {
                    if !p.busy {
                        p.leave(Leave::Open(Box::new(edit.clone())), cx)
                    }
                }))
                .child(table::cell(Some(DOT_WIDTH)).child(table::state_dot(dot)))
                .child(name);
            if columns.schedule {
                row = row.child(
                    table::cell(Some(SCHEDULE_WIDTH))
                        .font_family(theme.font_mono.clone())
                        .truncate()
                        .child(schedule_cell(&task.draft.schedule)),
                );
            }
            row = row.child(
                table::cell(Some(NEXT_WIDTH))
                    .truncate()
                    .child(next_label(&task, now)),
            );
            if columns.last {
                row = row.child(
                    table::cell(Some(LAST_WIDTH))
                        .truncate()
                        .text_color(if dot == theme.danger {
                            theme.danger
                        } else {
                            theme.text_muted
                        })
                        .child(last),
                );
            }
            if columns.agent {
                row = row.child(
                    table::cell(Some(AGENT_WIDTH))
                        .truncate()
                        .text_color(theme.text_muted)
                        .child(agent),
                );
            }
            if columns.work_item {
                row = row.child(
                    table::cell(Some(WORK_ITEM_WIDTH))
                        .truncate()
                        .text_color(theme.text_muted)
                        .child(work_item.unwrap_or_else(|| "—".into())),
                );
            }
            if columns.action {
                let action = match latest_chat {
                    Some(chat) => popover::btn_ghost(theme, "Open", format!("open-{id}"))
                        .id(SharedString::from(format!("open-{id}")))
                        .on_click(cx.listener(move |p, _, _, cx| {
                            cx.stop_propagation();
                            p.open_chat(chat.clone(), cx)
                        })),
                    None => popover::btn_ghost(theme, "Run", format!("run-{id}"))
                        .id(SharedString::from(format!("run-{id}")))
                        .debug_selector({
                            let id = id.clone();
                            move || format!("task-run-now-{id}")
                        })
                        .on_click(cx.listener(move |p, _, _, cx| {
                            cx.stop_propagation();
                            p.run_now(&run_id, cx)
                        })),
                };
                row = row.child(table::cell(Some(ACTION_WIDTH)).child(action));
            }
            row = row.child(
                table::cell(Some(SWITCH_WIDTH)).child(
                    crate::components::toggle_switch(theme, task.draft.enabled)
                        .id(SharedString::from(format!("toggle-{id}")))
                        .debug_selector(move || format!("task-toggle-{id}"))
                        .cursor_pointer()
                        .on_click(cx.listener(move |p, _, _, cx| {
                            cx.stop_propagation();
                            p.set_enabled(&toggle, !toggle.draft.enabled, cx)
                        })),
                ),
            );
            rows = rows.child(row);
        }
        rows
    }

    /// The next 24 hours: a line from now to +24h with one mark per task.
    pub(super) fn render_day_strip(&self, theme: &Theme) -> Option<Stateful<Div>> {
        let now = chrono::Utc::now().timestamp_millis();
        let marks = day_strip(&self.snapshot.tasks, now);
        if marks.is_empty() {
            return None;
        }
        let mut line = div().relative().w_full().h(px(34.0)).child(
            div()
                .absolute()
                .top(px(8.0))
                .left_0()
                .right_0()
                .h(px(2.0))
                .bg(theme.border),
        );
        for mark in &marks {
            let label = if mark.count > 1 {
                format!("{} ×{}", mark.name, mark.count)
            } else {
                format!("{} {}", mark.name, mark.time)
            };
            line = line.child(
                div()
                    .absolute()
                    .top(px(4.0))
                    .left(gpui::relative(mark.fraction * 0.9))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(table::state_dot(theme.accent).size(px(9.0)))
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_color(theme.text_muted)
                            .child(label),
                    ),
            );
        }
        Some(
            div()
                .id("scheduled-day-strip")
                .debug_selector(|| "scheduled-day-strip".into())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .text_color(theme.text_faint)
                        .child("Next 24 hours")
                        .child("+24h"),
                )
                .child(line),
        )
    }

    /// The definition pane: header with Close, then Definition, Last result
    /// and Runs.
    pub(super) fn render_pane(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (task_id, title, active) = if let Some(e) = &self.editor {
            let saved = self.snapshot.tasks.iter().find(|t| t.id == e.id);
            let title = saved
                .map(|t| t.draft.name.clone())
                .unwrap_or_else(|| "New task".into());
            (e.id.clone(), title, e.draft.enabled)
        } else {
            let id = self.requested_task.clone()?;
            (id, "Scheduled task".to_owned(), false)
        };
        let runs = self
            .snapshot
            .runs
            .iter()
            .filter(|r| r.task_id == task_id)
            .count();
        let header = div()
            .w_full()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .h(px(36.0))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(title),
            )
            .when(self.editor.is_some(), |el| {
                el.child(table::chip(
                    theme,
                    if active { "active" } else { "paused" },
                    active.then_some(theme.success),
                ))
            })
            .child(div().flex_1())
            .child(
                div()
                    .text_color(theme.text_muted)
                    .child(format!("Runs {runs}")),
            )
            .child(
                div()
                    .id("tasks-manage")
                    .debug_selector(|| "tasks-manage".into())
                    .child(crate::components::dock_parts::pane_close(theme))
                    .on_click(cx.listener(|p, _, _, cx| p.close_pane(cx))),
            );
        let mut body = div()
            .id("scheduled-task-pane-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0));
        if let Some(guard) = self.render_leave_guard(theme, cx) {
            body = body.child(guard);
        }
        if self.editor.is_some() {
            let open = self.sections.definition;
            body = body.child(
                table::pane_section_header(theme, "Definition", open)
                    .id("task-section-definition")
                    .on_click(cx.listener(|p, _, _, cx| {
                        p.sections.definition = !p.sections.definition;
                        cx.notify();
                    })),
            );
            if open {
                body = body
                    .child(self.render_editor(theme, cx))
                    .children(crate::components::explainer(&crate::guided_help::SCHEDULED_EACH_RUN, theme, cx));
            }
            if let Some(result) = self.render_last_result(&task_id, theme, cx) {
                body = body.child(result);
            }
        } else if self.busy {
            body = body.child("Loading task settings…");
        } else if self.error.is_none() {
            body = body.child(div().text_color(theme.text_muted).child(
                "This schedule is no longer available on this device. Its past runs remain below; use New task or the table to view or import schedules.",
            ));
        }
        if !task_id.is_empty() {
            body = body.child(self.render_task_history(&task_id, theme, cx));
        }
        Some(
            div()
                .id("scheduled-task-pane")
                .debug_selector(|| "scheduled-task-pane".into())
                .size_full()
                .flex()
                .flex_col()
                .child(header)
                .child(body)
                .into_any_element(),
        )
    }

    /// The newest finished run's results artifact, when it published one.
    fn render_last_result(
        &self,
        task_id: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let run = self
            .snapshot
            .runs
            .iter()
            .find(|r| r.task_id == task_id && r.results.is_some())?;
        let results = run.results.as_ref()?;
        let now = chrono::Utc::now().timestamp_millis();
        let open = self.sections.result;
        let mut section = div().flex().flex_col().gap(px(6.0)).child(
            table::pane_section_header(theme, "Last result", open)
                .id("task-section-result")
                .on_click(cx.listener(|p, _, _, cx| {
                    p.sections.result = !p.sections.result;
                    cx.notify();
                }))
                .child(div().flex_1())
                .child(
                    div()
                        .text_color(theme.text_faint)
                        .font_weight(gpui::FontWeight::NORMAL)
                        .child(format!(
                            "{}{}",
                            results
                                .revision
                                .map(|r| format!("rev {r} · "))
                                .unwrap_or_default(),
                            span_label(now - run.finished_at.unwrap_or(run.created_at))
                        )),
                ),
        );
        if open {
            section = section.child(
                div()
                    .p(px(8.0))
                    .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(6.0)))
                    .bg(theme.inset_bg())
                    .child(results.title.clone()),
            );
            if let Some(chat) = run.chat_id.clone() {
                section = section.child(
                    div().flex().gap(px(6.0)).child(
                        popover::btn_ghost(theme, "Open run chat", "task-result-chat")
                            .id("task-result-chat")
                            .on_click(
                                cx.listener(move |p, _, _, cx| p.open_chat(chat.clone(), cx)),
                            ),
                    ),
                );
            }
        }
        Some(section)
    }

    /// The Scheduled page: table beside the definition pane (Minimal,
    /// Guided), or the definition over a docked table (Compact).
    pub(super) fn layout(
        &self,
        list: AnyElement,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let behavior = theme.ui_style.behavior;
        let Some(pane) = self.render_pane(theme, cx) else {
            return list;
        };
        let split = self.dock.layout(behavior.pane_dock, true);
        if !split.is_docked() {
            return div()
                .size_full()
                .flex()
                .child(div().flex_1().min_w_0().h_full().child(list))
                .child(
                    div()
                        .flex_none()
                        .w(px(PANE_WIDTH))
                        .h_full()
                        .border_l_1()
                        .border_color(theme.border)
                        .bg(theme.pane_bg())
                        .child(pane),
                )
                .into_any_element();
        }
        let expanded = split == crate::pane_dock::DockLayout::Expanded;
        let key: SharedString = "⌘J".into();
        let control =
            crate::components::dock_parts::dock_expand_control(theme, "Tasks", key, expanded)
                .on_click(cx.listener(|p, _, _, cx| p.toggle_dock(cx)));
        let dock = div()
            .id("scheduled-tasks-dock")
            .debug_selector(|| "scheduled-tasks-dock".into())
            .w_full()
            .flex()
            .flex_col()
            .when(expanded, |el| el.flex_1().min_h_0())
            .when(!expanded, |el| el.flex_none().h(px(DOCK_HEIGHT)))
            .child(crate::components::dock_parts::dock_header(
                theme,
                control,
                "Scheduled tasks".into(),
            ))
            .child(div().flex_1().min_h_0().child(list));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.page_bg())
            .when(!expanded, |el| {
                el.child(div().flex_1().min_h_0().child(pane))
            })
            .child(dock)
            .into_any_element()
    }
}

/// The Schedule cell: the cron expression, or `once`.
fn schedule_cell(schedule: &TaskSchedule) -> String {
    match schedule {
        TaskSchedule::Cron { expression, .. } => expression.clone(),
        TaskSchedule::Once { .. } => "once".into(),
    }
}

/// `draft` as the editor reads it back: name, cwd and the schedule's fields
/// trimmed.
pub(super) fn trimmed(draft: &ScheduledTaskDraft) -> ScheduledTaskDraft {
    let mut out = draft.clone();
    out.name = out.name.trim().into();
    out.cwd = out.cwd.trim().into();
    if let TaskSchedule::Cron {
        expression,
        timezone,
    } = &mut out.schedule
    {
        *expression = expression.trim().into();
        *timezone = timezone.trim().into();
    }
    out
}

/// Whether two drafts hold the same settings outside the editor's text
/// inputs (which the editor reads back itself) and `enabled`.
pub(super) fn same_settings(a: &ScheduledTaskDraft, b: &ScheduledTaskDraft) -> bool {
    let settings = |d: &ScheduledTaskDraft| {
        let mut d = d.clone();
        d.name.clear();
        d.prompt.clear();
        d.cwd.clear();
        d.grace_minutes = 0;
        d.schedule = TaskSchedule::Once { at: 0 };
        d.enabled = false;
        d
    };
    settings(a) == settings(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(name: &str, enabled: bool, cron: &str) -> ScheduledTaskDraft {
        ScheduledTaskDraft {
            name: name.into(),
            prompt: String::new(),
            cwd: "/tmp".into(),
            space_id: None,
            config: ChatConfig {
                harness: HarnessId::ClaudeCode,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox: SandboxLevel::WorkspaceWrite,
                auto_approve: false,
                approval_rules: false,
            },
            schedule: TaskSchedule::Cron {
                expression: cron.into(),
                timezone: "UTC".into(),
            },
            enabled,
            grace_minutes: 0,
            cutover_confirmed: false,
            work_item_id: None,
            output: ScheduledTaskOutput::Background,
            after_success: Default::default(),
            chat_mode: Default::default(),
            refresh: Default::default(),
            write_to_notion: None,
        }
    }

    fn task(id: &str, enabled: bool, next_due: Option<i64>, cron: &str) -> ScheduledTask {
        ScheduledTask {
            id: id.into(),
            revision: 1,
            device_id: "laptop".into(),
            draft: draft(id, enabled, cron),
            created_at: 0,
            updated_at: 0,
            next_due,
            deleted: false,
            import_source: None,
            source_handoff_at: None,
        }
    }

    fn run(
        task_id: &str,
        state: ScheduledRunState,
        created: i64,
        finished: Option<i64>,
    ) -> ScheduledRun {
        ScheduledRun {
            id: format!("{task_id}-{created}"),
            task_id: task_id.into(),
            scheduled_for: created,
            created_at: created,
            finished_at: finished,
            manual: false,
            state,
            detail: None,
            chat_id: None,
            assistant_generation: None,
            rotation_source_chat_id: None,
            task_revision: 1,
            snapshot: draft(task_id, true, "0 7 * * *"),
            awaiting_request_id: None,
            awaiting_since: None,
            results: None,
            purged_at: None,
        }
    }

    const NOW: i64 = 1_796_000_000_000;

    #[test]
    fn filters_count_due_failing_and_paused_tasks() {
        let tasks = vec![
            task("soon", true, Some(NOW + 3_600_000), "0 7 * * *"),
            task("later", true, Some(NOW + 3 * DAY_MS), "0 9 * * 1"),
            task("paused", false, Some(NOW + 60_000), "0 2 * * *"),
            task("broken", true, Some(NOW + 2 * DAY_MS), "0 2 * * *"),
        ];
        let runs = vec![
            run("broken", ScheduledRunState::Failed, NOW - 10, Some(NOW - 5)),
            run(
                "broken",
                ScheduledRunState::Completed,
                NOW - 100,
                Some(NOW - 50),
            ),
            run(
                "soon",
                ScheduledRunState::Completed,
                NOW - 100,
                Some(NOW - 50),
            ),
        ];
        assert_eq!(filter_counts(&tasks, &runs, NOW), [4, 1, 1, 1]);
        assert!(
            !TaskFilter::Due.matches(&tasks[2], &runs, NOW),
            "paused is never due"
        );
    }

    #[test]
    fn last_run_label_reads_state_age_and_duration() {
        let ok = run(
            "t",
            ScheduledRunState::Completed,
            NOW - 6 * 3_600_000 - 130_000,
            Some(NOW - 6 * 3_600_000),
        );
        assert_eq!(last_run_label(&ok, NOW, true), "ok · 6h · 2m 10s");
        assert_eq!(last_run_label(&ok, NOW, false), "6h · 2m 10s");
        let mut failed = run(
            "t",
            ScheduledRunState::Failed,
            NOW - 9 * 3_600_000,
            Some(NOW - 9 * 3_600_000),
        );
        failed.detail = Some("exit 101".into());
        assert_eq!(last_run_label(&failed, NOW, true), "failed · exit 101 · 9h");
        let running = run("t", ScheduledRunState::Running, NOW - 40_000, None);
        assert_eq!(last_run_label(&running, NOW, true), "running · 40s");
    }

    #[test]
    fn day_strip_counts_repeats_within_24_hours_and_skips_paused() {
        // Each task's next run comes from its own schedule, so the counts
        // hold in any local time zone.
        let due = |cron: &str| {
            mast_engine::scheduled_tasks::evaluator::next(&draft("x", true, cron).schedule, NOW)
                .unwrap()
        };
        let next_week = NOW + 6 * DAY_MS;
        let tasks = vec![
            task("every half hour", true, due("*/30 * * * *"), "*/30 * * * *"),
            task("daily", true, due("0 7 * * *"), "0 7 * * *"),
            task("next week", true, Some(next_week), "0 9 * * 1"),
            task("paused", false, Some(NOW + 60_000), "0 2 * * *"),
        ];
        let marks = day_strip(&tasks, NOW);
        assert_eq!(marks.len(), 2);
        let half_hourly = marks.iter().find(|m| m.name == "every half hour").unwrap();
        assert_eq!(half_hourly.count, 48);
        let daily = marks.iter().find(|m| m.name == "daily").unwrap();
        assert_eq!(daily.count, 1);
        let first = due("0 7 * * *").unwrap();
        assert!((daily.fraction - (first - NOW) as f32 / DAY_MS as f32).abs() < 0.001);
        assert_eq!(
            daily.time, "07:00 UTC",
            "the schedule's zone, not the viewer's"
        );
    }

    /// The layout's behaviour, picked by label so the screen-branch ratchet
    /// (component_lint) stays where it is.
    fn behavior(name: &str) -> crate::ui_style::StyleBehavior {
        use crate::ui_style::{UiStyle, UiStyleId};
        let layout = crate::ui_style::UiLayout::ALL
            .iter()
            .copied()
            .find(|l| l.label().eq_ignore_ascii_case(name))
            .expect("a layout label");
        UiStyle::resolve(UiStyleId::Default, layout).behavior
    }

    #[test]
    fn columns_drop_in_order_as_the_table_narrows() {
        let guided = behavior("guided");
        let all = table_columns(None, guided);
        assert!(all.schedule && all.last && all.agent && all.work_item && all.action);
        assert_eq!(table_columns(Some(2000.0), guided), all);
        assert_eq!(
            table_columns(Some(all.needed()), guided),
            all,
            "an exact fit keeps all"
        );
        let narrower = table_columns(Some(all.needed() - 1.0), guided);
        assert!(
            !narrower.work_item && narrower.agent,
            "Work item goes first"
        );
        // The 400 px pane and the sidebar beside a 1280 px window leave
        // the table about 560 px.
        let beside = table_columns(Some(560.0), guided);
        assert!(!beside.work_item && !beside.agent && !beside.action);
        assert!(beside.needed() <= 560.0, "what is left fits");
        let narrow = table_columns(Some(300.0), guided);
        assert!(
            !narrow.schedule && !narrow.last,
            "Task, Next run and the switch stay"
        );
        let compact = table_columns(None, behavior("compact"));
        assert!(!compact.agent && !compact.action && !compact.work_item);
    }

    #[test]
    fn compact_reads_a_paused_filter_as_all() {
        assert_eq!(
            shown_filter(TaskFilter::Paused, behavior("compact")),
            TaskFilter::All
        );
        assert_eq!(
            shown_filter(TaskFilter::Paused, behavior("minimal")),
            TaskFilter::Paused
        );
        assert_eq!(
            shown_filter(TaskFilter::Due, behavior("compact")),
            TaskFilter::Due
        );
    }

    #[test]
    fn span_and_duration_labels() {
        assert_eq!(span_label(30_000), "now");
        assert_eq!(span_label(12 * 60_000), "12m");
        assert_eq!(span_label(-6 * 3_600_000), "6h");
        assert_eq!(span_label(3 * DAY_MS), "3d");
        assert_eq!(duration_label(40_000), "40s");
        assert_eq!(duration_label(3_900_000), "1h 05m");
    }
}
