//! Synced spec-orchestration state, one row per project, so a successor
//! Manager on any device resumes the `S0`-`S7` loop where it stopped.

use super::*;
use mast_proto::OrchestrationState;

impl RegistryDoc {
    /// The saved state of `project_id`: `Ok(None)` when the loop never
    /// started, an error when a row exists but cannot be read. A caller must
    /// not treat an unreadable row as absent and write a fresh state over it.
    pub fn orchestration_state(&self, project_id: &str) -> Result<Option<OrchestrationState>, String> {
        let Some(row) = self.overlay_row(KIND_ORCHESTRATION_STATES, project_id) else {
            return Ok(None);
        };
        let payload = row
            .fields
            .get("payload")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the orchestration state of {project_id} has no payload"))?;
        serde_json::from_str(payload)
            .map(Some)
            .map_err(|error| format!("the orchestration state of {project_id} is unreadable: {error}"))
    }

    /// Save `value`. `false` when it equals what is saved.
    pub fn put_orchestration_state(&mut self, value: &OrchestrationState) -> Result<bool, DocError> {
        if value.space_id.is_empty() || value.project_id.is_empty() {
            return Err(DocError::Schema("Orchestration state needs a Space and a project".into()));
        }
        // A row that exists but cannot be read is never written over: it may
        // hold a newer build's state, and a fresh one would start the run again.
        match self.orchestration_state(&value.project_id) {
            Ok(Some(saved)) if &saved == value => return Ok(false),
            Err(error) => return Err(DocError::Schema(format!("{error}; it is not overwritten"))),
            _ => {}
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
        assert_eq!(reopened.orchestration_state("project"), Ok(Some(state)));
        assert_eq!(reopened.orchestration_state("other"), Ok(None));
        assert!(doc.put_orchestration_state(&OrchestrationState::default()).is_err());
    }

    #[test]
    fn an_unreadable_row_is_an_error_not_an_absent_one() {
        let mut doc = RegistryDoc::new("device");
        doc.write(
            KIND_ORCHESTRATION_STATES,
            "project",
            OpKind::Upsert,
            fields([("spaceId", json!("space")), ("payload", json!("{ not json"))]),
        );
        assert!(doc.orchestration_state("project").unwrap_err().contains("unreadable"));
        doc.write(KIND_ORCHESTRATION_STATES, "bare", OpKind::Upsert, fields([("spaceId", json!("space"))]));
        assert!(doc.orchestration_state("bare").unwrap_err().contains("no payload"));
    }

    #[test]
    fn a_direct_put_leaves_an_unreadable_row_alone() {
        let mut doc = RegistryDoc::new("device");
        doc.write(
            KIND_ORCHESTRATION_STATES,
            "project",
            OpKind::Upsert,
            fields([("spaceId", json!("space")), ("payload", json!("{ not json"))]),
        );
        let fresh = OrchestrationState { space_id: "space".into(), project_id: "project".into(), ..Default::default() };
        let error = doc.put_orchestration_state(&fresh).unwrap_err().to_string();
        assert!(error.contains("unreadable") && error.contains("not overwritten"), "{error}");
        assert!(doc.orchestration_state("project").unwrap_err().contains("unreadable"), "the row is as it was");
    }

    #[test]
    fn a_stage_from_a_newer_build_reads_as_unknown() {
        let mut doc = RegistryDoc::new("device");
        let payload = r#"{"spaceId":"space","projectId":"project","stage":"S9FutureStage","auditLoops":1}"#;
        doc.write(
            KIND_ORCHESTRATION_STATES,
            "project",
            OpKind::Upsert,
            fields([("spaceId", json!("space")), ("payload", json!(payload))]),
        );
        let state = doc.orchestration_state("project").unwrap().unwrap();
        assert_eq!((state.stage, state.audit_loops), (SpecStage::Unknown, 1));
    }
}
