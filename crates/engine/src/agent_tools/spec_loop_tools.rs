//! `spec_loop`: the project's Manager (or an admin chat) starts, resumes,
//! stops or reads the spec loop (S0-S7). Decision D-2: this call is the only
//! way the driver ever starts; nothing starts it on its own.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{AgentToolError, AgentToolErrorCode, AgentToolsService, CallContext, non_empty, parse_args};
use crate::spec_loop_driver::{LoopError, LoopStatus, Started};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    op: String,
    #[serde(default)]
    spec_artifact_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
}

fn refuse(code: AgentToolErrorCode, message: impl Into<String>) -> AgentToolError {
    AgentToolError::refused(code, message.into())
}

/// A bad call is `invalid`; a store or runtime failure is `internal`, so the
/// caller retries instead of changing its arguments.
fn driver_error(error: LoopError) -> AgentToolError {
    match error {
        LoopError::Invalid(message) => refuse(AgentToolErrorCode::Invalid, message),
        LoopError::Internal(message) => refuse(AgentToolErrorCode::Internal, message),
    }
}

fn view(status: &LoopStatus, note: &str) -> Value {
    let state = status.state.as_ref();
    json!({
        "result": note,
        "running": status.running,
        "stage": state.map(|s| s.stage.code()),
        "halted": state.is_some_and(|s| s.halted),
        "blocked": state.and_then(|s| s.blocked.clone()),
        "reqIds": state.map(|s| s.req_ids.clone()).unwrap_or_default(),
        "executionRounds": state.map(|s| s.execution_rounds),
        "auditLoops": state.map(|s| s.audit_loops),
        "openGaps": state.map(|s| s.open_gaps.clone()).unwrap_or_default(),
        "readyHandoffId": state.and_then(|s| s.ready_handoff_id.clone()),
    })
}

impl AgentToolsService {
    pub(super) fn spec_loop(&self, context: &CallContext<'_>, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: Args = parse_args(arguments)?;
        let space = context.grant.space_id.clone();
        let snapshot = self.work_outline.snapshot(&space);
        let named = non_empty(args.project_id).map(|id| self.resolve_work_item_id(context, &id)).transpose()?;
        let project = named
            .or_else(|| context.manager_scope.clone())
            .or_else(|| context.current_item_id().and_then(|item| snapshot.project_root(&item).map(|root| root.id.clone())))
            .ok_or_else(|| refuse(AgentToolErrorCode::Invalid, "name the projectId"))?;
        if !snapshot.item(&project).is_some_and(|item| item.is_project && item.archived_at.is_none()) {
            return Err(refuse(AgentToolErrorCode::Invalid, "that item is not a live project"));
        }
        let admin = context.admin_space.as_deref() == Some(space.as_str());
        let manager = context.manager_scope.as_deref() == Some(project.as_str());
        if !(admin || manager) {
            return Err(refuse(
                AgentToolErrorCode::Forbidden,
                "only the project's Manager or an admin chat can run the spec loop",
            ));
        }
        let driver = super::lock(&self.spec_loop)
            .clone()
            .ok_or_else(|| refuse(AgentToolErrorCode::Unsupported, "the spec loop is not available on this engine"))?;
        match args.op.trim() {
            "start" => {
                let spec = non_empty(args.spec_artifact_id);
                match driver.start(&space, &project, spec.as_deref()).map_err(driver_error)? {
                    Started::Started(state) => {
                        let status = LoopStatus { running: true, state: Some(state) };
                        Ok(view(&status, "started"))
                    }
                    Started::Resumed(state) => {
                        Ok(view(&LoopStatus { running: true, state: Some(state) }, "resumed; pending stop cancelled"))
                    }
                    Started::AlreadyRunning(state) => {
                        Ok(view(&LoopStatus { running: true, state: Some(state) }, "already running"))
                    }
                }
            }
            "stop" => Ok(view(&driver.stop(&project).map_err(driver_error)?, "stop requested")),
            "status" => Ok(view(&driver.status(&project).map_err(driver_error)?, "status")),
            other => Err(refuse(AgentToolErrorCode::Invalid, format!("unknown op {other:?}; use start, stop or status"))),
        }
    }
}
