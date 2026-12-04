//! The ledger-v2 migration (T5, D-98) and the choices it leaves on legacy
//! rules.
//!
//! [`RegistryDoc::migrate_directive_ledger`] rewrites a Space's first-model
//! (v1) rows that are in force or pending as ledger-v2 rows, in one batch,
//! with one set revision per touched set (reason `migration`). It is
//! level-triggered and idempotent: a v2 row is never touched again, and the
//! set revision's id is derived from the Space, the set and `ledger-v2`, so a
//! second run writes nothing. It writes only while the v2 gate is open (no
//! recent paired device lacks `directive-ledger-v2`), so no peer is left
//! reading rows it cannot interpret.
//!
//! | v1 row | written |
//! |---|---|
//! | in force (approved, confirmed or provisional) | `ledgerVersion: 2`; with no lapse, `itemCompleted` for an item-scoped row, else 7 days from now (D-99) |
//! | proposed (agent or import) | `ledgerVersion: 2`; the lapse its v1 reading had, 7 days from creation (D-88) (a legacy rule too; it waits for the choice until then) |
//! | legacy `rule` / `preference` in force | `ledgerVersion: 2`, no lapse of its own (an item-scoped one still lapses with its item, D-99): it waits for the user's choice ([`DirectiveView::migration_choice`]) |
//! | rejected, expired, superseded | nothing (they keep their v1 reading) |
//!
//! A user-cited row past its 24 hours (or any legacy rule) is marked `seen`,
//! so it does not come back as undoable; a provisional one stays undoable,
//! as it was still reviewable. A row tied to a work item that already
//! completed is migrated like the rest and so lapses with its item (D-99):
//! the one case where the migration takes a row out of force. Any other row
//! the rewrite would take out of force stays v1 ([`LedgerMigration::kept_v1`]).
//!
//! The choices ([`DirectiveDecisionAction::MakeInstruction`],
//! [`DirectiveDecisionAction::MakeGlobalInstruction`],
//! [`DirectiveDecisionAction::KeepAsOverride`], or `retire`) are review
//! decisions: [`RegistryDoc::plan_migration_choice`].

use mast_proto::directives::{
    DirectiveDecision, DirectiveMark, DirectiveRecord, DirectiveStatus, KEPT_AS_OVERRIDE_REASON, LEDGER_MIGRATION_SEED, MADE_INSTRUCTION_REASON,
    MIGRATION_REVISION_REASON,
};
use mast_proto::work_outline_instructions::{InstructionScope, InstructionSource};

use super::super::instructions::{NewInstruction, check_instruction_text, checked_source};
use super::*;

/// What one migration pass did (ids of directive rows and set revisions).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerMigration {
    /// The devices that hold the migration back (the v2 gate); nothing was
    /// written.
    pub blocked_by: Vec<String>,
    /// Rows rewritten as ledger v2.
    pub migrated: Vec<String>,
    /// Legacy rules now waiting for the user's choice.
    pub choices: Vec<String>,
    /// Rows left on the first model because the rewrite would take them out
    /// of force (a safety net: none are expected).
    pub kept_v1: Vec<String>,
    /// Set revisions recorded (reason `migration`).
    pub revisions: Vec<String>,
    /// Sets that got no migration revision because they hold more than
    /// `MAX_REVISION_ENTRIES` rows (`None` = the Space level). Their rows
    /// are migrated all the same; the engine logs a warning.
    pub oversized_sets: Vec<Option<String>>,
}

impl LedgerMigration {
    /// Whether the pass wrote anything.
    pub fn wrote(&self) -> bool {
        !self.migrated.is_empty() || !self.revisions.is_empty()
    }
}

/// The Mast-global instruction a `makeGlobalInstruction` choice approves
/// (written by the user-config writer with the review joined).
pub(super) struct GlobalInstruction {
    pub row_id: String,
    pub text: String,
    /// The legacy directive the instruction was made from
    /// (`sourceDirectiveId` on the row).
    pub source_directive_id: String,
    pub provenance: Value,
}

/// The operation-id seed of `project`'s set (`None` = the Space level).
fn migration_seed(space_id: &str, project: Option<&str>) -> String {
    format!("{space_id}/{}/{LEDGER_MIGRATION_SEED}", project.unwrap_or("space"))
}

/// The writes that migrate `record` (shown as `view` before the pass) and
/// the record as it reads afterwards, or `None` when it stays v1.
fn migrate_row(
    record: &DirectiveRecord,
    view: &DirectiveView,
    system: &WorkOutlineActor,
    by: &Value,
    now_ms: i64,
) -> Option<(BTreeMap<String, Value>, DirectiveRecord)> {
    let mut next = record.clone();
    next.ledger_version = LEDGER_VERSION_2;
    let mut set = BTreeMap::from([("ledgerVersion".to_owned(), json!(LEDGER_VERSION_2))]);
    let mut lapse = None;
    match view.status {
        DirectiveStatus::Active => {
            // D-99: the 7-day clock of an approved row starts now; an
            // item-scoped one lapses with its item. A legacy rule keeps no
            // lapse until the user chooses.
            if !record.kind.is_legacy() && record.expires_when.is_none() {
                lapse = Some(match (&record.scope.scope, &record.scope.work_item_id) {
                    (DirectiveScopeKind::WorkItem, Some(item)) => {
                        DirectiveExpiry::ItemCompleted { work_item_id: item.clone() }
                    }
                    _ => DirectiveExpiry::At { at: now_ms.saturating_add(dlimits::LAPSE_MS) },
                });
            }
            let unreviewed_citation =
                record.source.is_user_message() && record.approval.is_none() && record.seen.is_none();
            if unreviewed_citation && (record.kind.is_legacy() || !view.provisional) {
                let mark = json!({ "by": by, "at": now_ms, "reason": MIGRATION_REVISION_REASON });
                next.seen = Some(DirectiveMark {
                    by: system.clone(),
                    at: now_ms,
                    reason: Some(MIGRATION_REVISION_REASON.to_owned()),
                });
                set.insert("seen".to_owned(), mark);
            }
        }
        DirectiveStatus::Proposed => {
            // D-88: in force unapproved now, lapsing when the v1 reading
            // would have rejected it as unreviewed.
            let due = record.created_at.saturating_add(dlimits::UNREVIEWED_EXPIRY_MS);
            let sooner = matches!(record.expires_when, Some(DirectiveExpiry::At { at }) if at <= due);
            if !sooner {
                lapse = Some(DirectiveExpiry::At { at: due });
            }
        }
        _ => return None,
    }
    if let Some(lapse) = lapse {
        set.insert("expiresWhen".to_owned(), serde_json::to_value(&lapse).unwrap_or(Value::Null));
        next.expires_when = Some(lapse);
    }
    Some((set, next))
}

/// A legacy row's provenance as an instruction source: the cited message
/// when it has one, and the directive text as the excerpt.
fn instruction_source(record: &DirectiveRecord, text: &str) -> InstructionSource {
    let excerpt = Some(text.chars().take(limits::MAX_INSTRUCTION_EXCERPT_CHARS).collect());
    match &record.source {
        DirectiveSource::UserMessage { chat_id, message_id, content_hash, .. } => InstructionSource {
            chat_id: Some(chat_id.clone()),
            message_id: Some(message_id.clone()),
            excerpt,
            content_hash: Some(content_hash.clone()),
        },
        _ => InstructionSource { chat_id: None, message_id: None, excerpt, content_hash: None },
    }
}

impl RegistryDoc {
    /// Migrate `space_id`'s v1 directive rows to ledger v2 (see the module
    /// docs). Writes nothing while the v2 gate is closed, and nothing on a
    /// second run. Run by the device that hosts the Space.
    pub fn migrate_directive_ledger(&mut self, space_id: &str, now_ms: i64) -> Outcome<LedgerMigration> {
        let (report, plan) = self.plan_ledger_migration(space_id, now_ms)?;
        if !plan.is_empty() {
            self.commit(plan, &[])?;
        }
        Ok(report)
    }

    /// What [`Self::migrate_directive_ledger`] would do now, without writing:
    /// [`LedgerMigration::wrote`] is false when the gate is closed or no row
    /// would be rewritten.
    /// The host reads this first, so a pass with nothing to write takes no
    /// write lock and wakes nobody.
    pub fn ledger_migration_preview(&self, space_id: &str, now_ms: i64) -> Outcome<LedgerMigration> {
        self.plan_ledger_migration(space_id, now_ms).map(|(report, _)| report)
    }

    fn plan_ledger_migration(&self, space_id: &str, now_ms: i64) -> Outcome<(LedgerMigration, Vec<Planned>)> {
        self.require_space(space_id)?;
        let mut report = LedgerMigration::default();
        let records = self.directive_records(space_id);
        if records.iter().all(|r| r.is_v2() || r.kind == DirectiveKind::Unknown) {
            return Ok((report, Vec::new()));
        }
        let blocking = self.ledger_v2_blocking_devices(now_ms);
        if !blocking.is_empty() {
            report.blocked_by = blocking;
            return Ok((report, Vec::new()));
        }
        let copies = self.directive_copies(space_id);
        let completed = self.completed_work_items(space_id);
        let before = self.directive_views_shared(space_id, now_ms);
        let system = WorkOutlineActor {
            kind: WorkOutlineActorKind::System,
            device_id: self.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        };
        let by = actor_row_value(&system);

        let mut after_records = records.clone();
        let mut writes: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        for (record, slot) in records.iter().zip(after_records.iter_mut()) {
            if record.is_v2() || record.kind == DirectiveKind::Unknown {
                continue;
            }
            let Some(view) = before.iter().find(|v| v.id == record.id) else { continue };
            if !matches!(view.status, DirectiveStatus::Active | DirectiveStatus::Proposed) {
                continue;
            }
            if let Some((set, next)) = migrate_row(record, view, &system, &by, now_ms) {
                writes.insert(record.id.clone(), set);
                *slot = next;
            }
        }
        if writes.is_empty() {
            return Ok((report, Vec::new()));
        }
        // The migration never takes a row out of force, except a row tied to
        // a work item that already completed: it lapses with its item (D-99).
        // Any other row that would drop out stays v1 (a safety net; the
        // table above keeps them all).
        let item_done = |v: &DirectiveView| {
            v.scope.scope == DirectiveScopeKind::WorkItem && v.scope.work_item_id.as_ref().is_some_and(|item| completed.contains(item))
        };
        let mut after = resolve_directives(&after_records, &copies, &completed, now_ms);
        let dropped: Vec<String> = before
            .iter()
            .filter(|v| v.in_force() && !item_done(v))
            .filter(|v| after.iter().find(|a| a.id == v.id).is_none_or(|a| !a.in_force()))
            .map(|v| v.id.clone())
            .collect();
        if !dropped.is_empty() {
            for (record, slot) in records.iter().zip(after_records.iter_mut()) {
                if dropped.contains(&record.id) && writes.remove(&record.id).is_some() {
                    *slot = record.clone();
                    report.kept_v1.push(record.id.clone());
                }
            }
            after = resolve_directives(&after_records, &copies, &completed, now_ms);
        }
        report.choices = after.iter().filter(|v| v.migration_choice).map(|v| v.id.clone()).collect();

        let mut plan: Vec<Planned> = writes
            .iter()
            .map(|(id, set)| Planned::update(KIND_DIRECTIVES, id, set.clone()))
            .collect();
        report.migrated = writes.keys().cloned().collect();

        // One revision per touched set: the Space level for a Space-root
        // row, plus every live project (Space-root rows belong to each).
        let tree = self.outline_tree(space_id);
        let projects: Vec<String> = tree
            .items
            .values()
            .filter(|item| item.is_project && !item.archived())
            .map(|item| item.id.clone())
            .collect();
        let migrated: Vec<&DirectiveView> = after.iter().filter(|v| writes.contains_key(&v.id)).collect();
        let mut sets: Vec<Option<String>> = Vec::new();
        if migrated.iter().any(|v| v.scope.scope == DirectiveScopeKind::SpaceRoot) {
            sets.push(None);
        }
        for project in &projects {
            if migrated.iter().any(|v| in_project_set(v, Some(project))) {
                sets.push(Some(project.clone()));
            }
        }
        let revisions = self.directive_set_revisions(space_id);
        let hash = inputs_hash(&(space_id, LEDGER_MIGRATION_SEED));
        for project in sets {
            let id = derive_id(&migration_seed(space_id, project.as_deref()), droles::SET_REVISION);
            if self.row_state(KIND_DIRECTIVE_SET_REVISIONS, &id) != RowState::Absent {
                continue;
            }
            let entries = current_entries(&after, project.as_deref());
            if entries.len() > dlimits::MAX_REVISION_ENTRIES {
                report.oversized_sets.push(project);
                continue;
            }
            let generation = revisions
                .iter()
                .filter(|r| r.project_item_id == project)
                .map(|r| r.generation)
                .max()
                .unwrap_or(0)
                + 1;
            let mut set = BTreeMap::from([
                ("spaceId".to_owned(), json!(space_id)),
                ("generation".to_owned(), json!(generation)),
                ("hash".to_owned(), json!(set_hash(&entries))),
                ("entries".to_owned(), serde_json::to_value(&entries).unwrap_or(Value::Null)),
                ("reason".to_owned(), json!(MIGRATION_REVISION_REASON)),
                ("createdBy".to_owned(), by.clone()),
                ("createdAt".to_owned(), json!(now_ms)),
                ("inputsHash".to_owned(), json!(hash)),
                ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
            ]);
            if let Some(project) = &project {
                set.insert("projectItemId".to_owned(), json!(project));
            }
            plan.push(Planned::upsert(KIND_DIRECTIVE_SET_REVISIONS, &id, set));
            report.revisions.push(id);
        }
        Ok((report, plan))
    }

    /// The writes of one migration choice on `record` (a legacy rule waiting
    /// for it): a Space or work-item instruction, or an approved override,
    /// plus the legacy row's retirement, all in the review's batch. A
    /// Mast-global instruction is returned for the user-config writer.
    #[allow(clippy::too_many_arguments)] // one decision's planner, fed the review's running state
    pub(super) fn plan_migration_choice(
        &self,
        p: &ReviewDirectivesParams,
        decision: &DirectiveDecision,
        record: &DirectiveRecord,
        view: &DirectiveView,
        actor: &WorkOutlineActor,
        next_seq: &mut u32,
        now_ms: i64,
    ) -> Outcome<(Vec<Planned>, Option<GlobalInstruction>)> {
        let derived = format!("{}/{}", p.operation_id, record.id);
        if !view.migration_choice {
            // A replay of the review that made this choice writes nothing:
            // the row it derived from the same operation id is there.
            if self.migration_choice_made(&derived, decision.action) {
                return Ok((Vec::new(), None));
            }
            return Err(invalid(format!(
                "{} is not a legacy rule waiting for a migration choice",
                view.label
            )));
        }
        let by = actor_row_value(actor);
        let text = match decision.text.as_deref() {
            Some(text) => text.trim().to_owned(),
            None => view.text.clone(),
        };
        let retire = |reason: &str| {
            Planned::update(
                KIND_DIRECTIVES,
                &record.id,
                BTreeMap::from([("expiry".to_owned(), json!({ "by": by, "at": now_ms, "reason": reason }))]),
            )
        };
        match decision.action {
            DirectiveDecisionAction::MakeInstruction => {
                check_instruction_text(&text)?;
                let scope = match (&view.scope.scope, &view.scope.work_item_id) {
                    (DirectiveScopeKind::WorkItem, Some(item)) => {
                        InstructionScope::WorkItem { work_item_id: item.clone() }
                    }
                    _ => InstructionScope::SpaceRoot,
                };
                let work_item_id = self.instruction_scope_item(&record.space_id, &scope)?;
                let source = checked_source(Some(&instruction_source(record, &text)))?;
                let id = derive_id(&derived, roles::INSTRUCTION);
                let hash = inputs_hash(&(&derived, &text));
                let mut plan = self.plan_new_instruction(
                    NewInstruction {
                        id: &id,
                        space_id: &record.space_id,
                        work_item_id: work_item_id.as_deref(),
                        text: &text,
                        placement: Default::default(),
                        source,
                        source_proposal_id: None,
                        inputs_hash: &hash,
                        action: "Making this an instruction",
                    },
                    actor,
                    now_ms,
                )?;
                plan.push(retire(MADE_INSTRUCTION_REASON));
                Ok((plan, None))
            }
            DirectiveDecisionAction::MakeGlobalInstruction => {
                check_instruction_text(&text)?;
                let source = checked_source(Some(&instruction_source(record, &text)))?;
                let global = GlobalInstruction {
                    row_id: derive_id(&derived, mast_proto::user_config::roles::USER_INSTRUCTION),
                    text,
                    source_directive_id: record.id.clone(),
                    provenance: serde_json::to_value(&source).unwrap_or(Value::Null),
                };
                Ok((vec![retire(MADE_INSTRUCTION_REASON)], Some(global)))
            }
            DirectiveDecisionAction::KeepAsOverride => {
                // The rule names no instruction it overrides, so the
                // override names no target: it keeps approved weight and
                // does not outrank instructions (S-4).
                check_directive_text(&text)?;
                // D-106: 24 hours unless the user sets the time.
                let lapse = match decision.expires_at {
                    Some(at) if at <= now_ms => return Err(invalid("A lapse time must be in the future")),
                    Some(at) => DirectiveExpiry::At { at },
                    None => default_lapse(DirectiveKind::Override, &record.scope, true, now_ms),
                };
                let id = derive_id(&derived, droles::DIRECTIVE);
                *next_seq += 1;
                let mut set = BTreeMap::from([
                    ("spaceId".to_owned(), json!(record.space_id)),
                    ("seq".to_owned(), json!(*next_seq)),
                    ("scope".to_owned(), serde_json::to_value(&record.scope).unwrap_or(Value::Null)),
                    ("kind".to_owned(), json!(DirectiveKind::Override.as_str())),
                    ("topic".to_owned(), json!(record.topic)),
                    ("text".to_owned(), json!(text)),
                    ("source".to_owned(), serde_json::to_value(&record.source).unwrap_or(Value::Null)),
                    ("createdBy".to_owned(), by.clone()),
                    ("createdAt".to_owned(), json!(now_ms)),
                    ("inputsHash".to_owned(), json!(inputs_hash(&(&derived, &text)))),
                    ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
                    ("ledgerVersion".to_owned(), json!(LEDGER_VERSION_2)),
                    ("expiresWhen".to_owned(), serde_json::to_value(&lapse).unwrap_or(Value::Null)),
                    ("rationale".to_owned(), json!(format!("Kept {} as an override", view.label))),
                    ("approval".to_owned(), json!({ "by": by, "at": now_ms, "lapseSet": true })),
                    ("seen".to_owned(), json!({ "by": by, "at": now_ms })),
                ]);
                if let Some(project) = &record.project_item_id {
                    set.insert("projectItemId".to_owned(), json!(project));
                }
                Ok((vec![Planned::upsert(KIND_DIRECTIVES, &id, set), retire(KEPT_AS_OVERRIDE_REASON)], None))
            }
            _ => Err(invalid("Not a migration choice")),
        }
    }

    /// Whether a review with this derived id (`operation/directive`) already
    /// made `action`'s choice: the row it writes exists.
    fn migration_choice_made(&self, derived: &str, action: DirectiveDecisionAction) -> bool {
        let (kind, id) = match action {
            DirectiveDecisionAction::MakeInstruction => {
                (KIND_WORK_ITEM_INSTRUCTIONS, derive_id(derived, roles::INSTRUCTION))
            }
            DirectiveDecisionAction::MakeGlobalInstruction => (
                mast_proto::user_config::KIND_USER_INSTRUCTIONS,
                derive_id(derived, mast_proto::user_config::roles::USER_INSTRUCTION),
            ),
            DirectiveDecisionAction::KeepAsOverride => (KIND_DIRECTIVES, derive_id(derived, droles::DIRECTIVE)),
            _ => return false,
        };
        self.row_state(kind, &id) != RowState::Absent
    }
}
