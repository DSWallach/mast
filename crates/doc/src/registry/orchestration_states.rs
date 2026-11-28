//! Synced spec-orchestration state, one row per project, so a successor
//! Manager on any device resumes the `S0`-`S7` loop where it stopped.

use super::*;
use mast_proto::OrchestrationState;

impl RegistryDoc {
    /// The saved state of `project_id`, if the loop ever started.
    pub fn orchestration_state(&self, project_id: &str) -> Option<OrchestrationState> {
        let row = self.overlay_row(KIND_ORCHESTRATION_STATES, project_id)?;
        serde_json::from_str(row.fields.get("payload")?.as_str()?).ok()
    }

    /// Save `value`. `false` when it equals what is saved.
    pub fn put_orchestration_state(&mut self, value: &OrchestrationState) -> Result<bool, DocError> {
        if value.space_id.is_empty() || value.project_id.is_empty() {
            return Err(DocError::Schema("Orchestration state needs a Space and a project".into()));
        }
        if self.orchestration_state(&value.project_id).as_ref() == Some(value) {
            return Ok(false);
        }
        self.write(
            KIND_ORCHESTRATION_STATES,
            &value.project_id,
            OpKind::Upsert,
            fields([("spaceId", json!(value.space_id)), ("payload", json!(serde_json::to_string(value)?))]),
        );
        Ok(true)
    }

    pub(super) fn orchestration_state_rows_of_space(&self, space_id: &str) -> Vec<String> {
        self.overlay_rows(KIND_ORCHESTRATION_STATES)
            .into_iter()
            .filter(|row| row.fields.get("spaceId").and_then(Value::as_str) == Some(space_id))
            .map(|row| row.id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::SpecStage;

    #[test]
    fn state_survives_reload_and_is_idempotent() {
        let mut doc = RegistryDoc::new("device");
        let mut state = OrchestrationState {
            space_id: "space".into(),
            project_id: "project".into(),
            stage: SpecStage::S6SpecAudit,
            audit_loops: 2,
            ..Default::default()
        };
        assert!(doc.put_orchestration_state(&state).unwrap());
        assert!(!doc.put_orchestration_state(&state).unwrap());
        state.stage = SpecStage::S7CloseoutArchive;
        assert!(doc.put_orchestration_state(&state).unwrap());
        let reopened = RegistryDoc::from_bytes(&doc.to_bytes().unwrap(), "device").unwrap();
        assert_eq!(reopened.orchestration_state("project"), Some(state));
        assert_eq!(reopened.orchestration_state("other"), None);
        assert!(doc.put_orchestration_state(&OrchestrationState::default()).is_err());
    }
}
