//! Work Outline service: the policy layer over the registry mutators in
//! `mast_doc::registry::work_outline` (contract `docs/internal/plans/work-outline/
//! m0-contract.md`, registry audit section 7.11).
//!
//! - `WorkOutlineMutate`: kill switch, operation-id replay protection (same
//!   id + same inputs returns the first reply without writing; same id +
//!   other inputs is `OperationConflict`), actor derivation, then one
//!   registry write. The mechanism checks (live Space, same Space,
//!   projectless, cycles, sizes, create-if-absent) run in the doc layer under
//!   the registry lock, so the check and the write are atomic.
//!
//! Replay protection is durable. An in-memory cache is the fast path; the
//! source of truth is the device-local processed-command ledger
//! (`processed_commands` in the profile `DocsStore`, shared with the chat
//! command plane, keyed globally, never pruned) under two reserved keys per
//! operation: [`ledger_operation_key`] (`work-outline:op:{operationId}`) and
//! [`ledger_inputs_key`] (`work-outline:in:{inputsHash}:{operationId}`). They
//! are claimed in the same SQLite transaction as the registry snapshot that
//! contains the write (`WorkspaceHost::work_outline_mutate`), so the ledger
//! and the registry can never disagree after a crash. Ledger TTL: none; the
//! ledger is never pruned, so an operation id is consumed for the lifetime of
//! the profile store on this device. It is device-local: the same id replayed
//! against another device's engine is guarded only by the doc layer's
//! replay-safe mutators (create-if-absent, compare-before-write).
//! - `WorkOutlineQuery`: read-only instruction questions answered from the
//!   local replica (effective instructions over the materialized tree,
//!   revision lookup with integrity, revision comparison of two intact
//!   revisions) and, from Milestone 3, `resolveExecutionConfiguration`
//!   (whole-row resolution; validation is the device-routed
//!   `ValidateExecutionConfiguration` method in `crate::execution_scope`).
//!   Not gated by the kill switch.
//! - `configureExecution` (Milestone 3) is an ordinary `WorkOutlineMutate`
//!   operation: kill switch, replay ledger, shape-only checks in the doc
//!   layer (paths may live on another device, so no filesystem access).
//! - [`WorkOutlineService::capture_chat_execution_binding`]: the engine
//!   entry point the Milestone 3 start workflow calls once per launch.
//! - Milestone 4: every mutation takes its originating actor
//!   ([`WorkOutlineService::mutate_as`]); `WorkOutlineMutate` over RPC is the
//!   local user's ([`WorkOutlineService::mutate`]). Agent actors are checked
//!   against the narrow agent policy ([`WorkOutlineService::authorize_agent`],
//!   contract section 8) inside the registry lock, after the replay check (a
//!   replay writes nothing). [`WorkOutlineService::agent_context`] is what an
//!   agent may read.
//! - `WatchWorkOutline(spaceId)`: driven by the registry change counter
//!   (WATCH_PREVIEWS pattern): coalesce bursts, skip the recompute when no
//!   row kind the outline reads changed (a per-kind registry generation;
//!   when unsure, recompute), clone inputs under the lock and materialize
//!   off the async runtime (both in `spawn_blocking`), emit only frames
//!   whose content changed, stamp a per-stream monotone `revision`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use mast_proto::work_outline::{
    DISABLE_WRITES_ENV, WorkOutlineErrorCode, derive_id, external_reference_id, roles,
};
use mast_proto::work_outline_instructions::{
    InstructionRevisionIntegrity, compare_instruction_revisions,
};
use mast_proto::{
    WorkOutlineActor, WorkOutlineActorKind, WorkOutlineError, WorkOutlineMutateReply,
    WorkOutlineMutation, WorkOutlineQueryRequest, WorkOutlineQueryResponse, WorkOutlineSnapshot,
};

use crate::workspace_host::WorkspaceHost;

/// How many recent operation ids the replay cache remembers.
const RECENT_OPERATIONS: usize = 4_096;
/// Coalescing window after a registry change: a burst of `rows` frames or
/// seen-marker writes becomes one recompute.
const COALESCE: Duration = Duration::from_millis(75);

/// The kill switch is on when the env var is set to anything but empty/`0`.
pub fn writes_disabled() -> bool {
    std::env::var(DISABLE_WRITES_ENV)
        .map(|value| {
            let value = value.trim();
            !value.is_empty() && value != "0"
        })
        .unwrap_or(false)
}

#[derive(Default)]
struct RecentOperations {
    order: VecDeque<String>,
    replies: HashMap<String, (String, WorkOutlineMutateReply)>,
}

impl RecentOperations {
    fn get(&self, operation_id: &str) -> Option<&(String, WorkOutlineMutateReply)> {
        self.replies.get(operation_id)
    }

    fn insert(&mut self, operation_id: String, hash: String, reply: WorkOutlineMutateReply) {
        if self.replies.contains_key(&operation_id) {
            return;
        }
        if self.order.len() >= RECENT_OPERATIONS
            && let Some(oldest) = self.order.pop_front()
        {
            self.replies.remove(&oldest);
        }
        self.order.push_back(operation_id.clone());
        self.replies.insert(operation_id, (hash, reply));
    }
}

/// Prefix of every Work Outline key in the processed-command ledger.
pub const LEDGER_KEY_PREFIX: &str = "work-outline:";

/// Ledger key recording that `operation_id` was applied on this device.
pub fn ledger_operation_key(operation_id: &str) -> String {
    format!("{LEDGER_KEY_PREFIX}op:{operation_id}")
}

/// Ledger key recording the inputs `operation_id` was applied with (the hash
/// is fixed-width hex, so the key is unambiguous).
pub fn ledger_inputs_key(inputs_hash: &str, operation_id: &str) -> String {
    format!("{LEDGER_KEY_PREFIX}in:{inputs_hash}:{operation_id}")
}

/// The reply of an already-applied mutation, recomputed without touching the
/// registry: every id a mutation returns is derived from its inputs.
fn replay_reply(mutation: &WorkOutlineMutation) -> WorkOutlineMutateReply {
    match mutation {
        WorkOutlineMutation::CreateWorkItem(p) => WorkOutlineMutateReply {
            work_item_id: Some(derive_id(&p.operation_id, roles::ITEM)),
            ..Default::default()
        },
        WorkOutlineMutation::ImportWorkItemTemplate(p) => WorkOutlineMutateReply {
            template_id: Some(p.template_id.clone().unwrap_or_else(|| derive_id(&p.operation_id, roles::TEMPLATE))),
            ..Default::default()
        },
        WorkOutlineMutation::CreateWorkItemExternalReference(p) => WorkOutlineMutateReply {
            reference_id: Some(external_reference_id(
                &p.work_item_id,
                &p.provider,
                &p.reference_type,
                &p.external_id,
            )),
            ..Default::default()
        },
        WorkOutlineMutation::UpsertExternalRun(p) => WorkOutlineMutateReply {
            external_run_id: Some(mast_proto::external_run_id(&p.work_item_id, &p.run_tag)),
            ..Default::default()
        },
        WorkOutlineMutation::CreateWorkItemInstruction(p) => WorkOutlineMutateReply {
            instruction_id: Some(derive_id(&p.operation_id, roles::INSTRUCTION)),
            ..Default::default()
        },
        WorkOutlineMutation::CreateInstructionRevision(p) => WorkOutlineMutateReply {
            revision_id: Some(derive_id(&p.operation_id, roles::REVISION)),
            ..Default::default()
        },
        WorkOutlineMutation::ApplyInstructionRevision(p) => WorkOutlineMutateReply {
            application_id: Some(derive_id(&p.operation_id, roles::APPLICATION)),
            ..Default::default()
        },
        WorkOutlineMutation::KeepInstructionSession(p) => WorkOutlineMutateReply {
            application_id: Some(derive_id(&p.operation_id, roles::APPLICATION)),
            ..Default::default()
        },
        WorkOutlineMutation::CreateUserActionRequest(p) => WorkOutlineMutateReply {
            user_action_request_id: Some(derive_id(&p.operation_id, roles::REQUEST)),
            ..Default::default()
        },
        WorkOutlineMutation::UpdateUserActionRequest(p) => WorkOutlineMutateReply {
            user_action_request_id: Some(p.user_action_request_id.clone()),
            ..Default::default()
        },
        WorkOutlineMutation::ProposeWorkItemInstruction(p) => WorkOutlineMutateReply {
            proposal_id: Some(derive_id(&p.operation_id, roles::PROPOSAL)),
            ..Default::default()
        },
        WorkOutlineMutation::ApproveWorkItemInstructionProposal(p) => WorkOutlineMutateReply {
            instruction_id: Some(derive_id(&p.proposal_id, roles::INSTRUCTION)),
            ..Default::default()
        },
        WorkOutlineMutation::SaveWorkItemTemplate(p) => WorkOutlineMutateReply {
            template_id: Some(
                p.template_id
                    .clone()
                    .unwrap_or_else(|| derive_id(&p.operation_id, roles::TEMPLATE)),
            ),
            ..Default::default()
        },
        WorkOutlineMutation::ProposeDirective(p) => WorkOutlineMutateReply {
            directive_id: Some(derive_id(&p.operation_id, mast_proto::directives::roles::DIRECTIVE)),
            ..Default::default()
        },
        WorkOutlineMutation::ExpireDirective(p) => WorkOutlineMutateReply {
            directive_id: Some(p.directive_id.clone()),
            ..Default::default()
        },
        WorkOutlineMutation::RetireDirectiveCopy(p) => WorkOutlineMutateReply {
            directive_copy_id: Some(p.copy_id.clone()),
            ..Default::default()
        },
        WorkOutlineMutation::DismissDirectiveCopy(p) => WorkOutlineMutateReply {
            directive_copy_id: Some(p.copy_id.clone()),
            ..Default::default()
        },
        WorkOutlineMutation::RecordDirectiveCopy(p) => WorkOutlineMutateReply {
            directive_copy_id: Some(derive_id(&p.operation_id, mast_proto::directives::roles::COPY)),
            ..Default::default()
        },
        WorkOutlineMutation::RecordDirectiveSetRevision(p) => WorkOutlineMutateReply {
            directive_set_revision_id: Some(derive_id(
                &p.operation_id,
                mast_proto::directives::roles::SET_REVISION,
            )),
            ..Default::default()
        },
        _ => WorkOutlineMutateReply::default(),
    }
}

/// This device's delivery record for a Chat it hosts (what
/// `keepInstructionSession` keeps): `None` = not hosted here or no record.
pub type KeptSessionResolver = std::sync::Arc<
    dyn Fn(&str) -> Option<Option<mast_proto::InstructionRevisionPin>> + Send + Sync,
>;

/// Last materialized watch snapshot. Keep just one strong reference beyond
/// live subscriptions so inactive Spaces cannot accumulate in the engine.
struct CachedWatchOutline {
    key: (u64, bool),
    marker: (u64, u64, bool),
    snapshot: WorkOutlineSnapshot,
}

/// The engine's Work Outline surface (one per `EngineRpc`).
pub struct WorkOutlineService {
    workspace: WorkspaceHost,
    /// Serializes check-then-apply so two concurrent calls with one
    /// operation id cannot both pass the replay check.
    gate: Mutex<RecentOperations>,
    last_watch: Arc<Mutex<Option<Arc<CachedWatchOutline>>>>,
    kept_session: Mutex<Option<KeptSessionResolver>>,
    workflow_pack: crate::workflow_pack_service::WorkflowPackService,
}

/// What a project manager's step may touch, re-checked by the registry
/// writer under its lock so a concurrent move or hand-off cannot slip a
/// target out of the project between the check and the write.
#[derive(Debug, Clone, Default)]
pub struct ManagerGuard {
    pub chat_id: String,
    /// The project item the role is scoped to.
    pub root: String,
    /// Items that must be at or below `root`.
    pub inside: Vec<String>,
    /// Items that must be strictly below `root`.
    pub strict: Vec<String>,
    /// Chats a step reassigns: each must be assigned inside `root` right now.
    pub chats: Vec<String>,
    /// The one item (the project) a bulk approval request may be raised on.
    pub request_item: Option<String>,
    /// `(op, item, expected)` of the step: re-counted against the current tree
    /// under the lock (a create counts the template it expands under its
    /// parent), and refused if `step_plan_digest` no longer equals `expected`
    /// (the preview's digest; empty = unchecked).
    pub effects: Vec<(String, String, String)>,
    /// The batch's shared budget: the step is refused if it would affect more
    /// than what is left, and its effects are debited once it commits.
    pub budget: Option<std::sync::Arc<crate::admin::BatchBudget>>,
    /// A Space Manager's step: the whole Space is in reach, so `root` and the
    /// scope lists are unused (`request_item` must be an item of the Space). The writer re-checks that the chat still holds
    /// the Space's live Space Manager role, then the plan and the budget.
    pub space_manager: bool,
}

/// Digest of what a step will touch. The preview binds the approval to it and
/// the writer re-checks it under its lock, so the same count over different
/// items, or the same shape under different template rules, does not keep an
/// old approval.
///
/// An archive or restore binds the ids of its whole subtree. A template apply
/// binds the template's full content and every row of the subtree it can adopt
/// or rewrite (id, title, rule node, flags, destination and instructions), and a
/// create binds its parent's template content, since that decides what the new
/// item expands to.
pub fn step_plan_digest(snapshot: &WorkOutlineSnapshot, op: &str, item_id: &str) -> String {
    use sha2::{Digest, Sha256};
    fn subtree(snapshot: &WorkOutlineSnapshot, id: &str, depth: usize, out: &mut Vec<String>) {
        out.push(id.to_owned());
        if depth > snapshot.items.len() {
            return;
        }
        if let Some(item) = snapshot.item(id) {
            for child in &item.child_ids {
                subtree(snapshot, child, depth + 1, out);
            }
        }
    }
    let mut ids = vec![item_id.to_owned()];
    let mut text = format!("{op}|{}", step_effects(snapshot, op, item_id));
    match op {
        "archive" | "restore" => {
            ids.clear();
            subtree(snapshot, item_id, 0, &mut ids);
        }
        "template_apply" | "create" => {
            let item = snapshot.item(item_id);
            let template = match op {
                "create" => item.and_then(|i| i.container_template.as_ref()),
                _ => item.and_then(|i| i.container_template.as_ref()).or_else(|| {
                    item.and_then(|i| i.parent_work_item_id.as_deref())
                        .and_then(|parent| snapshot.item(parent))
                        .and_then(|parent| parent.container_template.as_ref())
                }),
            };
            text.push_str(&format!("|tpl:{}", template.and_then(|t| serde_json::to_string(t).ok()).unwrap_or_default()));
            if op == "template_apply" {
                ids.clear();
                subtree(snapshot, item_id, 0, &mut ids);
                ids.sort();
                for id in &ids {
                    let Some(row) = snapshot.item(id) else { continue };
                    let instructions: Vec<String> = snapshot
                        .instructions
                        .iter()
                        .filter(|i| i.work_item_id.as_deref() == Some(id.as_str()))
                        .map(|i| format!("{}={}", i.id, i.text))
                        .collect();
                    // The planner reads live structure: where the row sits (parent,
                    // sibling order), whether it is archived, and what it says.
                    text.push_str(&format!(
                        "|row:{id}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
                        row.parent_work_item_id.as_deref().unwrap_or(""),
                        row.order_key,
                        row.archived_at.is_some(),
                        row.title,
                        row.template_node_id.as_deref().unwrap_or(""),
                        row.is_project,
                        row.worker_destination_id.as_deref().unwrap_or(""),
                        row.child_ids.join(","),
                        instructions.join(";"),
                    ));
                }
            } else if let Some(parent) = item {
                // A create lands last among the parent's children: their order
                // and status are inputs too.
                for child in parent.child_ids.iter().filter_map(|id| snapshot.item(id)) {
                    text.push_str(&format!("|kid:{}:{}:{}", child.id, child.order_key, child.archived_at.is_some()));
                }
            }
        }
        _ => {}
    }
    ids.sort();
    text.push_str(&format!("|ids:{}", ids.join(",")));
    format!("{:x}", Sha256::digest(text))
}

/// Items one step affects against `snapshot`: an archive or restore covers the
/// whole subtree, and a template apply puts the template's nodes under each
/// child (a child following its parent's template gets one copy). A
/// conservative count: it never undercounts what the writer will touch.
pub fn step_effects(snapshot: &WorkOutlineSnapshot, op: &str, item_id: &str) -> usize {
    fn subtree(snapshot: &WorkOutlineSnapshot, id: &str, depth: usize) -> usize {
        let Some(item) = snapshot.item(id) else { return 1 };
        if depth > snapshot.items.len() {
            return 1;
        }
        1 + item.child_ids.iter().map(|c| subtree(snapshot, c, depth + 1)).sum::<usize>()
    }
    match op {
        "archive" | "restore" => subtree(snapshot, item_id, 0),
        // A new child under a container template expands the template under it.
        "create" => snapshot
            .item(item_id)
            .and_then(|parent| parent.container_template.as_ref())
            .map_or(1, |template| template.root.node_count()),
        "template_apply" => {
            let Some(item) = snapshot.item(item_id) else { return 1 };
            match &item.container_template {
                Some(template) => item.child_ids.len().max(1) * template.root.node_count(),
                None => item
                    .parent_work_item_id
                    .as_deref()
                    .and_then(|parent| snapshot.item(parent))
                    .and_then(|parent| parent.container_template.as_ref())
                    .map_or(1, |template| template.root.node_count()),
            }
        }
        _ => 1,
    }
}

impl ManagerGuard {
    pub fn verify(
        &self,
        doc: &mast_doc::RegistryDoc,
        space_id: &str,
        synced: bool,
    ) -> Result<usize, WorkOutlineError> {
        if self.space_manager {
            if doc.space_manager_space_of_chat(&self.chat_id).as_deref() != Some(space_id) {
                return Err(WorkOutlineError::unauthorized(
                    "the Space Manager role was turned off or handed off; nothing was changed",
                ));
            }
            let snapshot = doc.work_outline_snapshot(space_id, synced);
            if self.request_item.as_ref().is_some_and(|item| snapshot.item(item).is_none()) {
                return Err(WorkOutlineError::unauthorized("approval requests belong on an item of the Space"));
            }
            return self.charge(&snapshot);
        }
        let holds = doc.standing_role_of_chat(&self.chat_id).is_some_and(|role| {
            role.role == mast_proto::StandingRoleKind::Manager && role.scope_item_id == self.root
        });
        if !holds {
            return Err(WorkOutlineError::unauthorized(
                "the manager role was handed off or ended; nothing was changed",
            ));
        }
        let snapshot = doc.work_outline_snapshot(space_id, synced);
        if snapshot.item(&self.root).is_none_or(|item| item.archived_at.is_some()) {
            return Err(WorkOutlineError::unauthorized("the managed project no longer exists"));
        }
        let outside = |id: &String, strict: bool| {
            snapshot.item(id).is_none()
                || !snapshot.is_within(&self.root, id)
                || (strict && *id == self.root)
        };
        if self.inside.iter().any(|id| outside(id, false)) || self.strict.iter().any(|id| outside(id, true)) {
            return Err(WorkOutlineError::unauthorized(
                "a target is no longer inside the managed project; nothing was changed",
            ));
        }
        // A chat being reassigned must be in the project as of this write,
        // not as of the call's opening snapshot.
        let chat_outside = |chat: &String| {
            !snapshot.assignments.iter().any(|a| {
                a.chat_id == *chat
                    && a.work_item_id.as_deref().is_some_and(|item| snapshot.is_within(&self.root, item))
            })
        };
        if self.chats.iter().any(chat_outside) {
            return Err(WorkOutlineError::unauthorized(
                "a chat is no longer assigned inside the managed project; nothing was changed",
            ));
        }
        if let Some(item) = &self.request_item
            && (*item != self.root || snapshot.item(item).is_none())
        {
            return Err(WorkOutlineError::unauthorized("approval requests belong on the managed project item"));
        }
        self.charge(&snapshot)
    }

    /// Last, because it reserves: the step may affect no more items than the
    /// batch has left. Reserved before the write (and persisted), so a crash
    /// after it can only over-count; the caller refunds if the write does not
    /// commit.
    fn charge(&self, snapshot: &WorkOutlineSnapshot) -> Result<usize, WorkOutlineError> {
        if self
            .effects
            .iter()
            .any(|(op, item, expected)| !expected.is_empty() && step_plan_digest(snapshot, op, item) != *expected)
        {
            return Err(WorkOutlineError::unauthorized(
                "the items this step affects changed since the preview; ask again. Nothing was changed",
            ));
        }
        let charge: usize = self.effects.iter().map(|(op, item, _)| step_effects(snapshot, op, item)).sum();
        if let Some(budget) = &self.budget
            && !budget.reserve(charge)
        {
            return Err(WorkOutlineError::unauthorized(
                "the change affects more items than were approved, or its budget could not be saved; ask again. Nothing was changed",
            ));
        }
        Ok(charge)
    }

    /// Give back a reservation whose write did not commit.
    pub fn refund(&self, charge: usize) {
        if let Some(budget) = &self.budget {
            budget.refund(charge);
        }
    }
}

impl WorkOutlineService {
    /// Workflow pack import previews, applies, undo and receipts.
    pub fn workflow_pack(&self) -> &crate::workflow_pack_service::WorkflowPackService {
        &self.workflow_pack
    }

    /// Whether an operation is already in the replay cache or durable ledger.
    pub(crate) fn operation_was_applied(&self, operation_id: &str) -> bool {
        self.gate.lock().unwrap_or_else(|error| error.into_inner()).get(operation_id).is_some()
            || self.workspace.ledger_holds(&ledger_operation_key(operation_id))
    }
    pub fn new(workspace: WorkspaceHost) -> Self {
        Self {
            workflow_pack: crate::workflow_pack_service::WorkflowPackService::new(workspace.clone()),
            workspace,
            gate: Mutex::new(RecentOperations::default()),
            last_watch: Arc::default(),
            kept_session: Mutex::new(None),
        }
    }

    /// Test seam: force later replay checks through the durable ledger.
    #[doc(hidden)]
    pub fn clear_recent_for_test(&self) {
        *self.gate.lock().unwrap_or_else(|e| e.into_inner()) = RecentOperations::default();
    }

    /// Wire the host's delivery record (engine assembly). Without it,
    /// `keepInstructionSession` keeps the reported Execution Session.
    pub fn set_kept_session_resolver(&self, resolver: KeptSessionResolver) {
        *self.kept_session.lock().unwrap_or_else(|e| e.into_inner()) = Some(resolver);
    }

    /// The local user on this device (every RPC `WorkOutlineMutate` call).
    pub fn local_user(&self) -> WorkOutlineActor {
        WorkOutlineActor {
            kind: WorkOutlineActorKind::User,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        }
    }

    /// This device's background writer (the Linear linked-item sync): never
    /// marks user-modified fields and never overwrites them.
    pub fn system_actor(&self) -> WorkOutlineActor {
        WorkOutlineActor {
            kind: WorkOutlineActorKind::System,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        }
    }

    /// An agent acting for `chat_id` on this device (optionally from one
    /// message), the actor agent tools pass to [`Self::mutate_as`].
    pub fn agent_actor(&self, chat_id: &str, message_id: Option<&str>) -> WorkOutlineActor {
        WorkOutlineActor {
            kind: WorkOutlineActorKind::Agent,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: Some(chat_id.to_owned()),
            message_id: message_id.map(str::to_owned),
        }
    }

    /// Handle one `WorkOutlineMutate` RPC call: the local user's write.
    pub fn mutate(
        &self,
        mutation: &WorkOutlineMutation,
    ) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
        self.mutate_as(mutation, &self.local_user())
    }

    /// True if a prior successful inventory creation must not be recreated
    /// after the user removed its task.
    pub(crate) fn inventory_creation_recorded(&self, operation_id: &str) -> bool {
        self.gate.lock().unwrap_or_else(|e| e.into_inner()).get(operation_id).is_some()
            || self.workspace.ledger_holds(&ledger_operation_key(operation_id))
    }

    /// Apply inventory creation with the destination checked under the same
    /// registry lock as the mutation and the standard replay ledger.
    pub(crate) fn mutate_inventory_create(&self, mutation: &WorkOutlineMutation, project_id: &str) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
        if writes_disabled() {
            return Err(WorkOutlineError::new(WorkOutlineErrorCode::WritesDisabled, "Work Outline changes are turned off on this device"));
        }
        let operation_id = mutation.operation_id().to_owned();
        let hash = mast_doc::registry::work_outline::inputs_hash(mutation);
        let conflict = || WorkOutlineError::new(WorkOutlineErrorCode::OperationConflict, "operationId was already used for a different change");
        let mut recent = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((stored, reply)) = recent.get(&operation_id) {
            return if *stored == hash { Ok(reply.clone()) } else { Err(conflict()) };
        }
        let operation_key = ledger_operation_key(&operation_id);
        let inputs_key = ledger_inputs_key(&hash, &operation_id);
        if self.workspace.ledger_holds(&operation_key) {
            if !self.workspace.ledger_holds(&inputs_key) { return Err(conflict()); }
            let reply = replay_reply(mutation);
            recent.insert(operation_id, hash, reply.clone());
            return Ok(reply);
        }
        let reply = self.workspace.work_outline_inventory_create(mutation, &self.local_user(), project_id, &[operation_key, inputs_key])?;
        recent.insert(operation_id, hash, reply.clone());
        Ok(reply)
    }

    /// Whether an agent acting for Chat `actor_chat_id` may perform
    /// `mutation` (contract section 8), from the local replica: its assigned
    /// item and descendants for children and status (`active` / `completed`
    /// only, never `resolveOpenRequests`), associating only its own Chat
    /// within its Space, requests on its assigned item with itself as origin
    /// and resolving requests it raised, and proposals for its item, its
    /// parent, or its Space root. Everything else is `unauthorized`.
    /// [`Self::mutate_as`] re-checks under the registry lock, so this is a
    /// preflight for agent tools, not a substitute.
    pub fn authorize_agent(
        &self,
        actor_chat_id: &str,
        mutation: &WorkOutlineMutation,
    ) -> Result<(), WorkOutlineError> {
        self.workspace
            .authorize_agent_work_outline(actor_chat_id, mutation)
    }

    /// What an agent acting for `chat_id` may read: its assigned item (as
    /// materialized, with effective status and rollups), the item's effective
    /// instructions, and the open requests the Chat raised. `unauthorized`
    /// when the Chat is missing, projectless, or not associated with a live
    /// item.
    pub fn agent_context(
        &self,
        chat_id: &str,
    ) -> Result<mast_proto::AgentWorkItemContext, WorkOutlineError> {
        let denied = |message: &str| WorkOutlineError::unauthorized(message);
        let chat = self
            .workspace
            .chat(chat_id)
            .ok()
            .flatten()
            .ok_or_else(|| denied("The agent's Chat no longer exists"))?;
        let space_id = chat
            .space_id
            .filter(|s| !s.is_empty())
            .ok_or_else(|| denied("The agent's Chat is not in a project"))?;
        let snapshot = self.snapshot(&space_id);
        self.agent_context_in(chat_id, &space_id, &snapshot)
    }

    /// [`Self::agent_context`] over a snapshot the caller already built for
    /// `space_id` (the Chat's Space), so one read materializes once.
    pub fn agent_context_in(
        &self,
        chat_id: &str,
        space_id: &str,
        snapshot: &WorkOutlineSnapshot,
    ) -> Result<mast_proto::AgentWorkItemContext, WorkOutlineError> {
        let denied = |message: &str| WorkOutlineError::unauthorized(message);
        let work_item_id = snapshot
            .assignments
            .iter()
            .find(|a| {
                a.chat_id == chat_id
                    && a.state == mast_proto::WorkItemChatAssignmentState::Associated
            })
            .and_then(|a| a.work_item_id.clone())
            .ok_or_else(|| denied("The agent's Chat is not associated with a work item"))?;
        let work_item = snapshot
            .item(&work_item_id)
            .cloned()
            .ok_or_else(|| denied("The agent's Chat is not associated with a work item"))?;
        Ok(mast_proto::AgentWorkItemContext {
            chat_id: chat_id.to_owned(),
            effective_instructions: snapshot.effective_instructions(&work_item_id),
            open_user_action_requests: snapshot
                .user_action_requests
                .iter()
                .filter(|r| r.chat_id == chat_id && r.is_open())
                .cloned()
                .collect(),
            space_id: space_id.to_owned(),
            work_item,
        })
    }

    /// The reply of `mutation` if an earlier attempt already committed it
    /// (the same replay check `mutate_as` makes), else `None`.
    pub fn committed_reply(&self, mutation: &WorkOutlineMutation) -> Option<WorkOutlineMutateReply> {
        let operation_id = mutation.operation_id().to_owned();
        let recent = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, reply)) = recent.get(&operation_id) {
            return Some(reply.clone());
        }
        drop(recent);
        self.workspace
            .ledger_holds(&ledger_operation_key(&operation_id))
            .then(|| replay_reply(mutation))
    }

    /// Apply one mutation as `actor` (kill switch, replay ledger, then one
    /// registry write). Agent actors (`kind: agent`, `chatId` required) are
    /// authorized under the registry lock by the doc layer; user actors are
    /// unchanged.
    pub fn mutate_as(
        &self,
        mutation: &WorkOutlineMutation,
        actor: &WorkOutlineActor,
    ) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
        self.mutate_as_admin(mutation, actor, None)
    }

    /// [`Self::mutate_as`] for an agent with a live admin grant on
    /// `admin_space` (checked by the caller at this call).
    pub fn mutate_as_admin(
        &self,
        mutation: &WorkOutlineMutation,
        actor: &WorkOutlineActor,
        admin_space: Option<&str>,
    ) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
        self.mutate_guarded(mutation, actor, admin_space, None)
    }

    /// [`Self::mutate_as_admin`] with a manager guard that the registry
    /// writer re-checks under its own lock, immediately before the write.
    pub fn mutate_guarded(
        &self,
        mutation: &WorkOutlineMutation,
        actor: &WorkOutlineActor,
        admin_space: Option<&str>,
        guard: Option<&ManagerGuard>,
    ) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
        self.mutate_guarded_with_receipt(mutation, actor, admin_space, guard).map(|(reply, _)| reply)
    }

    /// Returns whether this invocation committed the operation rather than replaying it.
    pub(crate) fn mutate_guarded_with_receipt(
        &self,
        mutation: &WorkOutlineMutation,
        actor: &WorkOutlineActor,
        admin_space: Option<&str>,
        guard: Option<&ManagerGuard>,
    ) -> Result<(WorkOutlineMutateReply, bool), WorkOutlineError> {
        if writes_disabled() {
            return Err(WorkOutlineError::new(
                WorkOutlineErrorCode::WritesDisabled,
                "Work Outline changes are turned off on this device",
            ));
        }
        let operation_id = mutation.operation_id().to_owned();
        let hash = mast_doc::registry::work_outline::inputs_hash(mutation);
        let persist = || -> Result<(), WorkOutlineError> {
            if matches!(mutation, WorkOutlineMutation::SetProjectCoordination(_) | WorkOutlineMutation::SetContainerTemplate(_))
                || matches!(mutation, WorkOutlineMutation::UpdateWorkItem(update)
                    if update.changes.coordination.is_some() || update.changes.is_project == Some(false))
            {
                self.workspace.persist_registry_now().map_err(|error| {
                    WorkOutlineError::new(WorkOutlineErrorCode::Invalid, error.to_string())
                })?;
            }
            Ok(())
        };
        let conflict = || {
            WorkOutlineError::new(
                WorkOutlineErrorCode::OperationConflict,
                "operationId was already used for a different change",
            )
        };
        let mut recent = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((stored, reply)) = recent.get(&operation_id) {
            return if *stored == hash {
                persist()?;
                Ok((reply.clone(), false))
            } else {
                Err(conflict())
            };
        }
        let operation_key = ledger_operation_key(&operation_id);
        let inputs_key = ledger_inputs_key(&hash, &operation_id);
        if self.workspace.ledger_holds(&operation_key) {
            if !self.workspace.ledger_holds(&inputs_key) {
                return Err(conflict());
            }
            let reply = replay_reply(mutation);
            recent.insert(operation_id, hash, reply.clone());
            return Ok((reply, false));
        }
        let keys = [operation_key, inputs_key];
        let reply = match mutation {
            // The target is the host's delivery record, read before the
            // registry lock (it may touch the journal sidecar on disk).
            WorkOutlineMutation::KeepInstructionSession(p) => {
                let resolver = self
                    .kept_session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let kept = resolver.and_then(|resolve| resolve(&p.chat_id));
                (self.workspace.work_outline_keep_session(p, kept, actor, &keys)?, true)
            }
            _ => self
                .workspace
                .work_outline_mutate_admin_with_receipt(mutation, actor, admin_space, guard, &keys)?,
        };
        recent.insert(operation_id, hash, reply.0.clone());
        persist()?;
        Ok(reply)
    }

    /// Handle one `WorkOutlineQuery` call.
    ///
    /// - `resolveEffectiveInstructions`: the item's effective instructions
    ///   over this Space's materialized (repaired) tree; `notFound` for an
    ///   unknown item or a suppressed Space.
    /// - `getInstructionRevision`: the revision with its integrity flag (a
    ///   corrupt revision is returned flagged, not as an error).
    /// - `compareInstructionRevisions`: both revisions must exist and verify
    ///   (`revisionIntegrity` otherwise).
    pub fn query(
        &self,
        query: &WorkOutlineQueryRequest,
    ) -> Result<WorkOutlineQueryResponse, WorkOutlineError> {
        let not_found = |what: &str| {
            WorkOutlineError::new(WorkOutlineErrorCode::NotFound, format!("{what} not found"))
        };
        let revision = |id: &str| {
            self.workspace
                .instruction_revision(id)
                .ok_or_else(|| not_found("Instruction revision"))
        };
        match query {
            WorkOutlineQueryRequest::ResolveEffectiveInstructions { work_item_id } => {
                let space_id = self
                    .workspace
                    .work_item_space(work_item_id)
                    .ok_or_else(|| not_found("Work item"))?;
                let snapshot = self.snapshot(&space_id);
                if snapshot.item(work_item_id).is_none() {
                    return Err(not_found("Work item"));
                }
                Ok(WorkOutlineQueryResponse::ResolveEffectiveInstructions(
                    snapshot.effective_instructions(work_item_id),
                ))
            }
            WorkOutlineQueryRequest::ResolveExecutionConfiguration { scope } => {
                Ok(WorkOutlineQueryResponse::ResolveExecutionConfiguration(
                    self.workspace.resolve_execution(scope)?,
                ))
            }
            WorkOutlineQueryRequest::GetInstructionRevision { revision_id } => Ok(
                WorkOutlineQueryResponse::GetInstructionRevision(revision(revision_id)?),
            ),
            WorkOutlineQueryRequest::CompareInstructionRevisions {
                source_revision_id,
                target_revision_id,
            } => {
                let source = revision(source_revision_id)?;
                let target = revision(target_revision_id)?;
                for view in [&source, &target] {
                    if view.integrity != InstructionRevisionIntegrity::Ok {
                        return Err(WorkOutlineError::new(
                            WorkOutlineErrorCode::RevisionIntegrity,
                            format!(
                                "Instruction revision {} failed its integrity check",
                                view.id
                            ),
                        ));
                    }
                }
                let comparison = compare_instruction_revisions(&source.body, &target.body)?;
                Ok(WorkOutlineQueryResponse::CompareInstructionRevisions {
                    source_revision_id: source_revision_id.clone(),
                    target_revision_id: target_revision_id.clone(),
                    comparison,
                })
            }
        }
    }

    /// Capture the resolved execution configuration a Chat launches with
    /// (contract 6.2; written once, keyed by Chat id). The start workflow
    /// calls this with its `operationId` before queueing the first Turn.
    /// Replay-safe without the ledger: the row itself records the operation
    /// id and an inputs hash, so a retry with the same id and snapshot is a
    /// no-op on any device, while another id or snapshot is
    /// `operationConflict`. Honors the kill switch. Returns whether a write
    /// was enqueued.
    pub fn capture_chat_execution_binding(
        &self,
        chat_id: &str,
        resolved: &mast_proto::ResolvedExecutionConfiguration,
        operation_id: &str,
    ) -> Result<bool, WorkOutlineError> {
        if writes_disabled() {
            return Err(WorkOutlineError::new(
                WorkOutlineErrorCode::WritesDisabled,
                "Work Outline changes are turned off on this device",
            ));
        }
        let actor = WorkOutlineActor {
            kind: WorkOutlineActorKind::User,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        };
        self.workspace
            .capture_chat_execution_binding(chat_id, resolved, operation_id, &actor)
    }

    /// The current snapshot of one Space (revision 0).
    pub fn snapshot(&self, space_id: &str) -> WorkOutlineSnapshot {
        let _span = crate::perf_probe::span("work_outline.snapshot");
        let inputs = self.workspace.work_outline_inputs(space_id);
        mast_doc::materialize_work_outline(space_id, &inputs)
    }

    /// `WatchWorkOutline`: the current snapshot first, then one frame per
    /// content change. Ends when the registry host goes away.
    pub fn watch(&self, space_id: String) -> BoxStream<'static, serde_json::Value> {
        struct State {
            workspace: WorkspaceHost,
            changes: tokio::sync::watch::Receiver<u64>,
            space_id: String,
            last: Option<Arc<CachedWatchOutline>>,
            shared: Arc<Mutex<Option<Arc<CachedWatchOutline>>>>,
            /// Inputs marker of the last recompute.
            marker: Option<(u64, u64, bool)>,
            revision: u64,
        }
        let state = State {
            changes: self.workspace.watch_changes(),
            workspace: self.workspace.clone(),
            space_id,
            last: None,
            shared: self.last_watch.clone(),
            marker: None,
            revision: 0,
        };
        futures::stream::unfold(state, |mut state| async move {
            loop {
                if state.last.is_some() {
                    state.changes.changed().await.ok()?;
                    tokio::time::sleep(COALESCE).await;
                    state.changes.borrow_and_update();
                    // Nothing the outline reads changed (devices, pins,
                    // seen markers, …): no recompute.
                    if state.marker
                        == Some(state.workspace.work_outline_inputs_marker(&state.space_id)) {
                        continue;
                    }
                }
                let workspace = state.workspace.clone();
                let space_id = state.space_id.clone();
                #[cfg(feature = "startup-bench")]
                let queued = std::time::Instant::now();
                let shared = state.shared.clone();
                let frame = tokio::task::spawn_blocking(move || {
                    #[cfg(feature = "startup-bench")]
                    eprintln!("BENCH phase | outline_blocking_queue | ms={:.3}", queued.elapsed().as_secs_f64() * 1000.0);
                    #[cfg(feature = "startup-bench")]
                    let outline_started = std::time::Instant::now();
                    #[cfg(feature = "startup-bench")]
                    eprintln!("BENCH event | outline_build_start | us={}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros());
                    let _span = crate::perf_probe::span("work_outline.watch.materialize");
                    let previous = shared.lock().unwrap_or_else(|e| e.into_inner()).clone()
                        .filter(|entry| entry.snapshot.space_id == space_id);
                    let Some((key, marker, inputs)) = workspace.outline_inputs_since(
                        &space_id, previous.as_ref().map(|entry| entry.key),
                    ) else {
                        return previous.expect("an unchanged key came from a cached frame");
                    };
                    let snapshot = mast_doc::materialize_work_outline(&space_id, &inputs);
                    #[cfg(feature = "startup-bench")]
                    eprintln!("BENCH phase | outline_snapshot | ms={:.3}", outline_started.elapsed().as_secs_f64() * 1000.0);
                    let frame = Arc::new(CachedWatchOutline { key, marker, snapshot });
                    let previous = shared.lock().unwrap_or_else(|e| e.into_inner()).replace(frame.clone());
                    drop(previous);
                    frame
                })
                .await
                .ok()?;
                state.marker = Some(frame.marker);
                if state
                    .last
                    .as_ref()
                    .is_some_and(|last| last.snapshot.same_content_as(&frame.snapshot))
                {
                    continue;
                }
                state.revision += 1;
                #[cfg(feature = "startup-bench")]
                let serialization_started = std::time::Instant::now();
                let mut value = serde_json::to_value(&frame.snapshot).ok()?;
                value["revision"] = state.revision.into();
                #[cfg(feature = "startup-bench")]
                eprintln!("BENCH phase | outline_to_value | ms={:.3} bytes={}", serialization_started.elapsed().as_secs_f64() * 1000.0, serde_json::to_vec(&value).map_or(0, |bytes| bytes.len()));
                #[cfg(feature = "startup-bench")]
                eprintln!("BENCH event | outline_value_ready | us={}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros());
                state.last = Some(frame);
                return Some((value, state));
            }
        })
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_operations_evict_oldest_first() {
        let mut recent = RecentOperations::default();
        for i in 0..RECENT_OPERATIONS + 1 {
            recent.insert(
                format!("op-{i}"),
                "h".into(),
                WorkOutlineMutateReply::default(),
            );
        }
        assert!(recent.get("op-0").is_none());
        assert!(recent.get("op-1").is_some());
        assert_eq!(recent.replies.len(), RECENT_OPERATIONS);
    }
}
