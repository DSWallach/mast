//! `import_propose`: the Import Agents Files worker's one tool (T9,
//! `docs/internal/user-config.md` § Import).
//!
//! The worker cites one clause it was given (path, line range, content hash),
//! names the clause's target and sends the condensed text. The engine checks
//! the citation against the file as it is now, writes the proposal as this
//! device's system actor (so nothing is in force until the user approves it)
//! and records the span so it is never proposed again.

use chrono::Utc;
use mast_proto::agent_tools::AgentToolErrorCode;
use serde_json::Value;

use super::{AgentToolError, AgentToolsService, CallContext, parse_args};
use crate::directives::import::agents_files::ProposeArgs;

impl AgentToolsService {
    pub(super) fn import_propose(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: ProposeArgs = parse_args(arguments)?;
        context.operation_id(arguments)?;
        let refused = || AgentToolError::refused(AgentToolErrorCode::Forbidden, "only the Import Agents Files worker may call import_propose");
        let import = self.agents_import().ok_or_else(refused)?;
        if !import.is_worker(&context.grant.chat_id) {
            return Err(refused());
        }
        let now = Utc::now().timestamp_millis();
        let outcome = import
            .propose(&self.work_outline, &self.workspace, &context.grant.chat_id, &args, now)
            .map_err(AgentToolError::invalid)?;
        serde_json::to_value(outcome).map_err(|e| AgentToolError::invalid(e.to_string()))
    }
}
