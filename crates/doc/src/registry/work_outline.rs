//! Work Outline registry rows: `workItems`, `workItemChatAssignments`,
//! `workItemExternalReferences` (Milestone 1); in [`instructions`],
//! `workItemInstructions`, `instructionRevisions`,
//! `instructionRevisionApplications` (Milestone 2); and in [`execution`],
//! `executionConfigurations` and `chatExecutionBindings` (Milestone 3); and in
//! [`user_actions`], `userActionRequests` and `workItemInstructionProposals`
//! plus the agent policy (Milestone 4).
//!
//! Mechanism layer (registry audit section 7.11): sizes, formats, immutable
//! field omission, same-Space and cycle checks on the RAW parent graph,
//! create-if-absent, order-key placement, and clock observation. Policy that
//! needs engine state (kill switch, actor derivation, operation-id replay
//! cache) lives in `crates/engine/src/work_outline.rs`.
//!
//! Row schemas: `docs/internal/plans/work-outline/m0-registry-persistence.md` 7.1, 7.3,
//! 7.5. Write rules R1-R8 (section 10):
//! - creation is one `upsert` after a [`RowState`] check that never revives a
//!   tombstone; every later write is an `update` without immutable fields;
//! - placement group P (`parentWorkItemId` + `orderKey`), archive group A
//!   (`archivedAt` + `archivedBy` + `archiveCause`) and assignment group S
//!   (`workItemId` + `assignedBy` + `assignedAt` + `generation`) are always written in one op;
//! - every touched row (and the destination parent) is observed into the
//!   local HLC before any clock is minted;
//! - every op passes the size gate before anything is enqueued, and one
//!   logical mutation is one `enqueue_ops` call (one batch when it fits);
//! - Chat, Space, and session rows are never written.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use mast_proto::work_outline::{
    ArchiveWorkItemParams, AssignChatToWorkItemParams, CreateWorkItemExternalReferenceParams,
    CreateWorkItemParams, DescendantArchivePolicy, FieldPatch, MoveWorkItemParams,
    RemoveChatFromWorkItemParams, RemoveWorkItemExternalReferenceParams, RepairWorkOutlineParams,
    QUEUE_MAX_PREREQUISITES, QueueChange, QueuePausedBy, RestoreWorkItemParams, SetQueuePausedParams, SetQueuePositionParams, UpdateWorkItemParams, WorkItemArchiveCause, WorkItemChanges, WorkItemStatus,
    WorkOutlineActor, WorkOutlineActorKind, WorkOutlineError, WorkOutlineErrorCode,
    WorkOutlineMutateReply, WorkOutlineMutation, WorkOutlinePlacement, WorkOutlineRepair,
    WorkOutlineSnapshot, derive_id, external_reference_id, limits, roles,
};
use mast_proto::external_runs::{UpsertExternalRunParams, external_run_id};
use mast_proto::work_outline_order::{order_keys_between, valid_order_key};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;

pub mod container_templates;
pub mod directives;
pub mod execution;
pub mod instructions;
pub mod linear;
mod materialize;
pub mod pr_review_sync;
mod role_model_defaults;
pub mod templates;
pub mod user_actions;

use materialize::{DecodedItem, OutlineTree, build_tree, cycle_victim, decode_item};
pub use materialize::{OutlineChat, WorkOutlineInputs, materialize_work_outline};

pub const KIND_WORK_ITEMS: &str = "workItems";
pub const KIND_WORK_ITEM_CHAT_ASSIGNMENTS: &str = "workItemChatAssignments";
pub const KIND_WORK_ITEM_EXTERNAL_REFERENCES: &str = "workItemExternalReferences";
/// Durable records of runs outside a local harness. Rows carry `spaceId`, so
/// the Space cascade and the orphan sweep cover them.
pub const KIND_EXTERNAL_RUNS: &str = "externalRuns";
pub const KIND_WORK_ITEM_INSTRUCTIONS: &str = "workItemInstructions";
pub const KIND_INSTRUCTION_REVISIONS: &str = "instructionRevisions";
pub const KIND_INSTRUCTION_REVISION_APPLICATIONS: &str = "instructionRevisionApplications";
pub use execution::{KIND_CHAT_EXECUTION_BINDINGS, KIND_EXECUTION_CONFIGURATIONS};
pub use linear::KIND_WORK_OUTLINE_SPACE_SETTINGS;
pub use templates::KIND_WORK_ITEM_TEMPLATES;
pub use user_actions::{KIND_USER_ACTION_REQUESTS, KIND_WORK_ITEM_INSTRUCTION_PROPOSALS};
pub use directives::{KIND_DIRECTIVES, KIND_DIRECTIVE_COPIES, KIND_DIRECTIVE_SET_REVISIONS};

/// Every outline kind this build writes: the `delete_space` cascade and the
/// orphan sweep cover exactly these. Later milestones append their kinds.
pub const WORK_OUTLINE_KINDS: &[&str] = &[
    KIND_WORK_ITEMS,
    KIND_WORK_ITEM_CHAT_ASSIGNMENTS,
    KIND_WORK_ITEM_EXTERNAL_REFERENCES,
    KIND_EXTERNAL_RUNS,
    KIND_WORK_ITEM_INSTRUCTIONS,
    KIND_INSTRUCTION_REVISIONS,
    KIND_INSTRUCTION_REVISION_APPLICATIONS,
    KIND_EXECUTION_CONFIGURATIONS,
    KIND_CHAT_EXECUTION_BINDINGS,
    KIND_USER_ACTION_REQUESTS,
    KIND_WORK_ITEM_INSTRUCTION_PROPOSALS,
    KIND_WORK_OUTLINE_SPACE_SETTINGS,
    pr_review_sync::KIND_APPROVAL_RULES,
    crate::registry::friction::KIND_FRICTION_REPORTS,
    crate::registry::final_handback::KIND_FINAL_HANDBACKS,
    KIND_WORK_ITEM_TEMPLATES,
    // Planning artifacts carry `spaceId` too: the Space cascade and the
    // orphan sweep cover them.
    mast_proto::artifacts::KIND_ARTIFACTS,
    KIND_DIRECTIVES,
    KIND_DIRECTIVE_COPIES,
    KIND_DIRECTIVE_SET_REVISIONS,
];

/// Additive schema version stamped on every outline row (`v`).
pub const WORK_OUTLINE_ROW_VERSION: u32 = 1;

type Outcome<T> = Result<T, WorkOutlineError>;

fn err(code: WorkOutlineErrorCode, message: impl Into<String>) -> WorkOutlineError {
    WorkOutlineError::new(code, message)
}

fn invalid(message: impl Into<String>) -> WorkOutlineError {
    err(WorkOutlineErrorCode::Invalid, message)
}

fn not_found(message: impl Into<String>) -> WorkOutlineError {
    err(WorkOutlineErrorCode::NotFound, message)
}

/// The registry id charset (`[A-Za-z0-9_.:@/-]{1,256}`, edge `ID_RE`).
pub fn valid_registry_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:@/-".contains(&b))
}

fn check_id(what: &str, id: &str) -> Outcome<()> {
    if valid_registry_id(id) {
        Ok(())
    } else {
        Err(invalid(format!("Invalid {what} id")))
    }
}

pub fn check_operation_id(id: &str) -> Result<(), WorkOutlineError> {
    if id.trim().is_empty() || id.chars().count() > limits::MAX_OPERATION_ID_CHARS {
        return Err(invalid("operationId must be a non-empty UUID"));
    }
    Ok(())
}

fn check_title(title: &str) -> Outcome<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(invalid("A work item needs a title"));
    }
    if title.chars().count() > limits::MAX_TITLE_CHARS {
        return Err(err(
            WorkOutlineErrorCode::LimitExceeded,
            format!(
                "Titles are limited to {} characters",
                limits::MAX_TITLE_CHARS
            ),
        ));
    }
    Ok(title.to_owned())
}

fn check_description(description: &str) -> Outcome<()> {
    if description.chars().count() > limits::MAX_DESCRIPTION_CHARS {
        return Err(err(
            WorkOutlineErrorCode::LimitExceeded,
            format!(
                "Descriptions are limited to {} characters",
                limits::MAX_DESCRIPTION_CHARS
            ),
        ));
    }
    Ok(())
}

/// `LimitExceeded` for an op over the unit budget, naming the field that
/// dominates it: a value within its character limit can still exceed the op
/// budget once JSON-escaped (for example 8,000 quote characters).
fn op_too_large(op: &RowOp) -> WorkOutlineError {
    let units = op_utf16_units(op);
    let largest = op.set.iter().flatten().max_by_key(|(_, value)| {
        serde_json::to_string(value).map_or(0, |s| s.encode_utf16().count())
    });
    let label = match largest.map(|(field, _)| field.as_str()) {
        Some("description") => "Description",
        Some("title") => "Title",
        Some("cachedTitle") => "Reference title",
        Some("text") => "Instruction",
        Some("source") => "Source excerpt",
        Some("body") => "Instruction revision",
        Some("configuration") | Some("resolved") => "Execution configuration",
        Some("info") => "Supporting detail",
        Some("resolution") => "Resolution note",
        Some("review") => "Review",
        Some(other) => other,
        None => "The change",
    };
    err(
        WorkOutlineErrorCode::LimitExceeded,
        format!(
            "{label} is too long to save ({units} of {} units after encoding)",
            limits::MAX_OP_UTF16_UNITS
        ),
    )
}

fn check_text(what: &str, value: &str, max: usize, required: bool) -> Outcome<()> {
    if required && value.trim().is_empty() {
        return Err(invalid(format!("{what} is required")));
    }
    if value.chars().count() > max {
        return Err(err(
            WorkOutlineErrorCode::LimitExceeded,
            format!("{what} is limited to {max} characters"),
        ));
    }
    Ok(())
}

fn status_str(status: WorkItemStatus) -> &'static str {
    match status {
        WorkItemStatus::Pending => "pending",
        WorkItemStatus::Active => "active",
        WorkItemStatus::Completed => "completed",
    }
}

/// The registry row form of an actor: one JSON field
/// `{k, deviceId, chatId?, msgId?}` (registry audit section 7).
pub fn actor_row_value(actor: &WorkOutlineActor) -> Value {
    let kind = match actor.kind {
        WorkOutlineActorKind::User => "user",
        WorkOutlineActorKind::Agent => "agent",
        WorkOutlineActorKind::System => "system",
    };
    let mut value = json!({ "k": kind, "deviceId": actor.device_id });
    if let Some(chat_id) = &actor.chat_id {
        value["chatId"] = json!(chat_id);
    }
    if let Some(message_id) = &actor.message_id {
        value["msgId"] = json!(message_id);
    }
    value
}

/// `hex(sha256(canonical JSON of the request))`: stamped on records derived
/// from an operation id so a replay with different inputs is detectable
/// (`OperationConflict`, contract section 4).
pub fn inputs_hash<T: serde::Serialize>(params: &T) -> String {
    let bytes = serde_json::to_vec(params).unwrap_or_default();
    format!("{:x}", Sha256::digest(&bytes))
}

/// One planned write; clocks are minted only after every touched row has
/// been observed.
struct Planned {
    kind: &'static str,
    id: String,
    op: OpKind,
    set: Option<BTreeMap<String, Value>>,
    /// Existing clocks to keep for specific fields of `set` instead of the
    /// op's fresh clock (re-keys keep the sibling's parent at its old clock).
    keep_clocks: BTreeMap<String, String>,
    /// A field set to the op's own HLC when the clock is minted
    /// (`appliedHlc`, registry audit 7.9).
    stamp_hlc: Option<&'static str>,
}

impl Planned {
    fn update(kind: &'static str, id: &str, set: BTreeMap<String, Value>) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            op: OpKind::Update,
            set: Some(set),
            keep_clocks: BTreeMap::new(),
            stamp_hlc: None,
        }
    }

    fn upsert(kind: &'static str, id: &str, set: BTreeMap<String, Value>) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            op: OpKind::Upsert,
            set: Some(set),
            keep_clocks: BTreeMap::new(),
            stamp_hlc: None,
        }
    }

    fn delete(kind: &'static str, id: &str) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            op: OpKind::Delete,
            set: None,
            keep_clocks: BTreeMap::new(),
            stamp_hlc: None,
        }
    }
}

/// The inputs of one new item ([`RegistryDoc::plan_new_item`]).
struct NewItem<'a> {
    id: &'a str,
    space_id: &'a str,
    parent: Option<&'a str>,
    placement: &'a WorkOutlinePlacement,
    /// Already checked with [`check_title`].
    title: &'a str,
    description: Option<&'a str>,
    status: WorkItemStatus,
    inputs_hash: &'a str,
}

/// Raw placement link of one item (any Space), mutable while a batch is
/// planned so a persisted cycle repair is visible to later steps.
#[derive(Debug, Clone)]
struct RawLink {
    space_id: String,
    parent: Option<String>,
    parent_clock: Option<String>,
    order_key: Option<String>,
}

fn opt_value(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |v| json!(v))
}

/// Group P write for an item: both fields, one op.
fn placement_set(parent: Option<&str>, order_key: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("parentWorkItemId".to_owned(), opt_value(parent)),
        ("orderKey".to_owned(), json!(order_key)),
    ])
}

/// Where the inserted items land and which existing siblings get new keys.
struct Placement {
    keys: Vec<String>,
    rekeys: Vec<(String, String)>,
}

/// Mint keys for `count` items inserted at `index` of `siblings` (sorted
/// `(validKey?, key, id)`, the inserted items already removed). Normal case:
/// one key strictly between the neighbors. A tie group (equal neighbor keys),
/// invalid neighbor keys, or a key that would exceed the length cap widen the
/// window, and every sibling inside it is re-keyed in the same batch; the
/// last resort is a full rebalance of the group.
fn place(siblings: &[(String, Option<String>)], index: usize, count: usize) -> Outcome<Placement> {
    let n = siblings.len();
    let index = index.min(n);
    let (mut a, mut b) = (index, index);
    let keys = loop {
        if a > 0 && siblings[a - 1].1.is_none() {
            a -= 1;
            continue;
        }
        if b < n && siblings[b].1.is_none() {
            b += 1;
            continue;
        }
        let lo = if a == 0 {
            None
        } else {
            siblings[a - 1].1.as_deref()
        };
        let hi = if b == n {
            None
        } else {
            siblings[b].1.as_deref()
        };
        if let (Some(l), Some(h)) = (lo, hi)
            && l >= h
        {
            a = a.saturating_sub(1);
            b = (b + 1).min(n);
            continue;
        }
        match order_keys_between(lo, hi, (b - a) + count) {
            Ok(keys) => break keys,
            Err(_) if !(a == 0 && b == n) => {
                a = 0;
                b = n;
            }
            Err(e) => {
                return Err(err(
                    WorkOutlineErrorCode::LimitExceeded,
                    format!("Could not place the item: {e}"),
                ));
            }
        }
    };
    let before = index - a;
    let mut rekeys = Vec::new();
    for (offset, sibling) in siblings[a..b].iter().enumerate() {
        let key = if offset < before {
            &keys[offset]
        } else {
            &keys[offset + count]
        };
        if sibling.1.as_deref() != Some(key.as_str()) {
            rekeys.push((sibling.0.clone(), key.clone()));
        }
    }
    Ok(Placement {
        keys: keys[before..before + count].to_vec(),
        rekeys,
    })
}

impl RegistryDoc {
    fn require_coordination_owner(&self, space_id: &str) -> Outcome<()> {
        if let Ok(Some(space)) = self.space(space_id)
            && space.device_id != self.device_id()
        {
            return Err(invalid("Change project coordination on the device that hosts this Space"));
        }
        Ok(())
    }

    /// Check both durable holders and first starts while the registry write
    /// lock is held. A first-start chat reserves the Manager position before
    /// its launch can queue the initial message.
    fn check_project_coordination_change(
        &self,
        item_id: &str,
        is_project: bool,
        coordination: Option<mast_proto::ProjectCoordination>,
    ) -> Outcome<()> {
        use mast_proto::{ProjectCoordination, StandingRoleKind};

        // A project's Coordinator holds it only in Coordinator mode, so any
        // other setting waits for that Coordinator to end.
        let was_project = self.live_item(item_id).is_ok_and(|item| item.is_project);
        let wants_coordinator = is_project && coordination == Some(ProjectCoordination::Coordinator);
        if !wants_coordinator && self.role_is_held(StandingRoleKind::Coordinator, item_id) {
            // Marking an item with a running Coordinator as a project: say
            // which choices keep it.
            let message = if is_project && !was_project {
                "This item's Coordinator is still running. Choose Coordinator in Coordination to keep it as the project's Coordinator, or end it first"
            } else {
                "The project's Coordinator must end before this change"
            };
            return Err(err(WorkOutlineErrorCode::OperationConflict, message));
        }
        // A project's Coordinator reports to no role, so an item Coordinator
        // that reports to one cannot become it.
        if wants_coordinator && !was_project {
            let reports_up = self
                .standing_role(StandingRoleKind::Coordinator, item_id)
                .and_then(|role| role.current_chat_id)
                .and_then(|chat| self.chat(&chat).ok().flatten())
                .is_some_and(|chat| chat.parent_chat_id.is_some());
            if reports_up {
                return Err(err(
                    WorkOutlineErrorCode::OperationConflict,
                    "This item's Coordinator reports to a role above it, and a project's Coordinator reports to none. End it first, then start the project's Coordinator",
                ));
            }
        }
        let manager = self.standing_role(StandingRoleKind::Manager, item_id);
        if is_project && matches!(
            coordination.unwrap_or_else(|| ProjectCoordination::infer(manager.as_ref())),
            ProjectCoordination::Manager { .. }
        ) {
            return Ok(());
        }
        if self.role_is_held(StandingRoleKind::Manager, item_id) {
            let message = if is_project && !was_project {
                "This item's Manager is still running. Choose Manager in Coordination to keep it, or end it first"
            } else {
                "The project's Manager must end before this change"
            };
            return Err(err(WorkOutlineErrorCode::OperationConflict, message));
        }
        Ok(())
    }

    /// A role's slot is taken by a holder, a role not yet idle, or a
    /// first-start chat that reserved it.
    fn role_is_held(&self, kind: mast_proto::StandingRoleKind, item_id: &str) -> bool {
        self.standing_role(kind, item_id).is_some_and(|role| {
            role.current_chat_id.is_some() || role.state != mast_proto::StandingRoleState::Idle
        }) || self.read_kind::<crate::workspace::RawChat>(KIND_CHATS).into_iter().any(|raw| {
            let chat = mast_proto::Chat::from(raw);
            !chat.archived && chat.is_provisional_for(kind, item_id)
        })
    }

    pub fn validate_project_coordination(&self, item_id: &str, mode: mast_proto::ProjectCoordination) -> Result<(), WorkOutlineError> {
        let item = self.live_item(item_id)?;
        if !item.is_project || item.archived() {
            return Err(invalid("Select a live project"));
        }
        self.require_coordination_owner(&item.space_id)?;
        if item.coordination != Some(mode) {
            self.check_project_coordination_change(item_id, true, Some(mode))?;
        }
        Ok(())
    }

    /// Manager launches on old clients may still omit the setting. Explicit
    /// Off and Coordinator always prevent adoption and first starts.
    pub fn check_project_manager_start(&self, item_id: &str) -> Outcome<()> {
        let item = self.live_item(item_id)?;
        if !item.is_project {
            return Err(invalid("Only a project can have a Manager"));
        }
        self.check_project_manager_adoption(item_id)
    }

    pub(super) fn check_project_manager_adoption(&self, item_id: &str) -> Outcome<()> {
        let item = self.live_item(item_id)?;
        if matches!(
            item.coordination,
            Some(mast_proto::ProjectCoordination::Off | mast_proto::ProjectCoordination::Coordinator)
        ) {
            return Err(invalid("The project is not configured for a Manager"));
        }
        Ok(())
    }
    /// A Coordinator on a project only when the project's coordination is
    /// Coordinator; on any other item it is an item role (checked at launch).
    pub(super) fn check_project_coordinator_adoption(&self, item_id: &str) -> Outcome<()> {
        let item = self.live_item(item_id)?;
        if item.is_project && item.coordination != Some(mast_proto::ProjectCoordination::Coordinator) {
            return Err(invalid("The project is not configured for a Coordinator"));
        }
        Ok(())
    }
    // ── reads ───────────────────────────────────────────────────────────────

    /// Clone everything the materializer needs (call under the registry lock,
    /// materialize after releasing it).
    pub fn work_outline_inputs(&self, space_id: &str, synced: bool) -> WorkOutlineInputs {
        let (applications, revisions, sessions) = self.instruction_inputs(space_id);
        let (execution_configurations, chat_execution_bindings, execution_space) =
            self.execution_inputs(space_id);
        let (user_action_requests, instruction_proposals) = self.user_action_inputs(space_id);
        WorkOutlineInputs {
            user_action_requests,
            instruction_proposals,
            execution_configurations,
            chat_execution_bindings,
            execution_space,
            standing_roles: self.standing_roles(),
            skip_bulk_confirmation: self.standing_role_bulk_skips(),
            space_live: self.row_state(KIND_SPACES, space_id) == RowState::Live,
            synced,
            items: self.overlay_rows(KIND_WORK_ITEMS),
            assignments: self.overlay_rows(KIND_WORK_ITEM_CHAT_ASSIGNMENTS),
            references: self.overlay_rows(KIND_WORK_ITEM_EXTERNAL_REFERENCES),
            runs: self.overlay_rows(KIND_EXTERNAL_RUNS),
            final_handbacks: self.overlay_rows(crate::registry::final_handback::KIND_FINAL_HANDBACKS),
            instructions: self.overlay_rows(KIND_WORK_ITEM_INSTRUCTIONS),
            space_settings: self.overlay_row(KIND_WORK_OUTLINE_SPACE_SETTINGS, space_id),
            approval_rules: self.overlay_rows(pr_review_sync::KIND_APPROVAL_RULES),
            approval_audit: self.friction_reports(space_id),
            templates: self
                .overlay_rows(KIND_WORK_ITEM_TEMPLATES)
                .into_iter()
                .filter(|row| row.fields.get("spaceId").and_then(Value::as_str) == Some(space_id))
                .collect(),
            applications,
            revisions,
            sessions,
            chats: {
                let chats = self.read_chats().unwrap_or_default();
                let hidden = mast_proto::hidden_task_chat_ids(&chats);
                chats
                    .iter()
                    .map(|chat| OutlineChat {
                        id: chat.id.clone(),
                        space_id: chat.space_id.clone(),
                        archived: chat.archived,
                        hidden_run: hidden.contains(chat.id.as_str()),
                    })
                    .collect()
            },
        }
    }

    /// Change marker of everything [`Self::work_outline_inputs`] reads (the
    /// outline kinds plus Spaces, Chats, and session rows): unchanged between
    /// two reads ⇒ every Space's inputs are unchanged too (`synced` aside).
    pub fn work_outline_inputs_generation(&self) -> u64 {
        let base = self.kinds_generation(WORK_OUTLINE_KINDS);
        base.max(self.kinds_generation(&[
            KIND_SPACES,
            KIND_CHATS,
            KIND_SESSIONS,
            KIND_STANDING_ROLES,
        ]))
    }

    /// Change marker of what a coordinator judgement reads: the outline kinds,
    /// Spaces (the hand-off token limit), standing roles and Chat rows
    /// (parents, archive state, model options). Session rows are left out, so
    /// heartbeats and turn bookkeeping do not move it.
    pub fn coordinator_judgement_generation(&self) -> u64 {
        self.work_outline_structure_generation().max(self.kinds_generation(&[KIND_CHATS]))
    }

    /// Change marker of the outline kinds plus Spaces, without the Chat and
    /// session rows (those are covered by
    /// [`Self::work_outline_chat_session_fingerprint`], which ignores writes
    /// the outline cannot see).
    pub fn work_outline_structure_generation(&self) -> u64 {
        self.kinds_generation(WORK_OUTLINE_KINDS)
            .max(self.kinds_generation(&[KIND_SPACES, KIND_STANDING_ROLES]))
    }

    /// Hash of exactly the Chat and session fields [`Self::work_outline_inputs`]
    /// reads. Every Chat counts, not only one Space's: assignments may name a
    /// Chat in another Space, and a scheduled run is hidden by its newer runs.
    /// Per Chat: `id`, `spaceId`, `archived`, whether it names a standing-role
    /// successor, for a scheduled run its `scheduledTaskInfo`, `deviceId`
    /// and `createdAt` (which run is newest), and whether the row decodes
    /// at all. Per session: its
    /// `executionSession` report. Heartbeats, transcript appends, titles,
    /// message previews and `lastSeenAt` leave it unchanged. Equal fingerprint
    /// and [`Self::work_outline_structure_generation`] ⇒ equal inputs for
    /// every Space.
    pub fn work_outline_chat_session_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (self.work_outline_chat_fingerprint(), self.work_outline_session_fingerprint()).hash(&mut hasher);
        hasher.finish()
    }

    /// The Chat half of [`Self::work_outline_chat_session_fingerprint`]
    /// (moves only with Chat rows). A row that stops decoding drops out of
    /// the outline's Chats, so whether each row decodes is hashed too: a
    /// value this build cannot read in a field that is otherwise ignored
    /// still moves the mark.
    pub fn work_outline_chat_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut chats: Vec<(String, Option<String>, bool, bool, String, bool)> = Vec::new();
        self.visit_rows(KIND_CHATS, |row| {
            let field = |name: &str| row.fields.get(name).unwrap_or(&Value::Null);
            let run = row
                .fields
                .get("scheduledTaskInfo")
                .filter(|v| !v.is_null())
                .map(|v| format!("{}|{}|{v}", field("deviceId"), field("createdAt")))
                .unwrap_or_default();
            chats.push((
                row.id.clone(),
                field("spaceId").as_str().map(str::to_owned),
                field("archived").as_bool().unwrap_or(false),
                !field("standingRoleSuccessor").is_null(),
                run,
                super::parse_row_fields::<crate::workspace::RawChat>(row).is_ok(),
            ));
        });
        chats.sort();
        chats.hash(&mut hasher);
        hasher.finish()
    }

    /// The session half of [`Self::work_outline_chat_session_fingerprint`]
    /// (moves only with session rows): each session's `executionSession`.
    pub fn work_outline_session_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut sessions: Vec<(String, String)> = Vec::new();
        self.visit_rows(KIND_SESSIONS, |row| {
            if let Some(report) = row.fields.get("executionSession").filter(|v| v.is_object()) {
                sessions.push((row.id.clone(), report.to_string()));
            }
        });
        sessions.sort();
        sessions.hash(&mut hasher);
        hasher.finish()
    }

    /// Fingerprint of the chat fields artifact question sync reads: which
    /// chats exist, their Space and whether they are archived. Message
    /// previews, seen markers, titles and heartbeats leave it unchanged.
    pub fn artifact_question_chat_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut chats: Vec<(String, bool, Option<String>)> = Vec::new();
        self.visit_rows(KIND_CHATS, |row| {
            chats.push((
                row.id.clone(),
                row.fields.get("archived").and_then(Value::as_bool).unwrap_or(false),
                row.fields.get("spaceId").and_then(Value::as_str).map(str::to_owned),
            ));
        });
        chats.sort();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        chats.hash(&mut hasher);
        hasher.finish()
    }

    /// Change marker of the outline kinds alone (work items, Required Actions,
    /// planning artifacts; no chat or session churn).
    pub fn work_outline_kinds_generation(&self) -> u64 {
        self.kinds_generation(WORK_OUTLINE_KINDS)
            .max(self.kinds_generation(&[KIND_STANDING_ROLES]))
    }

    /// Convenience: inputs + materialization in one call (tests, small reads).
    pub fn work_outline_snapshot(&self, space_id: &str, synced: bool) -> WorkOutlineSnapshot {
        materialize_work_outline(space_id, &self.work_outline_inputs(space_id, synced))
    }

    /// `(kind, id)` of every live outline row whose `spaceId` is `space_id`.
    pub(crate) fn work_outline_rows_of_space(&self, space_id: &str) -> Vec<(&'static str, String)> {
        let mut keys = Vec::new();
        for kind in WORK_OUTLINE_KINDS {
            for row in self.overlay_rows(kind) {
                if row.fields.get("spaceId").and_then(Value::as_str) == Some(space_id) {
                    keys.push((*kind, row.id));
                }
            }
        }
        keys.sort();
        keys
    }

    /// Live outline rows whose Space row is not live (sorted), computed
    /// without writing anything.
    pub fn work_outline_orphans(&self) -> Vec<(&'static str, String)> {
        let live: HashSet<String> = self
            .overlay_rows(KIND_SPACES)
            .into_iter()
            .map(|row| row.id)
            .collect();
        let mut doomed: Vec<(&'static str, String)> = Vec::new();
        for kind in WORK_OUTLINE_KINDS {
            for row in self.overlay_rows(kind) {
                if let Some(space) = row.fields.get("spaceId").and_then(Value::as_str)
                    && !live.contains(space)
                {
                    doomed.push((*kind, row.id));
                }
            }
        }
        doomed.sort();
        doomed
    }

    /// Orphan cleanup (contract section 3.5): tombstone live outline rows
    /// whose Space row is not live. Destructive on a stale view, so the caller
    /// must gate on `registry_synced()`. Idempotent: only live rows get a
    /// delete, and nothing is written (no clock minted) when there are none.
    /// Returns how many rows were tombstoned.
    pub fn sweep_work_outline_orphans(&mut self) -> usize {
        let doomed = self.work_outline_orphans();
        if doomed.is_empty() {
            return 0;
        }
        let keys: Vec<(&str, &str)> = doomed.iter().map(|(k, id)| (*k, id.as_str())).collect();
        self.delete_row_ops(&keys);
        doomed.len()
    }

    fn live_item(&self, id: &str) -> Outcome<DecodedItem> {
        let row = self
            .overlay_row(KIND_WORK_ITEMS, id)
            .ok_or_else(|| not_found("Work item not found"))?;
        decode_item(&row).map_err(|_| invalid("Work item row is malformed"))
    }

    fn require_space(&self, space_id: &str) -> Outcome<()> {
        check_id("Space", space_id)?;
        if self.row_state(KIND_SPACES, space_id) != RowState::Live {
            return Err(not_found("Space not found"));
        }
        Ok(())
    }

    fn raw_links(&self) -> BTreeMap<String, RawLink> {
        self.overlay_rows(KIND_WORK_ITEMS)
            .into_iter()
            .filter_map(|row| {
                let item = decode_item(&row).ok()?;
                Some((
                    item.id.clone(),
                    RawLink {
                        space_id: item.space_id,
                        parent: item.raw_parent,
                        parent_clock: item.parent_clock,
                        order_key: item.order_key,
                    },
                ))
            })
            .collect()
    }

    fn outline_tree(&self, space_id: &str) -> OutlineTree {
        build_tree(space_id, &self.overlay_rows(KIND_WORK_ITEMS))
    }

    /// Commit a planned mutation: observe every touched row (and `extra`
    /// rows) into the local clock (R3), mint one fresh clock per op, gate
    /// every op's size (R4), then enqueue all ops as one logical batch (R6).
    fn commit(&mut self, plan: Vec<Planned>, extra: &[(&str, &str)]) -> Outcome<()> {
        if plan.is_empty() {
            return Ok(());
        }
        for (kind, id) in extra {
            self.observe_row(kind, id);
        }
        for planned in &plan {
            self.observe_row(planned.kind, &planned.id);
        }
        let mut ops = Vec::with_capacity(plan.len());
        for planned in plan {
            let hlc = self.next_hlc();
            let mut set = planned.set;
            if let (Some(field), Some(set)) = (planned.stamp_hlc, set.as_mut()) {
                set.insert(field.to_owned(), json!(hlc));
            }
            ops.push(RowOp {
                kind: planned.kind.to_owned(),
                id: planned.id,
                op: planned.op,
                set,
                hlc,
                clocks: (!planned.keep_clocks.is_empty()).then_some(planned.keep_clocks),
            });
        }
        for op in &ops {
            if check_op_size(op).is_err() {
                return Err(op_too_large(op));
            }
        }
        self.enqueue_ops(ops);
        Ok(())
    }

    /// Walk the RAW parent chain from `start` (stopping at a root, a missing
    /// parent, or a parent in another Space). A raw cycle on the chain is
    /// repaired exactly as the reader would (same victim) and the repair is
    /// planned into the same batch, then the walk restarts (registry audit
    /// section 8: validating on the repaired graph would let a later move
    /// silently undo the user's move). Returns the chain.
    fn raw_chain_with_repairs(
        links: &mut BTreeMap<String, RawLink>,
        space_id: &str,
        start: &str,
        plan: &mut Vec<Planned>,
    ) -> Vec<String> {
        'walk: loop {
            let mut chain: Vec<String> = Vec::new();
            let mut cur = start.to_owned();
            loop {
                chain.push(cur.clone());
                let Some(parent) = links.get(&cur).and_then(|l| l.parent.clone()) else {
                    return chain;
                };
                if links.get(&parent).is_none_or(|l| l.space_id != space_id) {
                    return chain;
                }
                if let Some(at) = chain.iter().position(|id| *id == parent) {
                    let members = &chain[at..];
                    let victim = cycle_victim(
                        members
                            .iter()
                            .map(|id| (id.as_str(), links[id].parent_clock.as_deref())),
                    )
                    .unwrap_or(parent.as_str())
                    .to_owned();
                    let link = links.get_mut(&victim).expect("cycle member is indexed");
                    link.parent = None;
                    // The repair op carries a fresh clock; keep the victim's
                    // clock maximal for any later in-batch comparison.
                    link.parent_clock = Some("~".into());
                    let mut set = BTreeMap::from([("parentWorkItemId".to_owned(), Value::Null)]);
                    if let Some(key) = &link.order_key {
                        set.insert("orderKey".into(), json!(key));
                    }
                    plan.push(Planned::update(KIND_WORK_ITEMS, &victim, set));
                    continue 'walk;
                }
                cur = parent;
            }
        }
    }

    /// Sibling list of `parent` in effective order as `(id, valid key)`,
    /// without `exclude`.
    fn siblings(
        tree: &OutlineTree,
        parent: Option<&str>,
        exclude: &BTreeSet<&str>,
    ) -> Vec<(String, Option<String>)> {
        tree.children_of(parent)
            .iter()
            .filter(|id| !exclude.contains(id.as_str()))
            .map(|id| (id.clone(), tree.items[id].valid_key().map(str::to_owned)))
            .collect()
    }

    fn placement_index(
        siblings: &[(String, Option<String>)],
        placement: &WorkOutlinePlacement,
    ) -> Outcome<usize> {
        let find = |sibling: &str| {
            siblings
                .iter()
                .position(|(id, _)| id == sibling)
                .ok_or_else(|| not_found("The placement sibling is not a child of the destination"))
        };
        Ok(match placement {
            WorkOutlinePlacement::First => 0,
            WorkOutlinePlacement::Last => siblings.len(),
            WorkOutlinePlacement::Before {
                sibling_work_item_id,
            } => find(sibling_work_item_id)?,
            WorkOutlinePlacement::After {
                sibling_work_item_id,
            } => find(sibling_work_item_id)? + 1,
        })
    }

    /// Plan re-keys for siblings other than the placed item. Each is an
    /// order-only write: `orderKey` gets a fresh clock while
    /// `parentWorkItemId` is carried at the sibling's EXISTING value and
    /// clock (a derived repair stays derived). This device's view of a
    /// sibling's parent may be stale, so stamping it with a fresh clock could
    /// silently revert a concurrent offline move of that sibling; with the
    /// old clock a concurrent move always wins and a torn pair can only
    /// misorder.
    fn plan_rekeys(
        links: &BTreeMap<String, RawLink>,
        rekeys: &[(String, String)],
        plan: &mut Vec<Planned>,
    ) {
        for (id, key) in rekeys {
            let mut set = BTreeMap::from([("orderKey".to_owned(), json!(key))]);
            let mut keep = BTreeMap::new();
            if let Some(link) = links.get(id)
                // `~` marks a victim repaired earlier in this batch; its
                // parent write is already planned, and a never-written
                // parent has no clock to keep.
                && let Some(clock) = link.parent_clock.as_deref().filter(|c| *c != "~")
            {
                set.insert("parentWorkItemId".into(), opt_value(link.parent.as_deref()));
                keep.insert("parentWorkItemId".to_owned(), clock.to_owned());
            }
            let mut planned = Planned::update(KIND_WORK_ITEMS, id, set);
            planned.keep_clocks = keep;
            plan.push(planned);
        }
    }

    /// Validate a destination parent for create/move/move-descendants: live,
    /// same Space, not archived.
    fn destination(&self, space_id: &str, parent: Option<&str>) -> Outcome<()> {
        let Some(parent) = parent else {
            return Ok(());
        };
        check_id("work item", parent)?;
        let item = self
            .live_item(parent)
            .map_err(|_| not_found("Destination work item not found"))?;
        if item.space_id != space_id {
            return Err(err(
                WorkOutlineErrorCode::CrossSpace,
                "The destination belongs to another Space",
            ));
        }
        if item.archived() {
            return Err(err(
                WorkOutlineErrorCode::Archived,
                "The destination work item is archived",
            ));
        }
        Ok(())
    }

    // ── mutations ───────────────────────────────────────────────────────────

    /// Dispatch one `WorkOutlineMutate` call.
    pub fn apply_work_outline_mutation(
        &mut self,
        mutation: &WorkOutlineMutation,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<WorkOutlineMutateReply> {
        check_operation_id(mutation.operation_id())?;
        if matches!(mutation, WorkOutlineMutation::SetApprovalRule(_))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only a user may change approval rules",
            ));
        }
        if matches!(mutation, WorkOutlineMutation::SetWorkerContextWindow(_))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only a user may change the worker context window",
            ));
        }
        if matches!(
            mutation,
            WorkOutlineMutation::SetRoleDefaultModel(_) | WorkOutlineMutation::SetRoleModelDefault(_)
        ) && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only a user may change a role's default model",
            ));
        }
        if matches!(
            mutation,
            WorkOutlineMutation::SetManagerReadOnly(_)
                | WorkOutlineMutation::SetManagerWorkerModel(_)
                | WorkOutlineMutation::SetManagerFallbackChain(_)
        ) && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only a user may change a project's Manager settings",
            ));
        }
        if matches!(mutation, WorkOutlineMutation::SetWorkerCallNudge(_))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only a user may change the worker call nudge",
            ));
        }
        if matches!(mutation, WorkOutlineMutation::SetCoordinatorHandoffTokens(_))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only a user may change the coordinator hand-off limit",
            ));
        }
        if matches!(mutation, WorkOutlineMutation::ReviewDirectives(_))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only the user can review directives",
            ));
        }
        if matches!(mutation, WorkOutlineMutation::DismissDirectiveCopy(_))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only the user can dismiss a directive copy",
            ));
        }
        if matches!(mutation, WorkOutlineMutation::SetDirectiveAutoAccept(_))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Only the user can change a project's directive review rule",
            ));
        }
        if matches!(mutation, WorkOutlineMutation::RetireDirectiveCopy(_))
            && actor.kind != WorkOutlineActorKind::System
        {
            return Err(WorkOutlineError::unauthorized(
                "Only the engine that owns a copy can retire it",
            ));
        }
        if matches!(
            mutation,
            WorkOutlineMutation::RecordDirectiveSetRevision(_) | WorkOutlineMutation::ExpireDirective(_)
        ) && actor.kind == WorkOutlineActorKind::Agent
        {
            return Err(WorkOutlineError::unauthorized(
                "Agents cannot expire directives or record directive sets",
            ));
        }
        if actor.kind == WorkOutlineActorKind::Agent {
            let chat_id = actor.chat_id.as_deref().ok_or_else(|| {
                WorkOutlineError::unauthorized("Agent changes need an originating Chat")
            })?;
            self.authorize_agent_mutation(chat_id, mutation)?;
        }
        let empty = WorkOutlineMutateReply::default();
        match mutation {
            WorkOutlineMutation::CreateWorkItem(p) => {
                let id = self.create_work_item(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    work_item_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::UpdateWorkItem(p) => {
                self.update_work_item(p, actor, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetProjectCoordination(p) => {
                self.update_work_item(
                    &UpdateWorkItemParams {
                        work_item_id: p.work_item_id.clone(),
                        changes: WorkItemChanges {
                            coordination: Some(p.coordination),
                            ..Default::default()
                        },
                        operation_id: p.operation_id.clone(),
                    },
                    actor,
                    now_ms,
                ).map(|_| empty)
            }
            WorkOutlineMutation::MoveWorkItem(p) => self.move_work_item(p, now_ms).map(|_| empty),
            WorkOutlineMutation::SetQueuePosition(p) => {
                self.set_queue_position(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetQueuePaused(p) => {
                self.set_queue_paused(p, actor, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::ArchiveWorkItem(p) => {
                self.archive_work_item(p, actor, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::RestoreWorkItem(p) => {
                self.restore_work_item(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::AssignChatToWorkItem(p) => self
                .assign_chat_to_work_item(p, actor, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::RemoveChatFromWorkItem(p) => self
                .remove_chat_from_work_item(p, actor, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::CreateWorkItemExternalReference(p) => {
                let id = self.create_work_item_external_reference(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    reference_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::RemoveWorkItemExternalReference(p) => {
                self.remove_work_item_external_reference(p).map(|_| empty)
            }
            WorkOutlineMutation::UpsertExternalRun(p) => {
                let id = self.upsert_external_run(p, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    external_run_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::RepairWorkOutline(p) => self.repair_work_outline(p).map(|_| empty),
            WorkOutlineMutation::CreateWorkItemInstruction(p) => {
                let id = self.create_work_item_instruction(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    instruction_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::UpdateWorkItemInstruction(p) => {
                self.update_work_item_instruction(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::MoveWorkItemInstruction(p) => {
                self.move_work_item_instruction(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::ArchiveWorkItemInstruction(p) => self
                .archive_work_item_instruction(p, actor, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::RestoreWorkItemInstruction(p) => {
                self.restore_work_item_instruction(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::CreateInstructionRevision(p) => {
                let id = self.create_instruction_revision(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    revision_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::ApplyInstructionRevision(p) => {
                let id = self.apply_instruction_revision(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    application_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::KeepInstructionSession(p) => {
                // The registry's view of the host's delivery record; the
                // engine passes its own record for Chats it hosts
                // (`keep_instruction_session` with `kept`).
                let id = self.keep_instruction_session(p, None, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    application_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::ConfigureExecution(p) => {
                self.configure_execution(p, actor, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::CreateUserActionRequest(p) => {
                let id = self.create_user_action_request(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    user_action_request_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::UpdateUserActionRequest(p) => {
                self.update_user_action_request(p, actor)?;
                Ok(WorkOutlineMutateReply {
                    user_action_request_id: Some(p.user_action_request_id.clone()),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::ResolveUserActionRequest(p) => self
                .resolve_user_action_request(p, actor, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::ProposeWorkItemInstruction(p) => {
                let id = self.propose_work_item_instruction(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    proposal_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::ApproveWorkItemInstructionProposal(p) => {
                let id = self.approve_work_item_instruction_proposal(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    instruction_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::RejectWorkItemInstructionProposal(p) => self
                .reject_work_item_instruction_proposal(p, actor, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::SetSpaceLinearEnabled(p) => {
                self.set_space_linear_enabled(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetSpaceLinearAccount(p) => {
                self.set_space_linear_account(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetResolveMergedHandoffs(p) => {
                self.set_resolve_merged_handoffs(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetWorkerContextWindow(p) => {
                self.set_worker_context_window(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetRoleDefaultModel(p) => {
                self.set_role_default_model(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetRoleModelDefault(p) => {
                self.set_role_model_default(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetWorkerCallNudge(p) => {
                self.set_worker_call_nudge(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetCoordinatorHandoffTokens(p) => {
                self.set_coordinator_handoff_tokens(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetManagerReadOnly(p) => {
                self.set_manager_read_only_setting(p).map(|_| empty)
            }
            WorkOutlineMutation::SetManagerWorkerModel(p) => {
                self.set_manager_worker_model_setting(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetManagerFallbackChain(p) => {
                self.set_manager_fallback_chain_setting(p).map(|_| empty)
            }
            WorkOutlineMutation::SetWorkerAutomation(p) => {
                self.set_worker_automation(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetExternalRunSettings(p) => {
                self.set_external_run_settings(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::CreateWorkItemFromLinear(p) => {
                let (work_item_id, reference_id) =
                    self.create_work_item_from_linear(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    work_item_id: Some(work_item_id),
                    reference_id: Some(reference_id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::LinkLinearProject(p) => {
                let id = self.link_linear_project(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    reference_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::SetPrReviewPrompts(p) => {
                self.set_pr_review_prompts(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetPrReviewLaunchDefaults(p) => {
                self.set_pr_review_launch_defaults(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetApprovalRule(p) => {
                self.set_approval_rule(p, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::SetPrReviewSyncDestination(p) => self
                .set_pr_review_sync_destination(p, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::SetLinearAssignedDestination(p) => self
                .set_linear_assigned_destination(p, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::SaveWorkItemTemplate(p) => {
                let id = self.save_work_item_template(p, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    template_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::ImportWorkItemTemplate(p) => {
                let id = self.import_work_item_template(p, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    template_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::DeleteWorkItemTemplate(p) => {
                self.delete_work_item_template(p).map(|_| empty)
            }
            WorkOutlineMutation::SetContainerTemplate(p) => {
                self.set_container_template(p, actor, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::ApplyContainerTemplate(p) => self
                .apply_container_template(p, actor, now_ms)
                .map(|_| empty),
            WorkOutlineMutation::ProposeDirective(p) => {
                let id = self.propose_directive(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    directive_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::ReviewDirectives(p) => {
                self.review_directives(p, actor, now_ms).map(|_| empty)
            }
            WorkOutlineMutation::RecordDirectiveCopy(p) => {
                let id = self.record_directive_copy(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    directive_copy_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::RecordDirectiveSetRevision(p) => {
                let id = self.record_directive_set_revision(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    directive_set_revision_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::ExpireDirective(p) => {
                let id = self.expire_directive(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    directive_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::RetireDirectiveCopy(p) => {
                let id = self.retire_directive_copy(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    directive_copy_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::DismissDirectiveCopy(p) => {
                let id = self.dismiss_directive_copy(p, actor, now_ms)?;
                Ok(WorkOutlineMutateReply {
                    directive_copy_id: Some(id),
                    ..Default::default()
                })
            }
            WorkOutlineMutation::SetDirectiveAutoAccept(p) => {
                self.set_directive_auto_accept(p, now_ms).map(|_| empty)
            }
        }
    }

    /// `createWorkItem`: id = `derive_id(operationId, "item")`; a replay
    /// returns the same id without writing; a replay with other inputs is
    /// `OperationConflict`; a deleted id is never revived (R1).
    pub fn create_work_item(
        &mut self,
        p: &CreateWorkItemParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        let title = check_title(&p.title)?;
        if let Some(description) = &p.description {
            check_description(description)?;
        }
        let id = derive_id(&p.operation_id, roles::ITEM);
        let hash = inputs_hash(p);
        if self.created_item_replay(&id, &hash)? {
            return Ok(id);
        }
        let parent = p.parent_work_item_id.as_deref();
        let plan = self.plan_new_item(
            NewItem {
                id: &id,
                space_id: &p.space_id,
                parent,
                placement: &p.placement,
                title: &title,
                description: p.description.as_deref(),
                status: p.status.unwrap_or_default(),
                inputs_hash: &hash,
            },
            actor,
            now_ms,
        )?;
        let mut plan = plan;
        self.plan_follow_for_new_child(&p.space_id, parent, &id, actor, now_ms, &mut plan)?;
        let extra: Vec<(&str, &str)> = parent.map(|p| (KIND_WORK_ITEMS, p)).into_iter().collect();
        self.commit(plan, &extra)?;
        Ok(id)
    }

    /// Replay check of an item derived from an operation id: `Ok(true)` when
    /// it already exists with the same inputs (nothing to write),
    /// `OperationConflict` with other inputs, `NotFound` when deleted (a
    /// deleted id is never revived, R1).
    fn created_item_replay(&self, id: &str, hash: &str) -> Outcome<bool> {
        match self.row_state(KIND_WORK_ITEMS, id) {
            RowState::Live => {
                let stored = self
                    .overlay_row(KIND_WORK_ITEMS, id)
                    .and_then(|row| row.fields.get("inputsHash").cloned());
                if stored == Some(json!(hash)) {
                    Ok(true)
                } else {
                    Err(err(
                        WorkOutlineErrorCode::OperationConflict,
                        "operationId was already used for a different work item",
                    ))
                }
            }
            RowState::Tombstoned => Err(not_found("This work item was deleted")),
            RowState::Absent => Ok(false),
        }
    }

    /// Plan the creation of one item (placement, sibling re-keys, pending
    /// raw-cycle repairs on the parent chain, and the item's upsert).
    fn plan_new_item(
        &self,
        new: NewItem<'_>,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<Vec<Planned>> {
        self.require_space(new.space_id)?;
        let parent = new.parent;
        self.destination(new.space_id, parent)?;

        let mut plan = Vec::new();
        let mut links = self.raw_links();
        if let Some(parent) = parent {
            Self::raw_chain_with_repairs(&mut links, new.space_id, parent, &mut plan);
        }
        let tree = self.outline_tree(new.space_id);
        let siblings = Self::siblings(&tree, parent, &BTreeSet::new());
        if siblings.len() >= limits::MAX_CHILDREN_PER_PARENT {
            return Err(err(
                WorkOutlineErrorCode::LimitExceeded,
                format!(
                    "A work item can hold at most {} children",
                    limits::MAX_CHILDREN_PER_PARENT
                ),
            ));
        }
        let index = Self::placement_index(&siblings, new.placement)?;
        let placed = place(&siblings, index, 1)?;
        Self::plan_rekeys(&links, &placed.rekeys, &mut plan);

        let mut set = placement_set(parent, &placed.keys[0]);
        set.extend([
            ("spaceId".to_owned(), json!(new.space_id)),
            ("title".to_owned(), json!(new.title)),
            ("status".to_owned(), json!(status_str(new.status))),
            ("inheritParentInstructions".to_owned(), json!(true)),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("updatedAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(new.inputs_hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        if new.status == WorkItemStatus::Completed {
            set.insert("completedBy".into(), actor_row_value(actor));
        }
        if let Some(description) = new.description {
            set.insert("description".into(), json!(description));
        }
        plan.push(Planned::upsert(KIND_WORK_ITEMS, new.id, set));
        Ok(plan)
    }

    /// `updateWorkItem`: LWW fields only (never `spaceId`, `createdBy`, …).
    /// Setting status `completed` while the item has open user action
    /// requests needs `changes.resolveOpenRequests` (Milestone 4): without it
    /// the update fails with `openUserActionRequests`; with it every open
    /// request gets an explicit resolution in the same batch. The stored
    /// status never erases request history.
    pub fn update_work_item(
        &mut self,
        p: &UpdateWorkItemParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        let mut set = BTreeMap::new();
        if let Some(title) = &p.changes.title {
            let title = check_title(title)?;
            if item.title.as_deref() != Some(title.as_str()) {
                set.insert("title".to_owned(), json!(title));
            }
        }
        match &p.changes.description {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                if item.description.is_some() {
                    set.insert("description".to_owned(), Value::Null);
                }
            }
            FieldPatch::Set(description) => {
                check_description(description)?;
                if item.description.as_deref() != Some(description.as_str()) {
                    set.insert("description".to_owned(), json!(description));
                }
            }
        }
        if !p.changes.task_spec.is_unchanged() && actor.kind != WorkOutlineActorKind::User {
            return Err(WorkOutlineError::unauthorized("Only the user can change the task specification"));
        }
        match &p.changes.task_spec {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                set.insert("taskSpec".to_owned(), Value::Null);
            }
            FieldPatch::Set(spec) => {
                set.insert("taskSpec".to_owned(), json!(spec));
            }
        }
        match &p.changes.waiting_until {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                if item.waiting_until.is_some() {
                    set.insert("waitingUntil".to_owned(), Value::Null);
                }
            }
            FieldPatch::Set(until) => {
                if item.waiting_until != Some(*until) {
                    set.insert("waitingUntil".to_owned(), json!(until));
                }
            }
        }
        match &p.changes.waiting_reason {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                if item.waiting_reason.is_some() {
                    set.insert("waitingReason".to_owned(), Value::Null);
                }
            }
            FieldPatch::Set(reason) => {
                if reason.chars().count() > 200 {
                    return Err(invalid("Waiting reason must be at most 200 characters"));
                }
                if item.waiting_reason.as_deref() != Some(reason.as_str()) {
                    set.insert("waitingReason".to_owned(), json!(reason));
                }
            }
        }
        if let Some(status) = p.changes.status
            && (item.status != status || item.status_unknown)
        {
            set.insert("status".to_owned(), json!(status_str(status)));
            // Who completed it decides whether it counts as landed.
            let by = if status == WorkItemStatus::Completed { actor_row_value(actor) } else { Value::Null };
            set.insert("completedBy".to_owned(), by);
        } else if p.changes.status == Some(WorkItemStatus::Completed)
            && item.status == WorkItemStatus::Completed
            && actor.kind == WorkOutlineActorKind::User
            && !item.completed_by.as_ref().is_some_and(|by| by.kind == WorkOutlineActorKind::User)
        {
            // A person completing an item an agent (or an older build) completed takes
            // the completion over, so it can count as landed.
            set.insert("completedBy".to_owned(), actor_row_value(actor));
        }
        if let Some(inherit) = p.changes.inherit_parent_instructions
            && item.inherit_parent_instructions != inherit
        {
            set.insert("inheritParentInstructions".to_owned(), json!(inherit));
        }
        // Project templates: the project flag and the worker destination are
        // user decisions (agents are already limited to status above).
        let project_change = p.changes.is_project.is_some()
            || !p.changes.worker_destination.is_unchanged()
            || !p.changes.template.is_unchanged();
        if project_change && actor.kind == WorkOutlineActorKind::Agent && !self.admin_in_force() {
            return Err(WorkOutlineError::unauthorized(
                "Agents may not change a project's settings",
            ));
        }
        let becomes_project = p.changes.is_project.unwrap_or(item.is_project);
        if p.changes.coordination.is_some()
            || (item.is_project && !becomes_project && item.coordination.is_some())
        {
            self.require_coordination_owner(&item.space_id)?;
        }
        if p.changes.coordination.is_some() && !becomes_project {
            return Err(invalid("Coordination needs the item to be a project"));
        }
        if (p.changes.coordination.is_some() || (!becomes_project && item.coordination.is_some()))
            && actor.kind != WorkOutlineActorKind::User
        {
            return Err(WorkOutlineError::unauthorized(
                "Changing project coordination requires the user's approval",
            ));
        }
        if p.changes.coordination.is_some() && item.archived() {
            return Err(err(WorkOutlineErrorCode::Archived, "Restore the project before setting coordination"));
        }
        let coordination = if becomes_project {
            p.changes.coordination.or(item.coordination)
        } else {
            None
        };
        if item.is_project != becomes_project || item.coordination != coordination {
            self.check_project_coordination_change(&item.id, becomes_project, coordination)?;
            if item.coordination != coordination {
                set.insert("coordination".to_owned(), json!(coordination));
            }
        }
        let mut queue_clears: Vec<String> = Vec::new();
        if let Some(is_project) = p.changes.is_project
            && item.is_project != is_project
        {
            set.insert("isProject".to_owned(), json!(is_project));
            // Unmarking a project retires its queue and pause setting.
            if !is_project {
                if item.queue_paused {
                    set.insert("queuePaused".to_owned(), Value::Null);
                }
                let tree = self.outline_tree(&item.space_id);
                queue_clears = tree
                    .items
                    .iter()
                    .filter(|(id, other)| {
                        other.queue_order_key.is_some()
                            && Self::tree_project_root(&tree, id.as_str()).as_deref()
                                == Some(p.work_item_id.as_str())
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
            }
        }
        match &p.changes.worker_destination {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                if item.worker_destination_id.is_some() {
                    set.insert("workerDestinationId".to_owned(), Value::Null);
                }
            }
            FieldPatch::Set(destination) => {
                check_id("worker destination", destination)?;
                if !becomes_project {
                    return Err(invalid(
                        "A worker destination needs the item to be a project",
                    ));
                }
                let target = self.live_item(destination)?;
                if target.archived()
                    || !self
                        .outline_tree(&item.space_id)
                        .descendants(&p.work_item_id)
                        .iter()
                        .any(|id| id == destination)
                {
                    return Err(invalid(
                        "The worker destination must be a live item inside the project",
                    ));
                }
                if item.worker_destination_id.as_deref() != Some(destination.as_str()) {
                    set.insert("workerDestinationId".to_owned(), json!(destination));
                }
            }
        }
        match &p.changes.template {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                if item.template_id.is_some() || item.template_revision.is_some() {
                    set.insert("templateId".to_owned(), Value::Null);
                    set.insert("templateRevision".to_owned(), Value::Null);
                }
            }
            FieldPatch::Set(link) => {
                self.check_template_link(&item.space_id, link)?;
                if item.template_id.as_deref() != Some(link.template_id.as_str())
                    || item.template_revision != Some(link.revision)
                {
                    set.insert("templateId".to_owned(), json!(link.template_id));
                    set.insert("templateRevision".to_owned(), json!(link.revision));
                }
            }
        }
        // PR review sync: only the engine's sync (system actor) records it.
        if let Some(state) = &p.changes.external_sync_state {
            if actor.kind != WorkOutlineActorKind::System {
                return Err(WorkOutlineError::unauthorized(
                    "Only the PR review sync may change an item's sync record",
                ));
            }
            let value = pr_review_sync::check_sync_state(state)?;
            if item.external_sync_state.as_ref() != Some(state) {
                set.insert(pr_review_sync::SYNC_STATE_FIELD.to_owned(), value);
            }
        }
        // Linear: a user's own title/description edit on an issue-linked item
        // stops Linear sync for that field (same op, so it can never be lost).
        if actor.kind == WorkOutlineActorKind::User {
            let edited: Vec<&str> = [
                ("title", mast_proto::linear::SYNC_FIELD_TITLE),
                ("description", mast_proto::linear::SYNC_FIELD_DESCRIPTION),
            ]
            .into_iter()
            .filter(|(field, _)| set.contains_key(*field))
            .map(|(_, name)| name)
            .collect();
            if let Some(fields) = self.modified_fields_with(&item, &edited) {
                set.insert(linear::MODIFIED_FIELDS_FIELD.to_owned(), json!(fields));
            }
        }
        // The Linear sync writes as the system actor: a field the user has
        // taken over since the sync read the item is never overwritten
        // (checked here, under the registry lock).
        if actor.kind == WorkOutlineActorKind::System {
            for field in [
                mast_proto::linear::SYNC_FIELD_TITLE,
                mast_proto::linear::SYNC_FIELD_DESCRIPTION,
            ] {
                if item
                    .external_sync_modified_fields
                    .iter()
                    .any(|f| f == field)
                {
                    set.remove(field);
                }
            }
        }
        let mut plan = if p.changes.status == Some(WorkItemStatus::Completed) {
            if let Some(request_id) = &p.changes.completion_request_id {
                self.plan_merged_pr_completion(&p.work_item_id, request_id, actor, now_ms)?
            } else {
                self.plan_completion_resolutions(
                    &p.work_item_id,
                    p.changes.resolve_open_requests,
                    actor,
                    now_ms,
                )?
            }
        } else {
            Vec::new()
        };
        if !set.is_empty() {
            set.insert("updatedAt".to_owned(), json!(now_ms));
            plan.insert(0, Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set));
        }
        for id in &queue_clears {
            plan.push(Planned::update(
                KIND_WORK_ITEMS,
                id,
                BTreeMap::from([("queueOrderKey".to_owned(), Value::Null)]),
            ));
        }
        self.commit(plan, &[])
    }

    /// `moveWorkItem` (a move within the same parent is a reorder). Cycle
    /// validation walks the raw parent graph from the destination, persisting
    /// any pending raw cycle repair on that chain in the same batch.
    pub fn move_work_item(&mut self, p: &MoveWorkItemParams, now_ms: i64) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        let space_id = item.space_id.clone();
        self.require_space(&space_id)?;
        let dest = p.destination_parent_work_item_id.as_deref();
        if dest == Some(p.work_item_id.as_str()) {
            return Err(err(
                WorkOutlineErrorCode::Cycle,
                "A work item cannot be its own parent",
            ));
        }
        self.destination(&space_id, dest)?;
        if matches!(&p.placement, WorkOutlinePlacement::Before { sibling_work_item_id }
            | WorkOutlinePlacement::After { sibling_work_item_id }
            if *sibling_work_item_id == p.work_item_id)
        {
            return Err(invalid("A work item cannot be placed relative to itself"));
        }

        let mut plan = Vec::new();
        let mut links = self.raw_links();
        if let Some(dest) = dest {
            let chain = Self::raw_chain_with_repairs(&mut links, &space_id, dest, &mut plan);
            if chain.contains(&p.work_item_id) {
                return Err(err(
                    WorkOutlineErrorCode::Cycle,
                    "A work item cannot move under its own descendant",
                ));
            }
        }
        let tree = self.outline_tree(&space_id);
        let exclude = BTreeSet::from([p.work_item_id.as_str()]);
        let siblings = Self::siblings(&tree, dest, &exclude);
        let index = Self::placement_index(&siblings, &p.placement)?;

        let current_parent = tree.parent.get(&p.work_item_id).cloned().flatten();
        let same_parent = current_parent.as_deref() == dest && item.raw_parent.as_deref() == dest;
        if same_parent && plan.is_empty() && item.valid_key().is_some() {
            let current_index = tree
                .children_of(dest)
                .iter()
                .position(|id| *id == p.work_item_id);
            if current_index == Some(index) {
                return Ok(()); // already there
            }
        }
        if !same_parent && siblings.len() >= limits::MAX_CHILDREN_PER_PARENT {
            return Err(err(
                WorkOutlineErrorCode::LimitExceeded,
                format!(
                    "A work item can hold at most {} children",
                    limits::MAX_CHILDREN_PER_PARENT
                ),
            ));
        }
        let placed = place(&siblings, index, 1)?;
        Self::plan_rekeys(&links, &placed.rekeys, &mut plan);
        let mut set = placement_set(dest, &placed.keys[0]);
        set.insert("updatedAt".to_owned(), json!(now_ms));
        // A queued item that leaves its project's queue scope must not join
        // the destination project's queue with a stale key.
        if item.queue_order_key.is_some()
            && Self::tree_project_root(&tree, &p.work_item_id)
                != dest.and_then(|dest| Self::tree_project_root(&tree, dest))
        {
            set.insert("queueOrderKey".to_owned(), Value::Null);
        }
        // The same holds for queued descendants whose project changes with the
        // move (a project inside the moved subtree keeps its own queue).
        let new_root = dest.and_then(|dest| Self::tree_project_root(&tree, dest));
        let subtree = tree.descendants(&p.work_item_id);
        for descendant in &subtree {
            let before = Self::tree_project_root(&tree, descendant);
            // A project inside the moved subtree travels with its own queue.
            let stays_in_subtree = before
                .as_deref()
                .is_some_and(|root| root == p.work_item_id || subtree.iter().any(|id| id == root));
            if tree.items[descendant].queue_order_key.is_some()
                && !stays_in_subtree
                && before != new_root
            {
                plan.push(Planned::update(
                    KIND_WORK_ITEMS,
                    descendant,
                    BTreeMap::from([("queueOrderKey".to_owned(), Value::Null)]),
                ));
            }
        }
        plan.push(Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set));
        let extra: Vec<(&str, &str)> = dest.map(|d| (KIND_WORK_ITEMS, d)).into_iter().collect();
        self.commit(plan, &extra)
    }

    /// The nearest project at or above `id` in `tree` (the item itself counts).
    fn tree_project_root(tree: &OutlineTree, id: &str) -> Option<String> {
        let mut cursor = Some(id.to_owned());
        for _ in 0..=tree.items.len() {
            let current = cursor?;
            if tree.items.get(&current)?.is_project {
                return Some(current);
            }
            cursor = tree.parent.get(&current).cloned().flatten();
        }
        None
    }

    /// `setManagerReadOnly`: a project's choice, from its Manager's next run.
    pub fn set_manager_read_only_setting(&mut self, p: &mast_proto::work_outline::SetManagerReadOnlyParams) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        if !item.is_project {
            return Err(invalid("Only a project has a Manager"));
        }
        self.set_manager_read_only(&p.work_item_id, p.read_only, &p.operation_id)
            .map_err(|message| invalid(&message))
    }

    /// `setManagerWorkerModel`: a project's worker model, from its Manager's next spawn.
    pub fn set_manager_worker_model_setting(&mut self, p: &mast_proto::work_outline::SetManagerWorkerModelParams, now_ms: i64) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        if !item.is_project {
            return Err(invalid("Only a project has a Manager"));
        }
        if let Some(model) = &p.worker_model {
            mast_proto::StandingRoleModel::validate_chain(std::slice::from_ref(model))
                .map_err(|message| invalid(&message))?;
            // The spawn path parses the harness the same way and silently drops one it can't.
            serde_json::from_value::<mast_proto::HarnessId>(serde_json::Value::String(model.harness.clone()))
                .map_err(|_| invalid(format!("Unknown harness {:?}", model.harness)))?;
        }
        self.set_manager_worker_model(&p.work_item_id, p.worker_model.as_ref(), &p.operation_id)
            .map_err(|message| invalid(&message))?;
        // A written value takes the cell back from `auto`.
        self.reset_project_worker_model_cell(&p.work_item_id, now_ms)
    }

    /// `setManagerFallbackChain`: a project's credit fallback chain, read when
    /// its Manager next hits a usage limit.
    pub fn set_manager_fallback_chain_setting(&mut self, p: &mast_proto::work_outline::SetManagerFallbackChainParams) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        if !item.is_project {
            return Err(invalid("Only a project has a Manager"));
        }
        mast_proto::StandingRoleModel::validate_chain(&p.fallback_chain)
            .map_err(|message| invalid(&message))?;
        for entry in &p.fallback_chain {
            serde_json::from_value::<mast_proto::HarnessId>(serde_json::Value::String(entry.harness.clone()))
                .map_err(|_| invalid(format!("Unknown harness {:?}", entry.harness)))?;
        }
        self.set_manager_fallback_chain(&p.work_item_id, &p.fallback_chain, &p.operation_id)
            .map_err(|message| invalid(&message))
    }

    /// `setQueuePaused`: pause or resume Manager auto-start on a project.
    pub fn set_queue_paused(&mut self, p: &SetQueuePausedParams, actor: &WorkOutlineActor, now_ms: i64) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        if !item.is_project {
            return Err(invalid("Only a project has a work queue"));
        }
        // Only an agent's own queue tool states who it is; a user is a user.
        let by = if actor.kind == WorkOutlineActorKind::Agent {
            p.by.unwrap_or(QueuePausedBy::Admin)
        } else {
            QueuePausedBy::User
        };
        let reason = p.reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
        if reason.is_some_and(|r| r.chars().count() > 500) {
            return Err(invalid("The reason is at most 500 characters"));
        }
        if by == QueuePausedBy::Manager {
            if reason.is_none() {
                return Err(invalid("A Manager must give a reason to pause or resume the queue"));
            }
            let held_by = item.queue_pause.as_ref().map_or(QueuePausedBy::User, |note| note.by);
            if item.queue_paused && held_by != QueuePausedBy::Manager {
                return Err(WorkOutlineError::unauthorized(
                    "The queue was paused by a user or admin; only they can change that pause",
                ));
            }
        }
        if p.paused {
            if item.queue_paused && item.queue_pause.as_ref().is_some_and(|n| n.by == by && n.reason.as_deref() == reason) {
                return Ok(());
            }
        } else if !item.queue_paused {
            return Ok(());
        }
        let mut set = BTreeMap::from([("updatedAt".to_owned(), json!(now_ms))]);
        if p.paused {
            set.insert("queuePaused".to_owned(), json!(true));
            set.insert("queuePausedBy".to_owned(), json!(match by {
                QueuePausedBy::User => "user",
                QueuePausedBy::Admin => "admin",
                QueuePausedBy::Manager => "manager",
            }));
            set.insert("queuePauseReason".to_owned(), reason.map_or(Value::Null, Value::from));
            set.insert("queuePauseChat".to_owned(), actor.chat_id.clone().map_or(Value::Null, Value::from));
        } else {
            set.insert("queuePaused".to_owned(), json!(false));
            for key in ["queuePausedBy", "queuePauseReason", "queuePauseChat"] {
                set.insert(key.to_owned(), Value::Null);
            }
        }
        self.commit(vec![Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set)], &[])
    }

    /// `setQueuePosition`: add, move or remove one item in its project's work
    /// queue. Queue membership is the item's own `queueOrderKey`, so the item
    /// keeps its place in the outline. Placement mints a key between the
    /// queued neighbors the same way sibling order does.
    pub fn set_queue_position(&mut self, p: &SetQueuePositionParams, now_ms: i64) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        let space_id = item.space_id.clone();
        self.require_space(&space_id)?;
        let tree = self.outline_tree(&space_id);
        let project = Self::tree_project_root(&tree, &p.work_item_id)
            .ok_or_else(|| invalid("Only an item inside a project can be queued"))?;
        let placement = match &p.change {
            QueueChange::Remove => {
                if item.queue_order_key.is_none() {
                    return Ok(());
                }
                let mut set = BTreeMap::from([("queueOrderKey".to_owned(), Value::Null)]);
                set.insert("updatedAt".to_owned(), json!(now_ms));
                return self.commit(vec![Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set)], &[]);
            }
            QueueChange::SetCompletion { completion } => {
                if project == p.work_item_id {
                    return Err(invalid("A project has no completion in its own queue"));
                }
                if item.queue_completion == *completion {
                    return Ok(());
                }
                let value = if completion.is_default() {
                    Value::Null
                } else {
                    serde_json::to_value(completion).unwrap_or(Value::Null)
                };
                let mut set = BTreeMap::from([("queueCompletion".to_owned(), value)]);
                set.insert("updatedAt".to_owned(), json!(now_ms));
                return self.commit(vec![Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set)], &[]);
            }
            QueueChange::SetPrerequisites { work_item_ids } => {
                if project == p.work_item_id {
                    return Err(invalid("A project cannot wait on items"));
                }
                if work_item_ids.len() > QUEUE_MAX_PREREQUISITES {
                    return Err(invalid(format!(
                        "A queued item can have at most {QUEUE_MAX_PREREQUISITES} prerequisites"
                    )));
                }
                let mut ids: Vec<String> = Vec::new();
                for id in work_item_ids {
                    if !ids.contains(id) {
                        ids.push(id.clone());
                    }
                }
                if ids.len() > QUEUE_MAX_PREREQUISITES {
                    return Err(invalid(format!(
                        "A queued item can have at most {QUEUE_MAX_PREREQUISITES} prerequisites"
                    )));
                }
                for id in &ids {
                    check_id("prerequisite", id)?;
                    if *id == p.work_item_id {
                        return Err(invalid("A work item cannot be its own prerequisite"));
                    }
                    if !tree.items.contains_key(id)
                        || Self::tree_project_root(&tree, id).as_deref() != Some(project.as_str())
                        || *id == project
                    {
                        return Err(not_found("A prerequisite must be an item of the same project"));
                    }
                }
                // A prerequisite that already waits on this item, directly or through
                // others, would make both wait forever.
                let mut seen = std::collections::HashSet::new();
                let mut frontier: Vec<&String> = ids.iter().collect();
                while let Some(id) = frontier.pop() {
                    if !seen.insert(id) {
                        continue;
                    }
                    for next in tree.items.get(id).into_iter().flat_map(|other| &other.queue_prerequisites) {
                        if *next == p.work_item_id {
                            return Err(invalid("These prerequisites would make the items wait on each other"));
                        }
                        frontier.push(next);
                    }
                }
                if item.queue_prerequisites == ids {
                    return Ok(());
                }
                let value = if ids.is_empty() { Value::Null } else { json!(ids) };
                let mut set = BTreeMap::from([("queuePrerequisites".to_owned(), value)]);
                set.insert("updatedAt".to_owned(), json!(now_ms));
                return self.commit(vec![Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set)], &[]);
            }
            QueueChange::Place { placement } => placement,
        };
        if item.archived() {
            return Err(err(
                WorkOutlineErrorCode::Archived,
                "The work item is archived",
            ));
        }
        if project == p.work_item_id {
            return Err(invalid("A project cannot be queued in its own queue"));
        }
        if let WorkOutlinePlacement::Before { sibling_work_item_id }
        | WorkOutlinePlacement::After { sibling_work_item_id } = placement
            && *sibling_work_item_id == p.work_item_id
        {
            return Err(invalid("A work item cannot be placed relative to itself"));
        }
        let mut queued: Vec<(&String, &DecodedItem)> = tree
            .items
            .iter()
            .filter(|(id, other)| {
                **id != p.work_item_id
                    && other.queue_order_key.is_some()
                    && !other.archived()
                    && Self::tree_project_root(&tree, id).as_deref() == Some(project.as_str())
            })
            .collect();
        queued.sort_by(|(a_id, a), (b_id, b)| {
            let rank = |item: &DecodedItem| (item.queue_order_key.as_deref().is_some_and(valid_order_key)).then(|| item.queue_order_key.clone());
            (rank(a).is_none(), rank(a), *a_id).cmp(&(rank(b).is_none(), rank(b), *b_id))
        });
        let siblings: Vec<(String, Option<String>)> = queued
            .iter()
            .map(|(id, other)| {
                let key = other.queue_order_key.clone().filter(|key| valid_order_key(key));
                ((*id).clone(), key)
            })
            .collect();
        let index = Self::placement_index(&siblings, placement)
            .map_err(|_| not_found("The placement anchor is not queued in this project"))?;
        let placed = place(&siblings, index, 1)?;
        let mut plan = Vec::new();
        for (id, key) in &placed.rekeys {
            plan.push(Planned::update(
                KIND_WORK_ITEMS,
                id,
                BTreeMap::from([("queueOrderKey".to_owned(), json!(key))]),
            ));
        }
        if item.queue_order_key.as_deref() == Some(placed.keys[0].as_str()) && plan.is_empty() {
            return Ok(());
        }
        let mut set = BTreeMap::from([("queueOrderKey".to_owned(), json!(placed.keys[0]))]);
        set.insert("updatedAt".to_owned(), json!(now_ms));
        plan.push(Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set));
        self.commit(plan, &[])
    }

    fn archive_set(
        actor: &WorkOutlineActor,
        now_ms: i64,
        cause: WorkItemArchiveCause,
    ) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("archivedAt".to_owned(), json!(now_ms)),
            ("archivedBy".to_owned(), actor_row_value(actor)),
            (
                "archiveCause".to_owned(),
                serde_json::to_value(cause).unwrap_or(Value::Null),
            ),
            ("updatedAt".to_owned(), json!(now_ms)),
        ])
    }

    /// `archiveWorkItem` with a descendant policy: archive descendants (cause
    /// `cascade`; already archived ones keep their own state) or move the
    /// direct children, in order, to the end of a destination parent in the
    /// same Space. One batch.
    pub fn archive_work_item(
        &mut self,
        p: &ArchiveWorkItemParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        let space_id = item.space_id.clone();
        self.require_space(&space_id)?;
        if item.archived() && item.archive_cause == Some(WorkItemArchiveCause::SelfArchived) {
            return Ok(()); // already archived by the user
        }
        let tree = self.outline_tree(&space_id);
        let mut plan = Vec::new();
        let mut extra: Vec<(&str, String)> = Vec::new();
        match &p.descendant_archive_policy {
            DescendantArchivePolicy::ArchiveDescendants => {
                for id in tree.descendants(&p.work_item_id) {
                    if !tree.items[&id].archived() {
                        plan.push(Planned::update(
                            KIND_WORK_ITEMS,
                            &id,
                            Self::archive_set(actor, now_ms, WorkItemArchiveCause::Cascade),
                        ));
                    }
                }
            }
            DescendantArchivePolicy::MoveDescendants {
                destination_parent_work_item_id,
            } => {
                let dest = destination_parent_work_item_id.as_deref();
                let children: Vec<String> = tree.children_of(Some(&p.work_item_id)).to_vec();
                if !children.is_empty() {
                    if dest == Some(p.work_item_id.as_str()) {
                        return Err(invalid(
                            "Descendants cannot move under the item being archived",
                        ));
                    }
                    self.destination(&space_id, dest)?;
                    let mut links = self.raw_links();
                    if let Some(dest) = dest {
                        let chain =
                            Self::raw_chain_with_repairs(&mut links, &space_id, dest, &mut plan);
                        if chain.contains(&p.work_item_id) {
                            return Err(err(
                                WorkOutlineErrorCode::Cycle,
                                "Descendants cannot move under a descendant of the archived item",
                            ));
                        }
                        extra.push((KIND_WORK_ITEMS, dest.to_owned()));
                    }
                    let exclude: BTreeSet<&str> = children.iter().map(String::as_str).collect();
                    let siblings = Self::siblings(&tree, dest, &exclude);
                    if siblings.len() + children.len() > limits::MAX_CHILDREN_PER_PARENT {
                        return Err(err(
                            WorkOutlineErrorCode::LimitExceeded,
                            format!(
                                "A work item can hold at most {} children",
                                limits::MAX_CHILDREN_PER_PARENT
                            ),
                        ));
                    }
                    let placed = place(&siblings, siblings.len(), children.len())?;
                    Self::plan_rekeys(&links, &placed.rekeys, &mut plan);
                    for (child, key) in children.iter().zip(&placed.keys) {
                        let mut set = placement_set(dest, key);
                        set.insert("updatedAt".to_owned(), json!(now_ms));
                        plan.push(Planned::update(KIND_WORK_ITEMS, child, set));
                    }
                }
            }
        }
        plan.push(Planned::update(
            KIND_WORK_ITEMS,
            &p.work_item_id,
            Self::archive_set(actor, now_ms, WorkItemArchiveCause::SelfArchived),
        ));
        let extra: Vec<(&str, &str)> = extra.iter().map(|(k, id)| (*k, id.as_str())).collect();
        self.commit(plan, &extra)
    }

    /// `restoreWorkItem`: clear group A on the item and on every descendant
    /// that a cascade archived (stopping at descendants the user archived
    /// themselves, whose subtrees stay as they are).
    pub fn restore_work_item(&mut self, p: &RestoreWorkItemParams, now_ms: i64) -> Outcome<()> {
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        if !item.archived() {
            return Ok(());
        }
        let tree = self.outline_tree(&item.space_id);
        let restore_set = || {
            BTreeMap::from([
                ("archivedAt".to_owned(), Value::Null),
                ("archivedBy".to_owned(), Value::Null),
                ("archiveCause".to_owned(), Value::Null),
                ("updatedAt".to_owned(), json!(now_ms)),
            ])
        };
        let mut plan = vec![Planned::update(
            KIND_WORK_ITEMS,
            &p.work_item_id,
            restore_set(),
        )];
        let mut stack: Vec<&str> = tree
            .children_of(Some(&p.work_item_id))
            .iter()
            .rev()
            .map(String::as_str)
            .collect();
        while let Some(id) = stack.pop() {
            let child = &tree.items[id];
            if child.archived() {
                if child.archive_cause != Some(WorkItemArchiveCause::Cascade) {
                    continue;
                }
                plan.push(Planned::update(KIND_WORK_ITEMS, id, restore_set()));
            }
            stack.extend(tree.children_of(Some(id)).iter().rev().map(String::as_str));
        }
        self.commit(plan, &[])
    }

    /// `assignChatToWorkItem`: one group S op on the assignment row keyed by
    /// the Chat id. Never writes the Chat, Space, or session rows (R8).
    pub fn assign_chat_to_work_item(
        &mut self,
        p: &AssignChatToWorkItemParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_id("Chat", &p.chat_id)?;
        check_id("work item", &p.work_item_id)?;
        let chat = self
            .chat(&p.chat_id)
            .ok()
            .flatten()
            .ok_or_else(|| not_found("Chat not found"))?;
        let Some(chat_space) = chat.space_id.filter(|s| !s.is_empty()) else {
            return Err(err(
                WorkOutlineErrorCode::Projectless,
                "Chats outside a project cannot be assigned to a work item",
            ));
        };
        let item = self.live_item(&p.work_item_id)?;
        if item.space_id != chat_space {
            return Err(err(
                WorkOutlineErrorCode::CrossSpace,
                "The Chat and the work item belong to different Spaces",
            ));
        }
        self.require_space(&chat_space)?;
        if item.archived() {
            return Err(err(
                WorkOutlineErrorCode::Archived,
                "The work item is archived",
            ));
        }
        let mut group_s = BTreeMap::from([
            ("workItemId".to_owned(), json!(p.work_item_id)),
            ("assignedBy".to_owned(), actor_row_value(actor)),
            ("assignedAt".to_owned(), json!(now_ms)),
            ("generation".to_owned(), json!(uuid::Uuid::new_v4().to_string())),
        ]);
        let plan = match self.overlay_row(KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &p.chat_id) {
            Some(row) => {
                let stored_space = row.fields.get("spaceId").and_then(Value::as_str);
                if stored_space.is_some_and(|s| s != chat_space) {
                    return Err(err(
                        WorkOutlineErrorCode::CrossSpace,
                        "The Chat's assignment row belongs to another Space",
                    ));
                }
                if row.fields.get("workItemId").and_then(Value::as_str)
                    == Some(p.work_item_id.as_str())
                {
                    return Ok(()); // already assigned there
                }
                Planned::update(KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &p.chat_id, group_s)
            }
            // First assignment (or a re-assignment after an orphan cleanup
            // tombstoned the row: an explicit user action, so the upsert may
            // revive it). `spaceId` is written exactly once, here.
            None => {
                group_s.insert("spaceId".to_owned(), json!(chat_space));
                group_s.insert("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION));
                Planned::upsert(KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &p.chat_id, group_s)
            }
        };
        self.commit(vec![plan], &[(KIND_WORK_ITEMS, p.work_item_id.as_str())])
    }

    /// `removeChatFromWorkItem`: an explicit disassociation (group S with a
    /// null `workItemId`), never a tombstone. Works for dangling assignments
    /// whose Chat is gone.
    pub fn remove_chat_from_work_item(
        &mut self,
        p: &RemoveChatFromWorkItemParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_id("Chat", &p.chat_id)?;
        let Some(row) = self.overlay_row(KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &p.chat_id) else {
            return Ok(());
        };
        if row
            .fields
            .get("workItemId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Ok(());
        }
        let set = BTreeMap::from([
            ("workItemId".to_owned(), Value::Null),
            ("assignedBy".to_owned(), actor_row_value(actor)),
            ("assignedAt".to_owned(), json!(now_ms)),
        ]);
        self.commit(
            vec![Planned::update(
                KIND_WORK_ITEM_CHAT_ASSIGNMENTS,
                &p.chat_id,
                set,
            )],
            &[],
        )
    }

    /// `createWorkItemExternalReference`: content-derived id, so duplicate
    /// adds converge to one row; re-adding after removal revives it with a
    /// newer upsert (registry audit 7.5). Never touches `chatPrLinks` or the
    /// Chat's linked PR/ticket fields.
    pub fn create_work_item_external_reference(
        &mut self,
        p: &CreateWorkItemExternalReferenceParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_id("work item", &p.work_item_id)?;
        check_text(
            "Provider",
            &p.provider,
            limits::MAX_REFERENCE_PROVIDER_CHARS,
            true,
        )?;
        check_text(
            "Reference type",
            &p.reference_type,
            limits::MAX_REFERENCE_TYPE_CHARS,
            true,
        )?;
        check_text(
            "External id",
            &p.external_id,
            limits::MAX_EXTERNAL_ID_CHARS,
            true,
        )?;
        check_text("URL", &p.url, limits::MAX_REFERENCE_URL_CHARS, true)?;
        if let Some(title) = &p.cached_title {
            check_text("Title", title, limits::MAX_REFERENCE_TITLE_CHARS, false)?;
        }
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        let id = external_reference_id(
            &p.work_item_id,
            &p.provider,
            &p.reference_type,
            &p.external_id,
        );
        if self.row_state(KIND_WORK_ITEM_EXTERNAL_REFERENCES, &id) == RowState::Live {
            return Ok(id);
        }
        let mut set = BTreeMap::from([
            ("spaceId".to_owned(), json!(item.space_id)),
            ("workItemId".to_owned(), json!(p.work_item_id)),
            ("provider".to_owned(), json!(p.provider)),
            ("refType".to_owned(), json!(p.reference_type)),
            ("externalId".to_owned(), json!(p.external_id)),
            ("url".to_owned(), json!(p.url)),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        if let Some(title) = &p.cached_title {
            set.insert("cachedTitle".into(), json!(title));
        }
        let mut plan = vec![Planned::upsert(
            KIND_WORK_ITEM_EXTERNAL_REFERENCES,
            &id,
            set,
        )];
        // Linking an issue to an item that already has the user's own
        // description keeps that description (Linear only takes the title).
        if actor.kind == WorkOutlineActorKind::User
            && linear::is_linear_issue(&p.provider, &p.reference_type)
            && item
                .description
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty())
            && let Some(fields) = linear::merge_modified_fields(
                &item.external_sync_modified_fields,
                &[mast_proto::linear::SYNC_FIELD_DESCRIPTION],
            )
        {
            plan.push(Planned::update(
                KIND_WORK_ITEMS,
                &p.work_item_id,
                BTreeMap::from([(linear::MODIFIED_FIELDS_FIELD.to_owned(), json!(fields))]),
            ));
        }
        self.commit(plan, &[(KIND_WORK_ITEMS, p.work_item_id.as_str())])?;
        Ok(id)
    }

    /// `removeWorkItemExternalReference`: tombstone (registry audit 7.5).
    pub fn remove_work_item_external_reference(
        &mut self,
        p: &RemoveWorkItemExternalReferenceParams,
    ) -> Outcome<()> {
        check_id("reference", &p.reference_id)?;
        if self.row_state(KIND_WORK_ITEM_EXTERNAL_REFERENCES, &p.reference_id) != RowState::Live {
            return Ok(());
        }
        let mut plan = vec![Planned::delete(
            KIND_WORK_ITEM_EXTERNAL_REFERENCES,
            &p.reference_id,
        )];
        // Removing an item's last Linear issue reference ends the sync, so
        // its modified-field marks go with it (same batch).
        if let Some(work_item_id) = self.clears_modified_fields_on_unlink(&p.reference_id) {
            plan.push(Planned::update(
                KIND_WORK_ITEMS,
                &work_item_id,
                BTreeMap::from([(linear::MODIFIED_FIELDS_FIELD.to_owned(), json!([]))]),
            ));
        }
        self.commit(plan, &[])
    }

    /// `upsertExternalRun`: identity is `(workItemId, runTag)` through a
    /// content-derived row id, so two callers registering the same run
    /// converge on one row and a replay is a no-op. A live row is updated with
    /// only the fields supplied (two callers updating different fields both
    /// survive); a new or revived row is written whole. The row always carries
    /// `spaceId`, which the Space cascade and the orphan sweep rely on.
    pub fn upsert_external_run(
        &mut self,
        p: &UpsertExternalRunParams,
        now_ms: i64,
    ) -> Outcome<String> {
        use mast_proto::external_runs::{DEFAULT_RUN_KIND, limits as run_limits};
        check_id("work item", &p.work_item_id)?;
        check_text("Run tag", &p.run_tag, run_limits::MAX_RUN_TAG_CHARS, true)?;
        let texts: [(&str, &Option<String>, usize); 7] = [
            ("Kind", &p.kind, run_limits::MAX_RUN_KIND_CHARS),
            ("Codespace name", &p.codespace_name, run_limits::MAX_RUN_NAME_CHARS),
            ("Display name", &p.display_name, run_limits::MAX_RUN_NAME_CHARS),
            ("Provider", &p.provider, run_limits::MAX_RUN_PROVIDER_CHARS),
            ("Session id", &p.session_id, run_limits::MAX_RUN_SESSION_ID_CHARS),
            ("Branch", &p.branch, run_limits::MAX_RUN_BRANCH_CHARS),
            ("Owner chat id", &p.owner_chat_id, run_limits::MAX_RUN_SESSION_ID_CHARS),
        ];
        for (what, value, max) in texts {
            if let Some(value) = value {
                check_text(what, value, max, true)?;
            }
        }
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        let id = external_run_id(&p.work_item_id, &p.run_tag);
        let existing = match self.row_state(KIND_EXTERNAL_RUNS, &id) {
            RowState::Live => self.overlay_row(KIND_EXTERNAL_RUNS, &id),
            _ => None,
        };
        let was_ended = existing
            .as_ref()
            .is_some_and(|row| row.fields.get("endedAt").is_some_and(Value::is_i64));
        if p.reopen && (p.expected_alive == Some(false) || p.outcome.is_some()) {
            return Err(invalid("reopen cannot be combined with ending the run"));
        }
        // Ending a run implies it is no longer expected to be alive; a reopen
        // implies it is again.
        let alive = match (p.expected_alive, p.outcome, p.reopen) {
            (Some(alive), _, _) => Some(alive),
            (None, Some(_), _) => Some(false),
            (None, None, true) => Some(true),
            (None, None, false) => None,
        };
        if was_ended && alive == Some(true) && !p.reopen {
            return Err(invalid(
                "The run has ended; pass reopen to expect it alive again",
            ));
        }
        let mut set: BTreeMap<String, Value> = BTreeMap::new();
        for (field, value) in [
            ("kind", &p.kind),
            ("codespaceName", &p.codespace_name),
            ("displayName", &p.display_name),
            ("provider", &p.provider),
            ("sessionId", &p.session_id),
            ("branch", &p.branch),
            ("ownerChatId", &p.owner_chat_id),
        ] {
            if let Some(value) = value {
                set.insert(field.to_owned(), json!(value));
            }
        }
        if let Some(alive) = alive {
            set.insert("expectedAlive".into(), json!(alive));
        }
        if let Some(outcome) = p.outcome {
            set.insert("outcome".into(), json!(outcome.as_str()));
        }
        if alive == Some(false) && !was_ended {
            set.insert("endedAt".into(), json!(now_ms));
        }
        if p.reopen {
            set.insert("endedAt".into(), Value::Null);
            if p.outcome.is_none() {
                set.insert("outcome".into(), Value::Null);
            }
        }
        set.insert("updatedAt".into(), json!(now_ms));
        let plan = if existing.is_some() {
            Planned::update(KIND_EXTERNAL_RUNS, &id, set)
        } else {
            set.entry("kind".into()).or_insert_with(|| json!(DEFAULT_RUN_KIND));
            set.entry("expectedAlive".into()).or_insert_with(|| json!(true));
            set.insert("spaceId".into(), json!(item.space_id));
            set.insert("workItemId".into(), json!(p.work_item_id));
            set.insert("runTag".into(), json!(p.run_tag));
            set.insert("createdAt".into(), json!(now_ms));
            set.insert("v".into(), json!(WORK_OUTLINE_ROW_VERSION));
            Planned::upsert(KIND_EXTERNAL_RUNS, &id, set)
        };
        self.commit(vec![plan], &[(KIND_WORK_ITEMS, p.work_item_id.as_str())])?;
        Ok(id)
    }

    /// `repairWorkOutline`: persist the derived repairs that are safe to
    /// persist — cycle victims become roots, items with invalid keys get
    /// fresh keys after their group's last valid key. Missing parents are NOT
    /// persisted (the parent may simply not have synced yet).
    pub fn repair_work_outline(&mut self, p: &RepairWorkOutlineParams) -> Outcome<()> {
        self.require_space(&p.space_id)?;
        let tree = self.outline_tree(&p.space_id);
        let links = self.raw_links();
        let victims: BTreeSet<String> = tree
            .repairs
            .iter()
            .filter_map(|r| match r {
                WorkOutlineRepair::CycleBroken { victim, .. } => Some(victim.clone()),
                _ => None,
            })
            .collect();
        let mut new_keys: BTreeMap<String, String> = BTreeMap::new();
        for siblings in tree.children.values() {
            let bad: Vec<&String> = siblings
                .iter()
                .filter(|id| tree.items[*id].valid_key().is_none())
                .collect();
            if bad.is_empty() {
                continue;
            }
            let last_valid = siblings
                .iter()
                .filter_map(|id| tree.items[id].valid_key())
                .next_back();
            if let Ok(keys) = order_keys_between(last_valid, None, bad.len()) {
                for (id, key) in bad.into_iter().zip(keys) {
                    new_keys.insert(id.clone(), key);
                }
            } else {
                // Tail keys would overflow: rebalance the whole group.
                let all = order_keys_between(None, None, siblings.len())
                    .map_err(|e| err(WorkOutlineErrorCode::LimitExceeded, e.to_string()))?;
                for (id, key) in siblings.iter().zip(all) {
                    new_keys.insert(id.clone(), key);
                }
            }
        }
        let mut plan = Vec::new();
        let touched: BTreeSet<&String> = victims.iter().chain(new_keys.keys()).collect();
        for id in touched {
            let parent = if victims.contains(id) {
                None
            } else {
                links.get(id).and_then(|l| l.parent.as_deref())
            };
            let key = new_keys
                .get(id)
                .cloned()
                .or_else(|| tree.items[id].order_key.clone());
            let mut set = BTreeMap::from([("parentWorkItemId".to_owned(), opt_value(parent))]);
            if let Some(key) = key {
                set.insert("orderKey".to_owned(), json!(key));
            }
            plan.push(Planned::update(KIND_WORK_ITEMS, id, set));
        }
        self.commit(plan, &[])
    }
}

#[cfg(test)]
mod tests;
