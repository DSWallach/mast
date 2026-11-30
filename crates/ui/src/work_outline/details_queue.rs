//! The Queue section of Work Item Details: on a project, its ordered queue
//! (the Manager starts the next ready item); on an item inside a project, the
//! control that adds it to or removes it from that queue. A child module of
//! `details_panel`, so it uses the surface's private state directly.
use gpui::{AnyElement, Context, prelude::*};
use mast_proto::{WorkItemView, WorkOutlineSnapshot};

use super::super::actions::new_operation_id;
use super::WorkItemDetails;
use crate::components::{SummaryChip, SummaryTone};
use crate::theme::Theme;

/// How a queue entry reads in the compact queue list. This view has no pull
/// request cache, so a linked PR it cannot see points at the Tracker instead
/// of claiming a lookup is in progress.
fn queue_state_label(entry: &mast_proto::QueueEntry) -> String {
    use mast_proto::QueueEntryState;
    match entry.state {
        QueueEntryState::Ready if entry.facts_pending => "PR status: see Tracker".into(),
        QueueEntryState::Ready => "ready".into(),
        QueueEntryState::Running => "running".into(),
        QueueEntryState::Blocked => "blocked".into(),
        QueueEntryState::Stalled => match entry.stall {
            Some(stall) => format!("stalled: {}", crate::queue_activity::stall_text(stall)),
            None => "stalled".into(),
        },
        QueueEntryState::Done => "done".into(),
        // This compact view has no pull request cache, so a wait that depends on a
        // merge cannot be told from here.
        QueueEntryState::Waiting => "waiting: see Tracker".into(),
    }
}

impl WorkItemDetails {
    /// Add, move or remove `item_id` in its project's work queue.
    fn set_queue(
        &mut self,
        item_id: String,
        change: mast_proto::QueueChange,
        cx: &mut Context<Self>,
    ) {
        let task = self.state.read(cx).work_outline_actions().set_queue_position(
            mast_proto::SetQueuePositionParams {
                work_item_id: item_id.clone(),
                change,
                operation_id: new_operation_id(),
            },
        );
        self.run_logged(format!("queue-{item_id}"), task, None, cx, |_| {});
    }

    fn set_queue_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        let task = self.state.read(cx).work_outline_actions().set_queue_paused(
            mast_proto::SetQueuePausedParams {
                by: None,
                reason: None,
                work_item_id: self.item_id.clone(),
                paused,
                operation_id: new_operation_id(),
            },
        );
        self.run_logged("queue-paused", task, None, cx, |_| {});
    }

    /// "Queue": on a project, its ordered queue (the Manager starts the next
    /// ready item); on an item inside a project, add it to that queue. `None`
    /// for an item outside any project.
    pub(super) fn render_queue_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use mast_proto::{QueueChange, QueueEntryState, WorkOutlinePlacement};
        let mut summary = Vec::new();
        let project_title = if item.is_project {
            let queued = snapshot
                .items
                .iter()
                .filter(|other| {
                    other.queue_order_key.is_some()
                        && other.id != item.id
                        && snapshot.project_root(&other.id).is_some_and(|root| root.id == item.id)
                })
                .count();
            if item.queue_paused {
                summary.push(SummaryChip::new("paused", SummaryTone::Warning));
            }
            if queued > 0 {
                summary.push(SummaryChip::neutral(format!("{queued} queued")));
            }
            None
        } else {
            let project = snapshot.project_root(&item.id)?;
            if item.queue_order_key.is_some() {
                summary.push(SummaryChip::neutral("queued"));
            }
            Some(project.title.clone())
        };
        Some(self.section("queue", "Queue", summary, false, theme, cx, move |this, cx| {
            if let Some(project_title) = project_title {
                let queued = item.queue_order_key.is_some();
                let id = item.id.clone();
                let label = if queued { "Remove from project queue" } else { "Add to project queue" };
                return crate::components::outline_detail_section(theme)
                    .child(
                        crate::components::outline_detail_row(theme).child(
                            crate::work_outline::hints::details_button("work-item-queue-toggle", label, theme)
                                .debug_selector(|| "work-item-queue-toggle".into())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let change = if queued {
                                        QueueChange::Remove
                                    } else {
                                        QueueChange::Place { placement: WorkOutlinePlacement::Last }
                                    };
                                    this.set_queue(id.clone(), change, cx)
                                })),
                        ),
                    )
                    .child(crate::components::outline_secondary_text(
                        format!("Queued work is handed to the Manager of {project_title}."),
                        theme,
                    ))
                    .into_any_element();
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            // This compact view has no pull request cache; the Tracker shows the
            // order with merged PRs applied. A queued item with a linked PR is
            // labelled as such here rather than guessed at.
            let queue = {
                let state = this.state.read(cx);
                let chats = crate::queue_activity::chat_activity_lookup(&state.chats, &state.sessions);
                snapshot.work_queue(&item.id, now, &|_| Default::default(), &chats)
            };
            let paused = item.queue_paused;
            let mut section = crate::components::outline_detail_section(theme).child(
                crate::components::outline_detail_row(theme).child(
                    crate::work_outline::hints::details_button(
                        "work-queue-pause-toggle",
                        if paused { "Resume auto-start" } else { "Pause auto-start" },
                        theme,
                    )
                    .debug_selector(|| "work-queue-pause-toggle".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_queue_paused(!paused, cx))),
                ),
            );
            if paused {
                section = section.child(crate::components::outline_secondary_text(
                    "Auto-start is paused: the Manager is not offered queued work. A running worker continues.".into(),
                    theme,
                ));
                if let Some(note) = item.queue_pause.as_ref() {
                    section = section.child(
                        crate::components::outline_secondary_text(crate::queue_activity::pause_note_text(note), theme)
                            .debug_selector(|| "work-queue-pause-note".into()),
                    );
                }
            }
            if queue.is_empty() {
                return section
                    .child(crate::components::outline_secondary_text(
                        "Nothing queued. Open an item in this project and choose Add to project queue; the Manager starts it, and starts itself if it is not running.".into(),
                        theme,
                    ))
                    .into_any_element();
            }
            // Up and Down skip finished entries: the registry only places an item
            // relative to queued items that are still live.
            let ids: Vec<String> = queue
                .iter()
                .filter(|entry| entry.state != QueueEntryState::Done)
                .map(|entry| entry.work_item_id.clone())
                .collect();
            for (ix, entry) in queue.iter().enumerate() {
                let state = queue_state_label(entry);
                let id = entry.work_item_id.clone();
                let live_ix = ids.iter().position(|other| *other == id);
                let up_to = live_ix.and_then(|i| i.checked_sub(1)).map(|i| ids[i].clone());
                let down_to = live_ix.and_then(|i| ids.get(i + 1)).cloned();
                let (up_id, down_id, remove_id) = (id.clone(), id.clone(), id.clone());
                section = section.child(
                    crate::components::outline_detail_row(theme)
                        .child(crate::components::outline_detail_row_text(
                            format!("{}. {} \u{2014} {state}", ix + 1, entry.title),
                            theme,
                        ))
                        .when(live_ix.is_some(), |row| {
                            row.child(
                                crate::work_outline::hints::details_button(("work-queue-up", ix), "Up", theme)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(anchor) = up_to.clone() {
                                            this.set_queue(
                                                up_id.clone(),
                                                QueueChange::Place {
                                                    placement: WorkOutlinePlacement::Before { sibling_work_item_id: anchor },
                                                },
                                                cx,
                                            );
                                        }
                                    })),
                            )
                            .child(
                                crate::work_outline::hints::details_button(("work-queue-down", ix), "Down", theme)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(anchor) = down_to.clone() {
                                            this.set_queue(
                                                down_id.clone(),
                                                QueueChange::Place {
                                                    placement: WorkOutlinePlacement::After { sibling_work_item_id: anchor },
                                                },
                                                cx,
                                            );
                                        }
                                    })),
                            )
                        })
                        .child(
                            crate::work_outline::hints::details_button(("work-queue-remove", ix), "Remove", theme)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_queue(remove_id.clone(), QueueChange::Remove, cx)
                                })),
                        ),
                );
            }
            section.into_any_element()
        }))
    }
}

#[cfg(test)]
mod queue_label_tests {
    use mast_proto::{QueueEntry, QueueEntryState, QueueStall};

    fn entry(state: QueueEntryState, facts_pending: bool) -> QueueEntry {
        QueueEntry { work_item_id: "w".into(), title: "T".into(), state, facts_pending, stall: None, waiting_on: Vec::new() }
    }

    #[test]
    fn a_stalled_item_says_why() {
        let stalled = QueueEntry {
            stall: Some(QueueStall::Idle { minutes: Some(45) }),
            ..entry(QueueEntryState::Stalled, false)
        };
        assert_eq!(super::queue_state_label(&stalled), "stalled: idle 45m");
        let errored = QueueEntry { stall: Some(QueueStall::Errored), ..stalled };
        assert_eq!(super::queue_state_label(&errored), "stalled: errored");
    }

    #[test]
    fn a_linked_pr_this_view_cannot_see_points_at_the_tracker() {
        assert_eq!(super::queue_state_label(&entry(QueueEntryState::Ready, true)), "PR status: see Tracker");
        assert_eq!(super::queue_state_label(&entry(QueueEntryState::Ready, false)), "ready");
        assert_eq!(super::queue_state_label(&entry(QueueEntryState::Done, false)), "done");
    }
}
