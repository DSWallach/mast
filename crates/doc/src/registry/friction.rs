//! Per-Space friction reports.
use super::*;
use mast_proto::{FrictionOccurrence, FrictionReport, FrictionStatus, derive_id};

pub const KIND_FRICTION_REPORTS: &str = "frictionReports";
/// Row field naming the operation that dismissed a report, so a retry of
/// that call replays instead of being refused as a repeat.
pub const DISMISSAL_OPERATION_FIELD: &str = "dismissalOperationId";

/// Fingerprint independent of the originating chat and Space.
pub fn friction_fingerprint(report: &FrictionReport) -> String {
    let summary = report
        .summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let command = report
        .approval
        .as_ref()
        .map(|a| a.command.as_str())
        .unwrap_or("");
    let kind = serde_json::to_string(&report.kind).unwrap_or_default();
    derive_id(
        &format!("{kind}\0{summary}\0{command}"),
        "friction-fingerprint",
    )
}

const COUNTER_PREFIX: &str = "occurrence:";
const OCCURRENCES_KEPT: usize = 50;

fn decode(row: &RegistryRow) -> Option<FrictionReport> {
    let value = Value::Object(row.fields.clone().into_iter().collect());
    let mut report: FrictionReport = serde_json::from_value(value).ok()?;
    let counters: Vec<&Value> = row
        .fields
        .iter()
        .filter_map(|(name, value)| name.starts_with(COUNTER_PREFIX).then_some(value))
        .collect();
    if !counters.is_empty() {
        report.occurrences = counters
            .iter()
            .filter_map(|counter| counter.get("count").and_then(Value::as_u64))
            .fold(0, u64::saturating_add);
        report.occurrence_history = counters.iter()
            .filter_map(|counter| counter.get("history").and_then(Value::as_array))
            .flatten().filter_map(|value| serde_json::from_value::<FrictionOccurrence>(value.clone()).ok())
            .collect();
        report.occurrence_history.sort_by(|a, b| (a.at, &a.chat_id, &a.space_id).cmp(&(b.at, &b.chat_id, &b.space_id)));
        let excess = report.occurrence_history.len().saturating_sub(OCCURRENCES_KEPT);
        report.occurrence_history.drain(..excess);
        report.last_seen = counters
            .iter()
            .filter_map(|counter| counter.get("lastSeen").and_then(Value::as_i64))
            .max()
            .unwrap_or(report.last_seen);
    }
    Some(report)
}

/// The Space a stored friction row belongs to, read without decoding it.
fn row_space_id(row: &RegistryRow) -> Option<&str> {
    row.fields.get("provenance").and_then(|value| value.get("spaceId")).and_then(Value::as_str)
}

impl RegistryDoc {
    pub fn friction_reports(&self, space_id: &str) -> Vec<FrictionReport> {
        self.overlay_rows(KIND_FRICTION_REPORTS)
            .iter()
            .filter_map(decode)
            .filter(|report| report.provenance.space_id == space_id)
            .collect()
    }

    /// Read candidates for cross-Space filtering after releasing the registry lock.
    pub fn friction_report_candidates(&self, kind: Option<mast_proto::FrictionKind>, status: Option<FrictionStatus>, since: Option<i64>, harness: Option<&str>, model: Option<&str>) -> Vec<FrictionReport> {
        let mut reports = Vec::new();
        let expected_kind = kind.and_then(|value| serde_json::to_value(value).ok());
        let expected_status = status.and_then(|value| serde_json::to_value(value).ok());
        self.visit_filtered_rows(KIND_FRICTION_REPORTS, |row| {
            if let Some(expected) = &expected_kind
                && row.fields.get("kind") != Some(expected) { return false; }
            if let Some(expected) = &expected_status
                && row.fields.get("status") != Some(expected) { return false; }
            if let Some(since) = since {
                let last_seen = row.fields.iter().filter(|(name, _)| name.starts_with(COUNTER_PREFIX))
                    .filter_map(|(_, value)| value.get("lastSeen").and_then(Value::as_i64))
                    .max().or_else(|| row.fields.get("lastSeen").and_then(Value::as_i64));
                if last_seen.is_some_and(|last_seen| last_seen < since) { return false; }
            }
            true
        }, |row| {
            let Some(report) = decode(row) else { return; };
            if kind.is_none_or(|kind| report.kind == kind)
                && status.is_none_or(|status| report.status == status)
                && since.is_none_or(|since| report.last_seen >= since)
                && harness.is_none_or(|harness| report.provenance.harness == harness)
                && model.is_none_or(|model| report.provenance.model.as_deref() == Some(model)) {
                reports.push(report);
            }
        });
        reports
    }

    /// Update the answer without recording another occurrence.
    pub fn answer_friction_approval(&mut self, id: &str, answer: bool) -> Result<(), DocError> {
        let row = self
            .overlay_row(KIND_FRICTION_REPORTS, id)
            .ok_or_else(|| DocError::Schema("friction report not found".into()))?;
        let mut report =
            decode(&row).ok_or_else(|| DocError::Schema("invalid friction report".into()))?;
        let approval = report
            .approval
            .as_mut()
            .ok_or_else(|| DocError::Schema("friction report has no approval".into()))?;
        approval.answer = Some(answer);
        let mut fields = BTreeMap::new();
        fields.insert("approval".into(), serde_json::to_value(approval)?);
        self.observe_row(KIND_FRICTION_REPORTS, id);
        let op = RowOp {
            kind: KIND_FRICTION_REPORTS.into(),
            id: id.into(),
            op: OpKind::Update,
            set: Some(fields),
            hlc: self.next_hlc(),
            clocks: None,
        };
        check_op_size(&op)?;
        self.write_ops(vec![op])?;
        Ok(())
    }

    /// Ids of a Space's live friction reports, read from the row fields
    /// without decoding any report (id-prefix resolution).
    pub fn friction_report_ids(&self, space_id: &str) -> Vec<String> {
        let mut ids = Vec::new();
        self.visit_filtered_rows(KIND_FRICTION_REPORTS, |row| row_space_id(row) == Some(space_id), |row| ids.push(row.id.clone()));
        ids
    }

    /// The one report of `space_id` with `fingerprint`: rows are matched on
    /// their stored fields and only the match is decoded.
    fn friction_report_by_fingerprint(&self, space_id: &str, fingerprint: &str) -> Option<FrictionReport> {
        let mut found = None;
        self.visit_filtered_rows(KIND_FRICTION_REPORTS, |row| {
            row.fields.get("fingerprint").and_then(Value::as_str) == Some(fingerprint) && row_space_id(row) == Some(space_id)
        }, |row| {
            if found.is_none() { found = decode(row); }
        });
        found
    }

    /// Dismiss one report by id with its reason: one row read and one
    /// single-op batch (status, cleared promotion, reason, operation id).
    /// Refuses a report of another Space, one that does not decode and one
    /// that is already dismissed without writing; a repeat of the dismissing
    /// `operation_id` returns the dismissed report instead.
    pub fn dismiss_friction(&mut self, space_id: &str, id: &str, reason: &str, operation_id: &str) -> Result<FrictionReport, DocError> {
        let row = self
            .overlay_row(KIND_FRICTION_REPORTS, id)
            .filter(|row| row_space_id(row) == Some(space_id))
            .ok_or_else(|| DocError::Schema("friction report not found".into()))?;
        // Validate before writing: a row that does not decode would take the
        // dismissal and then fail to read back.
        let current = decode(&row).ok_or_else(|| DocError::Schema("friction report could not be read".into()))?;
        if row.fields.get("status").and_then(Value::as_str) == Some("dismissed") {
            if row.fields.get(DISMISSAL_OPERATION_FIELD).and_then(Value::as_str) == Some(operation_id) {
                return Ok(current);
            }
            return Err(DocError::Schema("friction report is already dismissed".into()));
        }
        let mut fields = BTreeMap::new();
        fields.insert("status".into(), serde_json::to_value(FrictionStatus::Dismissed)?);
        fields.insert("promotedItemId".into(), Value::Null);
        fields.insert("promotedAt".into(), Value::Null);
        fields.insert("dismissalReason".into(), Value::String(reason.into()));
        fields.insert(DISMISSAL_OPERATION_FIELD.into(), Value::String(operation_id.into()));
        self.observe_row(KIND_FRICTION_REPORTS, id);
        let op = RowOp {
            kind: KIND_FRICTION_REPORTS.into(),
            id: id.into(),
            op: OpKind::Update,
            set: Some(fields),
            hlc: self.next_hlc(),
            clocks: None,
        };
        check_op_size(&op)?;
        self.write_ops(vec![op])?;
        self.overlay_row(KIND_FRICTION_REPORTS, id)
            .as_ref()
            .and_then(decode)
            .ok_or_else(|| DocError::Schema("friction report could not be read".into()))
    }

    pub fn set_friction_status(
        &mut self,
        space_id: &str,
        fingerprint: &str,
        status: FrictionStatus,
        promoted_item_id: Option<String>,
        promoted_at: Option<i64>,
    ) -> Result<FrictionReport, DocError> {
        let report = self
            .friction_report_by_fingerprint(space_id, fingerprint)
            .ok_or_else(|| DocError::Schema("friction report not found".into()))?;
        let mut fields = BTreeMap::new();
        fields.insert("status".into(), serde_json::to_value(status)?);
        fields.insert(
            "promotedItemId".into(),
            serde_json::to_value(promoted_item_id)?,
        );
        fields.insert("promotedAt".into(), serde_json::to_value(promoted_at)?);
        self.observe_row(KIND_FRICTION_REPORTS, &report.id);
        let op = RowOp {
            kind: KIND_FRICTION_REPORTS.into(),
            id: report.id.clone(),
            op: OpKind::Update,
            set: Some(fields),
            hlc: self.next_hlc(),
            clocks: None,
        };
        check_op_size(&op)?;
        self.write_ops(vec![op])?;
        self.overlay_row(KIND_FRICTION_REPORTS, &report.id)
            .as_ref()
            .and_then(decode)
            .ok_or_else(|| DocError::Schema("friction report could not be read".into()))
    }

    /// Record an occurrence with a per-device counter, so concurrent devices merge.
    pub fn record_friction(&mut self, report: FrictionReport) -> Result<FrictionReport, DocError> {
        self.record_friction_occurrence(report, None)
            .map(|(report, _)| report)
    }

    /// Record one imported occurrence at most once per stable entry identifier.
    pub fn import_friction(
        &mut self,
        report: FrictionReport,
        import_id: &str,
    ) -> Result<(FrictionReport, bool), DocError> {
        let key = format!(
            "{COUNTER_PREFIX}{}",
            derive_id(import_id, "friction-import")
        );
        if let Some(existing) = self
            .overlay_rows(KIND_FRICTION_REPORTS)
            .iter()
            .filter(|row| row.fields.contains_key(&key))
            .filter_map(decode)
            .find(|row| row.provenance.space_id == report.provenance.space_id)
        {
            return Ok((existing, false));
        }
        self.record_friction_occurrence(report, Some(import_id))
    }

    fn record_friction_occurrence(
        &mut self,
        mut report: FrictionReport,
        import_id: Option<&str>,
    ) -> Result<(FrictionReport, bool), DocError> {
        if report.summary.trim().is_empty()
            || report.summary.chars().count() > 140
            || report.what_happened.trim().is_empty()
            || report.provenance.space_id.is_empty()
        {
            return Err(DocError::Schema(
                "friction requires a Space, summary of at most 140 characters, and what happened"
                    .into(),
            ));
        }
        report.fingerprint = friction_fingerprint(&report);
        report.id = derive_id(
            &format!("{}\0{}", report.provenance.space_id, report.fingerprint),
            "friction-report",
        );
        let state = self.row_state(KIND_FRICTION_REPORTS, &report.id);
        if state == RowState::Tombstoned {
            return Err(DocError::Schema("friction report was deleted".into()));
        }
        let existing = self.overlay_row(KIND_FRICTION_REPORTS, &report.id);
        let counter_key = match import_id {
            Some(id) => format!("{COUNTER_PREFIX}{}", derive_id(id, "friction-import")),
            None => format!(
                "{COUNTER_PREFIX}{}",
                derive_id(&self.device_id, "friction-device")
            ),
        };
        if import_id.is_some()
            && existing
                .as_ref()
                .is_some_and(|row| row.fields.contains_key(&counter_key))
        {
            return Ok((
                existing
                    .as_ref()
                    .and_then(decode)
                    .ok_or_else(|| DocError::Schema("invalid friction report".into()))?,
                false,
            ));
        }
        let counter = existing
            .as_ref()
            .and_then(|row| row.fields.get(&counter_key));
        let count = counter
            .and_then(|v| v.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        let last_seen = counter
            .and_then(|v| v.get("lastSeen"))
            .and_then(Value::as_i64)
            .unwrap_or(report.provenance.created_at)
            .max(report.provenance.created_at);
        let mut history: Vec<FrictionOccurrence> = counter
            .and_then(|v| v.get("history"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        history.push(FrictionOccurrence { at: report.provenance.created_at,
            chat_id: report.provenance.chat_id.clone(), space_id: report.provenance.space_id.clone() });
        history.sort_by_key(|occurrence| occurrence.at);
        let excess = history.len().saturating_sub(OCCURRENCES_KEPT);
        history.drain(..excess);
        report.occurrences = 1;
        report.occurrence_history.clear();
        report.last_seen = report.provenance.created_at;
        report.status = FrictionStatus::Open;
        let mut fields: BTreeMap<String, Value> = if existing.is_some() {
            BTreeMap::new()
        } else {
            let Value::Object(map) = serde_json::to_value(&report)? else {
                unreachable!()
            };
            map.into_iter().collect()
        };
        fields.insert(counter_key, json!({"count": count, "lastSeen": last_seen, "history": history}));
        self.observe_row(KIND_FRICTION_REPORTS, &report.id);
        let op = RowOp {
            kind: KIND_FRICTION_REPORTS.into(),
            id: report.id.clone(),
            op: if existing.is_some() {
                OpKind::Update
            } else {
                OpKind::Upsert
            },
            set: Some(fields),
            hlc: self.next_hlc(),
            clocks: None,
        };
        check_op_size(&op)?;
        self.write_ops(vec![op])?;
        let report = self
            .overlay_row(KIND_FRICTION_REPORTS, &report.id)
            .as_ref()
            .and_then(decode)
            .ok_or_else(|| DocError::Schema("friction report could not be read".into()))?;
        Ok((report, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::{FrictionKind, FrictionProvenance, FrictionSource};

    fn report(space: &str, chat: &str, summary: &str, time: i64) -> FrictionReport {
        FrictionReport {
            id: String::new(),
            space_name: None,
            kind: FrictionKind::Bug,
            summary: summary.into(),
            what_happened: "Failure".into(),
            workaround: None,
            suggestion: None,
            approval: None,
            severity: None,
            links: vec![],
            provenance: FrictionProvenance {
                chat_id: chat.into(),
                harness: "codex".into(),
                model: None,
                space_id: space.into(),
                work_item_id: None,
                branch: None,
                created_at: time,
                source: FrictionSource::Agent,
                file_name: None,
            },
            fingerprint: String::new(),
            occurrences: 0,
            occurrence_history: Vec::new(),
            last_seen: 0,
            status: FrictionStatus::Open,
            promoted_item_id: None,
            promoted_at: None,
        }
    }

    #[test]
    fn friction_cross_space_filters_pending_rows_before_decoding() {
        let mut doc = RegistryDoc::new("device");
        doc.record_friction(report("local", "chat", "Local", 5)).unwrap();
        let mut foreign = report("other", "chat", "review_publish failed", 10);
        foreign.kind = FrictionKind::ToolFailure;
        doc.record_friction(foreign).unwrap();
        let rows = doc.friction_report_candidates(Some(FrictionKind::ToolFailure), None, Some(8), None, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provenance.space_id, "other");
        assert!(doc.friction_report_candidates(None, None, Some(11), None, None).is_empty());
    }

    #[test]
    fn friction_round_trip_and_deduplication() {
        let mut doc = RegistryDoc::new("device");
        let first = doc
            .record_friction(report("space", "chat-1", "Test  failure", 1))
            .unwrap();
        assert_eq!(doc.friction_reports("space"), vec![first.clone()]);
        let mut value = serde_json::to_value(&first).unwrap();
        value.as_object_mut().unwrap().remove("promotedItemId");
        value.as_object_mut().unwrap().remove("promotedAt");
        value.as_object_mut().unwrap().remove("occurrenceHistory");
        let legacy: FrictionReport = serde_json::from_value(value).unwrap();
        assert_eq!(legacy.promoted_item_id, None);
        assert_eq!(legacy.promoted_at, None);
        assert!(legacy.occurrence_history.is_empty());
        let mut promoted = first.clone();
        promoted.promoted_item_id = Some("item".into());
        promoted.promoted_at = Some(42);
        assert_eq!(
            serde_json::from_value::<FrictionReport>(serde_json::to_value(&promoted).unwrap())
                .unwrap(),
            promoted
        );
        let second = doc
            .record_friction(report("space", "chat-2", " test failure ", 2))
            .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(second.occurrences, 2);
        assert_eq!(second.last_seen, 2);
        assert_eq!(second.occurrence_history.iter().map(|o| (o.at, o.chat_id.as_str(), o.space_id.as_str())).collect::<Vec<_>>(), vec![(1, "chat-1", "space"), (2, "chat-2", "space")]);
        assert_eq!(second.provenance.chat_id, "chat-1");
        let other = doc
            .record_friction(report("other", "chat-2", "test failure", 3))
            .unwrap();
        assert_ne!(second.id, other.id);
        assert_eq!(doc.friction_reports("space"), vec![second.clone()]);
        let restored = RegistryDoc::from_bytes(&doc.to_bytes().unwrap(), "device").unwrap();
        assert_eq!(restored.friction_reports("space"), vec![second]);
    }
    /// A row that no longer decodes is refused before the dismissal is
    /// written; a repeat of the dismissing operation replays, another is
    /// refused.
    #[test]
    fn dismiss_validates_before_writing_and_replays_its_operation() {
        let mut doc = RegistryDoc::new("device");
        let broken = doc.record_friction(report("space", "chat", "Broken", 1)).unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("kind".to_owned(), Value::String("not-a-kind".into()));
        let hlc = doc.next_hlc();
        doc.write_ops(vec![RowOp { kind: KIND_FRICTION_REPORTS.into(), id: broken.id.clone(), op: OpKind::Update, set: Some(fields), hlc, clocks: None }]).unwrap();
        let error = doc.dismiss_friction("space", &broken.id, "Fixed", "op-1").unwrap_err();
        assert!(error.to_string().contains("could not be read"), "{error}");
        let row = doc.overlay_row(KIND_FRICTION_REPORTS, &broken.id).unwrap();
        assert_eq!(row.fields.get("status").and_then(Value::as_str), Some("open"), "nothing was written");
        assert!(!row.fields.contains_key(DISMISSAL_OPERATION_FIELD));

        let good = doc.record_friction(report("space", "chat", "Good", 2)).unwrap();
        assert!(doc.dismiss_friction("other", &good.id, "Fixed", "op-1").unwrap_err().to_string().contains("not found"));
        let first = doc.dismiss_friction("space", &good.id, "Fixed", "op-1").unwrap();
        assert_eq!(first.status, FrictionStatus::Dismissed);
        let clocks = doc.overlay_row(KIND_FRICTION_REPORTS, &good.id).unwrap().clocks;
        assert_eq!(doc.dismiss_friction("space", &good.id, "Fixed", "op-1").unwrap(), first);
        assert_eq!(doc.overlay_row(KIND_FRICTION_REPORTS, &good.id).unwrap().clocks, clocks, "a replay writes nothing");
        assert!(doc.dismiss_friction("space", &good.id, "Again", "op-2").unwrap_err().to_string().contains("already dismissed"));
    }

    #[test]
    fn a_friction_write_moves_only_the_friction_aware_outline_marker() {
        let mut doc = RegistryDoc::new("device");
        let (full, blind) = (doc.work_outline_structure_generation(), doc.work_outline_structure_generation_except_friction());
        doc.record_friction(report("space", "chat", "failure", 1)).unwrap();
        assert!(doc.work_outline_structure_generation() > full);
        assert_eq!(doc.work_outline_structure_generation_except_friction(), blind);

        let mut fields = BTreeMap::new();
        fields.insert("title".to_owned(), Value::String("Item".into()));
        fields.insert("spaceId".to_owned(), Value::String("space".into()));
        let hlc = doc.next_hlc();
        doc.write_ops(vec![RowOp { kind: crate::registry::work_outline::KIND_WORK_ITEMS.into(), id: "item".into(), op: OpKind::Upsert, set: Some(fields), hlc, clocks: None }]).unwrap();
        assert!(doc.work_outline_structure_generation_except_friction() > blind, "outline rows still count");
    }

    #[test]
    fn friction_history_keeps_the_latest_fifty_occurrences() {
        let mut doc = RegistryDoc::new("device");
        for at in 0..55 {
            doc.record_friction(report("space", "chat", "failure", at)).unwrap();
        }
        let report = doc.friction_reports("space").pop().unwrap();
        assert_eq!(report.occurrences, 55);
        assert_eq!(report.occurrence_history.len(), 50);
        assert_eq!(report.occurrence_history.first().unwrap().at, 5);
        assert_eq!(report.occurrence_history.last().unwrap().at, 54);
    }

    #[test]
    fn friction_concurrent_devices_preserve_occurrences() {
        let mut first = RegistryDoc::new("device-a");
        let mut second = RegistryDoc::new("device-b");
        let a = first
            .record_friction(report("space", "chat-a", "failure", 1))
            .unwrap();
        second
            .record_friction(report("space", "chat-b", "failure", 2))
            .unwrap();
        let other_op = second.pending[0].ops[0].clone();
        let current = first.overlay_row(KIND_FRICTION_REPORTS, &a.id).unwrap();
        let merged = apply_op(Some(&current), &other_op).0.unwrap();
        let merged = decode(&merged).unwrap();
        assert_eq!(merged.occurrences, 2);
        assert_eq!(merged.last_seen, 2);
        assert_eq!(merged.occurrence_history.len(), 2);
    }
    #[test]
    fn friction_fingerprint_includes_kind_and_command() {
        let base = report("space", "chat", "failure", 1);
        let mut changed = base.clone();
        changed.kind = FrictionKind::Permission;
        assert_ne!(friction_fingerprint(&base), friction_fingerprint(&changed));
        changed = base.clone();
        changed.approval = Some(mast_proto::FrictionApproval {
            command: "cargo test".into(),
            why: "permission".into(),
            answer: None,
            exact: false,
        });
        assert_ne!(friction_fingerprint(&base), friction_fingerprint(&changed));
    }
}
