//! Space settings → Roles: the Space Manager (option C).
//!
//! One highlighted row turns the role on or off ("Add a Space Manager" /
//! "Space Manager · watching N projects"), with the perk grid under it. While
//! on, it starts the role chat or opens it, opens the latest Space status,
//! and holds "Skip bulk confirmation" (off by default).
//!
//! [`SpaceManagerSettings`] is its own entity so the Space root Details only
//! hosts it; [`summary`] and [`latest_space_status`] are pure.

use std::collections::HashMap;

use gpui::{
    Context, Entity, IntoElement, ParentElement, SharedString, Styled, WeakEntity,
    Window, div, prelude::*, px,
};
use mast_proto::{
    ArtifactsSnapshot, SetSpaceManagerBulkConfirmationParams, SetSpaceManagerEnabledParams,
    StandingRoleKind, StartSpaceManagerParams, WorkOutlineSnapshot,
};
use mast_theme::RoleColorKey;

use crate::components::{ButtonSize, ButtonVariant, button, button_disabled, toggle_switch};
use crate::shell::Shell;
use crate::state::AppState;
use crate::theme::Theme;
use crate::work_outline::actions::new_operation_id;

/// What the Roles row shows for one Space.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SpaceManagerSummary {
    pub enabled: bool,
    /// The chat holding the role, once started.
    pub chat_id: Option<String>,
    /// Live projects in the Space.
    pub watching: usize,
    /// "Skip bulk confirmation" as the snapshot carries it (off from an
    /// older peer).
    pub skip_bulk: bool,
}

pub(crate) fn summary(snapshot: &WorkOutlineSnapshot) -> SpaceManagerSummary {
    let role = snapshot
        .standing_roles
        .iter()
        .find(|role| role.role == StandingRoleKind::SpaceManager);
    let enabled = role.is_some_and(|role| role.is_enabled_space_manager());
    SpaceManagerSummary {
        enabled,
        chat_id: role
            .filter(|_| enabled)
            .and_then(|role| role.current_chat_id.clone()),
        watching: watched_projects(snapshot).count(),
        skip_bulk: role.is_some_and(|role| snapshot.skips_bulk_confirmation(&role.id)),
    }
}

/// The projects a Space Manager watches: every live project in the Space.
/// "watching N projects" and the role chat's Details list both count these.
pub(crate) fn watched_projects(
    snapshot: &WorkOutlineSnapshot,
) -> impl Iterator<Item = &mast_proto::WorkItemView> {
    snapshot
        .items
        .iter()
        .filter(|item| item.is_project && item.archived_at.is_none())
}

/// "watching N projects", singular for one.
pub(crate) fn watching_label(count: usize) -> String {
    if count == 1 {
        "watching 1 project".into()
    } else {
        format!("watching {count} projects")
    }
}

/// The newest live `space-status` artifact.
pub(crate) fn latest_space_status(artifacts: &ArtifactsSnapshot) -> Option<String> {
    artifacts
        .artifacts
        .iter()
        .filter(|artifact| artifact.archived_at.is_none())
        .filter(|artifact| artifact.role.as_deref().is_some_and(mast_proto::is_space_status_role))
        .max_by_key(|artifact| artifact.updated_at)
        .map(|artifact| artifact.id.clone())
}

pub(crate) fn headline(summary: &SpaceManagerSummary) -> String {
    match (summary.enabled, summary.watching) {
        (false, _) => "Add a Space Manager".into(),
        (true, count) => format!("Space Manager \u{b7} {}", watching_label(count)),
    }
}

/// The perk grid: (title, line).
pub(crate) const PERKS: [(&str, &str); 4] = [
    ("Reports", "A morning Space status: what needs you, then every project."),
    ("Tidies", "Archives finished chats and completes done items, one previewed pass at a time."),
    ("Read-only", "Never edits code or does project work; it coordinates."),
    ("Full Space rights", "Reads and arranges every project in this Space."),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    Enable,
    Start,
    Bulk,
}

pub(crate) struct SpaceManagerSettings {
    state: Entity<AppState>,
    shell: WeakEntity<Shell>,
    space_id: String,
    /// The call in flight, so a repeat click cannot double-submit.
    busy: Option<Op>,
    /// One operation id per call, reused on retry and dropped on success.
    /// Each call's operation id and the value it sets, kept for a retry of
    /// the same value; a different value is a new operation.
    ops: HashMap<Op, (Option<bool>, String)>,
    error: Option<String>,
    /// The switch as the last reply set it, until the snapshot catches up.
    skip_bulk_confirmation: Option<bool>,
}

/// The kept id when a retry sets the same value; a new one when the value
/// flips, so a retry never replays the other value's operation.
fn operation_id_for(ops: &mut HashMap<Op, (Option<bool>, String)>, op: Op, target: Option<bool>) -> String {
    match ops.get(&op) {
        Some((kept, id)) if *kept == target => id.clone(),
        _ => {
            let id = new_operation_id();
            ops.insert(op, (target, id.clone()));
            id
        }
    }
}

impl SpaceManagerSettings {
    pub(crate) fn new(
        state: Entity<AppState>,
        shell: WeakEntity<Shell>,
        space_id: String,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        Self {
            state,
            shell,
            space_id,
            busy: None,
            ops: HashMap::new(),
            error: None,
            skip_bulk_confirmation: None,
        }
    }

    pub(crate) fn space_id(&self) -> &str {
        &self.space_id
    }

    fn operation_id(&mut self, op: Op, target: Option<bool>) -> String {
        operation_id_for(&mut self.ops, op, target)
    }

    /// Runs one call: marks it busy, then clears it, keeping the error text
    /// (and the operation id for a retry) on failure.
    fn run<T: 'static>(
        &mut self,
        op: Op,
        task: gpui::Task<Result<T, mast_proto::WorkOutlineError>>,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.busy = Some(op);
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = None;
                match result {
                    Ok(value) => {
                        this.ops.remove(&op);
                        done(this, value, cx);
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let operation_id = self.operation_id(Op::Enable, Some(enabled));
        let task = self.state.read(cx).work_outline_actions().set_space_manager_enabled(
            SetSpaceManagerEnabledParams {
                space_id: self.space_id.clone(),
                enabled,
                operation_id,
            },
        );
        self.run(Op::Enable, task, |_, _, _| {}, cx);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let operation_id = self.operation_id(Op::Start, None);
        let task = self.state.read(cx).work_outline_actions().start_space_manager(
            StartSpaceManagerParams {
                space_id: self.space_id.clone(),
                prompt: None,
                config: None,
                operation_id,
                target_device_id: None,
            },
        );
        self.run(
            Op::Start,
            task,
            |this, reply, cx| {
                if let Some(shell) = this.shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.open_chat(reply.chat_id, cx));
                }
            },
            cx,
        );
    }

    fn set_skip_bulk(&mut self, skip: bool, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let operation_id = self.operation_id(Op::Bulk, Some(skip));
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .set_space_manager_bulk_confirmation(SetSpaceManagerBulkConfirmationParams {
                space_id: self.space_id.clone(),
                skip_bulk_confirmation: skip,
                operation_id,
            });
        self.run(Op::Bulk, task, move |this, _, _| this.skip_bulk_confirmation = Some(skip), cx);
    }

    fn open_chat(&self, chat_id: String, cx: &mut Context<Self>) {
        if let Some(shell) = self.shell.upgrade() {
            shell.update(cx, |shell, cx| shell.open_chat(chat_id, cx));
        }
    }

    fn open_status(&self, artifact_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(shell) = self.shell.upgrade() {
            shell.update(cx, |shell, cx| shell.open_artifact(artifact_id, window, cx));
        }
    }
}

fn switch(
    id: &'static str,
    on: bool,
    enabled: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .when(enabled, |el| el.cursor_pointer())
        .when(!enabled, |el| el.opacity(0.5))
        // `<id>-on` / `<id>-off` lets a flow check the switch's state.
        .child(
            div()
                .debug_selector(move || format!("{id}-{}", if on { "on" } else { "off" }))
                .child(toggle_switch(theme, on)),
        )
}

fn secondary_size(theme: &Theme) -> gpui::Rems {
    crate::typography::ui_rems(theme.ui_style.type_roles().secondary.unwrap_or(12.0))
}

fn perk_grid(theme: &Theme) -> gpui::Div {
    let colour = theme.role_strip(RoleColorKey::SpaceManager);
    let radius = px(theme.ui_style.tokens.control_radius.unwrap_or(8.0));
    div()
        .debug_selector(|| "space-manager-perks".into())
        .grid()
        .grid_cols(2)
        .gap(px(8.0))
        .children(PERKS.iter().map(|(title, line)| {
            div()
                .rounded(radius)
                .border_1()
                .border_color(theme.border)
                .p(px(10.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(div().size(px(6.0)).rounded_full().bg(colour))
                        .child(*title),
                )
                .child(
                    div()
                        .text_size(secondary_size(theme))
                        .text_color(theme.text_muted)
                        .child(*line),
                )
        }))
}

impl gpui::Render for SpaceManagerSettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = window;
        let theme = Theme::of(cx).clone();
        let state = self.state.read(cx);
        let snapshot = state.work_outline(&self.space_id).snapshot().cloned();
        let status = state
            .artifacts()
            .snapshot(&self.space_id)
            .and_then(|artifacts| latest_space_status(artifacts));
        let Some(snapshot) = snapshot else {
            return div().into_any_element();
        };
        let summary = summary(&snapshot);
        let idle = self.busy.is_none();
        let colour = theme.role_strip(RoleColorKey::SpaceManager);
        let radius = px(theme.ui_style.tokens.panel_radius.unwrap_or(12.0));
        let enabled = summary.enabled;

        let toggle = switch("space-manager-switch", enabled, idle, &theme).on_click(cx.listener(
            move |this, _, _, cx| this.set_enabled(!enabled, cx),
        ));
        let head = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(div().w(px(3.0)).h(px(32.0)).rounded_full().bg(colour))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        crate::components::settings_row_title(&theme, headline(&summary))
                            .id("space-manager-headline")
                            .role(gpui::Role::Group)
                            .aria_label(headline(&summary))
                            .debug_selector(|| "space-manager-headline".into()),
                    )
                    .child(
                        div()
                            .text_size(secondary_size(&theme))
                            .text_color(theme.text_muted)
                            .child(if enabled {
                                "One chat for the whole Space. It reports, tidies and asks you only what needs you."
                            } else {
                                "One chat that watches every project here, reports each morning and keeps the Space tidy."
                            }),
                    ),
            )
            .child(toggle);

        let mut card = div()
            .debug_selector(|| "space-manager-row".into())
            .mx(px(16.0))
            .my(px(6.0))
            .p(px(12.0))
            .rounded(radius)
            .border_1()
            .border_color(colour.opacity(0.45))
            .bg(colour.opacity(0.07))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(head)
            .child(perk_grid(&theme));

        if enabled {
            let mut actions = div().flex().flex_wrap().items_center().gap(px(8.0));
            actions = match summary.chat_id.clone() {
                Some(chat_id) => actions.child(
                    button("space-manager-open", "Open", ButtonVariant::Primary, ButtonSize::Sm, &theme)
                        .debug_selector(|| "space-manager-open".into())
                        .on_click(cx.listener(move |this, _, _, cx| this.open_chat(chat_id.clone(), cx))),
                ),
                None if idle => actions.child(
                    button("space-manager-start", "Start the Space Manager", ButtonVariant::Primary, ButtonSize::Sm, &theme)
                        .debug_selector(|| "space-manager-start".into())
                        .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
                ),
                None => actions.child(button_disabled(
                    "space-manager-start",
                    "Starting\u{2026}",
                    ButtonVariant::Primary,
                    ButtonSize::Sm,
                    &theme,
                    true,
                )),
            };
            let no_status = status.is_none();
            if let Some(artifact_id) = status {
                actions = actions.child(
                    button("space-manager-status", "Open Space status", ButtonVariant::Secondary, ButtonSize::Sm, &theme)
                        .debug_selector(|| "space-manager-open-status".into())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_status(artifact_id.clone(), window, cx)
                        })),
                );
            }
            if self.skip_bulk_confirmation == Some(summary.skip_bulk) {
                self.skip_bulk_confirmation = None;
            }
            let skip = self.skip_bulk_confirmation.unwrap_or(summary.skip_bulk);
            let bulk = div()
                .debug_selector(|| "space-manager-bulk-row".into())
                .flex()
                .items_center()
                .gap(px(10.0))
                .pt(px(8.0))
                .border_t_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(crate::components::settings_row_title(&theme, "Skip bulk confirmation"))
                        .child(
                            div()
                                .text_size(secondary_size(&theme))
                                .text_color(theme.text_muted)
                                .child("Let a tidy pass over more than 10 items run without asking you first."),
                        ),
                )
                .child(
                    switch("space-manager-skip-bulk", skip, idle, &theme)
                        .on_click(cx.listener(move |this, _, _, cx| this.set_skip_bulk(!skip, cx))),
                );
            card = card
                .child(actions)
                .when(no_status, |card| {
                    card.child(
                        div()
                            .debug_selector(|| "space-manager-status-empty".into())
                            .text_color(theme.text_muted)
                            .child("No Space status yet. The Space Manager publishes one after its first read of the Space."),
                    )
                })
                .child(bulk);
        }
        if let Some(error) = self.error.clone() {
            card = card.child(
                div()
                    .debug_selector(|| "space-manager-error".into())
                    .text_size(secondary_size(&theme))
                    .text_color(theme.danger)
                    .child(SharedString::from(error)),
            );
        }
        card.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_outline::store::fixture_item;
    use mast_proto::{ArtifactView, StandingRole, WorkItemStatus};

    fn role(disabled: bool, chat: Option<&str>) -> StandingRole {
        StandingRole {
            id: "spaceManager:space".into(),
            role: StandingRoleKind::SpaceManager,
            scope_item_id: "space".into(),
            current_chat_id: chat.map(str::to_owned),
            disabled_at_ms: disabled.then_some(1),
            ..serde_json::from_value(serde_json::json!({
                "id": "x", "role": "spaceManager", "scopeItemId": "space", "chain": [], "fallbackChain": [], "state": "idle"
            }))
            .unwrap()
        }
    }

    #[test]
    fn a_flipped_value_gets_a_fresh_operation_id() {
        let mut ops = HashMap::new();
        let on = operation_id_for(&mut ops, Op::Enable, Some(true));
        assert_eq!(operation_id_for(&mut ops, Op::Enable, Some(true)), on, "a retry keeps its id");
        let off = operation_id_for(&mut ops, Op::Enable, Some(false));
        assert_ne!(off, on, "the other value is a new operation");
        assert_ne!(operation_id_for(&mut ops, Op::Enable, Some(true)), on);
        let start = operation_id_for(&mut ops, Op::Start, None);
        assert_eq!(operation_id_for(&mut ops, Op::Start, None), start);
    }

    fn snapshot(roles: Vec<StandingRole>) -> WorkOutlineSnapshot {
        let project = |id: &str, archived: bool| {
            let mut item = fixture_item(id, "space", None, id, id, WorkItemStatus::Active, &[], &[]);
            item.is_project = true;
            item.archived_at = archived.then_some(1);
            item
        };
        WorkOutlineSnapshot {
            items: vec![
                project("p1", false),
                project("p2", false),
                project("old", true),
                fixture_item("task", "space", Some("p1"), "t", "Task", WorkItemStatus::Active, &[], &[]),
            ],
            standing_roles: roles,
            ..Default::default()
        }
    }

    #[test]
    fn the_roles_row_reads_the_space_manager_and_counts_live_projects() {
        let off = summary(&snapshot(vec![]));
        assert_eq!(off, SpaceManagerSummary { enabled: false, chat_id: None, watching: 2, skip_bulk: false });
        assert_eq!(headline(&off), "Add a Space Manager");

        let placeholder = summary(&snapshot(vec![role(false, None)]));
        assert!(placeholder.enabled && placeholder.chat_id.is_none());
        assert_eq!(headline(&placeholder), "Space Manager \u{b7} watching 2 projects");

        let running = summary(&snapshot(vec![role(false, Some("sm-chat"))]));
        assert_eq!(running.chat_id.as_deref(), Some("sm-chat"));

        let turned_off = summary(&snapshot(vec![role(true, Some("sm-chat"))]));
        assert_eq!(turned_off, SpaceManagerSummary { enabled: false, chat_id: None, watching: 2, skip_bulk: false });

        let mut skipping = snapshot(vec![role(false, Some("sm-chat"))]);
        skipping.skip_bulk_confirmation.insert("spaceManager:space".into(), true);
        assert!(summary(&skipping).skip_bulk, "the switch reads the snapshot's choice");

        assert_eq!(
            headline(&SpaceManagerSummary { enabled: true, watching: 1, ..Default::default() }),
            "Space Manager \u{b7} watching 1 project"
        );
    }

    #[test]
    fn open_space_status_picks_the_newest_live_status() {
        let artifact = |id: &str, role: Option<&str>, updated_at: i64, archived: bool| -> ArtifactView {
            serde_json::from_value(serde_json::json!({
                "id": id, "spaceId": "space", "title": id, "kind": "markdown",
                "role": role, "updatedAt": updated_at, "createdAt": 0,
                "archivedAt": if archived { Some(1) } else { None },
                "currentRevision": 1,
            }))
            .unwrap()
        };
        let snapshot = |artifacts: Vec<ArtifactView>| ArtifactsSnapshot {
            space_id: "space".into(),
            revision: 1,
            artifacts,
        };
        assert_eq!(latest_space_status(&snapshot(vec![artifact("plan", Some("plan"), 9, false)])), None);
        let found = latest_space_status(&snapshot(vec![
            artifact("old", Some("space-status"), 1, false),
            artifact("new", Some("space-status"), 5, false),
            artifact("gone", Some("space-status"), 9, true),
        ]));
        assert_eq!(found.as_deref(), Some("new"));
    }
}
