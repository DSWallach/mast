use super::{ScheduledTasks, fail, store::Followup};
use crate::{DocHost, EngineError};
use mast_proto::*;

const FOLLOWUP_RETRY_MS: i64 = 60_000;

impl ScheduledTasks {
    pub(super) fn record_run(
        &self,
        run: &ScheduledRun,
        changed_at: Option<i64>,
    ) -> Result<(), EngineError> {
        let needs_action = match run.state {
            ScheduledRunState::Completed => true,
            ScheduledRunState::AwaitingInput
            | ScheduledRunState::Failed
            | ScheduledRunState::Interrupted
            | ScheduledRunState::Cancelled => {
                run.snapshot.output == ScheduledTaskOutput::Background
            }
            _ => false,
        };
        self.0
            .store
            .write_run(run, changed_at.filter(|_| needs_action))?;
        self.0.briefing_nudge.notify_one();
        Ok(())
    }

    pub(super) fn reconcile_followups(&self, now: i64) -> Result<(), EngineError> {
        if !self.0.workspace.registry_synced() {
            return Ok(());
        }
        let mut done = Vec::new();
        for followup in [Followup::Action, Followup::Archive] {
            for run in self.0.store.due_followups(followup, now)? {
                let result = match followup {
                    Followup::Action => self.reconcile_run_action(&run),
                    Followup::Archive => self.reconcile_run_archive(&run),
                };
                match result {
                    Ok(true) => done.push((followup, run)),
                    Ok(false) => self.0.store.finish_followup(
                        followup,
                        &run,
                        Some(now + FOLLOWUP_RETRY_MS),
                    )?,
                    Err(error) => {
                        tracing::warn!(run = %run.id, %error, "scheduled run follow-up failed");
                        self.0.store.finish_followup(
                            followup,
                            &run,
                            Some(now + FOLLOWUP_RETRY_MS),
                        )?;
                    }
                }
            }
        }
        if !done.is_empty() {
            self.0.workspace.persist_scheduled_followups()?;
            for (followup, run) in done {
                self.0.store.finish_followup(followup, &run, None)?;
            }
        }
        Ok(())
    }

    fn reconcile_run_archive(&self, run: &ScheduledRun) -> Result<bool, EngineError> {
        let Some(chat_id) = run.chat_id.as_deref() else {
            return Ok(true);
        };
        let workspace = &self.0.workspace;
        let tokens = self.0.sessions.agent_tokens();
        workspace.archive_scheduled_run_if(
            chat_id,
            |chat| {
                chat.is_background_task_run()
                    && chat.scheduled_task_info
                    .as_ref()
                    .is_some_and(|info| info.task_id == run.task_id && info.run_id == run.id)
                    // The normal assistant matcher excludes Background runs,
                    // but a saved designation might still name this chat.
                    && !tokens
                        .personal_assistant()
                        .get()
                        .is_some_and(|assistant| assistant.chat_id == chat.id)
            },
            || {
                let doc = self.0.host.scheduled_run_doc(chat_id)?;
                Ok(move || {
                    if self.0.sessions.turn_in_flight(chat_id) {
                        return Ok(false);
                    }
                    match &doc {
                        Some(doc) => Ok(!DocHost::session_doc_has_queued_turn(doc)?),
                        None => Ok(false),
                    }
                })
            },
        )
    }

    fn reconcile_run_action(&self, run: &ScheduledRun) -> Result<bool, EngineError> {
        let workspace = &self.0.workspace;
        let dedupe_key = format!("{}{}", ScheduledRunResults::FAILED_DEDUPE_PREFIX, run.task_id);
        let actor = WorkOutlineActor {
            kind: WorkOutlineActorKind::System,
            device_id: workspace.device_id().into(),
            chat_id: None,
            message_id: None,
        };
        let requests = workspace.scheduled_task_actions(&dedupe_key);
        let resolve = |request: &UserActionRequestView, note: &str| {
            workspace
                .work_outline_mutate(
                    &WorkOutlineMutation::ResolveUserActionRequest(
                        ResolveUserActionRequestParams {
                            user_action_request_id: request.id.clone(),
                            note: Some(note.into()),
                            operation_id: work_outline::derive_id(&run.id, &request.id),
                            outcome: None,
                            values: None,
                            via: None,
                            answer: None,
                        },
                    ),
                    &actor,
                    &[],
                )
                .map_err(|e| fail(e.message))?;
            Ok::<_, EngineError>(())
        };
        if run.state == ScheduledRunState::Completed {
            for request in &requests {
                resolve(
                    request,
                    &format!("A run of {} completed successfully.", run.snapshot.name),
                )?;
            }
            return Ok(true);
        }

        let (Some(space), Some(item)) = (&run.snapshot.space_id, &run.snapshot.work_item_id) else {
            return Ok(true);
        };
        let snapshot =
            mast_doc::materialize_work_outline(space, &workspace.work_outline_inputs(space));
        if snapshot
            .item(item)
            .is_none_or(|item| item.archived_at.is_some())
        {
            return Ok(true);
        }
        let Some(status) = action_status(run.state, run.detail.as_deref()) else {
            return Ok(true);
        };
        let operation_id = work_outline::derive_id(
            &run.id,
            &format!(
                "{status}:{}",
                run.awaiting_request_id.as_deref().unwrap_or_default()
            ),
        );
        let ledger_key = format!("scheduled-action:{operation_id}");
        if workspace.ledger_holds(&ledger_key) {
            return Ok(true);
        }
        let mut links = Vec::new();
        if let Some(chat_id) = &run.chat_id
            && workspace.chat(chat_id)?.is_some()
        {
            links.push(RequestLink {
                label: "Open run chat".into(),
                target: RequestLinkTarget::Chat {
                    id: chat_id.clone(),
                },
            });
        }
        for previous in requests
            .iter()
            .filter(|request| request.work_item_id != *item)
        {
            resolve(
                previous,
                "A newer run reported its outcome on the task’s new work item.",
            )?;
        }
        let request = CreateUserActionRequestParams {
            work_item_id: item.clone(),
            origin: UserActionRequestOrigin {
                kind: UserActionOriginKind::System,
                ..Default::default()
            },
            text: format!("Scheduled task “{}” {status}", run.snapshot.name),
            info: run.detail.as_ref().map(|detail| {
                detail
                    .chars()
                    .take(user_action_limits::MAX_REQUEST_INFO_CHARS)
                    .collect()
            }),
            dedupe_key: Some(dedupe_key),
            operation_id,
            options: vec![],
            links,
            facts: vec![],
            kind: Some(UserActionKind::Ask),
            priority: None,
        };
        let mutation = if let Some(previous) = requests
            .iter()
            .find(|request| request.work_item_id == *item)
        {
            WorkOutlineMutation::UpdateUserActionRequest(UpdateUserActionRequestParams {
                user_action_request_id: previous.id.clone(),
                request,
            })
        } else {
            WorkOutlineMutation::CreateUserActionRequest(request)
        };
        workspace
            .work_outline_mutate(&mutation, &actor, &[ledger_key])
            .map_err(|e| fail(e.message))?;
        Ok(true)
    }
}

/// How a Required Action titles a run that needs attention; `None` when it needs none.
fn action_status(state: ScheduledRunState, detail: Option<&str>) -> Option<String> {
    Some(match state {
        ScheduledRunState::AwaitingInput => "is waiting for input".to_owned(),
        ScheduledRunState::Failed => "failed".to_owned(),
        ScheduledRunState::Interrupted => match detail.and_then(super::approval_stop_tool) {
            Some(tool) => format!("stopped waiting for approval: {tool}"),
            None => "was interrupted".to_owned(),
        },
        ScheduledRunState::Cancelled => "was cancelled".to_owned(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_timeout_retitles_only_interrupted_runs() {
        let detail = super::super::approval_stop_detail("notion-update-page");
        assert_eq!(
            action_status(ScheduledRunState::Interrupted, Some(&detail)).as_deref(),
            Some("stopped waiting for approval: notion-update-page")
        );
        assert_eq!(
            action_status(ScheduledRunState::Interrupted, Some("Stopped after 30 min waiting for input: Notion")).as_deref(),
            Some("was interrupted")
        );
        assert_eq!(action_status(ScheduledRunState::Interrupted, None).as_deref(), Some("was interrupted"));
        assert_eq!(
            action_status(ScheduledRunState::Failed, Some(&detail)).as_deref(),
            Some("failed")
        );
    }
}
