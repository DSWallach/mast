//! Work Outline wire contract: snapshot view types, operation requests and
//! replies, error codes, limits, and the operation-id derivation helper.
//!
//! Binding references: `docs/internal/plans/work-outline/m0-contract.md` (sections 2-4),
//! `m0-registry-persistence.md` (sections 7-9), `m0-idempotency-command-plane.md`
//! (section 3). The Work Outline is a *view* over additive registry rows;
//! these types are what `WatchWorkOutline` emits and what the mutation RPC
//! accepts. They are not the registry row schemas (the doc crate owns those).
//!
//! Wire conventions (house style, see `entities.rs`):
//! - field names are camelCase; enums are camelCase strings (or an internal
//!   tag, named in each type's docs);
//! - every non-identity field decodes when absent (`#[serde(default)]`), so a
//!   snapshot from an older or newer peer never fails to parse;
//! - enums that appear in snapshots are *lenient*: an unknown value decodes to
//!   a documented fallback instead of failing the frame. Request enums
//!   (placements, archive policies) are strict on purpose, a malformed
//!   request must be a `BadParams` error rather than a guess;
//! - timestamps are epoch milliseconds (`i64`), matching the registry rows;
//!   they are display-only, conflict resolution uses registry HLCs.
//!
//! Milestone scope: this is the Milestone 1 surface. Later milestones append
//! fields to [`WorkOutlineSnapshot`] and variants to [`WorkOutlineMutation`]
//! and [`WorkOutlineRepair`]; because everything is lenient, appending is
//! backward compatible. The planned additions are listed on
//! [`WorkOutlineSnapshot`].
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::work_outline_execution::{
    ChatExecutionBindingView, ConfigureExecutionParams, ExecutionConfigurationView, ExecutionScope,
    ExecutionSpace, ResolvedExecutionConfiguration, WorkItemExecutionException,
    resolve_execution_configuration,
};
use crate::work_outline_instructions::{
    ChatInstructionState, EffectiveInstructions, InstructionApplicationReason,
    InstructionRevisionComparison, InstructionRevisionView, InstructionScope, InstructionSource,
    InstructionTurnBoundary, WorkItemInstructionView, resolve_effective_instructions_in,
};
pub use crate::work_outline_order::MAX_ORDER_KEY_LEN;
use crate::work_outline_user_actions::{
    ApproveWorkItemInstructionProposalParams, CreateUserActionRequestParams,
    ProposeWorkItemInstructionParams, RejectWorkItemInstructionProposalParams,
    ResolveUserActionRequestParams, UpdateUserActionRequestParams, UserActionRequestView,
    WorkItemInstructionProposalView,
};

/// Hard limits enforced by typed mutators (doc crate) and the engine service,
/// and again by the edge as a backstop. Registry audit section 6.
pub mod limits {
    pub use super::MAX_ORDER_KEY_LEN;

    /// Work item title, in Unicode scalar values.
    pub const MAX_TITLE_CHARS: usize = 256;
    /// Work item description, in Unicode scalar values.
    pub const MAX_DESCRIPTION_CHARS: usize = 8_000;
    /// Children of one parent (or of the Space root). A rebalance of a full
    /// group fits in two registry batches.
    pub const MAX_CHILDREN_PER_PARENT: usize = 2_000;
    /// External reference field limits.
    pub const MAX_REFERENCE_URL_CHARS: usize = 2_048;
    pub const MAX_REFERENCE_TITLE_CHARS: usize = 256;
    pub const MAX_REFERENCE_PROVIDER_CHARS: usize = 64;
    pub const MAX_REFERENCE_TYPE_CHARS: usize = 64;
    pub const MAX_EXTERNAL_ID_CHARS: usize = 512;
    /// Operation ids are UUIDs; anything longer is rejected as `Invalid`.
    pub const MAX_OPERATION_ID_CHARS: usize = 64;
    /// Client-side budget for one serialized registry op, in UTF-16 code
    /// units (JS `JSON.stringify(op).length`). The edge rejects at 16,384 and
    /// a rejected batch wedges every later registry write, so an op over this
    /// budget must never enter the queue (registry audit section 6, rule R4).
    /// Serialized, not visible, length: JSON escaping can double text.
    pub const MAX_OP_UTF16_UNITS: usize = 15_000;

    // ── Milestone 2: instructions and revisions (contract 5.2) ──
    /// One instruction's text, in Unicode scalar values.
    pub const MAX_INSTRUCTION_TEXT_CHARS: usize = 6_000;
    /// The copied Chat excerpt of an instruction's source.
    pub const MAX_INSTRUCTION_EXCERPT_CHARS: usize = 1_500;
    /// Live (non-archived) instructions of one scope (a work item or the
    /// Space root).
    pub const MAX_INSTRUCTIONS_PER_SCOPE: usize = 50;
    /// Sum of entry text of one revision (effective instruction characters).
    pub const MAX_EFFECTIVE_INSTRUCTION_CHARS: usize = 9_000;
    /// Entries of one revision.
    pub const MAX_REVISION_ENTRIES: usize = 32;
    /// Serialized `instructionRevisions.body`, in UTF-16 code units: leaves
    /// room under [`MAX_OP_UTF16_UNITS`] for the row's other fields and clocks.
    pub const MAX_REVISION_BODY_UTF16_UNITS: usize = 14_000;
}

/// Environment kill switch: when set (any non-empty value other than `0`),
/// every mutation fails with [`WorkOutlineErrorCode::WritesDisabled`] while
/// reads keep working (contract section 3.6).
pub const DISABLE_WRITES_ENV: &str = "MAST_DISABLE_WORK_OUTLINE_WRITES";

/// Roles accepted by [`derive_id`] (contract section 4). Not an enum so a
/// later milestone can add a role without a wire change.
pub mod roles {
    pub const CHAT: &str = "chat";
    pub const MESSAGE: &str = "message";
    pub const COMMAND: &str = "command";
    pub const ASSIGNMENT: &str = "assignment";
    pub const REVISION: &str = "revision";
    pub const APPLICATION: &str = "application";
    pub const BINDING: &str = "binding";
    pub const REQUEST: &str = "request";
    pub const INSTRUCTION: &str = "instruction";
    pub const ITEM: &str = "item";
    /// Milestone 4: `workItemInstructionProposals` row ids.
    pub const PROPOSAL: &str = "proposal";
    /// Project templates: `workItemTemplates` row ids.
    pub const TEMPLATE: &str = "template";
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// `hex(sha256(operationId ‖ 0x00 ‖ role))[..32]`: a deterministic record id
/// derived from a client operation id. Every retry of one logical action
/// re-derives the same ids, so multi-step workflows converge without
/// duplicates (contract section 4). 32 hex characters fit the registry id
/// charset (`[A-Za-z0-9_.:@/-]{1,256}`).
pub fn derive_id(operation_id: &str, role: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(operation_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(role.as_bytes());
    hex(&hasher.finalize())[..32].to_owned()
}

/// Row id of a `workItemExternalReferences` row:
/// `hex(sha256(workItemId ‖ 0 ‖ provider ‖ 0 ‖ referenceType ‖ 0 ‖ externalId))`
/// (64 hex characters, registry audit section 7.5). Content-derived so a
/// duplicate add converges to one row; it is also the `referenceId` returned
/// by [`CreateWorkItemExternalReferenceResult`].
pub fn external_reference_id(
    work_item_id: &str,
    provider: &str,
    reference_type: &str,
    external_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    for (i, part) in [work_item_id, provider, reference_type, external_id]
        .into_iter()
        .enumerate()
    {
        if i > 0 {
            hasher.update([0u8]);
        }
        hasher.update(part.as_bytes());
    }
    hex(&hasher.finalize())
}

// --------------------------------------------------------------------------
// Shared small types
// --------------------------------------------------------------------------

/// Who performed a write. Provenance only; never an authorization input on
/// the client. On the registry row this is one JSON field (`k` is accepted as
/// an alias of `kind`).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineActor {
    #[serde(default, alias = "k")]
    pub kind: WorkOutlineActorKind,
    #[serde(default)]
    pub device_id: String,
    /// The originating Chat when `kind` is `agent` (or a user acting from a Chat).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, alias = "msgId", skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// Lenient: an unknown kind from a newer peer reads as `System`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkOutlineActorKind {
    User,
    Agent,
    #[default]
    #[serde(other)]
    System,
}

/// Stored work-item status. Lenient: unknown reads as `Pending` (the
/// materializer also emits [`WorkOutlineRepair::UnknownStatus`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkItemStatus {
    Active,
    Completed,
    /// Declared last because `#[serde(other)]` must sit on the last variant.
    #[default]
    #[serde(other)]
    Pending,
}

/// Status shown to the user: the stored status, overridden to
/// `UserActionRequired` while unresolved action requests exist.
/// Lenient: unknown reads as `Pending`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkItemEffectiveStatus {
    Active,
    UserActionRequired,
    Completed,
    /// Declared last because `#[serde(other)]` must sit on the last variant.
    #[default]
    #[serde(other)]
    Pending,
}

/// Why an item is archived, recorded so restore can undo exactly that:
/// `self` (the user archived this item) or `cascade` (an ancestor's
/// `archiveDescendants` policy). Lenient: unknown reads as `self`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkItemArchiveCause {
    Cascade,
    /// Declared last because `#[serde(other)]` must sit on the last variant.
    #[default]
    #[serde(rename = "self", other)]
    SelfArchived,
}

/// Where to put an item among its new siblings: a boundary or a neighbor,
/// never an integer index. Internally tagged by `type`:
/// `{"type":"first"}`, `{"type":"last"}`,
/// `{"type":"before","siblingWorkItemId":"…"}`,
/// `{"type":"after","siblingWorkItemId":"…"}`. Strict (request enum).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkOutlinePlacement {
    First,
    #[default]
    Last,
    #[serde(rename_all = "camelCase")]
    Before {
        sibling_work_item_id: String,
    },
    #[serde(rename_all = "camelCase")]
    After {
        sibling_work_item_id: String,
    },
}

/// What happens to descendants when an item is archived. Internally tagged by
/// `type`: `{"type":"archiveDescendants"}` or
/// `{"type":"moveDescendants","destinationParentWorkItemId":null}` (`null` =
/// the Space root). Strict (request enum).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DescendantArchivePolicy {
    ArchiveDescendants,
    #[serde(rename_all = "camelCase")]
    MoveDescendants {
        #[serde(default)]
        destination_parent_work_item_id: Option<String>,
    },
}

/// A tri-state field in a patch: absent (leave alone), `null` (clear), or a
/// value (set). Use with
/// `#[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FieldPatch<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> FieldPatch<T> {
    pub fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }
}

impl<T: Serialize> Serialize for FieldPatch<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unchanged | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FieldPatch<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(deserializer)? {
            None => Self::Clear,
            Some(value) => Self::Set(value),
        })
    }
}

// --------------------------------------------------------------------------
// Snapshot
// --------------------------------------------------------------------------

/// Subtree rollup for one work item. The three status counts and
/// `user_action_required_count` cover the item and all of its descendants
/// (the item itself included); which descendants are counted (for example
/// whether archived items are) is fixed by the materializer and documented
/// there. The status counts use the STORED status, so an item that is
/// `userActionRequired` also counts under its base status
/// (`user_action_required_count` overlaps them). `unresolved_user_action_count`
/// is the item's own unresolved (open, non-deduped) requests,
/// `subtree_unresolved_user_action_count` the same summed over the item and
/// its counted descendants (Milestone 4), and `associated_chat_count` its own
/// associated Chats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkItemRollup {
    #[serde(default)]
    pub pending_count: u32,
    #[serde(default)]
    pub active_count: u32,
    #[serde(default)]
    pub completed_count: u32,
    #[serde(default)]
    pub user_action_required_count: u32,
    #[serde(default)]
    pub unresolved_user_action_count: u32,
    #[serde(default)]
    pub associated_chat_count: u32,
    #[serde(default)]
    pub subtree_unresolved_user_action_count: u32,
}

fn default_true() -> bool {
    true
}

/// Optional documentation policy on an autonomous task. Absence remains
/// distinct from an explicit exemption.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DocRequirementSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<DocUpdatePolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DocUpdatePolicy {
    Required {
        #[serde(default)]
        owned_doc_paths: Vec<String>,
        #[serde(default)]
        shared_doc_deltas: Vec<String>,
        #[serde(default)]
        changelog_required: bool,
    },
    Exempt { reason: String },
}

/// Token bounds for the launch packet and individual context pulls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextBudget {
    pub launch_tokens: Option<u64>,
    pub pull_tokens: Option<u64>,
}

/// Limits delegated to a task or subtree. An absent limit is unspecified.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ItemBudget {
    pub max_tokens: Option<u64>,
    pub max_turns: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkItemTaskSpec {
    pub goal: String,
    pub req_ids: Vec<String>,
    pub contract_refs: Vec<String>,
    pub task_class: crate::TaskClass,
    pub owned_paths: Vec<String>,
    pub read_only_paths: Vec<String>,
    pub touches_hot_paths: bool,
    pub doc_requirements: DocRequirementSpec,
    pub acceptance_commands: Vec<String>,
    pub required_report: bool,
    /// Set to false to keep Claude's default built-in tools on this item's autonomous runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_restrict_tools: Option<bool>,
    /// Additional Claude built-ins for this item's autonomous runs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_tools: Vec<String>,
    /// When unspecified, the engine applies the autonomous-worker policy.
    pub approval_timeout_secs: Option<u64>,
    pub context_budget: ContextBudget,
    pub item_budget: ItemBudget,
    pub experiment_pinned: bool,
}

/// One materialized work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkItemView {
    pub id: String,
    pub space_id: String,
    /// The *effective* (repaired) parent; `None` = a Space-level root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_work_item_id: Option<String>,
    /// The parent as stored on the row, before repair. Differs from
    /// `parent_work_item_id` exactly when a repair applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_parent_work_item_id: Option<String>,
    /// Stored order key (possibly invalid, see `WorkOutlineRepair::BadOrderKey`).
    #[serde(default)]
    pub order_key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Unix timestamp in milliseconds at which the waiting period ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_reason: Option<String>,
    #[serde(default)]
    pub status: WorkItemStatus,
    #[serde(default)]
    pub effective_status: WorkItemEffectiveStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_by: Option<WorkOutlineActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_cause: Option<WorkItemArchiveCause>,
    /// Missing on the row reads as `true`.
    #[serde(default = "default_true")]
    pub inherit_parent_instructions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    /// Effective children in `(orderKey, id)` order (invalid keys last).
    #[serde(default)]
    pub child_ids: Vec<String>,
    /// Distance from the Space root; a root item has depth 0.
    #[serde(default)]
    pub depth: u32,
    /// Chats assigned to this item, sorted by Chat id: assignments in state
    /// `associated`, plus `danglingChat` ones (the Chat row is gone but the
    /// assignment is kept so the UI can render a "missing chat" row).
    #[serde(default)]
    pub chat_ids: Vec<String>,
    /// External references of this item, sorted by reference id.
    #[serde(default)]
    pub external_reference_ids: Vec<String>,
    #[serde(default)]
    pub rollup: WorkItemRollup,
    /// Linear integration: fields of an issue-linked item the user edited
    /// (`"title"`, `"description"`), which Linear sync no longer updates.
    /// Sorted, deduplicated; cleared when the item's last Linear issue
    /// reference is removed. Empty (omitted) for every other item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_sync_modified_fields: Vec<String>,
    /// PR review sync: what the sync last synced on this item
    /// (`workItems.externalSyncState`, written only by the system actor).
    /// `None` (omitted) for every item the sync does not manage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_sync_state: Option<crate::pr_review_sync::WorkItemExternalSyncState>,
    /// Project templates: the item is a project (`workItems.isProject`). The
    /// nearest project at or above a Chat's item is its agent "project scope".
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_project: bool,
    /// Explicit project coordination. An absent value uses Manager history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordination: Option<ProjectCoordination>,
    /// Project templates: the container where workers created by Chats on this
    /// project go (`workItems.workerDestinationId`), e.g. its "Tickets" child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_destination_id: Option<String>,
    /// Per-role model, effort and context window set on this item; they apply
    /// to its descendants too (`workItems.modelDefault:<role>`).
    #[serde(default, skip_serializing_if = "crate::RoleModelDefaults::is_empty")]
    pub model_defaults: crate::RoleModelDefaults,
    /// Project work queue: the item's sort key in its project's queue
    /// (`workItems.queueOrderKey`). Set = queued. The queue is the project's
    /// queued items ordered by `(queueOrderKey, id)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_order_key: Option<String>,
    /// Who set the item completed, recorded when the status is written
    /// (`workItems.completedBy`). Absent for items completed before it was
    /// recorded, so those never count as landed on a person's say-so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_by: Option<WorkOutlineActor>,
    /// Project work queue: items of the same project that must meet their
    /// completion before this one is offered (`workItems.queuePrerequisites`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue_prerequisites: Vec<String>,
    /// Project work queue: what counts as this item being complete for the
    /// items that wait on it (`workItems.queueCompletion`).
    #[serde(default, skip_serializing_if = "QueueCompletion::is_default")]
    pub queue_completion: QueueCompletion,
    /// Project work queue: the user paused Manager auto-start for this
    /// project (`workItems.queuePaused`). Absent = auto-start is on.
    #[serde(default, skip_serializing_if = "is_false")]
    pub queue_paused: bool,
    /// Who set the current pause and why. Absent for a pause set before
    /// provenance was recorded, which reads as the user's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_pause: Option<QueuePauseNote>,
    /// Project templates: the template this project was created from or last
    /// reviewed against (`workItems.templateId`); it may be dangling (deleted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    /// Project templates: the revision of `template_id` last applied or
    /// reviewed (`workItems.templateRevision`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_revision: Option<u32>,
    /// Container templates: the rules this item's DIRECT children follow
    /// (`workItems.containerTemplate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_template: Option<crate::work_outline_container_templates::ContainerTemplate>,
    /// Container templates: the rule node this item follows
    /// (`workItems.templateNodeId`); `None` = doesn't follow a template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_node_id: Option<String>,
    /// Directives: changes citing the user raise no review card for this
    /// project (`workItems.directiveAutoAccept`). They stay in force and
    /// confirm by the clock; no approval is ever written for them.
    #[serde(default, skip_serializing_if = "is_false")]
    pub directive_auto_accept: bool,
}

/// The standing role a project is configured to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ProjectCoordination {
    #[default]
    Off,
    Manager { delegate: bool },
    Coordinator,
}

impl ProjectCoordination {
    pub fn infer(manager: Option<&crate::StandingRole>) -> Self {
        if manager.is_some_and(|role| !role.chain.is_empty()) {
            Self::Manager { delegate: false }
        } else {
            Self::Off
        }
    }
}

impl WorkItemView {
    pub fn effective_coordination(&self, snapshot: &WorkOutlineSnapshot) -> ProjectCoordination {
        if !self.is_project {
            return ProjectCoordination::Off;
        }
        self.coordination.unwrap_or_else(|| {
            ProjectCoordination::infer(snapshot.standing_role(crate::StandingRoleKind::Manager, &self.id))
        })
    }
    /// Whether Linear sync may still update `field`
    /// ([`crate::linear::SYNC_FIELD_TITLE`] / `SYNC_FIELD_DESCRIPTION`).
    pub fn follows_external_sync(&self, field: &str) -> bool {
        !self
            .external_sync_modified_fields
            .iter()
            .any(|f| f == field)
    }
}

/// Per-Space Work Outline settings (registry kind `workOutlineSpaceSettings`,
/// row id = Space id, LWW fields). A Space without a row has the defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineSpaceSettings {
    /// Start new workers on an isolated worktree (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker_worktrees: bool,
    /// Keep the user's own `mast mcp` MCP servers (registered in their CLI
    /// config) in chats Mast starts (default off: the chat's own `mast-agent`
    /// server covers them).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_mast_mcp_in_chats: bool,
    /// Action to take when a linked pull request merges (default off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_pr_completion: Option<MergedPrCompletion>,
    /// When the current completion mode was enabled, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_pr_completion_since: Option<i64>,
    /// Archive eligible worker chats after this many days; absent disables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_workers_after_days: Option<u32>,
    /// Resolve handoff requests when their pull request merges (default on).
    #[serde(
        default = "default_resolve_merged_handoffs",
        skip_serializing_if = "is_true"
    )]
    pub resolve_merged_handoffs: bool,
    /// Context window in tokens for workers started without one (Codex
    /// only); `None` leaves the model's own window.
    #[serde(
        default = "default_worker_context_window",
        skip_serializing_if = "is_default_worker_context_window"
    )]
    pub worker_context_window: Option<u64>,
    /// Model a Manager starts on when its launch names none; absent uses
    /// the built-in ([`crate::DEFAULT_CLAUDE_MODEL`]). Claude Code only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager_default_model: Option<String>,
    /// Model a worker starts on when its launch names none; absent uses
    /// the built-in ([`crate::DEFAULT_WORKER_CLAUDE_MODEL`]). Claude Code only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_default_model: Option<String>,
    /// Per-role model, effort and context window at the Space level
    /// (`modelDefault:<role>` fields of the settings row). The manager and
    /// worker model and the worker window live in the legacy fields above
    /// when a Claude Code model or a window size can express them.
    #[serde(default, skip_serializing_if = "crate::RoleModelDefaults::is_empty")]
    pub role_model_defaults: crate::RoleModelDefaults,
    /// Tool calls in one worker turn between checkpoint nudges; `0` = off.
    #[serde(
        default = "default_worker_call_nudge",
        skip_serializing_if = "is_default_worker_call_nudge"
    )]
    pub worker_call_nudge: u32,
    /// Context tokens at which a coordinating chat (Manager, Lead or any chat
    /// with live workers) hands off, whichever comes first with the 80%/92%
    /// rule; `0` leaves only the percentage rule.
    #[serde(
        default = "default_coordinator_handoff_tokens",
        skip_serializing_if = "is_default_coordinator_handoff_tokens"
    )]
    pub coordinator_handoff_tokens: u64,
    /// Linear integration is on for this Space (default off).
    #[serde(default)]
    pub linear_enabled: bool,
    /// Linear account for this Space; absent selects Default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear_account_id: Option<String>,
    /// PR review sync: the work item that receives one child per PR that
    /// requests the user's review (`None` = the sync is off for this Space).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_review_sync_work_item_id: Option<String>,
    /// Linked Linear item: the work item that receives one child per Linear
    /// ticket assigned to the user that is not started and not in a project
    /// (`None` = off for this Space).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear_assigned_work_item_id: Option<String>,
    /// Editable prompt templates for PR launches; absent on an unmigrated Space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_review_prompts: Option<PrReviewPrompts>,
    /// Agent and model defaults for code review launches. Its own row field
    /// (`prReviewLaunch`), so a client that rewrites the prompts never drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_review_launch: Option<PrReviewLaunchDefaults>,
    /// Command approval rules. Missing settings never enable approvals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approval_rules: Vec<ApprovalRule>,
    /// External run poller: capacity cap, stale days and probe conventions.
    #[serde(default, skip_serializing_if = "is_default_external_runs")]
    pub external_runs: crate::external_run_state::ExternalRunSettings,
    /// The Space's directive lifetime in milliseconds (T15,
    /// `directiveLifetimeMs`); absent inherits the global setting. 1 hour
    /// to 90 days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_lifetime_ms: Option<i64>,
}

fn is_default_external_runs(value: &crate::external_run_state::ExternalRunSettings) -> bool {
    *value == crate::external_run_state::ExternalRunSettings::default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MergedPrCompletion {
    Ask,
    Automatic,
}

/// `createdBy` of the suggested rules Mast ships.
pub const BUILT_IN_RULE_PROVENANCE: &str = "built-in";

/// A user-configured command approval rule. Evaluation must fail closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ApprovalRuleWire", into = "ApprovalRuleWire")]
pub struct ApprovalRule {
    pub id: String,
    pub label: String,
    pub created_by: String,
    pub harness: ApprovalRuleHarness,
    pub enabled: bool,
    pub argv_prefix: Vec<String>,
    pub command_regex: Option<String>,
    pub cwd_scope: Option<String>,
    /// Require all three agent configuration directories to be under the system temporary directory.
    pub require_isolated_home: bool,
    pub constraints: Option<ApprovalRuleConstraints>,
    pub hit_count: u64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalRuleConstraints {
    /// The complete set of assignments. An explicit empty list matches no assignments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_executable: Option<RepositoryApprovalExecutable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryApprovalExecutable {
    pub path: String,
    /// Set by the Space's host device when the user saves this executable;
    /// only that device fingerprints, so a rule saved on another device is
    /// rejected with a message naming the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApprovalRulePolicy {
    harness: ApprovalRuleHarness,
    enabled: bool,
    argv_prefix: Vec<String>,
    command_regex: Option<String>,
    cwd_scope: Option<String>,
    require_isolated_home: bool,
    constraints: ApprovalRuleConstraints,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalRuleWire {
    id: String,
    label: String,
    created_by: String,
    harness: ApprovalRuleHarness,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    argv_prefix: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command_regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd_scope: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    require_isolated_home: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command_policy: Option<ApprovalRulePolicy>,
    #[serde(default)]
    hit_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_used_at: Option<i64>,
}

impl From<ApprovalRule> for ApprovalRuleWire {
    fn from(rule: ApprovalRule) -> Self {
        let mut wire = Self {
            id: rule.id,
            label: rule.label,
            created_by: rule.created_by,
            harness: rule.harness,
            enabled: rule.enabled,
            argv_prefix: rule.argv_prefix,
            command_regex: rule.command_regex,
            cwd_scope: rule.cwd_scope,
            require_isolated_home: rule.require_isolated_home,
            command_policy: None,
            hit_count: rule.hit_count,
            last_used_at: rule.last_used_at,
        };
        if let Some(constraints) = rule.constraints {
            // An older engine ignores commandPolicy, sees no selector, and
            // cannot match or resave this rule. Keep policy changes atomic.
            wire.command_policy = Some(ApprovalRulePolicy {
                harness: wire.harness,
                enabled: std::mem::take(&mut wire.enabled),
                argv_prefix: std::mem::take(&mut wire.argv_prefix),
                command_regex: wire.command_regex.take(),
                cwd_scope: wire.cwd_scope.take(),
                require_isolated_home: std::mem::take(&mut wire.require_isolated_home),
                constraints,
            });
            wire.harness = ApprovalRuleHarness::Any;
        }
        wire
    }
}

impl TryFrom<ApprovalRuleWire> for ApprovalRule {
    type Error = &'static str;

    fn try_from(wire: ApprovalRuleWire) -> Result<Self, Self::Error> {
        let mut rule = Self {
            id: wire.id,
            label: wire.label,
            created_by: wire.created_by,
            harness: wire.harness,
            enabled: wire.enabled,
            argv_prefix: wire.argv_prefix,
            command_regex: wire.command_regex,
            cwd_scope: wire.cwd_scope,
            require_isolated_home: wire.require_isolated_home,
            constraints: None,
            hit_count: wire.hit_count,
            last_used_at: wire.last_used_at,
        };
        if let Some(policy) = wire.command_policy {
            // A concurrent merge can pair a legacy enabled toggle with a
            // configured policy. Keep the rule visible but disabled so the
            // user can review and save it again.
            let legacy_conflict = rule.enabled || !rule.argv_prefix.is_empty() || rule.command_regex.is_some()
                || rule.cwd_scope.is_some() || rule.require_isolated_home
                || rule.harness != ApprovalRuleHarness::Any;
            rule.harness = policy.harness;
            rule.enabled = policy.enabled && !legacy_conflict;
            rule.argv_prefix = policy.argv_prefix;
            rule.command_regex = policy.command_regex;
            rule.cwd_scope = policy.cwd_scope;
            rule.require_isolated_home = policy.require_isolated_home;
            rule.constraints = Some(policy.constraints);
        }
        Ok(rule)
    }
}

impl ApprovalRule {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.label.trim().is_empty() || self.created_by.trim().is_empty()
            || self.cwd_scope.as_deref().is_some_and(|scope| !std::path::Path::new(scope).is_absolute())
        {
            return Err("Provide a rule label and use an absolute working directory scope");
        }
        let script = self.constraints.as_ref().and_then(|policy| policy.repository_executable.as_ref());
        if let Some(script) = script {
            if !repository_executable_path(&script.path) || self.cwd_scope.is_none()
                || self.command_regex.as_deref().is_none_or(|regex| !regex.starts_with('^') || !regex.ends_with('$') || has_top_level_alternation(regex))
                || (!self.argv_prefix.is_empty() && self.argv_prefix[0] != script.path)
                || script.sha256.as_deref().is_some_and(|digest| {
                    digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
            {
                return Err("A repository executable needs a repository-relative path, absolute checkout scope, and command regex");
            }
        } else if self.argv_prefix.is_empty() && self.command_regex.as_deref().is_none_or(str::is_empty) {
            return Err("Provide a command prefix or command regex");
        }
        if let Some(assignments) = self.constraints.as_ref().and_then(|policy| policy.environment.as_ref()) {
            let mut names = std::collections::HashSet::new();
            for assignment in assignments {
                let Some((name, value)) = assignment.split_once('=') else {
                    return Err("Enter environment assignments as NAME=value");
                };
                if !name.bytes().next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                    || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    || !names.insert(name) || value.chars().any(char::is_control)
                {
                    return Err("Use unique environment names and printable values");
                }
            }
        }
        Ok(())
    }
}

/// A top-level `|` lets one branch escape the `^` and `$` anchors, as in
/// `^a|.*$`, so script regexes may not contain one outside a group or class.
pub fn has_top_level_alternation(regex: &str) -> bool {
    let (mut depth, mut in_class, mut escaped) = (0usize, false, false);
    for ch in regex.chars() {
        if escaped { escaped = false; continue; }
        match ch {
            '\\' => escaped = true,
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => depth += 1,
            ')' if !in_class => depth = depth.saturating_sub(1),
            '|' if !in_class && depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// Only explicit relative paths, composed of ordinary names, are executable.
pub fn repository_executable_path(path: &str) -> bool {
    path.contains('/') && path.split('/').all(|part| {
        !part.is_empty() && !part.starts_with('.')
            && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalRuleHarness {
    Codex,
    ClaudeCode,
    Any,
}

/// Neutral, disabled suggestions. The user must explicitly enable one.
pub fn suggested_approval_rules(space_id: &str) -> Vec<ApprovalRule> {
    [
        (
            "rust-tests",
            "Rust tests with isolated HOME",
            r"^cargo (test|nextest)( |$)",
            true,
        ),
        (
            "ui-preview",
            "UI preview and snapshots",
            r"^(scripts/ui-preview\.sh|cargo test .*--features snapshot .*offscreen_snapshot)( |$)",
            false,
        ),
        (
            "process-inspection",
            "Process inspection",
            r"^(ps|pgrep)( |$)",
            false,
        ),
    ]
    .into_iter()
    .map(|(key, label, pattern, isolated)| ApprovalRule {
        id: crate::derive_id(space_id, key),
        label: label.into(),
        created_by: BUILT_IN_RULE_PROVENANCE.into(),
        harness: ApprovalRuleHarness::Any,
        enabled: false,
        argv_prefix: Vec::new(),
        command_regex: Some(pattern.into()),
        cwd_scope: None,
        require_isolated_home: isolated,
        constraints: None,
        hit_count: 0,
        last_used_at: None,
    })
    .collect()
}

/// The window workers get when a Space has not chosen one.
pub const DEFAULT_WORKER_CONTEXT_WINDOW: u64 = 200_000;

/// Fixed window sizes Mast offers for Codex. A model's own list keeps those
/// within its limit. The Space setting accepts these, Default (200K) and no cap.
pub const WORKER_CONTEXT_WINDOW_SIZES: [u64; 5] = [64_000, 128_000, 200_000, 272_000, 500_000];

fn default_worker_context_window() -> Option<u64> {
    Some(DEFAULT_WORKER_CONTEXT_WINDOW)
}
fn is_default_worker_context_window(value: &Option<u64>) -> bool {
    *value == default_worker_context_window()
}
/// Tool calls in one worker turn before the first checkpoint nudge, and the
/// spacing of later ones, when a Space has not chosen a count.
pub const DEFAULT_WORKER_CALL_NUDGE: u32 = 150;

/// Counts the Space setting offers besides Default and Off.
pub const WORKER_CALL_NUDGE_CHOICES: [u32; 3] = [100, 250, 400];

fn default_worker_call_nudge() -> u32 {
    DEFAULT_WORKER_CALL_NUDGE
}
fn is_default_worker_call_nudge(value: &u32) -> bool {
    *value == DEFAULT_WORKER_CALL_NUDGE
}
/// Context tokens at which a coordinating chat hands off when a Space has
/// not chosen a limit.
pub const DEFAULT_COORDINATOR_HANDOFF_TOKENS: u64 = 250_000;

fn default_coordinator_handoff_tokens() -> u64 {
    DEFAULT_COORDINATOR_HANDOFF_TOKENS
}
fn is_default_coordinator_handoff_tokens(value: &u64) -> bool {
    *value == DEFAULT_COORDINATOR_HANDOFF_TOKENS
}
fn default_resolve_merged_handoffs() -> bool {
    true
}
fn is_true(value: &bool) -> bool {
    *value
}

impl Default for WorkOutlineSpaceSettings {
    fn default() -> Self {
        Self {
            worker_worktrees: false,
            user_mast_mcp_in_chats: false,
            merged_pr_completion: None,
            merged_pr_completion_since: None,
            archive_workers_after_days: None,
            resolve_merged_handoffs: true,
            worker_context_window: default_worker_context_window(),
            manager_default_model: None,
            worker_default_model: None,
            role_model_defaults: Default::default(),
            worker_call_nudge: DEFAULT_WORKER_CALL_NUDGE,
            coordinator_handoff_tokens: DEFAULT_COORDINATOR_HANDOFF_TOKENS,
            linear_enabled: false,
            linear_account_id: None,
            pr_review_sync_work_item_id: None,
            linear_assigned_work_item_id: None,
            pr_review_prompts: None,
            pr_review_launch: None,
            approval_rules: Vec::new(),
            external_runs: Default::default(),
            directive_lifetime_ms: None,
        }
    }
}

/// Space-scoped PR launch templates. Placeholders: {url}, {branch}, {location}.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrReviewPrompts {
    pub review: String,
    pub self_review: String,
    pub fix_ci: String,
}

impl PrReviewPrompts {
    pub fn legacy() -> Self {
        Self {
            review: "/code-review {url} — someone else's PR; review it as a reviewer. Its branch `{branch}` is checked out at {location}; review the PR's commits against its base, not local changes. Publish the walkthrough with review_publish and keep your chat message to five lines. Don't post anything to GitHub unless I ask.".into(),
            self_review: "/code-review {url} — my own PR; review it as its author, before or while I wait for reviewers: look for bugs, missing tests, risky changes and unclear diffs. Its branch `{branch}` is checked out at {location}; review the PR's commits against its base, not local changes. Publish the walkthrough with review_publish and keep your chat message to five lines. Fix clear problems on the PR branch only if I ask, and don't post review comments or approve on GitHub.".into(),
            fix_ci: "/fix-ci {url} — my PR. Its branch `{branch}` is checked out at {location}; do all the work there.".into(),
        }
    }

    pub fn neutral() -> Self {
        let review = "Review {url} for bugs, risks, and missing tests. The branch `{branch}` is checked out at {location}. Review the PR against its base and publish the review with review_publish.".to_owned();
        Self { self_review: review.clone(), review, fix_ci: "Investigate and fix failing CI for {url}. The branch `{branch}` is checked out at {location}.".into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetPrReviewPromptsParams {
    pub space_id: String,
    pub prompts: PrReviewPrompts,
    pub operation_id: String,
}

/// Space-scoped defaults for code review launches (PR code reviews and
/// branch reviews; never fix-CI). Each field is optional: unset keeps the
/// launcher's own default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrReviewLaunchDefaults {
    /// Agent definition the review runs as, on harnesses that
    /// [run agent definitions](crate::HarnessId::runs_agent_definitions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Harness the models below belong to, and the one a review without an
    /// explicit pick starts on. Unset means Claude Code. Model ids are
    /// harness-specific, so they are never sent to another harness. A
    /// harness id this build does not know reads as unset.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_harness"
    )]
    pub harness: Option<crate::HarnessId>,
    /// Model of an ordinary (draft) review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_model: Option<String>,
    /// Model of a merge-gate review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_model: Option<String>,
}

fn lenient_harness<'de, D>(deserializer: D) -> Result<Option<crate::HarnessId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

impl PrReviewLaunchDefaults {
    /// Longest model id a Space default accepts.
    pub const MODEL_MAX_LEN: usize = 200;

    /// Trimmed, with blank fields unset.
    pub fn normalized(&self) -> Self {
        let clean = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        Self {
            agent: clean(&self.agent),
            harness: self.harness,
            draft_model: clean(&self.draft_model),
            gate_model: clean(&self.gate_model),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.agent.is_none()
            && self.harness.is_none()
            && self.draft_model.is_none()
            && self.gate_model.is_none()
    }

    /// The harness a review without an explicit pick starts on.
    pub fn harness_or_default(&self) -> crate::HarnessId {
        self.harness.unwrap_or(crate::HarnessId::ClaudeCode)
    }

    /// The model a review launch uses: the gate model for a merge-gate
    /// review, else the draft model.
    pub fn model_for(&self, merge_gate: bool) -> Option<&str> {
        if merge_gate {
            self.gate_model.as_deref()
        } else {
            self.draft_model.as_deref()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetPrReviewLaunchDefaultsParams {
    pub space_id: String,
    pub defaults: PrReviewLaunchDefaults,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetApprovalRuleParams {
    pub space_id: String,
    pub rule: ApprovalRule,
    pub operation_id: String,
    /// True only for an explicit save in the Space settings rule editor.
    #[serde(default)]
    pub edit_environment: bool,
}

/// How a Chat relates to the outline. Lenient: unknown reads as `unassociated`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkItemChatAssignmentState {
    /// Assigned to a live work item in this Space.
    Associated,
    /// The assignment survives but its Chat row is gone; kept inspectable.
    DanglingChat,
    /// The assignment names a work item that is missing or in another Space;
    /// the Chat is shown as unassociated.
    DanglingWorkItem,
    /// The assignment and the Chat disagree on Space; shown as unassociated.
    SpaceMismatch,
    /// No assignment, or explicitly disassociated (`workItemId` is null).
    /// Declared last because `#[serde(other)]` must sit on the last variant.
    #[default]
    #[serde(other)]
    Unassociated,
}

/// One Chat-to-work-item assignment (registry row keyed by Chat id).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkItemChatAssignmentView {
    pub chat_id: String,
    #[serde(default)]
    pub space_id: String,
    /// `None` = explicit disassociation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub assigned_at: i64,
    /// Opaque identity of this assignment. Missing on older registry rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default)]
    pub state: WorkItemChatAssignmentState,
}

/// One external reference (issue, PR, doc link) on a work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkItemExternalReferenceView {
    /// [`external_reference_id`].
    pub id: String,
    #[serde(default)]
    pub space_id: String,
    #[serde(default)]
    pub work_item_id: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub reference_type: String,
    #[serde(default)]
    pub external_id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub created_at: i64,
}

/// A derived repair the materializer applied (or that `repairWorkOutline`
/// persists). Registry audit section 8. Internally tagged by `type` (the tag
/// cannot be `kind`: `Malformed` carries a row kind). Lenient: an unknown
/// variant from a newer peer decodes to `Unknown`. Ordered so a snapshot's
/// repair list can be sorted deterministically.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkOutlineRepair {
    /// A row could not be decoded and was dropped.
    #[serde(rename_all = "camelCase")]
    Malformed {
        #[serde(default)]
        row_kind: String,
        #[serde(default)]
        id: String,
    },
    /// A row has no `spaceId` and was dropped.
    #[serde(rename_all = "camelCase")]
    MissingSpace {
        #[serde(default)]
        row_kind: String,
        #[serde(default)]
        id: String,
    },
    /// The raw parent is absent (missing, tombstoned, or not yet synced); the
    /// item is shown at the root.
    #[serde(rename_all = "camelCase")]
    ParentMissing {
        #[serde(default)]
        work_item_id: String,
        #[serde(default)]
        parent_work_item_id: String,
    },
    /// The raw parent lives in another Space; the item is shown at the root.
    #[serde(rename_all = "camelCase")]
    CrossSpaceParent {
        #[serde(default)]
        work_item_id: String,
        #[serde(default)]
        parent_work_item_id: String,
    },
    /// A parent cycle was cut at `victim` (greatest parent-field clock, then
    /// id); `members` is the whole cycle, sorted.
    #[serde(rename_all = "camelCase")]
    CycleBroken {
        #[serde(default)]
        victim: String,
        #[serde(default)]
        former_parent: String,
        #[serde(default)]
        members: Vec<String>,
    },
    /// Missing or invalid order key; the item sorts last, by id.
    #[serde(rename_all = "camelCase")]
    BadOrderKey {
        #[serde(default)]
        work_item_id: String,
    },
    /// Unknown stored status read as `pending`.
    #[serde(rename_all = "camelCase")]
    UnknownStatus {
        #[serde(default)]
        work_item_id: String,
    },
    /// Missing title shown as "Untitled".
    #[serde(rename_all = "camelCase")]
    MissingTitle {
        #[serde(default)]
        work_item_id: String,
    },
    /// The assignment and its Chat disagree on Space; shown unassociated.
    #[serde(rename_all = "camelCase")]
    AssignmentSpaceMismatch {
        #[serde(default)]
        chat_id: String,
    },
    /// The assignment's Chat row is gone.
    #[serde(rename_all = "camelCase")]
    DanglingChat {
        #[serde(default)]
        chat_id: String,
    },
    /// The assignment's work item is missing or in another Space.
    #[serde(rename_all = "camelCase")]
    DanglingWorkItem {
        #[serde(default)]
        chat_id: String,
        #[serde(default)]
        work_item_id: String,
    },
    /// An external reference whose work item is missing; dropped from the view.
    #[serde(rename_all = "camelCase")]
    OrphanReference {
        #[serde(default)]
        reference_id: String,
        #[serde(default)]
        work_item_id: String,
    },
    /// An instruction whose work item is missing or in another Space: listed,
    /// but excluded from effective instructions (Milestone 2).
    #[serde(rename_all = "camelCase")]
    OrphanInstruction {
        #[serde(default)]
        instruction_id: String,
        #[serde(default)]
        work_item_id: String,
    },
    /// A revision whose stored hash or envelope digest does not verify: flagged
    /// `corrupt` and never selected or delivered (Milestone 2).
    #[serde(rename_all = "camelCase")]
    CorruptRevision {
        #[serde(default)]
        revision_id: String,
    },
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

/// The composed, deterministic Work Outline of one Space (the item of the
/// `WatchWorkOutline` stream). Everything is sorted; two materializations of
/// the same inputs are `==`, so the stream can dedupe frames.
///
/// Milestone 2 added `instructions`, `chatInstructionStates`, and `revisions`
/// (effective instructions are computed on demand with
/// [`WorkOutlineSnapshot::effective_instructions`] or the
/// `resolveEffectiveInstructions` query). Milestone 3 added
/// `executionSpace`, `executionConfigurations`, `chatExecutionBindings`, and
/// `executionExceptions` (resolution on demand with
/// [`WorkOutlineSnapshot::resolve_execution`]). Milestone 4 added
/// `userActionRequests` and `instructionProposals` and populates the
/// request-dependent [`WorkItemRollup`] counts and `effectiveStatus`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineSnapshot {
    pub space_id: String,
    /// `false` when the Space row is not live (absent or tombstoned): the
    /// outline is suppressed and every list is empty.
    #[serde(default)]
    pub available: bool,
    /// Whether authoritative registry state has been received. `available ==
    /// false && synced == false` means "not heard yet", not "deleted".
    #[serde(default)]
    pub synced: bool,
    /// Per-stream monotone counter; lets the UI drop a stale frame that
    /// arrives after a mutation reply.
    #[serde(default)]
    pub revision: u64,
    /// Effective roots in `(orderKey, id)` order.
    #[serde(default)]
    pub root_work_item_ids: Vec<String>,
    /// Every item (archived included, nothing filtered) in depth-first
    /// pre-order of the repaired tree, roots first in root order.
    #[serde(default)]
    pub items: Vec<WorkItemView>,
    /// Every assignment row of this Space with its materialized state,
    /// sorted by Chat id.
    #[serde(default)]
    pub assignments: Vec<WorkItemChatAssignmentView>,
    /// Live Chats of this Space with no effective association (no assignment,
    /// an explicit disassociation, or a `danglingWorkItem` / `spaceMismatch`
    /// one), sorted. Chats themselves come from `WatchChats`; the snapshot
    /// only carries ids. Projectless Chats are never listed here (the "All
    /// spaces" Outline view adds them client-side).
    #[serde(default)]
    pub unassociated_chat_ids: Vec<String>,
    /// Scheduled runs of this Space that are not their task's latest run, or
    /// whose task is retired, sorted. They stay in each item's `chat_ids` so
    /// lookups find their item; lists and counts leave them out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_run_chat_ids: Vec<String>,
    /// Sorted by reference id.
    #[serde(default)]
    pub external_references: Vec<WorkItemExternalReferenceView>,
    /// Runs outside a local harness, sorted by run id. Runs of a missing
    /// item are left out. Older snapshots decode with none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_runs: Vec<crate::external_runs::ExternalRunView>,
    /// Items whose current worker assignment recorded a final handback (the
    /// work is reported done, whether or not the Chat has been archived
    /// since), sorted. A Chat reused for a later item does not carry the
    /// handback along. Older snapshots decode with none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handed_back_work_item_ids: Vec<String>,
    /// Sorted.
    #[serde(default)]
    pub repairs: Vec<WorkOutlineRepair>,
    /// Every instruction of this Space (Space-root and work-item scopes,
    /// archived ones included and flagged), sorted by
    /// `(workItemId (Space root first), orderKey, id)`.
    #[serde(default)]
    pub instructions: Vec<WorkItemInstructionView>,
    /// One state per assigned Chat of this Space that has a selection or an
    /// assigned item, sorted by Chat id.
    #[serde(default)]
    pub chat_instruction_states: Vec<ChatInstructionState>,
    /// Only the revisions referenced by Chat selections (and deliveries),
    /// sorted by id. Other revisions are fetched with `getInstructionRevision`.
    #[serde(default)]
    pub revisions: Vec<InstructionRevisionView>,
    /// The Space facts behind the implicit execution root (path and owning
    /// device); `None` when the Space is unavailable (Milestone 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_space: Option<ExecutionSpace>,
    /// Every `executionConfigurations` row of this Space (Space default and
    /// work-item rows), sorted by row id (Milestone 3).
    #[serde(default)]
    pub execution_configurations: Vec<ExecutionConfigurationView>,
    /// Captured bindings of this Space's Chats, sorted by Chat id, each with
    /// its exception flag (Milestone 3).
    #[serde(default)]
    pub chat_execution_bindings: Vec<ChatExecutionBindingView>,
    /// Per item: associated Chats whose captured binding differs from the
    /// item's current resolved configuration. Only items with at least one
    /// such Chat, sorted by item id (Milestone 3).
    #[serde(default)]
    pub execution_exceptions: Vec<WorkItemExecutionException>,
    /// Every open request of this Space (deduped duplicates included and
    /// flagged) plus the most recently resolved ones (at most
    /// `user_action_limits::MAX_RECENT_RESOLVED_REQUESTS`, by resolution
    /// time), sorted by `(createdAt, id)` (Milestone 4).
    #[serde(default)]
    pub user_action_requests: Vec<UserActionRequestView>,
    /// Every pending proposal of this Space plus the most recently reviewed
    /// ones (at most `user_action_limits::MAX_RECENT_REVIEWED_PROPOSALS`, by
    /// review time), sorted by `(createdAt, id)` (Milestone 4).
    #[serde(default)]
    pub instruction_proposals: Vec<WorkItemInstructionProposalView>,
    /// Per-Space settings (Linear integration); defaults when the Space has
    /// no settings row or is unavailable.
    #[serde(default)]
    pub space_settings: WorkOutlineSpaceSettings,
    /// Project templates of this Space (live rows), sorted by lowercase name
    /// then id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub templates: Vec<crate::work_outline_templates::WorkItemTemplateView>,
    /// Standing roles scoped to an item of this Space, sorted by role id.
    /// The Manager row of a project reads its chat and fallback model here.
    #[serde(
        default,
        deserialize_with = "crate::standing_role::deserialize_snapshot_roles",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub standing_roles: Vec<crate::StandingRole>,
    /// How many of the user's Mast-global instructions (D-85) apply, after
    /// the budget clamp. They join every launch, so an item with no Space or
    /// item instructions still has instructions when this is non-zero. Older
    /// snapshots decode with none.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub mast_global_entry_count: usize,
    /// Space Manager role id → the user chose to skip the bulk-change
    /// confirmation. Only `true` entries; an older peer sends none (off).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub skip_bulk_confirmation: std::collections::BTreeMap<String, bool>,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

impl WorkOutlineSnapshot {
    /// The standing role of `kind` scoped to `item_id`, if it has a record.
    pub fn standing_role(
        &self,
        kind: crate::StandingRoleKind,
        item_id: &str,
    ) -> Option<&crate::StandingRole> {
        self.standing_roles
            .iter()
            .find(|role| role.role == kind && role.scope_item_id == item_id)
    }

    /// Whether the role `role_id` skips the bulk-change confirmation.
    pub fn skips_bulk_confirmation(&self, role_id: &str) -> bool {
        self.skip_bulk_confirmation.get(role_id).copied().unwrap_or(false)
    }

    /// The role `chat_id` currently holds at `item_id`, if any.
    pub fn standing_role_kind_of_chat(
        &self,
        chat_id: &str,
        item_id: &str,
    ) -> Option<crate::StandingRoleKind> {
        self.standing_roles
            .iter()
            .find(|role| {
                role.scope_item_id == item_id && role.current_chat_id.as_deref() == Some(chat_id)
            })
            .map(|role| role.role)
    }

    /// A snapshot with no content for a Space that is not (yet) available.
    pub fn unavailable(space_id: impl Into<String>, synced: bool, revision: u64) -> Self {
        Self {
            space_id: space_id.into(),
            available: false,
            synced,
            revision,
            ..Self::default()
        }
    }

    /// The nearest project at or above `item_id` (the item itself counts).
    /// This is the agent "project scope" root; `None` when no ancestor is
    /// marked as a project.
    pub fn project_root(&self, item_id: &str) -> Option<&WorkItemView> {
        let mut cursor = self.item(item_id);
        let mut steps = 0usize;
        while let Some(item) = cursor {
            if item.is_project {
                return Some(item);
            }
            steps += 1;
            if steps > self.items.len() {
                return None;
            }
            cursor = item
                .parent_work_item_id
                .as_deref()
                .and_then(|parent| self.item(parent));
        }
        None
    }

    /// Whether `target` is `root` or one of its effective descendants.
    pub fn is_within(&self, root: &str, target: &str) -> bool {
        let mut cursor = Some(target);
        let mut steps = 0usize;
        while let Some(id) = cursor {
            if id == root {
                return true;
            }
            steps += 1;
            if steps > self.items.len() {
                return false;
            }
            cursor = self
                .item(id)
                .and_then(|item| item.parent_work_item_id.as_deref());
        }
        false
    }

    /// Where workers created by a Chat on `item_id` go when the agent names
    /// no parent: the nearest project's live worker destination, unless the
    /// Chat's own item is already the destination or inside it (a worker's
    /// sub-items stay under the worker).
    pub fn worker_destination_for(&self, item_id: &str) -> Option<&str> {
        let project = self.project_root(item_id)?;
        let destination = project.worker_destination_id.as_deref()?;
        let target = self.item(destination)?;
        if target.archived_at.is_some() || !self.is_within(&project.id, destination) {
            return None;
        }
        if self.is_within(destination, item_id) {
            return None;
        }
        Some(destination)
    }

    /// Equal in everything except the per-stream `revision` counter: the
    /// frame-dedupe comparison.
    pub fn same_content_as(&self, other: &Self) -> bool {
        self.space_id == other.space_id
            && self.available == other.available
            && self.synced == other.synced
            && self.root_work_item_ids == other.root_work_item_ids
            && self.items == other.items
            && self.assignments == other.assignments
            && self.unassociated_chat_ids == other.unassociated_chat_ids
            && self.hidden_run_chat_ids == other.hidden_run_chat_ids
            && self.external_references == other.external_references
            && self.external_runs == other.external_runs
            && self.handed_back_work_item_ids == other.handed_back_work_item_ids
            && self.repairs == other.repairs
            && self.instructions == other.instructions
            && self.chat_instruction_states == other.chat_instruction_states
            && self.revisions == other.revisions
            && self.execution_space == other.execution_space
            && self.execution_configurations == other.execution_configurations
            && self.chat_execution_bindings == other.chat_execution_bindings
            && self.execution_exceptions == other.execution_exceptions
            && self.user_action_requests == other.user_action_requests
            && self.instruction_proposals == other.instruction_proposals
            && self.space_settings == other.space_settings
            && self.templates == other.templates
            && self.standing_roles == other.standing_roles
            && self.mast_global_entry_count == other.mast_global_entry_count
            && self.skip_bulk_confirmation == other.skip_bulk_confirmation
    }

    /// The Linear issue reference of an item (provider `linear`, type
    /// `issue`), the earliest-created one when there are several.
    pub fn linear_issue_reference(
        &self,
        work_item_id: &str,
    ) -> Option<&WorkItemExternalReferenceView> {
        self.linear_reference(work_item_id, crate::linear::LINEAR_ISSUE_REFERENCE)
    }

    /// The Linear project reference of an item, if any.
    pub fn linear_project_reference(
        &self,
        work_item_id: &str,
    ) -> Option<&WorkItemExternalReferenceView> {
        self.linear_reference(work_item_id, crate::linear::LINEAR_PROJECT_REFERENCE)
    }

    fn linear_reference(
        &self,
        work_item_id: &str,
        reference_type: &str,
    ) -> Option<&WorkItemExternalReferenceView> {
        self.external_references
            .iter()
            .filter(|r| {
                r.work_item_id == work_item_id
                    && r.provider == crate::linear::LINEAR_PROVIDER
                    && r.reference_type == reference_type
            })
            .min_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)))
    }

    /// The nearest item on the path from `work_item_id` to its root (itself
    /// first) carrying a Linear reference of `reference_type`.
    pub fn nearest_linear_reference(
        &self,
        work_item_id: &str,
        reference_type: &str,
    ) -> Option<&WorkItemExternalReferenceView> {
        let mut cursor = Some(work_item_id.to_owned());
        let mut steps = 0;
        while let Some(id) = cursor {
            if let Some(reference) = self.linear_reference(&id, reference_type) {
                return Some(reference);
            }
            steps += 1;
            if steps > self.items.len() {
                return None;
            }
            cursor = self.item(&id).and_then(|i| i.parent_work_item_id.clone());
        }
        None
    }

    /// The GitHub pull request reference of an item (provider `github`,
    /// type `pullRequest`), the earliest-created one when there are several.
    pub fn github_pull_request_reference(
        &self,
        work_item_id: &str,
    ) -> Option<&WorkItemExternalReferenceView> {
        self.external_references
            .iter()
            .filter(|r| {
                r.work_item_id == work_item_id
                    && r.provider == crate::pr_review_sync::GITHUB_PROVIDER
                    && r.reference_type == crate::pr_review_sync::GITHUB_PULL_REQUEST_REFERENCE
            })
            .min_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)))
    }

    /// The Space's PR review sync destination, when set.
    pub fn pr_review_sync_destination(&self) -> Option<&str> {
        self.space_settings.pr_review_sync_work_item_id.as_deref()
    }

    /// The Space's linked Linear item (assigned, unstarted, project-less
    /// tickets), when set.
    pub fn linear_assigned_destination(&self) -> Option<&str> {
        self.space_settings.linear_assigned_work_item_id.as_deref()
    }

    pub fn item(&self, id: &str) -> Option<&WorkItemView> {
        self.items.iter().find(|item| item.id == id)
    }

    /// A superseded or retired scheduled run, which lists and counts skip.
    pub fn is_hidden_run(&self, chat_id: &str) -> bool {
        self.hidden_run_chat_ids
            .binary_search_by(|id| id.as_str().cmp(chat_id))
            .is_ok()
    }

    /// `item`'s chats as lists show them: without hidden scheduled runs.
    pub fn listed_chat_ids<'a>(&'a self, item: &'a WorkItemView) -> impl Iterator<Item = &'a String> {
        item.chat_ids.iter().filter(|id| !self.is_hidden_run(id))
    }

    /// Effective instructions of one item, resolved over this snapshot's
    /// repaired tree and instructions.
    pub fn effective_instructions(&self, work_item_id: &str) -> EffectiveInstructions {
        resolve_effective_instructions_in(work_item_id, &self.items, &self.instructions)
    }

    /// Whether a launch under `work_item_id` gets any instructions: Space or
    /// item entries, or the user's Mast-global ones.
    pub fn has_launch_instructions(&self, work_item_id: &str) -> bool {
        self.mast_global_entry_count > 0 || !self.effective_instructions(work_item_id).entries.is_empty()
    }

    /// [`Self::effective_instructions`] with the user's Mast-global
    /// instructions first (D-85).
    pub fn effective_instructions_with_global(
        &self,
        work_item_id: &str,
        mast_global: &[crate::user_config::UserInstruction],
    ) -> EffectiveInstructions {
        let by_id: std::collections::HashMap<&str, &WorkItemView> =
            self.items.iter().map(|item| (item.id.as_str(), item)).collect();
        crate::work_outline_instructions::resolve_effective_instructions_with_global(
            work_item_id,
            |id| by_id.get(id).copied(),
            &self.instructions,
            mast_global,
        )
    }

    /// [`Self::effective_instructions`] as the item's budget is judged: a
    /// project with a Manager record also carries the built-in Manager role,
    /// which its Manager's revisions include. For display and budget checks
    /// only; revisions and drift hashes stack the role themselves.
    pub fn budgeted_instructions(&self, work_item_id: &str) -> EffectiveInstructions {
        let effective = self.effective_instructions(work_item_id);
        match self.standing_role(crate::StandingRoleKind::Manager, work_item_id) {
            Some(role) => effective.with_manager_role(Some(role)),
            None => effective,
        }
    }

    pub fn chat_instruction_state(&self, chat_id: &str) -> Option<&ChatInstructionState> {
        self.chat_instruction_states
            .iter()
            .find(|state| state.chat_id == chat_id)
    }

    pub fn revision(&self, id: &str) -> Option<&InstructionRevisionView> {
        self.revisions.iter().find(|revision| revision.id == id)
    }

    /// The resolved execution configuration of a scope over this snapshot
    /// (whole-row: item, ancestors, Space default, implicit Space root).
    /// `None` when the Space is unavailable or the item is unknown.
    pub fn resolve_execution(
        &self,
        scope: &ExecutionScope,
    ) -> Option<ResolvedExecutionConfiguration> {
        let space = self.execution_space.as_ref()?;
        resolve_execution_configuration(scope, space, &self.items, &self.execution_configurations)
    }

    pub fn chat_execution_binding(&self, chat_id: &str) -> Option<&ChatExecutionBindingView> {
        self.chat_execution_bindings
            .iter()
            .find(|binding| binding.chat_id == chat_id)
    }

    pub fn user_action_request(&self, id: &str) -> Option<&UserActionRequestView> {
        self.user_action_requests
            .iter()
            .find(|request| request.id == id)
    }

    /// Unresolved (open, non-deduped) requests of one item.
    pub fn unresolved_user_action_requests<'a>(
        &'a self,
        work_item_id: &'a str,
    ) -> impl Iterator<Item = &'a UserActionRequestView> + 'a {
        self.user_action_requests
            .iter()
            .filter(move |request| request.work_item_id == work_item_id && request.is_unresolved())
    }

    pub fn instruction_proposal(&self, id: &str) -> Option<&WorkItemInstructionProposalView> {
        self.instruction_proposals
            .iter()
            .find(|proposal| proposal.id == id)
    }

    /// The exception Chats of one item (empty when none).
    pub fn execution_exception_chats(&self, work_item_id: &str) -> &[String] {
        self.execution_exceptions
            .iter()
            .find(|exception| exception.work_item_id == work_item_id)
            .map_or(&[], |exception| exception.chat_ids.as_slice())
    }
}

// --------------------------------------------------------------------------
// Requests and replies
// --------------------------------------------------------------------------
//
// Transport (idempotency audit section 3): `WatchWorkOutline` is a stream and
// every mutation is one `WorkOutlineMutate` call carrying a [`WorkOutlineMutation`]
// (tag `op`). Both are pure registry operations served by the local replica;
// neither is device-forwardable. Every mutation carries a client-generated
// `operationId` (UUID) and replays idempotently. The originating actor is
// derived by the engine, never sent by the client.

/// Params of `WatchWorkOutline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchWorkOutlineParams {
    pub space_id: String,
}

/// Params of `WorkOutlineHealth` for a user-facing Tracker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineHealthParams {
    pub space_id: String,
    pub work_item_id: String,
}

/// One chat a Tracker cleanup asks the engine to archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthArchiveChat {
    pub chat_id: String,
    /// The chat must still have been idle at least this long when it is
    /// archived, so activity after the user confirmed keeps it. Required, so
    /// no caller turns the check off by leaving it out.
    pub min_idle_seconds: i64,
}

/// Params of `WorkOutlineHealthArchive`: archive the listed chats of one
/// Tracker subtree. The engine re-checks every chat at archive time and
/// archives only the ones that are still safe. Reply:
/// [`WorkOutlineHealthArchiveReply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineHealthArchiveParams {
    pub space_id: String,
    pub work_item_id: String,
    pub chats: Vec<HealthArchiveChat>,
}

/// The `reason` of a requested chat that was archived before this request, so
/// a retry after a lost reply can count it as done.
pub const HEALTH_ALREADY_ARCHIVED: &str = "already archived";

/// What happened to one requested chat. `reason` says why it was kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthArchiveOutcome {
    pub chat_id: String,
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineHealthArchiveReply {
    pub results: Vec<HealthArchiveOutcome>,
}

/// `createWorkItem`. Reply: [`CreateWorkItemResult`]. The new item's id is
/// `derive_id(operationId, "item")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorkItemParams {
    pub space_id: String,
    /// `None` = a Space-level root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_work_item_id: Option<String>,
    #[serde(default)]
    pub placement: WorkOutlinePlacement,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<WorkItemStatus>,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorkItemResult {
    pub work_item_id: String,
}

/// The editable subset of a work item. `title`, `status`, and
/// `inheritParentInstructions` are "absent = unchanged"; `description` is
/// tri-state (absent = unchanged, `null` = clear, value = set). Unknown
/// fields are refused, naming the field and the accepted ones: a change that
/// was silently dropped looked like it had applied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkItemChanges {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub description: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub waiting_until: FieldPatch<i64>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub waiting_reason: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<WorkItemStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_parent_instructions: Option<bool>,
    /// Milestone 4: with `status: completed`, record an explicit resolution
    /// (note [`crate::COMPLETION_RESOLUTION_NOTE`]) for every open request of
    /// the item in the same batch. When `false` (the default) completing an
    /// item that has open requests fails with `openUserActionRequests`.
    /// Ignored for other statuses; agents may never set it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub resolve_open_requests: bool,
    /// Resolve only the specified merged-PR completion request while completing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_request_id: Option<String>,
    /// PR review sync: replace the item's `externalSyncState` record. Only
    /// the system actor (the engine's sync) may set it; a user or agent
    /// change carrying it is `unauthorized`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_sync_state: Option<crate::pr_review_sync::WorkItemExternalSyncState>,
    /// Set or clear the structured task specification (users only).
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub task_spec: FieldPatch<WorkItemTaskSpec>,
    /// Mark or unmark the item as a project (users only; absent = unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_project: Option<bool>,
    /// Set project coordination. An absent patch preserves the stored mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordination: Option<ProjectCoordination>,
    /// Set or clear the project's worker destination (a live item inside the
    /// project's own subtree; users only; absent = unchanged).
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub worker_destination: FieldPatch<String>,
    /// Set or clear the template link (users and system only; the template
    /// must be live in the item's Space; absent = unchanged).
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub template: FieldPatch<crate::work_outline_templates::WorkItemTemplateLink>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// `updateWorkItem`. Every change goes under `changes`; any other top-level
/// field is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateWorkItemParams {
    pub work_item_id: String,
    #[serde(default)]
    pub changes: WorkItemChanges,
    pub operation_id: String,
}

/// Set a project's coordination through the shared work item update path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetProjectCoordinationParams {
    pub work_item_id: String,
    pub coordination: ProjectCoordination,
    pub operation_id: String,
}

/// `moveWorkItem`. A move within the same parent is a reorder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveWorkItemParams {
    pub work_item_id: String,
    /// `None` = the Space root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_parent_work_item_id: Option<String>,
    #[serde(default)]
    pub placement: WorkOutlinePlacement,
    pub operation_id: String,
}

/// What counts as a queued item being complete for the items that wait on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueueCompletion {
    /// The item is done as the queue derives it: completed, archived, its pull
    /// request merged, or a final handback.
    #[default]
    Reported,
    /// The work has landed: its pull request merged, or the item was marked
    /// completed. A final handback or passing tests alone do not count.
    Landed,
}

impl QueueCompletion {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Most prerequisites one queued item may name.
pub const QUEUE_MAX_PREREQUISITES: usize = 8;

/// What `setQueuePosition` does to an item's place in its project's queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum QueueChange {
    /// Queue the item (or move it when already queued).
    Place { placement: WorkOutlinePlacement },
    /// Take the item out of the queue.
    Remove,
    /// Replace the item's prerequisites. They must be other items of the same
    /// project; an empty list clears them.
    SetPrerequisites { work_item_ids: Vec<String> },
    /// Set what counts as this item being complete for the items waiting on it.
    SetCompletion { completion: QueueCompletion },
}

/// `setQueuePosition`: add, move or remove one item in the work queue of the
/// project that contains it. A `before`/`after` anchor must be queued in the
/// same project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetQueuePositionParams {
    pub work_item_id: String,
    pub change: QueueChange,
    pub operation_id: String,
}

/// Who paused a project's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueuePausedBy {
    User,
    Admin,
    Manager,
}

/// The recorded provenance of a queue pause, shown beside the pause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuePauseNote {
    pub by: QueuePausedBy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The chat that paused, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
}

/// `setQueuePaused`: pause or resume Manager auto-start for a project's queue.
/// A running worker is never interrupted. `by` is set only by the engine's
/// queue tools (absent = the user); a pause set by `manager` can be lifted by
/// anyone, one set by the user or an admin only by a user or admin, and a
/// Manager's pause or resume must carry a `reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetQueuePausedParams {
    pub work_item_id: String,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<QueuePausedBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub operation_id: String,
}

/// `archiveWorkItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveWorkItemParams {
    pub work_item_id: String,
    pub descendant_archive_policy: DescendantArchivePolicy,
    pub operation_id: String,
}

/// `restoreWorkItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreWorkItemParams {
    pub work_item_id: String,
    pub operation_id: String,
}

/// `assignChatToWorkItem`. The Chat's Space must equal the item's Space;
/// projectless Chats are rejected with `Projectless`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignChatToWorkItemParams {
    pub chat_id: String,
    pub work_item_id: String,
    pub operation_id: String,
}

/// `removeChatFromWorkItem` (writes an explicit disassociation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveChatFromWorkItemParams {
    pub chat_id: String,
    pub operation_id: String,
}

/// `createWorkItemExternalReference`. Reply:
/// [`CreateWorkItemExternalReferenceResult`] (the content-derived
/// [`external_reference_id`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorkItemExternalReferenceParams {
    pub work_item_id: String,
    pub provider: String,
    pub reference_type: String,
    pub external_id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_title: Option<String>,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorkItemExternalReferenceResult {
    pub reference_id: String,
}

/// `removeWorkItemExternalReference`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveWorkItemExternalReferenceParams {
    pub reference_id: String,
    pub operation_id: String,
}

/// `repairWorkOutline`: persist the derived repairs (cycle victims, bad order
/// keys) for one Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairWorkOutlineParams {
    pub space_id: String,
    pub operation_id: String,
}

/// Where to put an instruction among the other instructions of its scope.
/// Internally tagged by `type`: `{"type":"first"}`, `{"type":"last"}`,
/// `{"type":"before","siblingInstructionId":"…"}`,
/// `{"type":"after","siblingInstructionId":"…"}`. Strict (request enum).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum InstructionPlacement {
    First,
    #[default]
    Last,
    #[serde(rename_all = "camelCase")]
    Before {
        sibling_instruction_id: String,
    },
    #[serde(rename_all = "camelCase")]
    After {
        sibling_instruction_id: String,
    },
}

/// `createWorkItemInstruction`. Reply: `instructionId` =
/// `derive_id(operationId, "instruction")`. `spaceId` is required for both
/// scopes (a work-item scope must name an item of that Space). `text` is at
/// most [`limits::MAX_INSTRUCTION_TEXT_CHARS`]; a source excerpt at most
/// [`limits::MAX_INSTRUCTION_EXCERPT_CHARS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorkItemInstructionParams {
    pub space_id: String,
    pub scope: InstructionScope,
    pub text: String,
    /// Absent = last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<InstructionPlacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<InstructionSource>,
    pub operation_id: String,
}

/// `updateWorkItemInstruction` (text only; scope and source are immutable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateWorkItemInstructionParams {
    pub instruction_id: String,
    pub text: String,
    pub operation_id: String,
}

/// `moveWorkItemInstruction`: reorder within the instruction's own scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveWorkItemInstructionParams {
    pub instruction_id: String,
    pub placement: InstructionPlacement,
    pub operation_id: String,
}

/// `archiveWorkItemInstruction`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveWorkItemInstructionParams {
    pub instruction_id: String,
    pub operation_id: String,
}

/// Restore an archived instruction without changing its identity or order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreWorkItemInstructionParams {
    pub instruction_id: String,
    pub operation_id: String,
}

/// `createInstructionRevision`: snapshot the item's current effective
/// instructions. Reply: `revisionId` = `derive_id(operationId, "revision")`.
/// Over budget fails with `limitExceeded` before any write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateInstructionRevisionParams {
    pub work_item_id: String,
    pub operation_id: String,
    /// The standing role the revision is for: a Manager's revision carries
    /// its built-in role instructions ahead of the item's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<crate::StandingRoleKind>,
    /// Snapshot this revision's entries (plus the role's) instead of the
    /// item's current effective instructions; an empty id snapshots none, for
    /// a Chat that had no selected revision. Adds a missing role to a Chat's
    /// selection without adopting unrelated drift. Needs `role`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision_id: Option<String>,
    /// Build an envelope version 2 revision carrying the project's directive
    /// block when its set has directives (IS-T2). Set only for a host that
    /// advertises `directive-ledger-v1`; otherwise the revision is version 1.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub directives: bool,
    /// Put the user's Mast-global instructions first (D-85), which makes an
    /// envelope version 3 revision when there are any. Set only for a host
    /// that advertises `user-config-v1`; otherwise they are left out and the
    /// revision is version 1 or 2 as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mast_global: bool,
}

/// `applyInstructionRevision`: select a revision for a Chat (an immutable
/// application row). Reply: `applicationId` =
/// `derive_id(operationId, "application")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyInstructionRevisionParams {
    pub chat_id: String,
    pub revision_id: String,
    pub reason: InstructionApplicationReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_boundary: Option<InstructionTurnBoundary>,
    pub operation_id: String,
}

/// `keepInstructionSession`: revert the Chat's selection to the revision its
/// Execution Session last received (or to "no Work Outline instructions" when
/// it received none), so the next Turn continues that session instead of
/// needing a context reset. The target is derived by the engine from the
/// host's delivery record, never supplied by the caller. Reply:
/// `applicationId` = `derive_id(operationId, "application")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepInstructionSessionParams {
    pub chat_id: String,
    pub operation_id: String,
}

/// `setSpaceLinearEnabled` (Linear integration): turn Linear on or off for a
/// Space (the `workOutlineSpaceSettings` row's `linearEnabled`, LWW). Reply
/// `{}`. Turning it off keeps every reference and title as they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSpaceLinearEnabledParams {
    pub space_id: String,
    pub enabled: bool,
    pub operation_id: String,
}

/// Select the Linear account for a Space; absent selects Default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSpaceLinearAccountParams {
    pub space_id: String,
    #[serde(default)]
    pub account_id: Option<String>,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetResolveMergedHandoffsParams {
    pub space_id: String,
    pub enabled: bool,
    pub operation_id: String,
}

/// Choose the Space's worker context window (`workOutlineSpaceSettings.workerContextWindow`).
/// `tokens`: absent = Default ([`DEFAULT_WORKER_CONTEXT_WINDOW`]), `0` = no cap,
/// otherwise one of [`WORKER_CONTEXT_WINDOW_SIZES`]. User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWorkerContextWindowParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    pub operation_id: String,
}

/// Choose the Space's worker tool-call nudge (`workOutlineSpaceSettings.workerCallNudge`).
/// `calls`: absent = Default ([`DEFAULT_WORKER_CALL_NUDGE`]), `0` = off,
/// otherwise one of [`WORKER_CALL_NUDGE_CHOICES`]. User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWorkerCallNudgeParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<u32>,
    pub operation_id: String,
}

/// Choose the Space's coordinator hand-off limit
/// (`workOutlineSpaceSettings.coordinatorHandoffTokens`). `tokens`: absent =
/// Default ([`DEFAULT_COORDINATOR_HANDOFF_TOKENS`]), `0` = percentage rule
/// only, otherwise a token count. User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCoordinatorHandoffTokensParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    pub operation_id: String,
}

/// Which chats a default model applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DefaultModelRole {
    Manager,
    Worker,
}

/// Choose the model a role starts on when its launch names none
/// (`workOutlineSpaceSettings.managerDefaultModel` / `workerDefaultModel`).
/// `model`: absent or empty = the built-in default. User action only. Applied
/// as a [`SetRoleModelDefaultParams`] on the Space for the same role, so the
/// effort and window of the role stay as they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRoleDefaultModelParams {
    pub space_id: String,
    pub role: DefaultModelRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub operation_id: String,
}

/// Set a role's model, effort and context window at the Space (no
/// `workItemId`), on a project or on any item (it applies to the item's
/// descendants). A field left out is unchanged; `inherit` clears it. User
/// action only (hosts with [`crate::capabilities::ROLE_MODEL_DEFAULTS_V1`]); a
/// retried operation id applies once, even after a later change.
///
/// A Claude Code model for the Manager or Worker, and a Worker window, at the
/// Space also go to `managerDefaultModel` / `workerDefaultModel` /
/// `workerContextWindow`; a project's Worker model also goes to its Manager's
/// `workerModel`. Each such value lives in one place, so the two never
/// disagree and an older client reads the same value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRoleModelDefaultParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    pub role: crate::LaunchRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<crate::FieldSetting<crate::StandingRoleModel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<crate::FieldSetting<crate::ReasoningLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<crate::FieldSetting<u64>>,
    /// The suggestion fingerprint the user dismissed; `null` clears it.
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub dismissed: FieldPatch<String>,
    pub operation_id: String,
}

/// Choose whether a project's Manager runs read-only (the project's Manager
/// role record, `readOnly`; absent means on). The setting applies from the
/// Manager's next run. A retried operation id applies once, even after a
/// later change. User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetManagerReadOnlyParams {
    pub work_item_id: String,
    pub read_only: bool,
    pub operation_id: String,
}

/// Turn the per-project rule for directives that cite the user on or off
/// (`workItems.directiveAutoAccept`). While it is on, such directives raise no
/// review card and no auto-confirm notice for the project; they stay in force
/// and confirm by the clock, and no approval is ever written for them. Works
/// for any project, with or without a Manager. Each toggle carries its own
/// operation id: a retried id applies once, so a delayed retry of an earlier
/// toggle cannot override a later one. User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDirectiveAutoAcceptParams {
    pub work_item_id: String,
    pub enabled: bool,
    pub operation_id: String,
}

/// Choose the model a project's Manager starts its workers on (the Manager
/// role record's `workerModel`; `None` clears it back to the built-in
/// default). Applies from the Manager's next `create_chat`. A retried
/// operation id applies once, even after a later change. User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetManagerWorkerModelParams {
    pub work_item_id: String,
    #[serde(default)]
    pub worker_model: Option<crate::StandingRoleModel>,
    pub operation_id: String,
}

/// Replace the credit fallback chain of a project's Manager (the Manager role
/// record's `fallbackChain`, at most [`crate::MAX_FALLBACK_CHAIN`] entries,
/// tried in order). An empty chain turns the fallback off. A hand-off already
/// decided keeps the entry it chose. A retried operation id applies once.
/// User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetManagerFallbackChainParams {
    pub work_item_id: String,
    pub fallback_chain: Vec<crate::StandingRoleModel>,
    pub operation_id: String,
}

/// Configure the opt-in worker automations for one Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWorkerAutomationParams {
    pub space_id: String,
    /// When present, update only this field, leaving other settings intact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<WorkerAutomationField>,
    #[serde(default)]
    pub worker_worktrees: bool,
    #[serde(default)]
    pub merged_pr_completion: Option<MergedPrCompletion>,
    #[serde(default)]
    pub archive_workers_after_days: Option<u32>,
    /// Keep the user's own `mast mcp` servers in chats; written only when
    /// present (or when `field` is `userMastMcp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_mast_mcp_in_chats: Option<bool>,
    pub operation_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkerAutomationField {
    Worktrees,
    MergedPrCompletion,
    ArchiveWorkers,
    UserMastMcp,
}

/// `createWorkItemFromLinear` (Linear integration): create a work item for a
/// Linear issue and its `linear`/`issue` external reference in ONE batch.
/// Title = [`crate::linear::linear_item_title`] (`"ENG-123 · title"`),
/// description = [`crate::linear::linear_item_description`]. Reply:
/// `workItemId` = `derive_id(operationId, "item")` and `referenceId`.
/// Idempotent by `operationId`. `linear/disabledForSpace` when the Space has
/// Linear off. User action only (agents are refused).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorkItemFromLinearParams {
    pub space_id: String,
    /// `None` = a Space-level root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_work_item_id: Option<String>,
    #[serde(default)]
    pub placement: WorkOutlinePlacement,
    pub issue: crate::linear::LinearIssueLink,
    pub operation_id: String,
}

/// `linkLinearProject` (Linear integration): add a `linear`/`project`
/// external reference (externalId = project id, url, cachedTitle = name) to
/// an existing item. Reply: `referenceId`. `linear/disabledForSpace` when
/// the item's Space has Linear off. Linking an ISSUE to an existing item is
/// the ordinary `createWorkItemExternalReference` with provider `linear`,
/// referenceType `issue`, externalId = identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkLinearProjectParams {
    pub work_item_id: String,
    pub project: crate::linear::LinearProjectRef,
    pub operation_id: String,
}

/// `setPrReviewSyncDestination` (PR review sync): pick the work item that
/// receives the Space's synced PR review items, or turn the sync off with
/// `workItemId: null` (the `workOutlineSpaceSettings` row's
/// `prReviewSyncWorkItemId`, LWW). The item must be live, not archived, and
/// in the Space. Reply `{}`. Turning the sync off (or moving the
/// destination) never moves, archives, or deletes synced items. User action
/// only (agents are refused).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetPrReviewSyncDestinationParams {
    pub space_id: String,
    #[serde(default)]
    pub work_item_id: Option<String>,
    pub operation_id: String,
}

/// `setLinearAssignedDestination` (linked Linear item): pick the work item
/// that receives the Space's auto-created children for Linear tickets assigned
/// to the user that are not started and not in a project, or turn it off with
/// `workItemId: null` (`workOutlineSpaceSettings.linearAssignedWorkItemId`,
/// LWW). The item must be live, not archived, and in the Space, and the Space
/// must have Linear on to set one. Reply `{}`. Turning it off (or moving the
/// destination) never moves, archives, or deletes children. User action only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetLinearAssignedDestinationParams {
    pub space_id: String,
    #[serde(default)]
    pub work_item_id: Option<String>,
    pub operation_id: String,
}

/// The params of `WorkOutlineMutate`: one tagged enum (`op`, camelCase) so a
/// peer that predates an operation answers a single, recognizable error.
/// Each variant's fields sit beside `op`, e.g.
/// `{"op":"moveWorkItem","workItemId":"…","placement":{"type":"last"},"operationId":"…"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
#[allow(clippy::large_enum_variant)] // wire enum: boxing variants would change every constructor and match site
pub enum WorkOutlineMutation {
    CreateWorkItem(CreateWorkItemParams),
    UpdateWorkItem(UpdateWorkItemParams),
    SetProjectCoordination(SetProjectCoordinationParams),
    MoveWorkItem(MoveWorkItemParams),
    SetQueuePosition(SetQueuePositionParams),
    SetQueuePaused(SetQueuePausedParams),
    ArchiveWorkItem(ArchiveWorkItemParams),
    RestoreWorkItem(RestoreWorkItemParams),
    AssignChatToWorkItem(AssignChatToWorkItemParams),
    RemoveChatFromWorkItem(RemoveChatFromWorkItemParams),
    CreateWorkItemExternalReference(CreateWorkItemExternalReferenceParams),
    RemoveWorkItemExternalReference(RemoveWorkItemExternalReferenceParams),
    UpsertExternalRun(crate::external_runs::UpsertExternalRunParams),
    RepairWorkOutline(RepairWorkOutlineParams),
    // ── Milestone 2 ──
    CreateWorkItemInstruction(CreateWorkItemInstructionParams),
    UpdateWorkItemInstruction(UpdateWorkItemInstructionParams),
    MoveWorkItemInstruction(MoveWorkItemInstructionParams),
    ArchiveWorkItemInstruction(ArchiveWorkItemInstructionParams),
    RestoreWorkItemInstruction(RestoreWorkItemInstructionParams),
    CreateInstructionRevision(CreateInstructionRevisionParams),
    ApplyInstructionRevision(ApplyInstructionRevisionParams),
    KeepInstructionSession(KeepInstructionSessionParams),
    // ── Milestone 3 ──
    ConfigureExecution(ConfigureExecutionParams),
    // ── Milestone 4 ──
    CreateUserActionRequest(CreateUserActionRequestParams),
    UpdateUserActionRequest(UpdateUserActionRequestParams),
    ResolveUserActionRequest(ResolveUserActionRequestParams),
    ProposeWorkItemInstruction(ProposeWorkItemInstructionParams),
    ApproveWorkItemInstructionProposal(ApproveWorkItemInstructionProposalParams),
    RejectWorkItemInstructionProposal(RejectWorkItemInstructionProposalParams),
    // ── Linear integration ──
    SetSpaceLinearEnabled(SetSpaceLinearEnabledParams),
    SetSpaceLinearAccount(SetSpaceLinearAccountParams),
    SetResolveMergedHandoffs(SetResolveMergedHandoffsParams),
    SetWorkerContextWindow(SetWorkerContextWindowParams),
    SetWorkerCallNudge(SetWorkerCallNudgeParams),
    SetCoordinatorHandoffTokens(SetCoordinatorHandoffTokensParams),
    SetRoleDefaultModel(SetRoleDefaultModelParams),
    SetRoleModelDefault(SetRoleModelDefaultParams),
    SetWorkerAutomation(SetWorkerAutomationParams),
    SetExternalRunSettings(crate::external_run_state::SetExternalRunSettingsParams),
    SetManagerReadOnly(SetManagerReadOnlyParams),
    SetManagerWorkerModel(SetManagerWorkerModelParams),
    SetManagerFallbackChain(SetManagerFallbackChainParams),
    CreateWorkItemFromLinear(CreateWorkItemFromLinearParams),
    LinkLinearProject(LinkLinearProjectParams),
    // ── PR review sync ──
    SetPrReviewSyncDestination(SetPrReviewSyncDestinationParams),
    SetPrReviewPrompts(SetPrReviewPromptsParams),
    SetPrReviewLaunchDefaults(SetPrReviewLaunchDefaultsParams),
    SetApprovalRule(SetApprovalRuleParams),
    SetLinearAssignedDestination(SetLinearAssignedDestinationParams),
    // ── Project templates ──
    SaveWorkItemTemplate(crate::work_outline_templates::SaveWorkItemTemplateParams),
    ImportWorkItemTemplate(crate::work_outline_templates::ImportWorkItemTemplateParams),
    DeleteWorkItemTemplate(crate::work_outline_templates::DeleteWorkItemTemplateParams),
    // ── Container templates ──
    SetContainerTemplate(crate::work_outline_container_templates::SetContainerTemplateParams),
    ApplyContainerTemplate(crate::work_outline_container_templates::ApplyContainerTemplateParams),
    // ── Directive ledger (capability `directive-ledger-v1`) ──
    // Boxed so the variants add only a pointer to the debug-build frames of
    // this enum's deserializer, which runs inside `EngineRpc::handle`.
    ProposeDirective(Box<crate::directives::ProposeDirectiveParams>),
    ReviewDirectives(Box<crate::directives::ReviewDirectivesParams>),
    RecordDirectiveCopy(Box<crate::directives::RecordDirectiveCopyParams>),
    RecordDirectiveSetRevision(Box<crate::directives::RecordDirectiveSetRevisionParams>),
    ExpireDirective(Box<crate::directives::ExpireDirectiveParams>),
    // Copy retirement (capability `directive-retire-v1`), boxed for the same reason.
    RetireDirectiveCopy(Box<crate::directives::RetireDirectiveCopyParams>),
    DismissDirectiveCopy(Box<crate::directives::DismissDirectiveCopyParams>),
    // Per-project rule for changes citing the user (user only), boxed likewise.
    SetDirectiveAutoAccept(Box<SetDirectiveAutoAcceptParams>),
    // Directive lifetime (capability `directive-lifetime-v1`), boxed likewise.
    SetDirectiveLifetime(Box<crate::directives::SetDirectiveLifetimeParams>),
    ReconcileDirectiveLapses(Box<crate::directives::ReconcileDirectiveLapsesParams>),
    // Directive routing (capability `directive-routing-v1`), boxed likewise.
    ProposeDirectiveRoute(Box<crate::directives::ProposeDirectiveRouteParams>),
}

impl WorkOutlineMutation {
    /// The idempotency key every variant carries.
    pub fn operation_id(&self) -> &str {
        match self {
            Self::CreateWorkItem(p) => &p.operation_id,
            Self::UpdateWorkItem(p) => &p.operation_id,
            Self::SetProjectCoordination(p) => &p.operation_id,
            Self::MoveWorkItem(p) => &p.operation_id,
            Self::SetQueuePosition(p) => &p.operation_id,
            Self::SetQueuePaused(p) => &p.operation_id,
            Self::ArchiveWorkItem(p) => &p.operation_id,
            Self::RestoreWorkItem(p) => &p.operation_id,
            Self::AssignChatToWorkItem(p) => &p.operation_id,
            Self::RemoveChatFromWorkItem(p) => &p.operation_id,
            Self::CreateWorkItemExternalReference(p) => &p.operation_id,
            Self::RemoveWorkItemExternalReference(p) => &p.operation_id,
            Self::UpsertExternalRun(p) => &p.operation_id,
            Self::RepairWorkOutline(p) => &p.operation_id,
            Self::CreateWorkItemInstruction(p) => &p.operation_id,
            Self::UpdateWorkItemInstruction(p) => &p.operation_id,
            Self::MoveWorkItemInstruction(p) => &p.operation_id,
            Self::ArchiveWorkItemInstruction(p) => &p.operation_id,
            Self::RestoreWorkItemInstruction(p) => &p.operation_id,
            Self::CreateInstructionRevision(p) => &p.operation_id,
            Self::ApplyInstructionRevision(p) => &p.operation_id,
            Self::KeepInstructionSession(p) => &p.operation_id,
            Self::ConfigureExecution(p) => &p.operation_id,
            Self::CreateUserActionRequest(p) => &p.operation_id,
            Self::UpdateUserActionRequest(p) => &p.request.operation_id,
            Self::ResolveUserActionRequest(p) => &p.operation_id,
            Self::ProposeWorkItemInstruction(p) => &p.operation_id,
            Self::ApproveWorkItemInstructionProposal(p) => &p.operation_id,
            Self::RejectWorkItemInstructionProposal(p) => &p.operation_id,
            Self::SetSpaceLinearEnabled(p) => &p.operation_id,
            Self::SetSpaceLinearAccount(p) => &p.operation_id,
            Self::SetResolveMergedHandoffs(p) => &p.operation_id,
            Self::SetWorkerContextWindow(p) => &p.operation_id,
            Self::SetWorkerCallNudge(p) => &p.operation_id,
            Self::SetCoordinatorHandoffTokens(p) => &p.operation_id,
            Self::SetRoleDefaultModel(p) => &p.operation_id,
            Self::SetRoleModelDefault(p) => &p.operation_id,
            Self::SetWorkerAutomation(p) => &p.operation_id,
            Self::SetExternalRunSettings(p) => &p.operation_id,
            Self::SetManagerReadOnly(p) => &p.operation_id,
            Self::SetManagerWorkerModel(p) => &p.operation_id,
            Self::SetManagerFallbackChain(p) => &p.operation_id,
            Self::CreateWorkItemFromLinear(p) => &p.operation_id,
            Self::LinkLinearProject(p) => &p.operation_id,
            Self::SetPrReviewSyncDestination(p) => &p.operation_id,
            Self::SetPrReviewPrompts(p) => &p.operation_id,
            Self::SetPrReviewLaunchDefaults(p) => &p.operation_id,
            Self::SetApprovalRule(p) => &p.operation_id,
            Self::SetLinearAssignedDestination(p) => &p.operation_id,
            Self::SaveWorkItemTemplate(p) => &p.operation_id,
            Self::ImportWorkItemTemplate(p) => &p.operation_id,
            Self::DeleteWorkItemTemplate(p) => &p.operation_id,
            Self::SetContainerTemplate(p) => &p.operation_id,
            Self::ApplyContainerTemplate(p) => &p.operation_id,
            Self::ProposeDirective(p) => &p.operation_id,
            Self::ReviewDirectives(p) => &p.operation_id,
            Self::RecordDirectiveCopy(p) => &p.operation_id,
            Self::RecordDirectiveSetRevision(p) => &p.operation_id,
            Self::ExpireDirective(p) => &p.operation_id,
            Self::RetireDirectiveCopy(p) => &p.operation_id,
            Self::DismissDirectiveCopy(p) => &p.operation_id,
            Self::SetDirectiveAutoAccept(p) => &p.operation_id,
            Self::SetDirectiveLifetime(p) => &p.operation_id,
            Self::ReconcileDirectiveLapses(p) => &p.operation_id,
            Self::ProposeDirectiveRoute(p) => &p.operation_id,
        }
    }

    /// The wire `op` name (for logs and authorization errors).
    pub fn op_name(&self) -> &'static str {
        match self {
            Self::CreateWorkItem(_) => "createWorkItem",
            Self::UpdateWorkItem(_) => "updateWorkItem",
            Self::SetProjectCoordination(_) => "setProjectCoordination",
            Self::MoveWorkItem(_) => "moveWorkItem",
            Self::SetQueuePosition(_) => "setQueuePosition",
            Self::SetQueuePaused(_) => "setQueuePaused",
            Self::ArchiveWorkItem(_) => "archiveWorkItem",
            Self::RestoreWorkItem(_) => "restoreWorkItem",
            Self::AssignChatToWorkItem(_) => "assignChatToWorkItem",
            Self::RemoveChatFromWorkItem(_) => "removeChatFromWorkItem",
            Self::CreateWorkItemExternalReference(_) => "createWorkItemExternalReference",
            Self::RemoveWorkItemExternalReference(_) => "removeWorkItemExternalReference",
            Self::UpsertExternalRun(_) => "upsertExternalRun",
            Self::RepairWorkOutline(_) => "repairWorkOutline",
            Self::CreateWorkItemInstruction(_) => "createWorkItemInstruction",
            Self::UpdateWorkItemInstruction(_) => "updateWorkItemInstruction",
            Self::MoveWorkItemInstruction(_) => "moveWorkItemInstruction",
            Self::ArchiveWorkItemInstruction(_) => "archiveWorkItemInstruction",
            Self::RestoreWorkItemInstruction(_) => "restoreWorkItemInstruction",
            Self::CreateInstructionRevision(_) => "createInstructionRevision",
            Self::ApplyInstructionRevision(_) => "applyInstructionRevision",
            Self::KeepInstructionSession(_) => "keepInstructionSession",
            Self::ConfigureExecution(_) => "configureExecution",
            Self::CreateUserActionRequest(_) => "createUserActionRequest",
            Self::UpdateUserActionRequest(_) => "updateUserActionRequest",
            Self::ResolveUserActionRequest(_) => "resolveUserActionRequest",
            Self::ProposeWorkItemInstruction(_) => "proposeWorkItemInstruction",
            Self::ApproveWorkItemInstructionProposal(_) => "approveWorkItemInstructionProposal",
            Self::RejectWorkItemInstructionProposal(_) => "rejectWorkItemInstructionProposal",
            Self::SetSpaceLinearEnabled(_) => "setSpaceLinearEnabled",
            Self::SetSpaceLinearAccount(_) => "setSpaceLinearAccount",
            Self::SetResolveMergedHandoffs(_) => "setResolveMergedHandoffs",
            Self::SetWorkerContextWindow(_) => "setWorkerContextWindow",
            Self::SetWorkerCallNudge(_) => "setWorkerCallNudge",
            Self::SetCoordinatorHandoffTokens(_) => "setCoordinatorHandoffTokens",
            Self::SetRoleDefaultModel(_) => "setRoleDefaultModel",
            Self::SetRoleModelDefault(_) => "setRoleModelDefault",
            Self::SetWorkerAutomation(_) => "setWorkerAutomation",
            Self::SetExternalRunSettings(_) => "setExternalRunSettings",
            Self::SetManagerReadOnly(_) => "setManagerReadOnly",
            Self::SetManagerWorkerModel(_) => "setManagerWorkerModel",
            Self::SetManagerFallbackChain(_) => "setManagerFallbackChain",
            Self::CreateWorkItemFromLinear(_) => "createWorkItemFromLinear",
            Self::LinkLinearProject(_) => "linkLinearProject",
            Self::SetPrReviewSyncDestination(_) => "setPrReviewSyncDestination",
            Self::SetPrReviewPrompts(_) => "setPrReviewPrompts",
            Self::SetPrReviewLaunchDefaults(_) => "setPrReviewLaunchDefaults",
            Self::SetApprovalRule(_) => "setApprovalRule",
            Self::SetLinearAssignedDestination(_) => "setLinearAssignedDestination",
            Self::SaveWorkItemTemplate(_) => "saveWorkItemTemplate",
            Self::ImportWorkItemTemplate(_) => "importWorkItemTemplate",
            Self::DeleteWorkItemTemplate(_) => "deleteWorkItemTemplate",
            Self::SetContainerTemplate(_) => "setContainerTemplate",
            Self::ApplyContainerTemplate(_) => "applyContainerTemplate",
            Self::ProposeDirective(_) => "proposeDirective",
            Self::ReviewDirectives(_) => "reviewDirectives",
            Self::RecordDirectiveCopy(_) => "recordDirectiveCopy",
            Self::RecordDirectiveSetRevision(_) => "recordDirectiveSetRevision",
            Self::ExpireDirective(_) => "expireDirective",
            Self::RetireDirectiveCopy(_) => "retireDirectiveCopy",
            Self::DismissDirectiveCopy(_) => "dismissDirectiveCopy",
            Self::SetDirectiveAutoAccept(_) => "setDirectiveAutoAccept",
            Self::SetDirectiveLifetime(_) => "setDirectiveLifetime",
            Self::ReconcileDirectiveLapses(_) => "reconcileDirectiveLapses",
            Self::ProposeDirectiveRoute(_) => "proposeDirectiveRoute",
        }
    }

    /// Whether this is a Linear integration operation that is only allowed
    /// in a Space with Linear on (`linear/disabledForSpace` otherwise).
    pub fn requires_linear_enabled(&self) -> bool {
        matches!(
            self,
            Self::CreateWorkItemFromLinear(_) | Self::LinkLinearProject(_)
        )
    }

    /// Whether this is a Milestone 2 instruction operation (hosts without
    /// instruction support answer `unsupported`).
    pub fn is_instruction_operation(&self) -> bool {
        matches!(
            self,
            Self::CreateWorkItemInstruction(_)
                | Self::UpdateWorkItemInstruction(_)
                | Self::MoveWorkItemInstruction(_)
                | Self::ArchiveWorkItemInstruction(_)
                | Self::RestoreWorkItemInstruction(_)
                | Self::CreateInstructionRevision(_)
                | Self::ApplyInstructionRevision(_)
                | Self::KeepInstructionSession(_)
        )
    }
}

/// The reply of `WorkOutlineMutate`. Operations that mint an id set exactly
/// one of the fields (`createWorkItem` -> `workItemId`,
/// `createWorkItemExternalReference` -> `referenceId`,
/// `createWorkItemInstruction` -> `instructionId`,
/// `createInstructionRevision` -> `revisionId`,
/// `applyInstructionRevision` / `keepInstructionSession` -> `applicationId`,
/// `createUserActionRequest` -> `userActionRequestId`,
/// `proposeWorkItemInstruction` -> `proposalId`,
/// `approveWorkItemInstructionProposal` -> `instructionId`,
/// `linkLinearProject` -> `referenceId`); `createWorkItemFromLinear` sets
/// both `workItemId` and `referenceId`; every other operation replies `{}`. [`CreateWorkItemResult`] and
/// [`CreateWorkItemExternalReferenceResult`] decode from the same reply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineMutateReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_action_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<String>,
    /// `saveWorkItemTemplate`: the saved template's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    /// `upsertExternalRun`: the run's content-derived row id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_run_id: Option<String>,
    /// `proposeDirective` / `expireDirective`: the directive's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_id: Option<String>,
    /// `recordDirectiveCopy`: the copy row's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_copy_id: Option<String>,
    /// `recordDirectiveSetRevision`: the new revision's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_set_revision_id: Option<String>,
}

impl WorkOutlineMutateReply {
    fn require(id: Option<String>, what: &str) -> Result<String, WorkOutlineError> {
        id.ok_or_else(|| {
            WorkOutlineError::new(
                WorkOutlineErrorCode::Invalid,
                format!("reply is missing {what}"),
            )
        })
    }

    /// The `createWorkItemInstruction` result.
    pub fn into_instruction_id(self) -> Result<String, WorkOutlineError> {
        Self::require(self.instruction_id, "instructionId")
    }

    /// The `createInstructionRevision` result.
    pub fn into_revision_id(self) -> Result<String, WorkOutlineError> {
        Self::require(self.revision_id, "revisionId")
    }

    /// The `applyInstructionRevision` result.
    pub fn into_application_id(self) -> Result<String, WorkOutlineError> {
        Self::require(self.application_id, "applicationId")
    }

    /// The `createUserActionRequest` result.
    pub fn into_user_action_request_id(self) -> Result<String, WorkOutlineError> {
        Self::require(self.user_action_request_id, "userActionRequestId")
    }

    /// The `proposeWorkItemInstruction` result.
    pub fn into_proposal_id(self) -> Result<String, WorkOutlineError> {
        Self::require(self.proposal_id, "proposalId")
    }

    /// The `createWorkItem` result; `Invalid` if the host replied without an id.
    pub fn into_create_work_item(self) -> Result<CreateWorkItemResult, WorkOutlineError> {
        self.work_item_id
            .map(|work_item_id| CreateWorkItemResult { work_item_id })
            .ok_or_else(|| {
                WorkOutlineError::new(
                    WorkOutlineErrorCode::Invalid,
                    "createWorkItem reply is missing workItemId",
                )
            })
    }

    /// The `createWorkItemExternalReference` result; `Invalid` if the host
    /// replied without an id.
    pub fn into_create_external_reference(
        self,
    ) -> Result<CreateWorkItemExternalReferenceResult, WorkOutlineError> {
        self.reference_id
            .map(|reference_id| CreateWorkItemExternalReferenceResult { reference_id })
            .ok_or_else(|| {
                WorkOutlineError::new(
                    WorkOutlineErrorCode::Invalid,
                    "createWorkItemExternalReference reply is missing referenceId",
                )
            })
    }
}

// --------------------------------------------------------------------------
// Queries (Milestone 2)
// --------------------------------------------------------------------------

/// The params of `WorkOutlineQuery`: read-only questions answered from the
/// local registry replica. Internally tagged by `query` (camelCase), e.g.
/// `{"query":"resolveEffectiveInstructions","workItemId":"…"}`. Strict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "query", rename_all = "camelCase")]
pub enum WorkOutlineQueryRequest {
    #[serde(rename_all = "camelCase")]
    ResolveEffectiveInstructions { work_item_id: String },
    #[serde(rename_all = "camelCase")]
    CompareInstructionRevisions {
        source_revision_id: String,
        target_revision_id: String,
    },
    #[serde(rename_all = "camelCase")]
    GetInstructionRevision { revision_id: String },
    /// Milestone 3: the whole-row resolution of a scope from the local
    /// replica (pure; no filesystem). Validation is the separate,
    /// device-routed `ValidateExecutionConfiguration` method.
    #[serde(rename_all = "camelCase")]
    ResolveExecutionConfiguration { scope: ExecutionScope },
}

/// The reply of `WorkOutlineQuery`, tagged by the same `query` name as the
/// request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "query", rename_all = "camelCase")]
pub enum WorkOutlineQueryResponse {
    ResolveEffectiveInstructions(EffectiveInstructions),
    #[serde(rename_all = "camelCase")]
    CompareInstructionRevisions {
        source_revision_id: String,
        target_revision_id: String,
        comparison: InstructionRevisionComparison,
    },
    GetInstructionRevision(InstructionRevisionView),
    ResolveExecutionConfiguration(ResolvedExecutionConfiguration),
}

// --------------------------------------------------------------------------
// Errors
// --------------------------------------------------------------------------

/// Machine-readable failure code shared by every Work Outline operation.
/// Lenient: an unknown code from a newer peer reads as `unsupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkOutlineErrorCode {
    /// The work item, Chat, Space, or reference does not exist (or is tombstoned).
    NotFound,
    /// The operation would link rows of different Spaces.
    CrossSpace,
    /// The move would make an item its own ancestor.
    Cycle,
    /// The Chat has no Space and cannot be assigned.
    Projectless,
    /// The target is archived and the operation needs it live.
    Archived,
    /// A size, count, or op-byte limit in [`limits`] was exceeded.
    LimitExceeded,
    /// The `operationId` was already used with different inputs.
    OperationConflict,
    /// Malformed or out-of-range input.
    Invalid,
    /// The [`DISABLE_WRITES_ENV`] kill switch is on.
    WritesDisabled,
    /// A stored instruction revision failed its hash or envelope check
    /// (fail closed; never delivered).
    RevisionIntegrity,
    /// The harness or host cannot deliver Work Outline instructions; the
    /// message carries the upgrade path.
    Capability,
    /// Completing a work item that still has open user action requests
    /// without `resolveOpenRequests` (Milestone 4). The message starts with
    /// the count ([`WorkOutlineError::open_request_count`]).
    OpenUserActionRequests,
    /// The originating agent is not allowed to perform this operation
    /// (Milestone 4 agent policy, contract section 8).
    Unauthorized,
    /// The host lacks the Work Outline capability or operation.
    #[serde(other)]
    Unsupported,
}

impl WorkOutlineErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "notFound",
            Self::CrossSpace => "crossSpace",
            Self::Cycle => "cycle",
            Self::Projectless => "projectless",
            Self::Archived => "archived",
            Self::LimitExceeded => "limitExceeded",
            Self::OperationConflict => "operationConflict",
            Self::Invalid => "invalid",
            Self::WritesDisabled => "writesDisabled",
            Self::RevisionIntegrity => "revisionIntegrity",
            Self::Capability => "capability",
            Self::OpenUserActionRequests => "openUserActionRequests",
            Self::Unauthorized => "unauthorized",
            Self::Unsupported => "unsupported",
        }
    }

    pub fn parse(code: &str) -> Self {
        match code {
            "notFound" => Self::NotFound,
            "crossSpace" => Self::CrossSpace,
            "cycle" => Self::Cycle,
            "projectless" => Self::Projectless,
            "archived" => Self::Archived,
            "limitExceeded" => Self::LimitExceeded,
            "operationConflict" => Self::OperationConflict,
            "invalid" => Self::Invalid,
            "writesDisabled" => Self::WritesDisabled,
            "revisionIntegrity" => Self::RevisionIntegrity,
            "capability" => Self::Capability,
            "openUserActionRequests" => Self::OpenUserActionRequests,
            "unauthorized" => Self::Unauthorized,
            _ => Self::Unsupported,
        }
    }
}

/// A failed Work Outline operation. RPC errors travel as plain strings
/// (`ServerFrame.err`), so the engine renders this with
/// [`WorkOutlineError::to_wire_message`] and clients recover it with
/// [`WorkOutlineError::from_wire_message`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOutlineError {
    pub code: WorkOutlineErrorCode,
    #[serde(default)]
    pub message: String,
}

/// Prefix of a wire-encoded [`WorkOutlineError`].
const ERROR_PREFIX: &str = "work-outline/";

impl WorkOutlineError {
    pub fn new(code: WorkOutlineErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// `openUserActionRequests`: "`N` open user action request(s) …".
    pub fn open_user_action_requests(count: usize) -> Self {
        let noun = if count == 1 { "request" } else { "requests" };
        Self::new(
            WorkOutlineErrorCode::OpenUserActionRequests,
            format!(
                "{count} open user action {noun}: resolve {} or confirm that completing the \
                 work item resolves {}",
                if count == 1 { "it" } else { "them" },
                if count == 1 { "it" } else { "them" },
            ),
        )
    }

    /// `openUserActionRequests` for an agent, which has no confirm input:
    /// it names the open requests and the tool that resolves them. The
    /// message still leads with the count.
    pub fn open_user_action_requests_for_agent(ids: &[String]) -> Self {
        let count = ids.len().max(1);
        let noun = if count == 1 { "request" } else { "requests" };
        Self::new(
            WorkOutlineErrorCode::OpenUserActionRequests,
            format!(
                "{count} open user action {noun}: resolve {} first \
                 (work_outline_resolve_user_action_request <id>), then complete the item. Open: {}",
                if count == 1 { "it" } else { "them" },
                ids.join(", "),
            ),
        )
    }

    /// The count an `openUserActionRequests` error carries (its message's
    /// leading integer); `None` for any other error.
    pub fn open_request_count(&self) -> Option<usize> {
        if self.code != WorkOutlineErrorCode::OpenUserActionRequests {
            return None;
        }
        self.message.split_whitespace().next()?.parse().ok()
    }

    /// `unauthorized` for an agent operation outside its policy.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(WorkOutlineErrorCode::Unauthorized, message)
    }

    /// `work-outline/<code>: <message>`.
    pub fn to_wire_message(&self) -> String {
        format!("{ERROR_PREFIX}{}: {}", self.code.as_str(), self.message)
    }

    /// Inverse of [`Self::to_wire_message`]; `None` for any other error string
    /// (for example `unknown method: …` from a host that predates the feature).
    pub fn from_wire_message(text: &str) -> Option<Self> {
        let rest = text.strip_prefix(ERROR_PREFIX)?;
        let (code, message) = rest.split_once(": ").unwrap_or((rest, ""));
        Some(Self {
            code: WorkOutlineErrorCode::parse(code),
            message: message.to_owned(),
        })
    }
}

impl std::fmt::Display for WorkOutlineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkOutlineError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effective_instructions_mast_global_count_makes_launch_instructions_and_round_trips() {
        let mut snapshot = WorkOutlineSnapshot::default();
        assert!(!snapshot.has_launch_instructions("item"));
        let value = serde_json::to_value(&snapshot).unwrap();
        assert!(value.get("mastGlobalEntryCount").is_none(), "zero is omitted");
        snapshot.mast_global_entry_count = 2;
        assert!(snapshot.has_launch_instructions("item"));
        let value = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(value["mastGlobalEntryCount"], 2);
        let back: WorkOutlineSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(back.mast_global_entry_count, 2);
    }

    #[test]
    fn claude_tool_fields_round_trip_and_default_off() {
        let spec: WorkItemTaskSpec = serde_json::from_value(json!({})).unwrap();
        assert_eq!((spec.claude_restrict_tools, spec.extra_tools.is_empty()), (None, true));
        let value = serde_json::to_value(&spec).unwrap();
        assert!(value.get("claudeRestrictTools").is_none() && value.get("extraTools").is_none());
        let spec: WorkItemTaskSpec =
            serde_json::from_value(json!({"claudeRestrictTools": false, "extraTools": ["WebSearch"]})).unwrap();
        assert_eq!(spec.claude_restrict_tools, Some(false));
        let back: WorkItemTaskSpec = serde_json::from_value(serde_json::to_value(&spec).unwrap()).unwrap();
        assert_eq!(back, spec);
        assert_eq!(back.extra_tools, ["WebSearch"]);
    }

    fn script_rule(regex: &str) -> ApprovalRule {
        ApprovalRule {
            id: "r".into(), label: "Script".into(), created_by: "user".into(), harness: ApprovalRuleHarness::Codex,
            enabled: true, argv_prefix: vec![], command_regex: Some(regex.into()), cwd_scope: Some("/work/checkout".into()),
            require_isolated_home: false,
            constraints: Some(ApprovalRuleConstraints {
                environment: Some(vec![]),
                repository_executable: Some(RepositoryApprovalExecutable { path: "scripts/run.sh".into(), sha256: None }),
            }),
            hit_count: 0, last_used_at: None,
        }
    }

    #[test]
    fn script_regex_may_not_hide_an_unanchored_alternative() {
        assert!(script_rule(r"^scripts/run\.sh [0-9a-f]+$").validate().is_ok());
        assert!(script_rule(r"^scripts/run\.sh (a|b)$").validate().is_ok());
        assert!(script_rule(r"^scripts/run\.sh [|]$").validate().is_ok());
        assert!(script_rule("^a|.*$").validate().is_err());
        assert!(script_rule(r"^scripts/run\.sh$|^.*$").validate().is_err());
        assert!(has_top_level_alternation("^a|b$") && !has_top_level_alternation(r"^a\|b$"));
    }

    #[test]
    fn a_pinned_digest_must_be_64_lowercase_hex_digits() {
        let pinned = |digest: &str| {
            let mut rule = script_rule(r"^scripts/run\.sh$");
            rule.constraints.as_mut().unwrap().repository_executable.as_mut().unwrap().sha256 = Some(digest.into());
            rule
        };
        let good = "0123456789abcdef".repeat(4);
        assert!(pinned(&good).validate().is_ok());
        assert!(script_rule(r"^scripts/run\.sh$").validate().is_ok(), "an explicit save has no digest yet");
        for bad in [good.to_uppercase(), good[..63].to_owned(), format!("{good}0"), format!("sha256:{good}"), format!(" {}", &good[1..]), format!("g{}", &good[1..]), String::new()] {
            assert!(pinned(&bad).validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_pinned_script_rule_fails_closed_for_older_readers() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct LegacySelector {
            #[serde(default)] enabled: bool,
            #[serde(default)] argv_prefix: Vec<String>,
            #[serde(default)] command_regex: Option<String>,
            #[serde(default)] cwd_scope: Option<String>,
        }
        let mut rule = script_rule(r"^scripts/run\.sh$");
        let digest = "ab".repeat(32);
        rule.constraints.as_mut().unwrap().repository_executable.as_mut().unwrap().sha256 = Some(digest.clone());
        let encoded = serde_json::to_value(&rule).unwrap();
        // The selector and the pin travel together inside commandPolicy, so a reader that
        // does not know the policy sees an empty, disabled rule instead of an unpinned one.
        assert_eq!(encoded["commandPolicy"]["constraints"]["repositoryExecutable"]["sha256"], digest);
        let mut outside_policy = encoded.clone();
        outside_policy.as_object_mut().unwrap().remove("commandPolicy");
        assert!(!outside_policy.to_string().contains(&digest), "{outside_policy}");
        assert_eq!(encoded["enabled"], false);
        assert_eq!(encoded["argvPrefix"], json!([]));
        assert!(encoded.get("commandRegex").is_none() && encoded.get("cwdScope").is_none());
        let old: LegacySelector = serde_json::from_value(encoded.clone()).unwrap();
        assert!(!old.enabled && old.argv_prefix.is_empty() && old.command_regex.is_none() && old.cwd_scope.is_none());
        assert_eq!(serde_json::from_value::<ApprovalRule>(encoded.clone()).unwrap(), rule);
        // A legacy toggle merged onto the pinned rule keeps the pin and decodes disabled.
        let mut merged = encoded;
        merged["enabled"] = json!(true);
        let merged: ApprovalRule = serde_json::from_value(merged).unwrap();
        assert!(!merged.enabled);
        assert_eq!(merged.constraints, rule.constraints);
    }

    #[test]
    fn enabled_toggle_merged_with_a_configured_policy_decodes_as_a_disabled_rule() {
        let rule: ApprovalRule = serde_json::from_value(json!({
            "id": "r", "label": "Tests", "createdBy": "user", "harness": "any", "enabled": true,
            "argvPrefix": [], "commandRegex": null, "cwdScope": null, "requireIsolatedHome": false,
            "commandPolicy": {
                "harness": "codex", "enabled": true, "argvPrefix": ["cargo", "test"], "commandRegex": null,
                "cwdScope": null, "requireIsolatedHome": false, "constraints": {"environment": []}
            }
        })).unwrap();
        assert!(!rule.enabled);
        assert_eq!(rule.argv_prefix, vec!["cargo".to_owned(), "test".to_owned()]);
        assert!(rule.constraints.is_some());
    }

    fn round_trip<T>(value: &T, expected: serde_json::Value)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_value(value).unwrap(), expected);
        assert_eq!(&serde_json::from_value::<T>(expected).unwrap(), value);
    }

    fn actor() -> WorkOutlineActor {
        WorkOutlineActor {
            kind: WorkOutlineActorKind::Agent,
            device_id: "dev-1".into(),
            chat_id: Some("chat-1".into()),
            message_id: Some("msg-1".into()),
        }
    }

    #[test]
    fn derive_id_is_pinned_and_role_separated() {
        // hex(sha256("op-1" 0x00 "chat"))[..32]
        assert_eq!(
            derive_id("op-1", roles::CHAT),
            "1eebfbaab6f831f687fd763a12a083da"
        );
        assert_eq!(
            derive_id("op-1", roles::MESSAGE),
            "acc82841aa3d4961136a928cb097f57a"
        );
        assert_ne!(derive_id("op-1", "chat"), derive_id("op-2", "chat"));
        assert_eq!(derive_id("op-1", "chat").len(), 32);
        // The NUL separator prevents `("a","bc")` colliding with `("ab","c")`.
        assert_ne!(derive_id("a", "bc"), derive_id("ab", "c"));
    }

    #[test]
    fn external_reference_id_is_pinned_content_derived_and_nul_separated() {
        assert_eq!(
            external_reference_id("wi-1", "github", "pull_request", "123"),
            "1d7c3d35d998cefd274c944e5546c8a5f3c7a042eeb937f9c077f8b27daec570"
        );
        assert_ne!(
            external_reference_id("a", "bc", "d", "e"),
            external_reference_id("ab", "c", "d", "e")
        );
    }

    #[test]
    fn actor_wire_shape_and_registry_aliases() {
        round_trip(
            &actor(),
            json!({"kind":"agent","deviceId":"dev-1","chatId":"chat-1","messageId":"msg-1"}),
        );
        // The registry row spells the fields `k` and `msgId`.
        let from_row: WorkOutlineActor =
            serde_json::from_value(json!({"k":"user","deviceId":"d","msgId":"m"})).unwrap();
        assert_eq!(from_row.kind, WorkOutlineActorKind::User);
        assert_eq!(from_row.message_id.as_deref(), Some("m"));
        // Unknown kind degrades to system; everything is optional.
        let odd: WorkOutlineActor = serde_json::from_value(json!({"kind":"robot"})).unwrap();
        assert_eq!(odd.kind, WorkOutlineActorKind::System);
        assert_eq!(odd.device_id, "");
    }

    #[test]
    fn enums_use_exact_camel_case_spellings() {
        let v = |x: &dyn erased::Ser| x.to_value();
        mod erased {
            pub trait Ser {
                fn to_value(&self) -> serde_json::Value;
            }
            impl<T: serde::Serialize> Ser for T {
                fn to_value(&self) -> serde_json::Value {
                    serde_json::to_value(self).unwrap()
                }
            }
        }
        assert_eq!(v(&WorkItemStatus::Pending), json!("pending"));
        assert_eq!(v(&WorkItemStatus::Active), json!("active"));
        assert_eq!(v(&WorkItemStatus::Completed), json!("completed"));
        assert_eq!(
            v(&WorkItemEffectiveStatus::UserActionRequired),
            json!("userActionRequired")
        );
        assert_eq!(v(&WorkItemArchiveCause::SelfArchived), json!("self"));
        assert_eq!(v(&WorkItemArchiveCause::Cascade), json!("cascade"));
        assert_eq!(v(&WorkOutlineActorKind::System), json!("system"));
        for (state, name) in [
            (WorkItemChatAssignmentState::Associated, "associated"),
            (WorkItemChatAssignmentState::Unassociated, "unassociated"),
            (WorkItemChatAssignmentState::DanglingChat, "danglingChat"),
            (
                WorkItemChatAssignmentState::DanglingWorkItem,
                "danglingWorkItem",
            ),
            (WorkItemChatAssignmentState::SpaceMismatch, "spaceMismatch"),
        ] {
            assert_eq!(v(&state), json!(name));
            assert_eq!(
                serde_json::from_value::<WorkItemChatAssignmentState>(json!(name)).unwrap(),
                state
            );
        }
    }

    #[test]
    fn update_work_item_refuses_unknown_fields_and_names_the_accepted_ones() {
        let top = serde_json::json!({"op":"updateWorkItem","workItemId":"i","operationId":"o",
            "inheritParentInstructions":false});
        let error = serde_json::from_value::<WorkOutlineMutation>(top).unwrap_err().to_string();
        assert!(error.contains("unknown field `inheritParentInstructions`"), "{error}");
        assert!(error.contains("`changes`"), "{error}");
        let nested = serde_json::json!({"op":"updateWorkItem","workItemId":"i","operationId":"o",
            "changes":{"patch":{"title":"x"}}});
        let error = serde_json::from_value::<WorkOutlineMutation>(nested).unwrap_err().to_string();
        assert!(error.contains("unknown field `patch`") && error.contains("`inheritParentInstructions`"), "{error}");
        let good = serde_json::json!({"op":"updateWorkItem","workItemId":"i","operationId":"o",
            "changes":{"inheritParentInstructions":false}});
        assert!(serde_json::from_value::<WorkOutlineMutation>(good).is_ok());
    }

    #[test]
    fn snapshot_enums_are_lenient() {
        let status: WorkItemStatus = serde_json::from_value(json!("blocked")).unwrap();
        assert_eq!(status, WorkItemStatus::Pending);
        let effective: WorkItemEffectiveStatus = serde_json::from_value(json!("snoozed")).unwrap();
        assert_eq!(effective, WorkItemEffectiveStatus::Pending);
        let cause: WorkItemArchiveCause = serde_json::from_value(json!("merged")).unwrap();
        assert_eq!(cause, WorkItemArchiveCause::SelfArchived);
        let state: WorkItemChatAssignmentState = serde_json::from_value(json!("moved")).unwrap();
        assert_eq!(state, WorkItemChatAssignmentState::Unassociated);
        let repair: WorkOutlineRepair =
            serde_json::from_value(json!({"type":"futureRepair","x":1})).unwrap();
        assert_eq!(repair, WorkOutlineRepair::Unknown);
        let code: WorkOutlineErrorCode = serde_json::from_value(json!("brandNew")).unwrap();
        assert_eq!(code, WorkOutlineErrorCode::Unsupported);
    }

    #[test]
    fn request_enums_are_strict() {
        assert!(serde_json::from_value::<WorkOutlinePlacement>(json!({"type":"middle"})).is_err());
        assert!(
            serde_json::from_value::<DescendantArchivePolicy>(json!({"type":"delete"})).is_err()
        );
    }

    #[test]
    fn placement_wire_shapes() {
        round_trip(&WorkOutlinePlacement::First, json!({"type":"first"}));
        round_trip(&WorkOutlinePlacement::Last, json!({"type":"last"}));
        round_trip(
            &WorkOutlinePlacement::Before {
                sibling_work_item_id: "w-1".into(),
            },
            json!({"type":"before","siblingWorkItemId":"w-1"}),
        );
        round_trip(
            &WorkOutlinePlacement::After {
                sibling_work_item_id: "w-2".into(),
            },
            json!({"type":"after","siblingWorkItemId":"w-2"}),
        );
    }

    #[test]
    fn descendant_archive_policy_wire_shapes() {
        round_trip(
            &DescendantArchivePolicy::ArchiveDescendants,
            json!({"type":"archiveDescendants"}),
        );
        round_trip(
            &DescendantArchivePolicy::MoveDescendants {
                destination_parent_work_item_id: None,
            },
            json!({"type":"moveDescendants","destinationParentWorkItemId":null}),
        );
        round_trip(
            &DescendantArchivePolicy::MoveDescendants {
                destination_parent_work_item_id: Some("w-9".into()),
            },
            json!({"type":"moveDescendants","destinationParentWorkItemId":"w-9"}),
        );
        // A missing destination also means the Space root.
        assert_eq!(
            serde_json::from_value::<DescendantArchivePolicy>(json!({"type":"moveDescendants"}))
                .unwrap(),
            DescendantArchivePolicy::MoveDescendants {
                destination_parent_work_item_id: None
            }
        );
    }

    #[test]
    fn work_item_changes_description_is_tri_state() {
        let absent: WorkItemChanges = serde_json::from_value(json!({"title":"T"})).unwrap();
        assert_eq!(absent.description, FieldPatch::Unchanged);
        assert_eq!(serde_json::to_value(&absent).unwrap(), json!({"title":"T"}));

        let cleared: WorkItemChanges = serde_json::from_value(json!({"description":null})).unwrap();
        assert_eq!(cleared.description, FieldPatch::Clear);
        assert_eq!(
            serde_json::to_value(&cleared).unwrap(),
            json!({"description":null})
        );

        let set: WorkItemChanges = serde_json::from_value(json!({"description":"d"})).unwrap();
        assert_eq!(set.description, FieldPatch::Set("d".into()));
        assert_eq!(
            serde_json::to_value(&set).unwrap(),
            json!({"description":"d"})
        );

        let waiting: WorkItemChanges = serde_json::from_value(json!({
            "waitingUntil": 1800000000000_i64, "waitingReason": null
        }))
        .unwrap();
        assert_eq!(waiting.waiting_until, FieldPatch::Set(1800000000000));
        assert_eq!(waiting.waiting_reason, FieldPatch::Clear);
        assert_eq!(
            serde_json::to_value(waiting).unwrap(),
            json!({
                "waitingUntil": 1800000000000_i64, "waitingReason": null
            })
        );

        let all = WorkItemChanges {
            title: Some("T".into()),
            description: FieldPatch::Set("d".into()),
            waiting_until: FieldPatch::Unchanged,
            waiting_reason: FieldPatch::Unchanged,
            status: Some(WorkItemStatus::Completed),
            inherit_parent_instructions: Some(false),
            resolve_open_requests: false,
            completion_request_id: None,
            external_sync_state: None,
            is_project: None,
            worker_destination: FieldPatch::Unchanged,
            task_spec: FieldPatch::Unchanged,
            template: FieldPatch::Unchanged,
            coordination: None,
        };
        round_trip(
            &all,
            json!({"title":"T","description":"d","status":"completed","inheritParentInstructions":false}),
        );
        assert_eq!(
            serde_json::to_value(WorkItemChanges::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn an_old_work_item_row_decodes_with_the_directive_rule_off() {
        let old: WorkItemView = serde_json::from_value(json!({"id": "w-1", "spaceId": "s"})).unwrap();
        assert!(!old.directive_auto_accept);
        assert!(serde_json::to_value(&old).unwrap().get("directiveAutoAccept").is_none());
        let on: WorkItemView =
            serde_json::from_value(json!({"id": "w-1", "spaceId": "s", "directiveAutoAccept": true})).unwrap();
        assert!(on.directive_auto_accept);
        assert_eq!(serde_json::to_value(&on).unwrap()["directiveAutoAccept"], json!(true));
    }

    #[test]
    fn set_directive_auto_accept_wire_shape_is_pinned() {
        let wire = json!({"op": "setDirectiveAutoAccept", "workItemId": "p-1", "enabled": true, "operationId": "op-1"});
        let mutation: WorkOutlineMutation = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(mutation.op_name(), "setDirectiveAutoAccept");
        assert_eq!(mutation.operation_id(), "op-1");
        assert_eq!(serde_json::to_value(&mutation).unwrap(), wire);
    }

    #[test]
    fn snapshot_json_field_names_are_pinned() {
        let snapshot = WorkOutlineSnapshot {
            space_id: "space-1".into(),
            available: true,
            synced: true,
            revision: 7,
            root_work_item_ids: vec!["w-1".into()],
            items: vec![WorkItemView {
                id: "w-1".into(),
                space_id: "space-1".into(),
                parent_work_item_id: Some("w-0".into()),
                raw_parent_work_item_id: Some("w-x".into()),
                order_key: "a0".into(),
                title: "Ship".into(),
                description: Some("Ship it".into()),
                status: WorkItemStatus::Active,
                waiting_until: None,
                waiting_reason: None,
                effective_status: WorkItemEffectiveStatus::UserActionRequired,
                archived_at: Some(1_700_000_000_500),
                archived_by: Some(actor()),
                archive_cause: Some(WorkItemArchiveCause::Cascade),
                inherit_parent_instructions: false,
                created_by: Some(actor()),
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_100,
                child_ids: vec!["w-2".into()],
                depth: 1,
                chat_ids: vec!["chat-1".into()],
                external_reference_ids: vec!["ref-1".into()],
                rollup: WorkItemRollup {
                    pending_count: 1,
                    active_count: 2,
                    completed_count: 3,
                    user_action_required_count: 4,
                    unresolved_user_action_count: 5,
                    associated_chat_count: 6,
                    subtree_unresolved_user_action_count: 7,
                },
                external_sync_modified_fields: Vec::new(),
                external_sync_state: None,
                is_project: false,
                coordination: None,
                worker_destination_id: None,
                model_defaults: Default::default(),
                queue_order_key: None,
                queue_prerequisites: Vec::new(),
                queue_completion: QueueCompletion::default(),
                completed_by: None,
                queue_paused: false,
                queue_pause: None,
                template_id: None,
                template_revision: None,
                container_template: None,
                template_node_id: None,
                directive_auto_accept: false,
            }],
            assignments: vec![WorkItemChatAssignmentView {
                chat_id: "chat-1".into(),
                space_id: "space-1".into(),
                work_item_id: Some("w-1".into()),
                assigned_by: Some(actor()),
                assigned_at: 1_700_000_000_200,
                generation: None,
                state: WorkItemChatAssignmentState::DanglingWorkItem,
            }],
            unassociated_chat_ids: vec!["chat-2".into()],
            hidden_run_chat_ids: vec!["chat-2".into()],
            external_references: vec![WorkItemExternalReferenceView {
                id: "ref-1".into(),
                space_id: "space-1".into(),
                work_item_id: "w-1".into(),
                provider: "github".into(),
                reference_type: "pullRequest".into(),
                external_id: "acme/repo#1".into(),
                url: "https://github.com/acme/repo/pull/1".into(),
                cached_title: Some("Fix".into()),
                created_by: Some(actor()),
                created_at: 1_700_000_000_300,
            }],
            external_runs: vec![crate::external_runs::ExternalRunView {
                id: "run-1".into(),
                space_id: "space-1".into(),
                work_item_id: "w-1".into(),
                kind: "codespace".into(),
                run_tag: "tag-1".into(),
                codespace_name: Some("box-1".into()),
                display_name: None,
                provider: Some("claude".into()),
                session_id: None,
                branch: Some("feature".into()),
                owner_chat_id: None,
                created_at: 1_700_000_000_400,
                updated_at: 1_700_000_000_500,
                expected_alive: true,
                ended_at: None,
                outcome: None,
            }],
            handed_back_work_item_ids: vec!["w-1".into()],
            repairs: vec![WorkOutlineRepair::CycleBroken {
                victim: "w-1".into(),
                former_parent: "w-2".into(),
                members: vec!["w-1".into(), "w-2".into()],
            }],
            // Element shapes are pinned in `work_outline_instructions::tests`.
            instructions: Vec::new(),
            chat_instruction_states: Vec::new(),
            revisions: Vec::new(),
            // Execution shapes are pinned in `work_outline_execution::tests`.
            execution_space: None,
            execution_configurations: Vec::new(),
            chat_execution_bindings: Vec::new(),
            execution_exceptions: Vec::new(),
            // Request and proposal shapes are pinned in
            // `work_outline_user_actions::tests`.
            user_action_requests: Vec::new(),
            instruction_proposals: Vec::new(),
            space_settings: Default::default(),
            templates: Vec::new(),
            standing_roles: Vec::new(),
            mast_global_entry_count: 0,
            skip_bulk_confirmation: Default::default(),
        };
        let actor_json =
            json!({"kind":"agent","deviceId":"dev-1","chatId":"chat-1","messageId":"msg-1"});
        round_trip(
            &snapshot,
            json!({
                "spaceId": "space-1",
                "available": true,
                "synced": true,
                "revision": 7,
                "rootWorkItemIds": ["w-1"],
                "items": [{
                    "id": "w-1",
                    "spaceId": "space-1",
                    "parentWorkItemId": "w-0",
                    "rawParentWorkItemId": "w-x",
                    "orderKey": "a0",
                    "title": "Ship",
                    "description": "Ship it",
                    "status": "active",
                    "effectiveStatus": "userActionRequired",
                    "archivedAt": 1_700_000_000_500i64,
                    "archivedBy": actor_json,
                    "archiveCause": "cascade",
                    "inheritParentInstructions": false,
                    "createdBy": actor_json,
                    "createdAt": 1_700_000_000_000i64,
                    "updatedAt": 1_700_000_000_100i64,
                    "childIds": ["w-2"],
                    "depth": 1,
                    "chatIds": ["chat-1"],
                    "externalReferenceIds": ["ref-1"],
                    "rollup": {
                        "pendingCount": 1,
                        "activeCount": 2,
                        "completedCount": 3,
                        "userActionRequiredCount": 4,
                        "unresolvedUserActionCount": 5,
                        "associatedChatCount": 6,
                        "subtreeUnresolvedUserActionCount": 7
                    }
                }],
                "assignments": [{
                    "chatId": "chat-1",
                    "spaceId": "space-1",
                    "workItemId": "w-1",
                    "assignedBy": actor_json,
                    "assignedAt": 1_700_000_000_200i64,
                    "state": "danglingWorkItem"
                }],
                "unassociatedChatIds": ["chat-2"],
                "hiddenRunChatIds": ["chat-2"],
                "externalReferences": [{
                    "id": "ref-1",
                    "spaceId": "space-1",
                    "workItemId": "w-1",
                    "provider": "github",
                    "referenceType": "pullRequest",
                    "externalId": "acme/repo#1",
                    "url": "https://github.com/acme/repo/pull/1",
                    "cachedTitle": "Fix",
                    "createdBy": actor_json,
                    "createdAt": 1_700_000_000_300i64
                }],
                "externalRuns": [{
                    "id": "run-1",
                    "spaceId": "space-1",
                    "workItemId": "w-1",
                    "kind": "codespace",
                    "runTag": "tag-1",
                    "codespaceName": "box-1",
                    "provider": "claude",
                    "branch": "feature",
                    "createdAt": 1_700_000_000_400i64,
                    "updatedAt": 1_700_000_000_500i64,
                    "expectedAlive": true
                }],
                "handedBackWorkItemIds": ["w-1"],
                "repairs": [{
                    "type": "cycleBroken",
                    "victim": "w-1",
                    "formerParent": "w-2",
                    "members": ["w-1", "w-2"]
                }],
                "instructions": [],
                "chatInstructionStates": [],
                "revisions": [],
                "executionConfigurations": [],
                "chatExecutionBindings": [],
                "executionExceptions": [],
                "userActionRequests": [],
                "instructionProposals": [],
                "spaceSettings": {"linearEnabled": false}
            }),
        );
    }

    #[test]
    fn minimal_snapshot_and_item_decode_with_defaults() {
        // Only identity fields: an older or sparser peer must still decode.
        let snapshot: WorkOutlineSnapshot =
            serde_json::from_value(json!({"spaceId":"s","items":[{"id":"w","spaceId":"s"}]}))
                .unwrap();
        assert!(!snapshot.available && !snapshot.synced);
        assert_eq!(snapshot.revision, 0);
        let item = &snapshot.items[0];
        assert_eq!(item.status, WorkItemStatus::Pending);
        assert_eq!(item.effective_status, WorkItemEffectiveStatus::Pending);
        assert!(item.inherit_parent_instructions, "missing reads as true");
        assert_eq!(item.title, "");
        assert!(item.child_ids.is_empty() && item.parent_work_item_id.is_none());
        // Unknown extra fields from a newer peer are ignored.
        let newer: WorkOutlineSnapshot =
            serde_json::from_value(json!({"spaceId":"s","futureList":[1,2],"future":{}})).unwrap();
        assert_eq!(newer.space_id, "s");
    }

    #[test]
    fn same_content_ignores_only_the_revision() {
        let a = WorkOutlineSnapshot::unavailable("s", true, 1);
        let mut b = a.clone();
        b.revision = 9;
        assert!(a.same_content_as(&b) && a != b);
        b.synced = false;
        assert!(!a.same_content_as(&b));
    }

    #[test]
    fn a_change_to_runs_or_handbacks_alone_is_a_change_of_content() {
        // The watch stream drops a frame whose content is the same, so a
        // change only to these lists must not compare as the same.
        let a = WorkOutlineSnapshot::unavailable("s", true, 1);
        let mut with_run = a.clone();
        with_run.external_runs = vec![crate::external_runs::ExternalRunView {
            id: "r".into(),
            space_id: "s".into(),
            work_item_id: "w".into(),
            kind: "codespace".into(),
            run_tag: "t".into(),
            codespace_name: None,
            display_name: None,
            provider: None,
            session_id: None,
            branch: None,
            owner_chat_id: None,
            created_at: 0,
            updated_at: 0,
            expected_alive: true,
            ended_at: None,
            outcome: None,
        }];
        assert!(!a.same_content_as(&with_run));
        let mut handed_back = a.clone();
        handed_back.handed_back_work_item_ids = vec!["w".into()];
        assert!(!a.same_content_as(&handed_back));
    }

    #[test]
    fn a_change_to_a_standing_role_alone_is_a_change_of_content() {
        // A Manager setting (read-only, worker model, fallback chain) changes
        // only the role row. The watch stream and the UI store drop a frame
        // whose content is the same, so this must not compare as the same.
        let role = crate::StandingRole {
            id: "manager:p".into(),
            role: crate::StandingRoleKind::Manager,
            scope_item_id: "p".into(),
            current_chat_id: Some("c".into()),
            chain: vec!["c".into()],
            fallback_chain: Vec::new(),
            state: crate::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        };
        let mut a = WorkOutlineSnapshot::unavailable("s", true, 1);
        a.standing_roles = vec![role.clone()];
        let edits: [fn(&mut crate::StandingRole); 3] = [
            |role| role.read_only = Some(false),
            |role| role.worker_model = Some(crate::StandingRoleModel { harness: "cursor".into(), model: Some("m".into()) }),
            |role| role.fallback_chain = vec![crate::StandingRoleModel { harness: "codex".into(), model: None }],
        ];
        for edit in edits {
            let mut b = a.clone();
            edit(&mut b.standing_roles[0]);
            assert!(!a.same_content_as(&b));
        }
        // A Mast-global row change alone is a new frame.
        let mut global = a.clone();
        global.mast_global_entry_count = 1;
        assert!(!a.same_content_as(&global));
        let mut same = a.clone();
        same.revision = 9;
        assert!(a.same_content_as(&same));
    }

    fn project_manager_role(chain: &[&str]) -> crate::StandingRole {
        crate::StandingRole {
            id: "manager:p".into(),
            role: crate::StandingRoleKind::Manager,
            scope_item_id: "p".into(),
            current_chat_id: chain.last().map(|chat| (*chat).to_owned()),
            chain: chain.iter().map(|chat| (*chat).to_owned()).collect(),
            fallback_chain: Vec::new(),
            state: crate::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        }
    }

    #[test]
    fn project_coordination_inference_table() {
        let project: WorkItemView =
            serde_json::from_value(json!({"id": "p", "spaceId": "s", "isProject": true})).unwrap();
        let mut snapshot = WorkOutlineSnapshot::unavailable("s", true, 1);
        // No role, or a role that never had a chat: Off.
        assert_eq!(project.effective_coordination(&snapshot), ProjectCoordination::Off);
        snapshot.standing_roles = vec![project_manager_role(&[])];
        assert_eq!(project.effective_coordination(&snapshot), ProjectCoordination::Off);
        // A role with a chain: Manager, without delegation.
        snapshot.standing_roles = vec![project_manager_role(&["c1", "c2"])];
        assert_eq!(project.effective_coordination(&snapshot), ProjectCoordination::Manager { delegate: false });
        // An explicit mode wins over the role, Off included.
        for explicit in [
            ProjectCoordination::Off,
            ProjectCoordination::Coordinator,
            ProjectCoordination::Manager { delegate: true },
        ] {
            let chosen = WorkItemView { coordination: Some(explicit), ..project.clone() };
            assert_eq!(chosen.effective_coordination(&snapshot), explicit, "{explicit:?}");
        }
        // A plain item is Off whatever it stores.
        let plain = WorkItemView { is_project: false, coordination: Some(ProjectCoordination::Coordinator), ..project };
        assert_eq!(plain.effective_coordination(&snapshot), ProjectCoordination::Off);
    }

    #[test]
    fn older_peer_decodes_project_coordination_snapshot() {
        let mut project: WorkItemView =
            serde_json::from_value(json!({"id": "p", "spaceId": "s", "isProject": true})).unwrap();
        project.coordination = Some(ProjectCoordination::Coordinator);
        let mut snapshot = WorkOutlineSnapshot::unavailable("s", true, 1);
        snapshot.items = vec![project];
        snapshot.standing_roles = vec![project_manager_role(&["c1"])];
        let mut wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(wire["items"][0]["coordination"], json!({"kind": "coordinator"}));
        // A peer from before project coordination sends no `coordination`.
        wire["items"][0].as_object_mut().unwrap().remove("coordination");
        let old: WorkOutlineSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(old.items[0].coordination, None);
        assert_eq!(old.items[0].effective_coordination(&old), ProjectCoordination::Manager { delegate: false });
    }

    #[test]
    fn unavailable_snapshot_serializes_empty_lists() {
        let value = serde_json::to_value(WorkOutlineSnapshot::unavailable("s", false, 3)).unwrap();
        assert_eq!(
            value,
            json!({
                "spaceId": "s",
                "available": false,
                "synced": false,
                "revision": 3,
                "rootWorkItemIds": [],
                "items": [],
                "assignments": [],
                "unassociatedChatIds": [],
                "externalReferences": [],
                "repairs": [],
                "instructions": [],
                "chatInstructionStates": [],
                "revisions": [],
                "executionConfigurations": [],
                "chatExecutionBindings": [],
                "executionExceptions": [],
                "userActionRequests": [],
                "instructionProposals": [],
                "spaceSettings": {"linearEnabled": false}
            })
        );
    }

    #[test]
    fn repair_wire_shapes_cover_every_variant() {
        let cases = [
            (
                WorkOutlineRepair::Malformed {
                    row_kind: "workItems".into(),
                    id: "w".into(),
                },
                json!({"type":"malformed","rowKind":"workItems","id":"w"}),
            ),
            (
                WorkOutlineRepair::MissingSpace {
                    row_kind: "workItems".into(),
                    id: "w".into(),
                },
                json!({"type":"missingSpace","rowKind":"workItems","id":"w"}),
            ),
            (
                WorkOutlineRepair::ParentMissing {
                    work_item_id: "w".into(),
                    parent_work_item_id: "p".into(),
                },
                json!({"type":"parentMissing","workItemId":"w","parentWorkItemId":"p"}),
            ),
            (
                WorkOutlineRepair::CrossSpaceParent {
                    work_item_id: "w".into(),
                    parent_work_item_id: "p".into(),
                },
                json!({"type":"crossSpaceParent","workItemId":"w","parentWorkItemId":"p"}),
            ),
            (
                WorkOutlineRepair::CycleBroken {
                    victim: "a".into(),
                    former_parent: "b".into(),
                    members: vec!["a".into(), "b".into()],
                },
                json!({"type":"cycleBroken","victim":"a","formerParent":"b","members":["a","b"]}),
            ),
            (
                WorkOutlineRepair::BadOrderKey {
                    work_item_id: "w".into(),
                },
                json!({"type":"badOrderKey","workItemId":"w"}),
            ),
            (
                WorkOutlineRepair::UnknownStatus {
                    work_item_id: "w".into(),
                },
                json!({"type":"unknownStatus","workItemId":"w"}),
            ),
            (
                WorkOutlineRepair::MissingTitle {
                    work_item_id: "w".into(),
                },
                json!({"type":"missingTitle","workItemId":"w"}),
            ),
            (
                WorkOutlineRepair::AssignmentSpaceMismatch {
                    chat_id: "c".into(),
                },
                json!({"type":"assignmentSpaceMismatch","chatId":"c"}),
            ),
            (
                WorkOutlineRepair::DanglingChat {
                    chat_id: "c".into(),
                },
                json!({"type":"danglingChat","chatId":"c"}),
            ),
            (
                WorkOutlineRepair::DanglingWorkItem {
                    chat_id: "c".into(),
                    work_item_id: "w".into(),
                },
                json!({"type":"danglingWorkItem","chatId":"c","workItemId":"w"}),
            ),
            (
                WorkOutlineRepair::OrphanReference {
                    reference_id: "r".into(),
                    work_item_id: "w".into(),
                },
                json!({"type":"orphanReference","referenceId":"r","workItemId":"w"}),
            ),
            (
                WorkOutlineRepair::OrphanInstruction {
                    instruction_id: "i".into(),
                    work_item_id: "w".into(),
                },
                json!({"type":"orphanInstruction","instructionId":"i","workItemId":"w"}),
            ),
            (
                WorkOutlineRepair::CorruptRevision {
                    revision_id: "r".into(),
                },
                json!({"type":"corruptRevision","revisionId":"r"}),
            ),
        ];
        for (repair, expected) in cases {
            round_trip(&repair, expected);
        }
    }

    #[test]
    fn watch_params_field_names_are_pinned() {
        round_trip(
            &WatchWorkOutlineParams {
                space_id: "s".into(),
            },
            json!({"spaceId":"s"}),
        );
    }

    /// One pin per mutation: exact `op` spelling plus every field name.
    #[test]
    fn mutation_field_names_are_pinned() {
        let create = WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
            space_id: "s".into(),
            parent_work_item_id: Some("p".into()),
            placement: WorkOutlinePlacement::After {
                sibling_work_item_id: "x".into(),
            },
            title: "T".into(),
            description: Some("D".into()),
            status: Some(WorkItemStatus::Active),
            operation_id: "op".into(),
        });
        round_trip(
            &create,
            json!({
                "op":"createWorkItem","spaceId":"s","parentWorkItemId":"p",
                "placement":{"type":"after","siblingWorkItemId":"x"},
                "title":"T","description":"D","status":"active","operationId":"op"
            }),
        );
        // Optional fields absent: a minimal create defaults placement to last.
        let minimal: WorkOutlineMutation = serde_json::from_value(
            json!({"op":"createWorkItem","spaceId":"s","title":"T","operationId":"op"}),
        )
        .unwrap();
        let WorkOutlineMutation::CreateWorkItem(minimal) = minimal else {
            panic!()
        };
        assert_eq!(minimal.placement, WorkOutlinePlacement::Last);
        assert!(minimal.parent_work_item_id.is_none() && minimal.status.is_none());

        round_trip(
            &WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
                work_item_id: "w".into(),
                changes: WorkItemChanges {
                    title: Some("T".into()),
                    description: FieldPatch::Clear,
                    waiting_until: FieldPatch::Unchanged,
                    waiting_reason: FieldPatch::Unchanged,
                    status: Some(WorkItemStatus::Completed),
                    inherit_parent_instructions: Some(true),
                    resolve_open_requests: false,
                    completion_request_id: None,
                    external_sync_state: None,
                    is_project: None,
                    worker_destination: FieldPatch::Unchanged,
                    task_spec: FieldPatch::Unchanged,
                    template: FieldPatch::Unchanged,
                    coordination: None,
                },
                operation_id: "op".into(),
            }),
            json!({
                "op":"updateWorkItem","workItemId":"w",
                "changes":{"title":"T","description":null,"status":"completed","inheritParentInstructions":true},
                "operationId":"op"
            }),
        );
        round_trip(
            &WorkOutlineMutation::MoveWorkItem(MoveWorkItemParams {
                work_item_id: "w".into(),
                destination_parent_work_item_id: Some("p".into()),
                placement: WorkOutlinePlacement::First,
                operation_id: "op".into(),
            }),
            json!({
                "op":"moveWorkItem","workItemId":"w","destinationParentWorkItemId":"p",
                "placement":{"type":"first"},"operationId":"op"
            }),
        );
        round_trip(
            &WorkOutlineMutation::ArchiveWorkItem(ArchiveWorkItemParams {
                work_item_id: "w".into(),
                descendant_archive_policy: DescendantArchivePolicy::ArchiveDescendants,
                operation_id: "op".into(),
            }),
            json!({
                "op":"archiveWorkItem","workItemId":"w",
                "descendantArchivePolicy":{"type":"archiveDescendants"},"operationId":"op"
            }),
        );
        round_trip(
            &WorkOutlineMutation::RestoreWorkItem(RestoreWorkItemParams {
                work_item_id: "w".into(),
                operation_id: "op".into(),
            }),
            json!({"op":"restoreWorkItem","workItemId":"w","operationId":"op"}),
        );
        round_trip(
            &WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                chat_id: "c".into(),
                work_item_id: "w".into(),
                operation_id: "op".into(),
            }),
            json!({"op":"assignChatToWorkItem","chatId":"c","workItemId":"w","operationId":"op"}),
        );
        round_trip(
            &WorkOutlineMutation::RemoveChatFromWorkItem(RemoveChatFromWorkItemParams {
                chat_id: "c".into(),
                operation_id: "op".into(),
            }),
            json!({"op":"removeChatFromWorkItem","chatId":"c","operationId":"op"}),
        );
        round_trip(
            &WorkOutlineMutation::CreateWorkItemExternalReference(
                CreateWorkItemExternalReferenceParams {
                    work_item_id: "w".into(),
                    provider: "github".into(),
                    reference_type: "pullRequest".into(),
                    external_id: "1".into(),
                    url: "https://example.com/1".into(),
                    cached_title: Some("Title".into()),
                    operation_id: "op".into(),
                },
            ),
            json!({
                "op":"createWorkItemExternalReference","workItemId":"w","provider":"github",
                "referenceType":"pullRequest","externalId":"1","url":"https://example.com/1",
                "cachedTitle":"Title","operationId":"op"
            }),
        );
        round_trip(
            &WorkOutlineMutation::RemoveWorkItemExternalReference(
                RemoveWorkItemExternalReferenceParams {
                    reference_id: "r".into(),
                    operation_id: "op".into(),
                },
            ),
            json!({"op":"removeWorkItemExternalReference","referenceId":"r","operationId":"op"}),
        );
        round_trip(
            &WorkOutlineMutation::RepairWorkOutline(RepairWorkOutlineParams {
                space_id: "s".into(),
                operation_id: "op".into(),
            }),
            json!({"op":"repairWorkOutline","spaceId":"s","operationId":"op"}),
        );
    }

    #[test]
    fn every_mutation_exposes_its_operation_id() {
        let m: WorkOutlineMutation = serde_json::from_value(
            json!({"op":"restoreWorkItem","workItemId":"w","operationId":"op-9"}),
        )
        .unwrap();
        assert_eq!(m.operation_id(), "op-9");
    }

    #[test]
    fn unknown_mutation_op_and_missing_operation_id_are_rejected() {
        assert!(serde_json::from_value::<WorkOutlineMutation>(json!({"op":"explode"})).is_err());
        assert!(
            serde_json::from_value::<WorkOutlineMutation>(
                json!({"op":"restoreWorkItem","workItemId":"w"})
            )
            .is_err()
        );
    }

    #[test]
    fn replies_are_pinned() {
        round_trip(
            &CreateWorkItemResult {
                work_item_id: "w".into(),
            },
            json!({"workItemId":"w"}),
        );
        round_trip(
            &CreateWorkItemExternalReferenceResult {
                reference_id: "r".into(),
            },
            json!({"referenceId":"r"}),
        );
        round_trip(&WorkOutlineMutateReply::default(), json!({}));
        round_trip(
            &WorkOutlineMutateReply {
                work_item_id: Some("w".into()),
                ..Default::default()
            },
            json!({"workItemId":"w"}),
        );
        assert_eq!(
            WorkOutlineMutateReply {
                work_item_id: Some("w".into()),
                ..Default::default()
            }
            .into_create_work_item()
            .unwrap()
            .work_item_id,
            "w"
        );
        assert_eq!(
            WorkOutlineMutateReply::default()
                .into_create_external_reference()
                .unwrap_err()
                .code,
            WorkOutlineErrorCode::Invalid
        );
        // A combined reply decodes as each typed result.
        let reply = json!({"workItemId":"w"});
        assert_eq!(
            serde_json::from_value::<CreateWorkItemResult>(reply)
                .unwrap()
                .work_item_id,
            "w"
        );
    }

    #[test]
    fn error_codes_use_pinned_spellings_and_wire_message_round_trips() {
        let codes = [
            (WorkOutlineErrorCode::NotFound, "notFound"),
            (WorkOutlineErrorCode::CrossSpace, "crossSpace"),
            (WorkOutlineErrorCode::Cycle, "cycle"),
            (WorkOutlineErrorCode::Projectless, "projectless"),
            (WorkOutlineErrorCode::Archived, "archived"),
            (WorkOutlineErrorCode::LimitExceeded, "limitExceeded"),
            (WorkOutlineErrorCode::OperationConflict, "operationConflict"),
            (WorkOutlineErrorCode::Invalid, "invalid"),
            (WorkOutlineErrorCode::WritesDisabled, "writesDisabled"),
            (WorkOutlineErrorCode::RevisionIntegrity, "revisionIntegrity"),
            (WorkOutlineErrorCode::Capability, "capability"),
            (WorkOutlineErrorCode::Unsupported, "unsupported"),
        ];
        for (code, name) in codes {
            assert_eq!(serde_json::to_value(code).unwrap(), json!(name));
            assert_eq!(code.as_str(), name);
            assert_eq!(WorkOutlineErrorCode::parse(name), code);
            let error = WorkOutlineError::new(code, "because: reasons");
            let wire = error.to_wire_message();
            assert_eq!(wire, format!("work-outline/{name}: because: reasons"));
            assert_eq!(WorkOutlineError::from_wire_message(&wire), Some(error));
        }
        round_trip(
            &WorkOutlineError::new(WorkOutlineErrorCode::Cycle, "would create a cycle"),
            json!({"code":"cycle","message":"would create a cycle"}),
        );
        assert_eq!(
            WorkOutlineError::from_wire_message("unknown method: X"),
            None
        );
        assert_eq!(
            WorkOutlineError::from_wire_message("work-outline/invalid"),
            Some(WorkOutlineError::new(WorkOutlineErrorCode::Invalid, ""))
        );
    }

    #[test]
    fn limits_match_the_contract() {
        assert_eq!(limits::MAX_TITLE_CHARS, 256);
        assert_eq!(limits::MAX_DESCRIPTION_CHARS, 8_000);
        assert_eq!(limits::MAX_CHILDREN_PER_PARENT, 2_000);
        assert_eq!(limits::MAX_ORDER_KEY_LEN, 64);
        const { assert!(limits::MAX_OP_UTF16_UNITS < 16 * 1024) };
    }

    #[test]
    fn approval_rules_default_to_disabled() {
        let settings: WorkOutlineSpaceSettings = serde_json::from_value(json!({})).unwrap();
        assert!(settings.approval_rules.is_empty());
        let rule: ApprovalRule = serde_json::from_value(json!({
            "id": "r", "label": "Tests", "createdBy": "user", "harness": "claude-code",
            "argvPrefix": ["cargo", "test"]
        }))
        .unwrap();
        assert!(!rule.enabled);
        assert_eq!(rule.harness, ApprovalRuleHarness::ClaudeCode);
        assert_eq!(
            serde_json::from_value::<ApprovalRule>(serde_json::to_value(&rule).unwrap()).unwrap(),
            rule
        );
        let suggestions = suggested_approval_rules("space-1");
        assert_eq!(suggestions.len(), 3);
        assert!(suggestions.iter().all(|rule| !rule.enabled));
        assert_ne!(suggestions[0].id, suggested_approval_rules("space-2")[0].id);
    }

    #[test]
    fn configured_approval_rules_fail_closed_for_older_readers() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct LegacySelector {
            #[serde(default)] enabled: bool,
            #[serde(default)] argv_prefix: Vec<String>,
            #[serde(default)] command_regex: Option<String>,
        }
        let legacy = json!({"id":"r", "label":"Tests", "createdBy":"user", "harness":"codex", "enabled":true, "argvPrefix":["cargo", "test"]});
        let mut upgraded: ApprovalRule = serde_json::from_value(legacy.clone()).unwrap();
        assert!(upgraded.enabled);
        assert_eq!(upgraded.argv_prefix, ["cargo", "test"]);
        assert!(upgraded.constraints.is_none());
        upgraded.constraints = Some(ApprovalRuleConstraints { environment: Some(vec!["CARGO_INCREMENTAL=0".into()]), repository_executable: None });
        let encoded = serde_json::to_value(&upgraded).unwrap();
        let old: LegacySelector = serde_json::from_value(encoded.clone()).unwrap();
        assert!(!old.enabled);
        assert!(old.argv_prefix.is_empty());
        assert!(old.command_regex.is_none());
        assert_eq!(serde_json::from_value::<ApprovalRule>(encoded.clone()).unwrap(), upgraded);
        // A concurrent merge can leave a legacy enabled flag beside the policy.
        // It decodes as a disabled configured rule instead of being dropped.
        let mut merged = encoded;
        merged["enabled"] = json!(true);
        let merged: ApprovalRule = serde_json::from_value(merged).unwrap();
        assert!(!merged.enabled);
        assert_eq!(merged.constraints, upgraded.constraints);
    }

    #[test]
    fn worker_context_window_defaults_to_200k_and_stays_off_the_wire_until_changed() {
        let defaults = WorkOutlineSpaceSettings::default();
        assert_eq!(defaults.worker_context_window, Some(DEFAULT_WORKER_CONTEXT_WINDOW));
        assert!(serde_json::to_value(&defaults).unwrap().get("workerContextWindow").is_none());
        // A peer that predates the field sends none and gets the default.
        let old: WorkOutlineSpaceSettings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(old.worker_context_window, Some(200_000));
        let custom = WorkOutlineSpaceSettings { worker_context_window: Some(128_000), ..defaults.clone() };
        assert_eq!(serde_json::to_value(&custom).unwrap()["workerContextWindow"], 128_000);
        let off = WorkOutlineSpaceSettings { worker_context_window: None, ..defaults };
        let wire = serde_json::to_value(&off).unwrap();
        assert!(wire["workerContextWindow"].is_null());
        assert_eq!(serde_json::from_value::<WorkOutlineSpaceSettings>(wire).unwrap(), off);
    }

    #[test]
    fn worker_call_nudge_defaults_to_150_and_stays_off_the_wire_until_changed() {
        let defaults = WorkOutlineSpaceSettings::default();
        assert_eq!(defaults.worker_call_nudge, DEFAULT_WORKER_CALL_NUDGE);
        assert!(serde_json::to_value(&defaults).unwrap().get("workerCallNudge").is_none());
        let old: WorkOutlineSpaceSettings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(old.worker_call_nudge, 150);
        let off = WorkOutlineSpaceSettings { worker_call_nudge: 0, ..defaults };
        let wire = serde_json::to_value(&off).unwrap();
        assert_eq!(wire["workerCallNudge"], 0);
        assert_eq!(serde_json::from_value::<WorkOutlineSpaceSettings>(wire).unwrap(), off);
    }

    #[test]
    fn coordinator_handoff_tokens_default_to_250k_and_stay_off_the_wire_until_changed() {
        let defaults = WorkOutlineSpaceSettings::default();
        assert_eq!(defaults.coordinator_handoff_tokens, 250_000);
        assert!(serde_json::to_value(&defaults).unwrap().get("coordinatorHandoffTokens").is_none());
        let old: WorkOutlineSpaceSettings = serde_json::from_value(json!({ "workerCallNudge": 100 })).unwrap();
        assert_eq!(old.coordinator_handoff_tokens, 250_000);
        let off = WorkOutlineSpaceSettings { coordinator_handoff_tokens: 0, ..defaults.clone() };
        let wire = serde_json::to_value(&off).unwrap();
        assert_eq!(wire["coordinatorHandoffTokens"], 0);
        assert_eq!(serde_json::from_value::<WorkOutlineSpaceSettings>(wire).unwrap(), off);
        let custom = WorkOutlineSpaceSettings { coordinator_handoff_tokens: 400_000, ..defaults };
        let wire = serde_json::to_value(&custom).unwrap();
        assert_eq!(serde_json::from_value::<WorkOutlineSpaceSettings>(wire).unwrap(), custom);
    }

    #[test]
    fn role_default_models_are_absent_by_default_and_stay_off_the_wire() {
        let defaults = WorkOutlineSpaceSettings::default();
        let wire = serde_json::to_value(&defaults).unwrap();
        assert!(
            wire.get("workerDefaultModel").is_none()
                && wire.get("managerDefaultModel").is_none()
                && wire.get("roleModelDefaults").is_none()
        );
        let old: WorkOutlineSpaceSettings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(
            (old.worker_default_model, old.manager_default_model, old.role_model_defaults.is_empty()),
            (None, None, true)
        );
        let set = WorkOutlineSpaceSettings { worker_default_model: Some("m".into()), ..defaults };
        let wire = serde_json::to_value(&set).unwrap();
        assert_eq!(wire["workerDefaultModel"], "m");
        assert_eq!(serde_json::from_value::<WorkOutlineSpaceSettings>(wire).unwrap(), set);
    }

    #[test]
    fn a_role_model_default_mutation_round_trips_and_a_field_left_out_stays_unchanged() {
        let wire = json!({
            "op": "setRoleModelDefault",
            "spaceId": "s", "workItemId": "w", "role": "worker",
            "effort": { "value": "high" }, "contextWindow": "inherit",
            "dismissed": null, "operationId": "op"
        });
        let WorkOutlineMutation::SetRoleModelDefault(p) = serde_json::from_value(wire).unwrap() else {
            panic!("a setRoleModelDefault mutation")
        };
        assert_eq!(p.role, crate::LaunchRole::Worker);
        assert_eq!(p.model, None, "a field left out is unchanged");
        assert_eq!(p.effort, Some(crate::FieldSetting::Value(crate::ReasoningLevel::High)));
        assert_eq!(p.context_window, Some(crate::FieldSetting::Inherit));
        assert_eq!(p.dismissed, FieldPatch::Clear);
        let item = WorkOutlineMutation::SetRoleModelDefault(p).operation_id().to_owned();
        assert_eq!(item, "op");
    }

    #[test]
    fn an_older_peer_snapshot_reads_the_bulk_choice_as_off() {
        // T11: a peer without `skipBulkConfirmation` decodes to an empty map,
        // so the Space Manager's switch shows off.
        let older: WorkOutlineSnapshot = serde_json::from_value(serde_json::json!({
            "spaceId": "space",
            "standingRoles": [{"id": "spaceManager:space", "role": "spaceManager", "scopeItemId": "space", "chain": [], "fallbackChain": [], "state": "idle"}],
        }))
        .unwrap();
        assert!(older.skip_bulk_confirmation.is_empty());
        assert!(!older.skips_bulk_confirmation("spaceManager:space"));
        let mut newer = older.clone();
        newer.skip_bulk_confirmation.insert("spaceManager:space".into(), true);
        let wire = serde_json::to_value(&newer).unwrap();
        assert_eq!(wire["skipBulkConfirmation"]["spaceManager:space"], true);
        assert!(serde_json::from_value::<WorkOutlineSnapshot>(wire).unwrap().skips_bulk_confirmation("spaceManager:space"));
        assert!(serde_json::to_value(&older).unwrap().get("skipBulkConfirmation").is_none(), "empty is omitted");
    }

}
