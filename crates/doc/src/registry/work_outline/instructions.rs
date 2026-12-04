//! Work Outline instruction rows (Milestone 2): `workItemInstructions`,
//! `instructionRevisions`, `instructionRevisionApplications`, and the
//! host-written `executionSession` report on session-status rows.
//!
//! Schemas: `docs/internal/plans/work-outline/m0-registry-persistence.md` 7.2, 7.8,
//! 7.9 as amended by `m0-contract.md` sections 5.2 and 5.6 and the
//! "Milestone 2 contract notes". The write rules are the Milestone 1 ones
//! (create-if-absent that never revives a tombstone, `update` ops without
//! immutable fields, clock observation, size gate, one batch per mutation):
//!
//! - instructions: id `derive_id(operationId, "instruction")`; `spaceId`,
//!   `workItemId` (absent = Space root), `source`, `createdBy`, `createdAt`,
//!   `inputsHash` are written once at create; `text`, `orderKey`, and the
//!   archive pair `archivedAt` + `archivedBy` (one op) are LWW. Ordering is
//!   `(orderKey, id)` within the scope; re-keyed siblings are order-only
//!   writes. Budgets: text, excerpt, live instructions per scope, and every
//!   affected item's effective instructions must still build a revision.
//! - revisions: id `derive_id(operationId, "revision")`, ONE `body` JSON
//!   field written by a single upsert, never updated. Integrity is verified
//!   on every read.
//! - applications: id `derive_id(operationId, "application")`, written once;
//!   `appliedHlc` is the writing op's own HLC; `revisionHash` (additive)
//!   records the verified hash so a selection can be pinned before the
//!   revision row syncs. A `keepSession` application (`keepInstructionSession`)
//!   targets what the Chat's Execution Session received; with an empty
//!   `revisionId` it selects "no Work Outline instructions".

use std::collections::HashMap;

use mast_proto::work_outline::{
    ApplyInstructionRevisionParams, ArchiveWorkItemInstructionParams,
    CreateInstructionRevisionParams, CreateWorkItemInstructionParams, InstructionPlacement,
    KeepInstructionSessionParams, MoveWorkItemInstructionParams, RestoreWorkItemInstructionParams, UpdateWorkItemInstructionParams,
    WorkItemView,
};
use mast_proto::work_outline_instructions::{
    EffectiveInstructions, ExecutionSessionReport, InstructionApplicationReason,
    InstructionRevisionIntegrity, InstructionRevisionPin, InstructionRevisionView,
    InstructionScope, InstructionSource, InstructionTurnBoundary, SPACE_ROOT_SCOPE_TITLE,
    WorkItemInstructionView, resolve_effective_instructions,
    resolve_effective_instructions_with_global,
};
use mast_proto::work_outline_instructions::DirectivesSection;
use mast_proto::directives_render::{BlockOptions, render_directive_block};
use mast_proto::work_outline_order::valid_order_key;

use super::materialize::{
    DecodedApplication, RevisionCheck, bare_view, decode_application, decode_instruction,
    decode_revision, resolver_views, select_application,
};
use super::*;

/// Longest accepted source Chat / message id.
const MAX_SOURCE_ID_CHARS: usize = 256;

fn limit(message: impl Into<String>) -> WorkOutlineError {
    err(WorkOutlineErrorCode::LimitExceeded, message)
}

pub(super) fn check_instruction_text(text: &str) -> Outcome<()> {
    if text.trim().is_empty() {
        return Err(invalid("An instruction needs text"));
    }
    let chars = text.chars().count();
    if chars > limits::MAX_INSTRUCTION_TEXT_CHARS {
        return Err(limit(format!(
            "Instructions are limited to {} characters (this one is {chars})",
            limits::MAX_INSTRUCTION_TEXT_CHARS
        )));
    }
    Ok(())
}

/// Validate creation provenance. `contentHash` is recomputed as
/// `sha256(excerpt)` whenever an excerpt is present (contract M2 note 5); a
/// hash without an excerpt is kept as given. An empty source is no source.
pub(super) fn checked_source(
    source: Option<&InstructionSource>,
) -> Outcome<Option<InstructionSource>> {
    let Some(source) = source else {
        return Ok(None);
    };
    if let Some(excerpt) = &source.excerpt {
        let chars = excerpt.chars().count();
        if chars > limits::MAX_INSTRUCTION_EXCERPT_CHARS {
            return Err(limit(format!(
                "Source excerpts are limited to {} characters (this one is {chars})",
                limits::MAX_INSTRUCTION_EXCERPT_CHARS
            )));
        }
    }
    for (what, value) in [
        ("Chat", &source.chat_id),
        ("message", &source.message_id),
        ("content hash", &source.content_hash),
    ] {
        if let Some(value) = value
            && (value.is_empty() || value.chars().count() > MAX_SOURCE_ID_CHARS)
        {
            return Err(invalid(format!("Invalid source {what}")));
        }
    }
    let checked = InstructionSource {
        content_hash: source
            .excerpt
            .as_ref()
            .map(|excerpt| format!("{:x}", Sha256::digest(excerpt.as_bytes())))
            .or_else(|| source.content_hash.clone()),
        ..source.clone()
    };
    Ok((checked != InstructionSource::default()).then_some(checked))
}

/// Live, non-archived instructions of one scope as `(id, valid key)`, in
/// the resolver's `(orderKey, id)` order, without `exclude`.
pub(super) fn scope_siblings(
    instructions: &[WorkItemInstructionView],
    scope: Option<&str>,
    exclude: Option<&str>,
) -> Vec<(String, Option<String>)> {
    let mut scope: Vec<&WorkItemInstructionView> = instructions
        .iter()
        .filter(|i| {
            !i.archived() && i.work_item_id.as_deref() == scope && Some(i.id.as_str()) != exclude
        })
        .collect();
    scope.sort_by(|a, b| (&a.order_key, &a.id).cmp(&(&b.order_key, &b.id)));
    scope
        .into_iter()
        .map(|i| {
            (
                i.id.clone(),
                Some(i.order_key.clone()).filter(|k| valid_order_key(k)),
            )
        })
        .collect()
}

fn instruction_placement_index(
    siblings: &[(String, Option<String>)],
    placement: &InstructionPlacement,
) -> Outcome<usize> {
    let find = |sibling: &str| {
        siblings
            .iter()
            .position(|(id, _)| id == sibling)
            .ok_or_else(|| not_found("The placement sibling is not an instruction of this scope"))
    };
    Ok(match placement {
        InstructionPlacement::First => 0,
        InstructionPlacement::Last => siblings.len(),
        InstructionPlacement::Before {
            sibling_instruction_id,
        } => find(sibling_instruction_id)?,
        InstructionPlacement::After {
            sibling_instruction_id,
        } => find(sibling_instruction_id)? + 1,
    })
}

fn placement_sibling(placement: &InstructionPlacement) -> Option<&str> {
    match placement {
        InstructionPlacement::Before {
            sibling_instruction_id,
        }
        | InstructionPlacement::After {
            sibling_instruction_id,
        } => Some(sibling_instruction_id),
        InstructionPlacement::First | InstructionPlacement::Last => None,
    }
}

/// A new instruction to plan ([`RegistryDoc::plan_new_instruction`]).
pub(super) struct NewInstruction<'a> {
    pub id: &'a str,
    pub space_id: &'a str,
    /// `None` = Space root (already validated).
    pub work_item_id: Option<&'a str>,
    pub text: &'a str,
    pub placement: InstructionPlacement,
    /// Already checked with [`checked_source`].
    pub source: Option<InstructionSource>,
    pub source_proposal_id: Option<&'a str>,
    pub inputs_hash: &'a str,
    /// Leads the budget error ("Adding this instruction would put …").
    pub action: &'a str,
}

/// Order-only writes for re-keyed sibling instructions.
fn plan_instruction_rekeys(rekeys: &[(String, String)], plan: &mut Vec<Planned>) {
    for (id, key) in rekeys {
        plan.push(Planned::update(
            KIND_WORK_ITEM_INSTRUCTIONS,
            id,
            BTreeMap::from([("orderKey".to_owned(), json!(key))]),
        ));
    }
}

/// UTF-16 units of a text once JSON-escaped (what the revision body budget
/// measures).
fn escaped_units(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |s| s.encode_utf16().count())
}

impl RegistryDoc {
    // ── reads ───────────────────────────────────────────────────────────────

    /// Application, revision, and session rows the materializer needs for
    /// one Space (see [`WorkOutlineInputs`]).
    pub(super) fn instruction_inputs(
        &self,
        space_id: &str,
    ) -> (Vec<RegistryRow>, Vec<RegistryRow>, Vec<RegistryRow>) {
        // Only each Chat's newest application decides its selection, so only
        // those rows (and their revisions) are cloned: frames stay the same
        // size however many revisions a Chat has applied over time.
        let mut newest: BTreeMap<String, (DecodedApplication, RegistryRow)> = BTreeMap::new();
        for row in self.overlay_rows(KIND_INSTRUCTION_REVISION_APPLICATIONS) {
            if row.fields.get("spaceId").and_then(Value::as_str) != Some(space_id) {
                continue;
            }
            let Some(decoded) = decode_application(&row) else {
                continue;
            };
            let replace = newest.get(&decoded.view.chat_id).is_none_or(|(kept, _)| {
                (&decoded.view.applied_hlc, &decoded.view.id)
                    > (&kept.view.applied_hlc, &kept.view.id)
            });
            if replace {
                newest.insert(decoded.view.chat_id.clone(), (decoded, row));
            }
        }
        let applications: Vec<RegistryRow> = newest.into_values().map(|(_, row)| row).collect();
        let sessions: Vec<RegistryRow> = self
            .overlay_rows(KIND_SESSIONS)
            .into_iter()
            .filter(|row| {
                row.fields
                    .get("executionSession")
                    .is_some_and(Value::is_object)
            })
            .collect();
        let wanted: BTreeSet<&str> = applications
            .iter()
            .filter_map(|row| row.fields.get("revisionId").and_then(Value::as_str))
            .filter(|id| !id.is_empty())
            .chain(sessions.iter().filter_map(|row| {
                row.fields
                    .get("executionSession")
                    .and_then(|report| report.get("revisionId"))
                    .and_then(Value::as_str)
            }))
            .collect();
        let revisions = wanted
            .into_iter()
            .filter_map(|id| self.overlay_row(KIND_INSTRUCTION_REVISIONS, id))
            .collect();
        (applications, revisions, sessions)
    }

    /// The live revision `revision_id` with its integrity verified.
    pub fn instruction_revision(&self, revision_id: &str) -> Option<InstructionRevisionView> {
        self.overlay_row(KIND_INSTRUCTION_REVISIONS, revision_id)
            .map(|row| decode_revision(&row))
    }

    /// The Space of a live work item.
    pub fn work_item_space(&self, work_item_id: &str) -> Option<String> {
        self.live_item(work_item_id).ok().map(|item| item.space_id)
    }

    /// The Chat's selected revision: the newest accepted application by
    /// `(appliedHlc, id)` among this Space's applications, never substituted
    /// (the same rule as the snapshot's `chatInstructionStates`). A missing
    /// or corrupt revision still returns its pin (hash as recorded by the
    /// application) so delivery fails closed on the integrity check.
    pub fn selected_instruction_revision(&self, chat_id: &str) -> Option<InstructionRevisionPin> {
        let space_id = self
            .chat(chat_id)
            .ok()
            .flatten()?
            .space_id
            .filter(|s| !s.is_empty())?;
        let applications: Vec<DecodedApplication> = self
            .overlay_rows(KIND_INSTRUCTION_REVISION_APPLICATIONS)
            .iter()
            .filter_map(decode_application)
            .filter(|a| a.view.chat_id == chat_id && a.view.space_id == space_id)
            .collect();
        let (application, _integrity, hash) =
            select_application(&applications, |id| match self.instruction_revision(id) {
                None => RevisionCheck::Missing,
                Some(view)
                    if view.space_id == space_id
                        && view.integrity == InstructionRevisionIntegrity::Ok =>
                {
                    RevisionCheck::Valid(view.body.hash)
                }
                Some(view) => RevisionCheck::Corrupt(view.body.hash),
            })?;
        Some(InstructionRevisionPin {
            revision_id: application.view.revision_id.clone(),
            revision_hash: hash,
        })
    }

    /// Whether a chat's selected revision is out of date with the directive
    /// ledger (IS-T2): its directive delivery key differs from the current
    /// one. The new revision is built from the selected one, so instruction
    /// edits made since stay unapplied drift, like a Manager role upgrade.
    /// A chat with no selected revision needs nothing.
    ///
    /// With `mast_global` (the hosting device reads envelope version 3) a
    /// selected revision whose Mast-global entries differ from what a new
    /// revision would carry also needs one (`mast_global_changed`): a
    /// Mast-global edit on any device reaches every running Mast chat this
    /// way. For that change only, a chat with no work-item assignment uses
    /// its selected revision's item, and a chat assigned to an item with no
    /// selected revision gets one built on an empty base (`base_revision_id`
    /// empty: the Mast-global entries, plus the directive section, and none
    /// of the item's unapplied text).
    pub fn directive_refresh(&self, chat_id: &str, now_ms: i64, mast_global: bool) -> DirectiveRefresh {
        let refresh = self.directive_refresh_unchecked(chat_id, now_ms, mast_global);
        match refresh {
            DirectiveRefresh::Needed { mast_global_changed: true, .. }
                if !self.mast_global_refresh_changes(chat_id, &refresh, now_ms) =>
            {
                DirectiveRefresh::NotNeeded
            }
            refresh => refresh,
        }
    }

    /// Whether the revision a Mast-global refresh would build changes the
    /// chat's Mast-global entries, or its directive section. The rows can
    /// differ from what a body carries when the body cap left trailing
    /// entries out; without this check every send would mint the same
    /// clamped revision again.
    fn mast_global_refresh_changes(&self, chat_id: &str, refresh: &DirectiveRefresh, now_ms: i64) -> bool {
        let DirectiveRefresh::Needed {
            work_item_id,
            base_revision_id,
            role,
            from_delivery_key,
            to_delivery_key,
            ..
        } = refresh
        else {
            return false;
        };
        if from_delivery_key != to_delivery_key {
            return true;
        }
        let selected = self
            .selected_instruction_revision(chat_id)
            .and_then(|pin| self.instruction_revision(&pin.revision_id))
            .map(|view| mast_proto::mast_global_content_key(&view.body.entries))
            .unwrap_or_else(|| mast_proto::mast_global_content_key(&[]));
        let params = CreateInstructionRevisionParams {
            work_item_id: work_item_id.clone(),
            operation_id: String::new(),
            role: *role,
            base_revision_id: Some(base_revision_id.clone()),
            directives: to_delivery_key.is_some(),
            mast_global: true,
        };
        // A build that fails is left to the refresh, which reports it.
        self.instruction_revision_body(&params, now_ms)
            .map_or(true, |body| mast_proto::mast_global_content_key(&body.entries) != selected)
    }

    fn directive_refresh_unchecked(&self, chat_id: &str, now_ms: i64, mast_global: bool) -> DirectiveRefresh {
        let Some(pin) = self.selected_instruction_revision(chat_id) else {
            return self.unpinned_mast_global_refresh(chat_id, now_ms, mast_global);
        };
        let Some(space_id) = self
            .chat(chat_id)
            .ok()
            .flatten()
            .and_then(|chat| chat.space_id)
            .filter(|s| !s.is_empty())
        else {
            return DirectiveRefresh::NotNeeded;
        };
        let Some(revision) = self.instruction_revision(&pin.revision_id).filter(|view| {
            view.space_id == space_id && view.integrity == InstructionRevisionIntegrity::Ok
        }) else {
            return DirectiveRefresh::NotNeeded;
        };
        // The common case, a Space with no directives and a chat that never
        // had any: answered without resolving the ledger or the outline.
        let quiet_directives =
            revision.body.directives.is_none() && self.directive_records(&space_id).is_empty();
        let selected_global = mast_proto::mast_global_content_key(&revision.body.entries);
        let current_global = mast_global.then(|| {
            mast_proto::mast_global_content_key(&mast_global_entries_of(&self.user_instructions(false)))
        });
        let mast_global_changed = current_global.as_ref().is_some_and(|key| *key != selected_global);
        if quiet_directives && !mast_global_changed {
            return DirectiveRefresh::NotNeeded;
        }
        // A chat with no assignment cannot apply a revision; it takes the
        // current list when it is assigned or launched again.
        let Some(work_item_id) = self.chat_work_item(chat_id) else {
            return DirectiveRefresh::NotNeeded;
        };
        let current = self.directives_section(&space_id, &work_item_id, now_ms, &[]).map(|s| s.delivery_key);
        let selected = revision.body.directives.as_ref().map(|s| s.delivery_key.clone());
        if current == selected && !mast_global_changed {
            return DirectiveRefresh::NotNeeded;
        }
        DirectiveRefresh::Needed {
            mast_global_changed,
            mast_global_key: current_global,
            work_item_id,
            base_revision_id: pin.revision_id,
            role: self
                .standing_role_of_chat(chat_id)
                .map(|role| role.role)
                .filter(|role| *role == mast_proto::StandingRoleKind::Manager),
            from_delivery_key: selected,
            to_delivery_key: current,
        }
    }

    /// The chat's work-item assignment, if any.
    fn chat_work_item(&self, chat_id: &str) -> Option<String> {
        self.overlay_row(KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id)
            .and_then(|row| row.fields.get("workItemId").and_then(Value::as_str).map(str::to_owned))
            .filter(|id| !id.is_empty())
    }

    /// [`Self::directive_refresh`] for a chat with no selected revision: a
    /// chat assigned to a live item, on a host that reads envelope version 3,
    /// gets its first revision once the user has Mast-global instructions.
    fn unpinned_mast_global_refresh(&self, chat_id: &str, now_ms: i64, mast_global: bool) -> DirectiveRefresh {
        if !mast_global {
            return DirectiveRefresh::NotNeeded;
        }
        let rows = self.user_instructions(false);
        if rows.is_empty() {
            return DirectiveRefresh::NotNeeded;
        }
        let Some(space_id) = self
            .chat(chat_id)
            .ok()
            .flatten()
            .and_then(|chat| chat.space_id)
            .filter(|s| !s.is_empty())
        else {
            return DirectiveRefresh::NotNeeded;
        };
        let Some(work_item_id) = self
            .chat_work_item(chat_id)
            .filter(|id| self.live_item(id).is_ok_and(|item| item.space_id == space_id && !item.archived()))
        else {
            return DirectiveRefresh::NotNeeded;
        };
        DirectiveRefresh::Needed {
            mast_global_changed: true,
            mast_global_key: Some(mast_proto::mast_global_content_key(&mast_global_entries_of(&rows))),
            to_delivery_key: self.directives_section(&space_id, &work_item_id, now_ms, &[]).map(|s| s.delivery_key),
            from_delivery_key: None,
            work_item_id,
            base_revision_id: String::new(),
            role: None,
        }
    }

    /// What a Manager chat's next new send must add to its instructions. Only
    /// the role's current chat qualifies. A selected revision that already
    /// carries the role needs nothing; a missing or corrupt one fails closed
    /// in delivery instead. A `keepSession` application counts as a decision
    /// on the role only when the application just before it selected a
    /// revision that carried the role (the user was offered it and kept the
    /// session); an earlier keep over unrelated project drift is not.
    pub fn manager_role_upgrade(&self, chat_id: &str) -> ManagerRoleUpgrade {
        let Some(role) = self.standing_role_of_chat(chat_id) else {
            return ManagerRoleUpgrade::NotNeeded;
        };
        if role.role != mast_proto::StandingRoleKind::Manager {
            return ManagerRoleUpgrade::NotNeeded;
        }
        let Some(space_id) = self
            .chat(chat_id)
            .ok()
            .flatten()
            .and_then(|chat| chat.space_id)
            .filter(|s| !s.is_empty())
        else {
            return ManagerRoleUpgrade::NotNeeded;
        };
        let mut applications: Vec<DecodedApplication> = self
            .overlay_rows(KIND_INSTRUCTION_REVISION_APPLICATIONS)
            .iter()
            .filter_map(decode_application)
            .filter(|a| a.view.chat_id == chat_id && a.view.space_id == space_id)
            .collect();
        applications.sort_by(|a, b| {
            (&a.view.applied_hlc, &a.view.id).cmp(&(&b.view.applied_hlc, &b.view.id))
        });
        let carries_role = |revision_id: &str| {
            self.instruction_revision(revision_id).is_some_and(|view| {
                view.space_id == space_id
                    && view.integrity == InstructionRevisionIntegrity::Ok
                    && view
                        .body
                        .entries
                        .iter()
                        .any(|entry| entry.instruction_id == mast_proto::MANAGER_ROLE_INSTRUCTION_ID)
            })
        };
        let needed = |base_revision_id| ManagerRoleUpgrade::Needed {
            work_item_id: role.scope_item_id.clone(),
            base_revision_id,
        };
        let Some(newest) = applications.last() else {
            return needed(None);
        };
        if newest.view.reason == InstructionApplicationReason::KeepSession
            && applications
                .len()
                .checked_sub(2)
                .and_then(|i| applications.get(i))
                .is_some_and(|before| carries_role(&before.view.revision_id))
        {
            return ManagerRoleUpgrade::NotNeeded;
        }
        // An empty keepSession revision means the Chat has no selection.
        if newest.view.revision_id.is_empty() {
            return needed(None);
        }
        match self.instruction_revision(&newest.view.revision_id) {
            Some(view)
                if view.space_id == space_id && view.integrity == InstructionRevisionIntegrity::Ok =>
            {
                if carries_role(&view.id) {
                    ManagerRoleUpgrade::NotNeeded
                } else {
                    needed(Some(view.id))
                }
            }
            _ => ManagerRoleUpgrade::NotNeeded,
        }
    }

    /// Decoded instructions of one Space (archived included).
    pub(super) fn instructions_of_space(&self, space_id: &str) -> Vec<WorkItemInstructionView> {
        self.overlay_rows(KIND_WORK_ITEM_INSTRUCTIONS)
            .iter()
            .filter_map(|row| decode_instruction(row).ok())
            .filter(|i| i.space_id == space_id)
            .collect()
    }

    pub(super) fn live_instruction(&self, id: &str) -> Outcome<WorkItemInstructionView> {
        check_id("instruction", id)?;
        let row = self
            .overlay_row(KIND_WORK_ITEM_INSTRUCTIONS, id)
            .ok_or_else(|| not_found("Instruction not found"))?;
        decode_instruction(&row).map_err(|_| invalid("Instruction row is malformed"))
    }

    /// The current effective instructions of a live item, resolved over the
    /// repaired tree exactly as the snapshot resolves them.
    pub fn effective_instructions_of(&self, work_item_id: &str) -> Outcome<EffectiveInstructions> {
        let item = self.live_item(work_item_id)?;
        let tree = self.outline_tree(&item.space_id);
        let views = resolver_views(&tree);
        let by_id: HashMap<&str, &WorkItemView> =
            views.iter().map(|view| (view.id.as_str(), view)).collect();
        let instructions = self.instructions_of_space(&item.space_id);
        Ok(resolve_effective_instructions_with_global(
            work_item_id,
            |id| by_id.get(id).copied(),
            &instructions,
            &self.user_instructions(false),
        ))
    }

    /// The Space Manager's instruction entries: its built-in role text, then
    /// the Space root's own live instructions. It has no work item, so these
    /// are rendered into an envelope with its first prompt, never stored as
    /// a revision.
    pub fn space_manager_instruction_entries(
        &self,
        space_id: &str,
    ) -> Vec<mast_proto::InstructionRevisionEntry> {
        const ROOT_PROBE: &str = "\u{0}space-root";
        let probe = bare_view(ROOT_PROBE, space_id, None, SPACE_ROOT_SCOPE_TITLE.into(), true);
        let instructions = self.instructions_of_space(space_id);
        let root = resolve_effective_instructions(
            ROOT_PROBE,
            |id| (id == ROOT_PROBE).then_some(&probe),
            &instructions,
        );
        mast_proto::stack_space_manager_role_entry(space_id, root.revision_entries())
    }

    /// Whether `scope_item_id` would still fit the instruction budget as the
    /// Manager `role` (its resulting holder and worker model) would carry it.
    /// Nothing is written; the error names what to shorten.
    pub(crate) fn check_manager_role_budget(
        &self,
        scope_item_id: &str,
        role: &mast_proto::StandingRole,
        action: &str,
    ) -> Result<(), String> {
        let Ok(item) = self.live_item(scope_item_id) else {
            return Ok(());
        };
        let Ok(effective) = self.effective_instructions_of(scope_item_id) else {
            return Ok(());
        };
        match effective.with_manager_role(Some(role)).budget_error {
            None => Ok(()),
            Some(error) => Err(format!(
                "{action} would put \"{}\" over the instruction budget: {error}. \
                 Shorten its instructions (or those it inherits), then try again.",
                item.title.as_deref().unwrap_or("Untitled")
            )),
        }
    }

    /// Display label of an instruction scope for error messages.
    fn scope_label(&self, work_item_id: Option<&str>) -> String {
        match work_item_id {
            None => SPACE_ROOT_SCOPE_TITLE.to_owned(),
            Some(id) => {
                let title = self
                    .live_item(id)
                    .ok()
                    .and_then(|item| item.title)
                    .unwrap_or_else(|| "Untitled".into());
                format!("\"{title}\"")
            }
        }
    }

    /// Every item whose effective instructions include `scope` (all items of
    /// the Space for the Space root, else the item and its descendants) must
    /// still build a revision with `instructions` (this Space's rows after
    /// the change), so no item can be pushed over the budget. Items sharing
    /// the same contributing scopes are checked once.
    fn check_instruction_budget(
        &self,
        space_id: &str,
        scope: Option<&str>,
        instructions: &[WorkItemInstructionView],
        action: &str,
    ) -> Outcome<()> {
        let live: Vec<WorkItemInstructionView> = instructions
            .iter()
            .filter(|i| !i.archived())
            .cloned()
            .collect();
        let tree = self.outline_tree(space_id);
        let mut views = resolver_views(&tree);
        // The Space root alone (a Space with no items still has a budget).
        const ROOT_PROBE: &str = "\u{0}space-root";
        views.push(bare_view(
            ROOT_PROBE,
            space_id,
            None,
            SPACE_ROOT_SCOPE_TITLE.into(),
            false,
        ));
        let by_id: HashMap<&str, &WorkItemView> =
            views.iter().map(|view| (view.id.as_str(), view)).collect();
        let contributing: BTreeSet<&str> = live
            .iter()
            .filter_map(|i| i.work_item_id.as_deref())
            .collect();
        let affected: Vec<String> = match scope {
            None => std::iter::once(ROOT_PROBE.to_owned())
                .chain(tree.items.keys().cloned())
                .collect(),
            Some(item) => std::iter::once(item.to_owned())
                .chain(tree.descendants(item))
                .collect(),
        };
        let mut checked: BTreeSet<(Vec<&str>, usize)> = BTreeSet::new();
        for id in &affected {
            // A Manager's revisions carry the built-in role text, so its
            // item is checked with that text counted. The role's length
            // (it follows the project's worker model) is part of the key.
            let manager = self.standing_role(mast_proto::StandingRoleKind::Manager, id);
            let role_chars = manager.as_ref().map_or(0, |role| {
                mast_proto::stack_manager_role_entry(Vec::new(), Some(role))[0]
                    .text
                    .chars()
                    .count()
            });
            let mut key = Vec::new();
            let mut seen = BTreeSet::new();
            let mut cursor = by_id.get(id.as_str()).copied();
            while let Some(item) = cursor {
                if !seen.insert(item.id.as_str()) {
                    break;
                }
                if contributing.contains(item.id.as_str()) {
                    key.push(item.id.as_str());
                }
                if !item.inherit_parent_instructions {
                    break;
                }
                cursor = item
                    .parent_work_item_id
                    .as_deref()
                    .and_then(|p| by_id.get(p).copied());
            }
            if !checked.insert((key, role_chars)) {
                continue;
            }
            let mut effective =
                resolve_effective_instructions(id, |x| by_id.get(x).copied(), &live);
            if manager.is_some() {
                effective = effective.with_manager_role(manager.as_ref());
            }
            if let Some(error) = effective.budget_error {
                let target = if id == ROOT_PROBE {
                    SPACE_ROOT_SCOPE_TITLE.to_owned()
                } else {
                    format!("\"{}\"", by_id[id.as_str()].title)
                };
                return Err(limit(format!(
                    "{action} would put {target} over the instruction budget: {error}"
                )));
            }
        }
        Ok(())
    }

    // ── instruction mutations ──────────────────────────────────────────────

    /// `createWorkItemInstruction`: id = `derive_id(operationId,
    /// "instruction")`; a replay returns the same id without writing, other
    /// inputs are `OperationConflict`, a deleted id is never revived.
    pub fn create_work_item_instruction(
        &mut self,
        p: &CreateWorkItemInstructionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        check_instruction_text(&p.text)?;
        let source = checked_source(p.source.as_ref())?;
        let id = derive_id(&p.operation_id, roles::INSTRUCTION);
        let hash = inputs_hash(p);
        match self.row_state(KIND_WORK_ITEM_INSTRUCTIONS, &id) {
            RowState::Live => {
                let stored = self
                    .overlay_row(KIND_WORK_ITEM_INSTRUCTIONS, &id)
                    .and_then(|row| row.fields.get("inputsHash").cloned());
                return if stored == Some(json!(hash)) {
                    Ok(id)
                } else {
                    Err(err(
                        WorkOutlineErrorCode::OperationConflict,
                        "operationId was already used for a different instruction",
                    ))
                };
            }
            RowState::Tombstoned => return Err(not_found("This instruction was deleted")),
            RowState::Absent => {}
        }
        self.require_space(&p.space_id)?;
        let work_item_id = self.instruction_scope_item(&p.space_id, &p.scope)?;
        let plan = self.plan_new_instruction(
            NewInstruction {
                id: &id,
                space_id: &p.space_id,
                work_item_id: work_item_id.as_deref(),
                text: &p.text,
                placement: p.placement.clone().unwrap_or_default(),
                source,
                source_proposal_id: None,
                inputs_hash: &hash,
                action: "Adding this instruction",
            },
            actor,
            now_ms,
        )?;
        let extra: Vec<(&str, &str)> = work_item_id
            .as_deref()
            .map(|w| (KIND_WORK_ITEMS, w))
            .into_iter()
            .collect();
        self.commit(plan, &extra)?;
        Ok(id)
    }

    /// The work item of an instruction scope, validated for a new
    /// instruction: live, in `space_id`, not archived (`None` = Space root).
    pub(super) fn instruction_scope_item(
        &self,
        space_id: &str,
        scope: &InstructionScope,
    ) -> Outcome<Option<String>> {
        match scope {
            InstructionScope::MastGlobal => Err(invalid(
                "Mast-global instructions are user config, not Space instructions; only the user \
                 writes them (agents propose them)",
            )),
            InstructionScope::Unknown => Err(invalid("Unknown instruction scope")),
            InstructionScope::SpaceRoot => Ok(None),
            InstructionScope::WorkItem { work_item_id } => {
                check_id("work item", work_item_id)?;
                let item = self.live_item(work_item_id)?;
                if item.space_id != space_id {
                    return Err(err(
                        WorkOutlineErrorCode::CrossSpace,
                        "The work item belongs to another Space",
                    ));
                }
                if item.archived() {
                    return Err(err(
                        WorkOutlineErrorCode::Archived,
                        "The work item is archived",
                    ));
                }
                Ok(Some(work_item_id.clone()))
            }
        }
    }

    /// Plan the writes of a new instruction (placement re-keys, then the
    /// create upsert) after the per-scope cap and every affected item's
    /// budget check. Shared by `createWorkItemInstruction` and proposal
    /// approval (Milestone 4), which commits it in one batch with the review.
    pub(super) fn plan_new_instruction(
        &self,
        new: NewInstruction<'_>,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<Vec<Planned>> {
        let scope = new.work_item_id;
        let mut instructions = self.instructions_of_space(new.space_id);
        let siblings = scope_siblings(&instructions, scope, None);
        if siblings.len() >= limits::MAX_INSTRUCTIONS_PER_SCOPE {
            return Err(limit(format!(
                "{} already has {} instructions; archive one before adding another",
                self.scope_label(scope),
                limits::MAX_INSTRUCTIONS_PER_SCOPE
            )));
        }
        let index = instruction_placement_index(&siblings, &new.placement)?;
        let placed = place(&siblings, index, 1)?;
        instructions.push(WorkItemInstructionView {
            id: new.id.to_owned(),
            space_id: new.space_id.to_owned(),
            work_item_id: scope.map(str::to_owned),
            text: new.text.to_owned(),
            order_key: placed.keys[0].clone(),
            created_by: Some(actor.clone()),
            created_at: now_ms,
            updated_at: now_ms,
            source: new.source.clone(),
            source_proposal_id: new.source_proposal_id.map(str::to_owned),
            archived_at: None,
            archived_by: None,
            template_instruction_id: None,
        });
        self.check_instruction_budget(new.space_id, scope, &instructions, new.action)?;

        let mut plan = Vec::new();
        plan_instruction_rekeys(&placed.rekeys, &mut plan);
        let mut set = BTreeMap::from([
            ("spaceId".to_owned(), json!(new.space_id)),
            ("text".to_owned(), json!(new.text)),
            ("orderKey".to_owned(), json!(placed.keys[0])),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("updatedAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(new.inputs_hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        if let Some(work_item_id) = scope {
            set.insert("workItemId".into(), json!(work_item_id));
        }
        if let Some(source) = &new.source {
            set.insert(
                "source".into(),
                serde_json::to_value(source).unwrap_or(Value::Null),
            );
        }
        if let Some(proposal_id) = new.source_proposal_id {
            set.insert("sourceProposalId".into(), json!(proposal_id));
        }
        plan.push(Planned::upsert(KIND_WORK_ITEM_INSTRUCTIONS, new.id, set));
        Ok(plan)
    }

    /// `updateWorkItemInstruction`: text only (scope and source are
    /// immutable). Unchanged text writes nothing; growing text is checked
    /// against every affected item's budget.
    pub fn update_work_item_instruction(
        &mut self,
        p: &UpdateWorkItemInstructionParams,
        now_ms: i64,
    ) -> Outcome<()> {
        let instruction = self.live_instruction(&p.instruction_id)?;
        self.require_space(&instruction.space_id)?;
        let plan = self.plan_instruction_text_update(&instruction, &p.text, now_ms)?;
        match plan {
            Some(plan) => self.commit(vec![plan], &[]),
            None => Ok(()),
        }
    }

    /// The text-update op of `instruction` (`None` when the text is
    /// unchanged), after the archived, text and growth-budget checks. Shared
    /// with approving an edit proposal.
    pub(super) fn plan_instruction_text_update(
        &self,
        instruction: &WorkItemInstructionView,
        text: &str,
        now_ms: i64,
    ) -> Outcome<Option<Planned>> {
        if instruction.template_instruction_id.is_some() {
            return Err(invalid(
                "This instruction comes from the container's template. Edit the template, or add your own instruction",
            ));
        }
        if instruction.archived() {
            return Err(err(
                WorkOutlineErrorCode::Archived,
                "Archived instructions cannot be edited",
            ));
        }
        check_instruction_text(text)?;
        if instruction.text == text {
            return Ok(None);
        }
        let grows = text.chars().count() > instruction.text.chars().count()
            || escaped_units(text) > escaped_units(&instruction.text);
        if grows {
            let instructions: Vec<WorkItemInstructionView> = self
                .instructions_of_space(&instruction.space_id)
                .into_iter()
                .map(|mut i| {
                    if i.id == instruction.id {
                        i.text = text.to_owned();
                    }
                    i
                })
                .collect();
            self.check_instruction_budget(
                &instruction.space_id,
                instruction.work_item_id.as_deref(),
                &instructions,
                "This edit",
            )?;
        }
        Ok(Some(Planned::update(
            KIND_WORK_ITEM_INSTRUCTIONS,
            &instruction.id,
            BTreeMap::from([
                ("text".to_owned(), json!(text)),
                ("updatedAt".to_owned(), json!(now_ms)),
            ]),
        )))
    }

    /// `moveWorkItemInstruction`: reorder within the instruction's own scope
    /// (an instruction already at the requested position writes nothing).
    pub fn move_work_item_instruction(
        &mut self,
        p: &MoveWorkItemInstructionParams,
        now_ms: i64,
    ) -> Outcome<()> {
        let instruction = self.live_instruction(&p.instruction_id)?;
        self.require_space(&instruction.space_id)?;
        if instruction.archived() {
            return Err(err(
                WorkOutlineErrorCode::Archived,
                "Archived instructions cannot be moved",
            ));
        }
        if placement_sibling(&p.placement) == Some(p.instruction_id.as_str()) {
            return Err(invalid(
                "An instruction cannot be placed relative to itself",
            ));
        }
        let scope = instruction.work_item_id.as_deref();
        let instructions = self.instructions_of_space(&instruction.space_id);
        let siblings = scope_siblings(&instructions, scope, Some(&p.instruction_id));
        let index = instruction_placement_index(&siblings, &p.placement)?;
        let current = scope_siblings(&instructions, scope, None)
            .iter()
            .position(|(id, _)| *id == p.instruction_id);
        if current == Some(index) && valid_order_key(&instruction.order_key) {
            return Ok(()); // already there
        }
        let placed = place(&siblings, index, 1)?;
        let mut plan = Vec::new();
        plan_instruction_rekeys(&placed.rekeys, &mut plan);
        plan.push(Planned::update(
            KIND_WORK_ITEM_INSTRUCTIONS,
            &p.instruction_id,
            BTreeMap::from([
                ("orderKey".to_owned(), json!(placed.keys[0])),
                ("updatedAt".to_owned(), json!(now_ms)),
            ]),
        ));
        self.commit(plan, &[])
    }

    /// `archiveWorkItemInstruction`: the archive pair in one op. Existing
    /// revisions keep the text they snapshotted.
    pub fn archive_work_item_instruction(
        &mut self,
        p: &ArchiveWorkItemInstructionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        let instruction = self.live_instruction(&p.instruction_id)?;
        self.require_space(&instruction.space_id)?;
        if instruction.archived() {
            return Ok(());
        }
        self.commit(
            vec![Planned::update(
                KIND_WORK_ITEM_INSTRUCTIONS,
                &p.instruction_id,
                BTreeMap::from([
                    ("archivedAt".to_owned(), json!(now_ms)),
                    ("archivedBy".to_owned(), actor_row_value(actor)),
                    ("updatedAt".to_owned(), json!(now_ms)),
                ]),
            )],
            &[],
        )
    }

    /// Restore the original row after checking the current scope and budgets.
    pub fn restore_work_item_instruction(&mut self, p: &RestoreWorkItemInstructionParams, now_ms: i64) -> Outcome<()> {
        let instruction = self.live_instruction(&p.instruction_id)?;
        self.require_space(&instruction.space_id)?;
        if !instruction.archived() { return Ok(()); }
        self.instruction_scope_item(&instruction.space_id, &instruction.scope())?;
        let mut instructions = self.instructions_of_space(&instruction.space_id);
        let scope = instruction.work_item_id.as_deref();
        if scope_siblings(&instructions, scope, None).len() >= limits::MAX_INSTRUCTIONS_PER_SCOPE {
            return Err(limit("The instruction scope is full"));
        }
        let restored = instructions.iter_mut().find(|i| i.id == p.instruction_id)
            .ok_or_else(|| not_found("Instruction not found"))?;
        restored.archived_at = None;
        restored.archived_by = None;
        self.check_instruction_budget(&instruction.space_id, scope, &instructions, "Restoring this instruction")?;
        self.commit(vec![Planned::update(KIND_WORK_ITEM_INSTRUCTIONS, &p.instruction_id, BTreeMap::from([
            ("archivedAt".to_owned(), Value::Null),
            ("archivedBy".to_owned(), Value::Null),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]))], &[])
    }

    // ── revisions and applications ─────────────────────────────────────────

    /// Shared create-if-absent check of the write-once kinds: `Some(id)` when
    /// the row already exists with the same inputs.
    fn existing_write_once(
        &self,
        kind: &str,
        id: &str,
        hash: &str,
        what: &str,
    ) -> Outcome<Option<String>> {
        match self.row_state(kind, id) {
            RowState::Live => {
                let stored = self
                    .overlay_row(kind, id)
                    .and_then(|row| row.fields.get("inputsHash").cloned());
                if stored == Some(json!(hash)) {
                    Ok(Some(id.to_owned()))
                } else {
                    Err(err(
                        WorkOutlineErrorCode::OperationConflict,
                        format!("operationId was already used for a different {what}"),
                    ))
                }
            }
            RowState::Tombstoned => Err(not_found(format!("This {what} was deleted"))),
            RowState::Absent => Ok(None),
        }
    }

    /// The directive section of an envelope version 2 revision for the
    /// project at or above `work_item_id`, or `None` when its set has nothing
    /// to show (the revision then stays version 1). `instructions` are the
    /// ones in effect, so an override line quotes the instruction it names;
    /// the delivery key does not depend on them.
    fn directives_section(
        &self,
        space_id: &str,
        work_item_id: &str,
        now_ms: i64,
        instructions: &[mast_proto::directives_render::NamedInstruction<'_>],
    ) -> Option<DirectivesSection> {
        let project = self.project_of_item(space_id, work_item_id);
        let title = project
            .as_deref()
            .and_then(|id| self.live_item(id).ok())
            .and_then(|item| item.title)
            .unwrap_or_default();
        let views = self.directive_views(space_id, now_ms);
        let block = render_directive_block(
            &views,
            project.as_deref(),
            &BlockOptions { project_title: &title, instructions, ..BlockOptions::default() },
        )?;
        Some(DirectivesSection {
            block: block.text,
            delivery_key: block.keys.delivery_key,
            retired_set_hash: block.keys.retired_set_hash,
            retired_count: block.keys.retired_count,
        })
    }

    /// Build the exact revision body, including the currently effective
    /// directives and the encoding they require, without writing a row.
    pub fn instruction_revision_body(
        &self,
        p: &CreateInstructionRevisionParams,
        now_ms: i64,
    ) -> Outcome<mast_proto::InstructionRevisionBody> {
        let item = self.live_item(&p.work_item_id)?;
        let effective = self.effective_instructions_of(&p.work_item_id)?;
        let mut entries = effective.revision_entries();
        // Mast-global instructions go only to a host that reads envelope
        // version 3.
        let global: Vec<_> = entries.iter().filter(|e| e.is_mast_global()).cloned().collect();
        entries.retain(|e| !e.is_mast_global());
        if let Some(base_id) = &p.base_revision_id {
            if p.role != Some(mast_proto::StandingRoleKind::Manager) && !p.directives && !p.mast_global {
                return Err(invalid("A base revision needs a role"));
            }
            entries = if base_id.is_empty() {
                Vec::new()
            } else {
                let base = self
                    .instruction_revision(base_id)
                    .filter(|base| {
                        base.space_id == item.space_id
                            && base.integrity == InstructionRevisionIntegrity::Ok
                    })
                    .ok_or_else(|| not_found("The base revision is missing or corrupt"))?;
                base.body
                    .entries
                    .into_iter()
                    .filter(|entry| {
                        entry.instruction_id != mast_proto::MANAGER_ROLE_INSTRUCTION_ID
                            && !entry.is_mast_global()
                    })
                    .collect()
            };
        }
        if p.mast_global {
            entries = global.into_iter().chain(entries).collect();
        }
        if p.role == Some(mast_proto::StandingRoleKind::Manager) {
            let role = self.standing_role(mast_proto::StandingRoleKind::Manager, &p.work_item_id);
            entries = mast_proto::stack_manager_role_entry(entries, role.as_ref());
        }
        let named: Vec<mast_proto::directives_render::NamedInstruction<'_>> = effective
            .entries
            .iter()
            .map(|e| mast_proto::directives_render::NamedInstruction { id: &e.instruction_id, text: &e.text })
            .collect();
        let directives = p
            .directives
            .then(|| self.directives_section(&item.space_id, &p.work_item_id, now_ms, &named))
            .flatten();
        // The resolver already clamped the Mast-global list; its warning
        // rides on the body.
        let warning = if p.mast_global { effective.mast_global_warning.clone() } else { None };
        mast_proto::build_revision_body_carrying(entries, directives, warning)
    }

    /// `createInstructionRevision`: snapshot the item's current effective
    /// instructions into an immutable revision (one upsert of the whole
    /// `body`). Over budget fails before any write. A new operation id over
    /// unchanged content writes a new row with the same hash.
    pub fn create_instruction_revision(
        &mut self,
        p: &CreateInstructionRevisionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        self.save_instruction_revision(p, actor, now_ms, None)
    }

    /// Save the already validated body captured by a host launch preflight.
    pub fn save_instruction_revision(
        &mut self,
        p: &CreateInstructionRevisionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
        prepared: Option<mast_proto::InstructionRevisionBody>,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        let id = derive_id(&p.operation_id, roles::REVISION);
        let hash = inputs_hash(p);
        if let Some(id) =
            self.existing_write_once(KIND_INSTRUCTION_REVISIONS, &id, &hash, "revision")?
        {
            return Ok(id);
        }
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        let body = match prepared {
            Some(body) => body,
            None => self.instruction_revision_body(p, now_ms)?,
        };
        let set = BTreeMap::from([
            ("spaceId".to_owned(), json!(item.space_id)),
            ("workItemId".to_owned(), json!(p.work_item_id)),
            (
                "body".to_owned(),
                serde_json::to_value(&body).map_err(|e| invalid(e.to_string()))?,
            ),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        self.commit(
            vec![Planned::upsert(KIND_INSTRUCTION_REVISIONS, &id, set)],
            &[(KIND_WORK_ITEMS, p.work_item_id.as_str())],
        )?;
        Ok(id)
    }

    /// `applyInstructionRevision`: record that a revision is selected for a
    /// Chat (an immutable application row whose `appliedHlc` is its op's
    /// HLC). The Chat must be assigned to a live work item of its Space and
    /// the revision must belong to that Space and verify. Every existing
    /// application of the Chat is observed first, so an application made
    /// after seeing another device's always sorts after it.
    pub fn apply_instruction_revision(
        &mut self,
        p: &ApplyInstructionRevisionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        let id = derive_id(&p.operation_id, roles::APPLICATION);
        let hash = inputs_hash(p);
        if let Some(id) = self.existing_write_once(
            KIND_INSTRUCTION_REVISION_APPLICATIONS,
            &id,
            &hash,
            "application",
        )? {
            return Ok(id);
        }
        check_id("Chat", &p.chat_id)?;
        check_id("revision", &p.revision_id)?;
        if let Some(message_id) = p.turn_boundary.as_ref().and_then(|t| t.message_id.as_ref())
            && (message_id.is_empty() || message_id.chars().count() > MAX_SOURCE_ID_CHARS)
        {
            return Err(invalid("Invalid turn boundary message id"));
        }
        let chat = self
            .chat(&p.chat_id)
            .ok()
            .flatten()
            .ok_or_else(|| not_found("Chat not found"))?;
        let Some(space_id) = chat.space_id.filter(|s| !s.is_empty()) else {
            return Err(err(
                WorkOutlineErrorCode::Projectless,
                "Chats outside a project have no Work Outline instructions",
            ));
        };
        self.require_space(&space_id)?;
        let unassigned = || invalid("Assign the Chat to a work item before applying instructions");
        let assignment = self
            .overlay_row(KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &p.chat_id)
            .ok_or_else(unassigned)?;
        if assignment.fields.get("spaceId").and_then(Value::as_str) != Some(space_id.as_str()) {
            return Err(err(
                WorkOutlineErrorCode::CrossSpace,
                "The Chat's assignment belongs to another Space",
            ));
        }
        let work_item_id = assignment
            .fields
            .get("workItemId")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty())
            .ok_or_else(unassigned)?
            .to_owned();
        let item = self.live_item(&work_item_id).map_err(|_| unassigned())?;
        if item.space_id != space_id {
            return Err(err(
                WorkOutlineErrorCode::CrossSpace,
                "The Chat's work item belongs to another Space",
            ));
        }
        let revision = self
            .instruction_revision(&p.revision_id)
            .ok_or_else(|| not_found("Instruction revision not found"))?;
        if revision.space_id != space_id {
            return Err(err(
                WorkOutlineErrorCode::CrossSpace,
                "The instruction revision belongs to another Space",
            ));
        }
        if revision.integrity != InstructionRevisionIntegrity::Ok {
            return Err(err(
                WorkOutlineErrorCode::RevisionIntegrity,
                "The instruction revision failed its integrity check and cannot be applied",
            ));
        }
        let set = BTreeMap::from([
            ("spaceId".to_owned(), json!(space_id)),
            ("chatId".to_owned(), json!(p.chat_id)),
            ("workItemId".to_owned(), json!(work_item_id)),
            ("revisionId".to_owned(), json!(p.revision_id)),
            ("revisionHash".to_owned(), json!(revision.body.hash)),
            (
                "turnBoundary".to_owned(),
                serde_json::to_value(p.turn_boundary.clone().unwrap_or_default())
                    .unwrap_or(Value::Null),
            ),
            (
                "reason".to_owned(),
                serde_json::to_value(p.reason).unwrap_or(Value::Null),
            ),
            ("idempotencyKey".to_owned(), json!(p.operation_id)),
            ("result".to_owned(), json!("accepted")),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        let mut planned = Planned::upsert(KIND_INSTRUCTION_REVISION_APPLICATIONS, &id, set);
        planned.stamp_hlc = Some("appliedHlc");
        let earlier: Vec<String> = self
            .overlay_rows(KIND_INSTRUCTION_REVISION_APPLICATIONS)
            .into_iter()
            .filter(|row| {
                row.fields.get("chatId").and_then(Value::as_str) == Some(p.chat_id.as_str())
            })
            .map(|row| row.id)
            .collect();
        let mut extra: Vec<(&str, &str)> = vec![
            (KIND_INSTRUCTION_REVISIONS, p.revision_id.as_str()),
            (KIND_WORK_ITEM_CHAT_ASSIGNMENTS, p.chat_id.as_str()),
        ];
        extra.extend(
            earlier
                .iter()
                .map(|id| (KIND_INSTRUCTION_REVISION_APPLICATIONS, id.as_str())),
        );
        self.commit(vec![planned], &extra)?;
        Ok(id)
    }

    /// The revision the Chat's host last reported its Execution Session
    /// received (`executionSession` on the session-status row): `Some(pin)`,
    /// or `None` when the report names no revision or there is no report (a
    /// session started before any selection reports nothing).
    pub fn reported_session_revision(&self, chat_id: &str) -> Option<InstructionRevisionPin> {
        let report: ExecutionSessionReport = self
            .overlay_row(KIND_SESSIONS, chat_id)?
            .fields
            .get("executionSession")
            .and_then(|v| serde_json::from_value(v.clone()).ok())?;
        let revision_id = report.revision_id.filter(|id| !id.is_empty())?;
        let revision_hash = report
            .revision_hash
            .filter(|h| !h.is_empty())
            .or_else(|| {
                self.instruction_revision(&revision_id)
                    .map(|view| view.body.hash)
            })
            .unwrap_or_default();
        Some(InstructionRevisionPin {
            revision_id,
            revision_hash,
        })
    }

    /// `keepInstructionSession`: an immutable `keepSession` application that
    /// selects exactly what the Chat's Execution Session received, so the
    /// next Turn continues that session. `kept` is the host's own delivery
    /// record when this device hosts the Chat (`Some(None)` = the session has
    /// no Work Outline instructions); `None` falls back to the host's
    /// reported Execution Session in the registry. A session without
    /// instructions writes an application with an empty `revisionId`: the
    /// Chat then has no selected revision. The Chat need not be assigned
    /// (keeping is a revert, never a new selection). Replays return the same
    /// id whatever the session received since.
    pub fn keep_instruction_session(
        &mut self,
        p: &KeepInstructionSessionParams,
        kept: Option<Option<InstructionRevisionPin>>,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        let id = derive_id(&p.operation_id, roles::APPLICATION);
        let hash = inputs_hash(p);
        if let Some(id) = self.existing_write_once(
            KIND_INSTRUCTION_REVISION_APPLICATIONS,
            &id,
            &hash,
            "application",
        )? {
            return Ok(id);
        }
        check_id("Chat", &p.chat_id)?;
        let chat = self
            .chat(&p.chat_id)
            .ok()
            .flatten()
            .ok_or_else(|| not_found("Chat not found"))?;
        let Some(space_id) = chat.space_id.filter(|s| !s.is_empty()) else {
            return Err(err(
                WorkOutlineErrorCode::Projectless,
                "Chats outside a project have no Work Outline instructions",
            ));
        };
        self.require_space(&space_id)?;
        let target = kept.unwrap_or_else(|| self.reported_session_revision(&p.chat_id));
        let work_item_id = self
            .overlay_row(KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &p.chat_id)
            .filter(|row| row.fields.get("spaceId").and_then(Value::as_str) == Some(&space_id))
            .and_then(|row| {
                row.fields
                    .get("workItemId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let (revision_id, revision_hash) = match &target {
            None => (String::new(), String::new()),
            Some(pin) => {
                check_id("revision", &pin.revision_id)?;
                let revision = self.instruction_revision(&pin.revision_id).ok_or_else(|| {
                    not_found("The session's instruction revision has not synced to this device")
                })?;
                if revision.space_id != space_id {
                    return Err(err(
                        WorkOutlineErrorCode::CrossSpace,
                        "The session's instruction revision belongs to another Space",
                    ));
                }
                if revision.integrity != InstructionRevisionIntegrity::Ok
                    || (!pin.revision_hash.is_empty() && pin.revision_hash != revision.body.hash)
                {
                    return Err(err(
                        WorkOutlineErrorCode::RevisionIntegrity,
                        "The session's instruction revision failed its integrity check",
                    ));
                }
                (pin.revision_id.clone(), revision.body.hash)
            }
        };
        let mut set = BTreeMap::from([
            ("spaceId".to_owned(), json!(space_id)),
            ("chatId".to_owned(), json!(p.chat_id)),
            ("workItemId".to_owned(), json!(work_item_id)),
            ("revisionId".to_owned(), json!(revision_id)),
            (
                "turnBoundary".to_owned(),
                serde_json::to_value(InstructionTurnBoundary::default()).unwrap_or(Value::Null),
            ),
            (
                "reason".to_owned(),
                serde_json::to_value(InstructionApplicationReason::KeepSession)
                    .unwrap_or(Value::Null),
            ),
            ("idempotencyKey".to_owned(), json!(p.operation_id)),
            ("result".to_owned(), json!("accepted")),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        if !revision_hash.is_empty() {
            set.insert("revisionHash".to_owned(), json!(revision_hash));
        }
        let mut planned = Planned::upsert(KIND_INSTRUCTION_REVISION_APPLICATIONS, &id, set);
        planned.stamp_hlc = Some("appliedHlc");
        let earlier: Vec<String> = self
            .overlay_rows(KIND_INSTRUCTION_REVISION_APPLICATIONS)
            .into_iter()
            .filter(|row| {
                row.fields.get("chatId").and_then(Value::as_str) == Some(p.chat_id.as_str())
            })
            .map(|row| row.id)
            .collect();
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if !revision_id.is_empty() {
            extra.push((KIND_INSTRUCTION_REVISIONS, revision_id.as_str()));
        }
        if !work_item_id.is_empty() {
            extra.push((KIND_WORK_ITEM_CHAT_ASSIGNMENTS, p.chat_id.as_str()));
        }
        extra.push((KIND_SESSIONS, p.chat_id.as_str()));
        extra.extend(
            earlier
                .iter()
                .map(|id| (KIND_INSTRUCTION_REVISION_APPLICATIONS, id.as_str())),
        );
        self.commit(vec![planned], &extra)?;
        Ok(id)
    }

    // ── host-reported Execution Session (contract 5.6) ──────────────────────

    /// Write `report` into the additive `executionSession` field of the
    /// Chat's session-status row (host-written). An equal report writes
    /// nothing; the row's clocks are observed first (R3); a deleted row is
    /// never revived. When no status row exists yet one is created as
    /// `idle` (the next status write overwrites it). Returns whether a write
    /// was enqueued.
    pub fn report_execution_session(
        &mut self,
        chat_id: &str,
        report: &ExecutionSessionReport,
        now_ms: i64,
    ) -> Result<bool, DocError> {
        let value = serde_json::to_value(report)?;
        let (op, set) = match self.row_state(KIND_SESSIONS, chat_id) {
            RowState::Tombstoned => return Ok(false),
            RowState::Live => {
                let current = self
                    .overlay_row(KIND_SESSIONS, chat_id)
                    .and_then(|row| row.fields.get("executionSession").cloned());
                if current.as_ref() == Some(&value) {
                    return Ok(false);
                }
                (
                    OpKind::Update,
                    BTreeMap::from([("executionSession".to_owned(), value)]),
                )
            }
            RowState::Absent => (
                OpKind::Upsert,
                BTreeMap::from([
                    ("chatId".to_owned(), json!(chat_id)),
                    ("deviceId".to_owned(), json!(self.device_id)),
                    ("status".to_owned(), json!("idle")),
                    ("updatedAt".to_owned(), json!(now_ms)),
                    ("executionSession".to_owned(), value),
                ]),
            ),
        };
        self.observe_row(KIND_SESSIONS, chat_id);
        let hlc = self.next_hlc();
        self.write_ops(vec![RowOp {
            kind: KIND_SESSIONS.to_owned(),
            id: chat_id.to_owned(),
            op,
            set: Some(set),
            hlc,
            clocks: None,
        }])?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod mast_global_tests;

/// See [`RegistryDoc::directive_refresh`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectiveRefresh {
    NotNeeded,
    Needed {
        work_item_id: String,
        /// Whether the selected revision's Mast-global entries are out of
        /// date (only asked of a host that reads envelope version 3).
        mast_global_changed: bool,
        /// Content key of the current Mast-global entries, when asked.
        mast_global_key: Option<String>,
        /// The chat's selected revision, the base of the new one.
        base_revision_id: String,
        /// `Some(Manager)` when the new revision restacks the Manager role.
        role: Option<mast_proto::StandingRoleKind>,
        /// Delivery key of the selected revision (`None`: it had no
        /// directive section) and of the current ledger (`None`: nothing to
        /// show now).
        from_delivery_key: Option<String>,
        to_delivery_key: Option<String>,
    },
}

/// See [`RegistryDoc::manager_role_upgrade`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagerRoleUpgrade {
    NotNeeded,
    Needed {
        work_item_id: String,
        /// The chat's selected revision, or `None` when it has none.
        base_revision_id: Option<String>,
    },
}

/// Mast-global rows as the revision entries a resolved item would carry
/// (only their content key is compared, which numbers by position).
fn mast_global_entries_of(
    rows: &[mast_proto::user_config::UserInstruction],
) -> Vec<mast_proto::InstructionRevisionEntry> {
    mast_proto::mast_global_effective_entries(rows)
        .iter()
        .map(mast_proto::EffectiveInstructionEntry::to_revision_entry)
        .collect()
}
