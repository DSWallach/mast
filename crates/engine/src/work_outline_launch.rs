//! Work Outline launch (Milestone 3 stage 2): `CreateChatForWorkItem` and
//! `ContinueChatForWorkItem` (contract section 4; idempotency audit section
//! 7; execution audit section 5.4).
//!
//! `createChatForWorkItem` is ONE recoverable, idempotent workflow whose
//! state is derived from durable facts (no journal):
//!
//! 1. claim the operation's inputs in the device-local processed-command
//!    ledger (`work-outline:launch:{op}` + `work-outline:launch-in:{hash}:
//!    {op}`), so a replay with other inputs is `operationConflict`;
//! 2. resolve the effective execution configuration (the captured binding
//!    when a previous attempt got that far, else the item's resolution or the
//!    deliberate override, plus the worktree choice: an existing worktree, or
//!    a new `.worktrees/<label>/<slug>` created idempotently for this
//!    operation), validate it on this (owning) device, and check the
//!    harness's instruction capability. Nothing is written before this
//!    passes, and it re-runs on every retry;
//! 3. create the Chat (`derive_id(op, "chat")`) in the item's Space with
//!    `cwd` = the validated execution root (never retargeted later);
//! 4. assign it (only if no assignment exists: a user's later reassignment is
//!    never stomped);
//! 5. capture the execution binding (keyed by Chat id, carries `op`);
//! 6. `createInstructionRevision` (`derive_id(op, "revision")`) and
//!    `applyInstructionRevision` (`derive_id(op, "application")`, reason
//!    `launch`, turn boundary = the first message id);
//! 7. queue the first Turn LAST: `runWithInstructions` pinned to that
//!    revision, command id `derive_id(op, "command")`, message id
//!    `derive_id(op, "message")`. The session doc dedupes the command id and
//!    the processed ledger dedupes execution, so there is exactly one Run.
//!
//! Every step reads before it writes, so a retry after a crash at any step
//! completes the missing ones without duplicates.

use std::path::Path;
use std::sync::{Arc, Mutex};

use mast_doc::{RowState, SessionCommandPayload, SessionCommandStatus};
use mast_proto::work_outline::{WorkOutlineErrorCode, derive_id, roles};
use mast_proto::{
    ApplyInstructionRevisionParams, AssignChatToWorkItemParams, ChatConfig, RemoveChatFromWorkItemParams,
    ContinueChatForWorkItemParams, ContinueChatForWorkItemReply, CreateChatForWorkItemParams,
    CreateChatForWorkItemReply, CreateInstructionRevisionParams, ExecutionHostCapabilities,
    ExecutionOverride, ExecutionScope, ExecutionValidationError, InstructionApplicationReason,
    InstructionRevisionPin, InstructionTurnBoundary, RepositoryBinding,
    ResolvedExecutionConfiguration, RunRequest, SandboxLevel, ValidatedExecution,
    WorkItemLaunchState, WorkItemPrompt, WorkOutlineActor, WorkOutlineActorKind, WorkOutlineError,
    WorkOutlineMutation, WorktreeChoice,
};
use serde::Serialize;

use crate::EngineError;
use crate::doc_host::DocHost;
use crate::coordination_tier as lead_role;
use crate::handoff_roles::{AutomaticHandoff, PendingHandoff, RoleObservations};
use crate::path_leases;
use crate::execution_scope::{
    ExecutionScopeService, canonical_lenient, describe_repository, rejection_message,
};
use crate::sessions::SessionsEngine;
use crate::workspace_host::WorkspaceHost;

mod mast_manager_launch;
mod space_manager_launch;

/// Shared deterministic launch identities, including standalone scheduled chats.
pub(crate) fn scheduled_id(operation: &str, role: &str) -> String {
    derive_id(operation, role)
}

/// Standalone variant of the normal durable launch path. Intent and immutable
/// inputs are persisted by the scheduler before this is called. Each step is
/// idempotent, including the first message and command across a crash/retry.
pub(crate) fn launch_scheduled_chat(
    workspace: &WorkspaceHost,
    host: &DocHost,
    sessions: &SessionsEngine,
    run: &mast_proto::ScheduledRun,
) -> Result<(), EngineError> {
    let chat_id = run
        .chat_id
        .as_deref()
        .ok_or_else(|| EngineError::Other("Missing scheduled chat identity".into()))?;
    let draft = &run.snapshot;
    let request = prompt_request(
        &WorkItemPrompt {
            text: crate::scheduled_tasks::results::prompt_with_contract(run),
            attachments: vec![],
        },
        Some(&draft.config),
        &draft.cwd,
    );
    // Check before the first write, like an item launch: a run that cannot
    // start leaves no chat behind to become its task's latest run.
    let item = match draft.work_item_id.as_deref() {
        Some(item) => Some((
            item,
            validate_scheduled_item(workspace, host, sessions, run, chat_id, item, &request)?,
        )),
        None => None,
    };
    let parent = match (draft.space_id.as_deref(), draft.work_item_id.as_deref()) {
        (Some(space), Some(item)) => {
            let snapshot = mast_doc::materialize_work_outline(space, &workspace.work_outline_inputs(space));
            // The firewall holds for scheduled runs: an item inside a live
            // Lead's slice reports to that Lead, anything else to the Manager.
            let chats = workspace.read_chats().unwrap_or_default();
            // Routing goes to the deepest live role whose scope holds the item.
            let lead = crate::coordination_tier::deepest_live_role(&workspace.standing_roles(), &snapshot, &|id| chats.iter().any(|c| c.id == id && !c.archived), item, Some(item))
                .filter(|role| role.role != mast_proto::StandingRoleKind::Manager)
                .and_then(|role| role.current_chat_id);
            lead.or_else(|| {
                snapshot.project_root(item).and_then(|project| workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &project.id))
            })
        }
        _ => None,
    };
    workspace.create_scheduled_chat(
        chat_id,
        draft.space_id.as_deref(),
        draft.config.clone(),
        draft.cwd.clone(),
        mast_proto::ScheduledChat {
            task_id: run.task_id.clone(),
            task_name: draft.name.clone(),
            session_created_at: Some(run.created_at),
            run_id: run.id.clone(),
            output: draft.output,
            write_to_notion: draft.write_to_notion,
            ..Default::default()
        },
        parent,
    )?;
    if workspace.chat(chat_id)?.is_some_and(|c| c.title.is_none()) {
        workspace.rename_chat(chat_id, &draft.name)?;
    }
    let message_id = scheduled_id(&run.id, roles::MESSAGE);
    let command_id = scheduled_id(&run.id, roles::COMMAND);
    let payload = match item {
        Some((item, deliver)) => {
            scheduled_item_payload(workspace, run, chat_id, item, &message_id, request, deliver)?
        }
        None => SessionCommandPayload::Run {
            request,
            message_id,
        },
    };
    host.queue_command_with_id(chat_id, &command_id, payload)?;
    Ok(())
}

/// The checks an item launch makes before writing anything: Work Outline
/// writes are on, the item still exists, and the harness can receive its
/// instructions when the run delivers them. Returns whether it delivers:
/// the same stable decision as an item launch, so a revision this run
/// already created means it delivers, whatever the item holds now.
fn validate_scheduled_item(
    workspace: &WorkspaceHost,
    host: &DocHost,
    sessions: &SessionsEngine,
    run: &mast_proto::ScheduledRun,
    chat_id: &str,
    work_item_id: &str,
    request: &RunRequest,
) -> Result<bool, EngineError> {
    if crate::work_outline::writes_disabled() {
        return Err(EngineError::Other(
            "Work Outline changes are turned off on this device".into(),
        ));
    }
    let space = workspace
        .work_item_space(work_item_id)
        .ok_or_else(|| EngineError::Other("The task's work item was deleted".into()))?;
    let deliver = workspace.registry_row_state(
        mast_doc::KIND_INSTRUCTION_REVISIONS,
        &derive_id(&run.id, roles::REVISION),
    ) != RowState::Absent
        || !mast_doc::materialize_work_outline(&space, &workspace.work_outline_inputs(&space))
            .effective_instructions(work_item_id)
            .entries
            .is_empty();
    if deliver
        && let mast_harness::InstructionSupport::Unsupported { reason, .. } =
            sessions.instruction_support(host.harness_for_request(chat_id, request))?
    {
        return Err(EngineError::Other(format!(
            "This harness cannot receive the work item's instructions: {reason}"
        )));
    }
    Ok(deliver)
}

/// Attach a scheduled run to its task's work item (steps 4 and 6 of the item
/// launch, with the run as the operation) and pick the first Turn's payload:
/// pinned to the item's instructions when `deliver`. Replay-safe: a retry
/// finds the assignment, revision and application it already wrote.
fn scheduled_item_payload(
    workspace: &WorkspaceHost,
    run: &mast_proto::ScheduledRun,
    chat_id: &str,
    work_item_id: &str,
    message_id: &str,
    request: RunRequest,
    deliver: bool,
) -> Result<SessionCommandPayload, EngineError> {
    let failed = |e: WorkOutlineError| EngineError::Other(e.message);
    let actor = WorkOutlineActor {
        kind: WorkOutlineActorKind::User,
        device_id: workspace.device_id().to_owned(),
        chat_id: None,
        message_id: None,
    };
    let assigned = workspace
        .registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id)
        .is_some_and(|row| !row.deleted);
    if !assigned {
        workspace
            .work_outline_mutate(
                &WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                    chat_id: chat_id.to_owned(),
                    work_item_id: work_item_id.to_owned(),
                    operation_id: derive_id(&run.id, roles::ASSIGNMENT),
                }),
                &actor,
                &[],
            )
            .map_err(failed)?;
    }
    if !deliver {
        return Ok(SessionCommandPayload::Run {
            request,
            message_id: message_id.to_owned(),
        });
    }
    let revision_id = workspace
        .work_outline_mutate(
            &WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
                work_item_id: work_item_id.to_owned(),
                operation_id: run.id.clone(),
                role: None,
                base_revision_id: None,
                directives: false,
            }),
            &actor,
            &[],
        )
        .and_then(|reply| reply.into_revision_id())
        .map_err(failed)?;
    workspace
        .work_outline_mutate(
            &WorkOutlineMutation::ApplyInstructionRevision(ApplyInstructionRevisionParams {
                chat_id: chat_id.to_owned(),
                revision_id: revision_id.clone(),
                reason: InstructionApplicationReason::Launch,
                turn_boundary: Some(InstructionTurnBoundary {
                    message_id: Some(message_id.to_owned()),
                }),
                operation_id: run.id.clone(),
            }),
            &actor,
            &[],
        )
        .map_err(failed)?;
    let revision = workspace
        .instruction_revision(&revision_id)
        .ok_or_else(|| EngineError::Other("The launch instruction revision is missing".into()))?;
    Ok(SessionCommandPayload::RunWithInstructions {
        request,
        message_id: message_id.to_owned(),
        instructions: InstructionRevisionPin {
            revision_id,
            revision_hash: revision.body.hash.clone(),
        },
        context_reset_confirmed: false,
    })
}

/// Branch prefix of worker worktrees. Not `mast/`, so `is_owned_branch` is false.
const WORK_BRANCH_PREFIX: &str = "work/";
/// How many fresh attempts a same-key hand-off retry runs after dead
/// successors before it reuses the last one.
pub(crate) const MAX_HAND_OFF_ATTEMPTS: u32 = 32;

/// The operation of fresh attempt `n` of hand-off `operation`.
fn hand_off_attempt(operation: &str, n: u32) -> String {
    derive_id(operation, &format!("hand-off-attempt-{n}"))
}

/// Every operation a hand-off with `operation` can run under: its own, then
/// each fresh attempt in order.
pub(crate) fn hand_off_attempts(operation: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once(operation.to_owned()).chain((1..=MAX_HAND_OFF_ATTEMPTS).map(move |n| hand_off_attempt(operation, n)))
}

/// Rename a new worker worktree's branch `<slug>` to `work/<slug>`.
fn move_to_work_branch(worktree: &Path, slug: &str) -> Result<(), String> {
    let target = format!("{WORK_BRANCH_PREFIX}{slug}");
    match crate::chat_workspace_plan::current_branch(worktree) {
        Some(current) if current == target => Ok(()),
        Some(current) if current == slug => {
            let output = mast_harness::git_command()
                .args(["branch", "-m", slug, &target])
                .current_dir(worktree)
                .output()
                .map_err(|e| format!("failed to spawn git: {e}"))?;
            output.status.success().then_some(()).ok_or_else(|| {
                String::from_utf8_lossy(&output.stderr).trim().to_owned()
            })
        }
        // Someone checked out another branch: leave it alone.
        _ => Ok(()),
    }
}

fn worker_branch_name(issue: Option<&str>, title: &str) -> String {
    let issue = issue.map(crate::chat_workspace_plan::kebab_case).filter(|s| !s.is_empty());
    let mut title = crate::chat_workspace_plan::kebab_case(title);
    if let Some(prefix) = issue.as_deref() {
        if title == prefix { title.clear(); }
        else if let Some(rest) = title.strip_prefix(&format!("{prefix}-")) { title = rest.to_owned(); }
    }
    title.truncate(title.len().min(48));
    let title = title.trim_end_matches('-');
    match (issue, title.is_empty()) {
        (Some(issue), false) => format!("{issue}-{title}"),
        (Some(issue), true) => issue,
        (None, false) => title.to_owned(),
        (None, true) => "worker".to_owned(),
    }
}

#[cfg(test)]
#[test]
fn worker_branch_names_include_the_issue_and_title() {
    assert_eq!(worker_branch_name(Some("ENG-123"), "ENG-123 · Fix login"), "eng-123-fix-login");
    assert_eq!(worker_branch_name(None, "Repair login"), "repair-login");
    assert_eq!(worker_branch_name(None, "!!!"), "worker");
}

/// Ledger key: this device accepted `operationId` for a launch.
pub(crate) fn ledger_launch_key(operation_id: &str) -> String {
    format!(
        "{}launch:{operation_id}",
        crate::work_outline::LEDGER_KEY_PREFIX
    )
}

/// Ledger key: the inputs `operationId` was accepted with.
fn ledger_launch_inputs_key(inputs_hash: &str, operation_id: &str) -> String {
    format!(
        "{}launch-in:{inputs_hash}:{operation_id}",
        crate::work_outline::LEDGER_KEY_PREFIX
    )
}

fn manager_recovery_key(alias: &str, original: &str) -> String {
    format!(
        "{}manager-handoff-recovery:{alias}:{}",
        crate::work_outline::LEDGER_KEY_PREFIX,
        derive_id(original, "manager-handoff-alias"),
    )
}

/// Ledger key: this operation is about to create the worktree at `path`
/// (claimed BEFORE `git worktree add`, so a retry can tell its own worktree
/// from someone else's).
/// The ledger record of the exact checkout a launch created at `path`
/// (the ledger is a key set, so the checkout id is part of the key). A retry
/// adopts the path only when this record names the checkout found there.
fn ledger_worktree_checkout_key(operation_id: &str, path: &Path, checkout_id: &str) -> String {
    let role = format!("worktree-checkout:{}:{checkout_id}", path.display());
    format!(
        "{}launch-wt-checkout:{}",
        crate::work_outline::LEDGER_KEY_PREFIX,
        derive_id(operation_id, &role)
    )
}

fn ledger_worktree_key(operation_id: &str, path: &Path) -> String {
    let role = format!("worktree:{}", path.display());
    format!(
        "{}launch-wt:{}",
        crate::work_outline::LEDGER_KEY_PREFIX,
        derive_id(operation_id, &role)
    )
}

/// A completed workflow step, for crash injection in tests: the workflow
/// fails right AFTER the named step is durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchStep {
    /// Inputs claimed, configuration validated, capability checked.
    Validated,
    ChatCreated,
    Assigned,
    BindingCaptured,
    WorkersTransferred,
    /// A reopened Manager operation is durably bound to the original launch.
    ManagerRecoveryClaimed,
    RevisionCreated,
    RevisionApplied,
    /// The provisional chat, its binding and records are saved (role launches).
    RegistryPersisted,
    TurnQueued,
    /// The new Chat holds the standing role (role launches only).
    RoleAdopted,
}

fn error(code: WorkOutlineErrorCode, message: impl Into<String>) -> WorkOutlineError {
    WorkOutlineError::new(code, message)
}

fn conflict(message: impl Into<String>) -> WorkOutlineError {
    error(WorkOutlineErrorCode::OperationConflict, message)
}

fn read_only_unsupported(harness: mast_proto::HarnessId) -> WorkOutlineError {
    error(
        WorkOutlineErrorCode::Capability,
        format!("{harness:?} cannot enforce the read-only sandbox; use Claude Code or Codex"),
    )
}

fn engine_error(err: EngineError) -> WorkOutlineError {
    error(WorkOutlineErrorCode::Invalid, err.to_string())
}

/// A validation failure as a Work Outline error (`invalid` with the
/// `execution-scope:<code>: …` rejection text).
fn validation_error(errors: &[ExecutionValidationError]) -> WorkOutlineError {
    error(WorkOutlineErrorCode::Invalid, rejection_message(errors))
}

/// The launch role stored for a new chat. A hand-off successor takes the standing
/// role its source holds, or the review role its source was stamped with; otherwise the launch parameters name it (a coordinator
/// for a source with no standing role). A user start names none.
fn chat_launch_role(
    workspace: &crate::WorkspaceHost,
    hand_off_source: Option<&str>,
    p: &CreateChatForWorkItemParams,
) -> Option<mast_proto::LaunchRole> {
    hand_off_source
        .and_then(|source| workspace.standing_role_of_chat(source))
        .map(|standing| mast_proto::LaunchRole::of_standing_role(standing.role))
        .or_else(|| {
            let stored = hand_off_source.and_then(|source| workspace.chat_launch_role(source))?;
            match stored.as_str() {
                "verifier" => Some(mast_proto::LaunchRole::Verifier),
                "reviewer" => Some(mast_proto::LaunchRole::Reviewer),
                _ => None,
            }
        })
        .or_else(|| crate::model_defaults::launch_role(p))
}

/// A plain worker launch (no role, not a hand-off) is the only kind a Lead's
/// Worker limits apply to. A reviewer routed to a Lead or Coordinator reads
/// and reports; it is not one of its Workers.
fn hand_off_free(p: &CreateChatForWorkItemParams, hand_off: bool) -> bool {
    !hand_off && p.standing_role.is_none() && p.launch_role != Some(mast_proto::LaunchRole::Reviewer)
}

fn same_path(a: &str, b: &str) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && canonical_lenient(Path::new(a)) == canonical_lenient(Path::new(b))
}

/// A Lead or Coordinator launched on a project whose coordination is not Coordinator.
pub(crate) const PROJECT_ROLE_REFUSAL: &str =
    "A Lead or Coordinator takes a work item inside a project; a project takes a Coordinator only when its coordination is Coordinator";

/// The role's name as a person reads it, with what it belongs to.
fn role_phrase(kind: mast_proto::StandingRoleKind) -> &'static str {
    use mast_proto::StandingRoleKind as K;
    match kind {
        K::Manager => "This project's Manager",
        K::Lead => "This item's Lead",
        K::Coordinator => "This item's Coordinator",
        K::Assistant => "This Space's Assistant",
        K::SpaceManager => "This Space's Space Manager",
        K::Reviewer => "This item's Reviewer",
        K::Verifier => "This item's Verifier",
    }
}

/// What a start is told when the role already has a chat: which chat holds
/// it, whether that chat is live, and what the caller can do instead. The
/// message was not sent, so the dialog keeps its text.
fn role_already_started(kind: mast_proto::StandingRoleKind, holder: &str, state: &str) -> String {
    format!(
        "{} already started in chat {holder} ({state}); your message wasn't sent. Open that chat or message it (send_message); \
         to give the role to a new chat, hand off from it (hand_off_orchestrator); to give it to a chat that already exists, \
         move it (move_standing_role).",
        role_phrase(kind),
    )
}

fn check_operation_id(operation_id: &str) -> Result<(), WorkOutlineError> {
    let ok = !operation_id.is_empty()
        && operation_id.chars().count() <= mast_proto::work_outline::limits::MAX_OPERATION_ID_CHARS
        && operation_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
    if ok {
        Ok(())
    } else {
        Err(error(
            WorkOutlineErrorCode::Invalid,
            "operationId must be 1-64 characters of letters, digits, '-', '_', '.', ':'",
        ))
    }
}

fn check_prompt(prompt: &WorkItemPrompt) -> Result<(), WorkOutlineError> {
    if prompt.text.trim().is_empty() && prompt.attachments.is_empty() {
        return Err(error(WorkOutlineErrorCode::Invalid, "The prompt is empty"));
    }
    Ok(())
}

/// The inputs a launch's `operationId` is bound to (everything but the id
/// and the routing hint).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaunchInputs<'a> {
    work_item_id: &'a str,
    initial_prompt: &'a WorkItemPrompt,
    config: &'a Option<ChatConfig>,
    execution_override: &'a Option<ExecutionOverride>,
    worktree_choice: &'a Option<WorktreeChoice>,
    /// Omitted when absent, so a user launch's hash never changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_chat_id: &'a Option<String>,
    /// Likewise omitted when absent: an operation id used for a role launch
    /// cannot be replayed as a plain one.
    #[serde(skip_serializing_if = "Option::is_none")]
    standing_role: &'a Option<mast_proto::StandingRoleKind>,
    /// Omitted when absent, so a launch that names no role keeps its hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    launch_role: &'a Option<mast_proto::LaunchRole>,
    /// Explicit archive choices are part of a user hand-off operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    hand_off_archive: Option<bool>,
}

fn launch_inputs_hash(p: &CreateChatForWorkItemParams, archive: Option<bool>) -> String {
    mast_doc::registry::work_outline::inputs_hash(&LaunchInputs {
        work_item_id: &p.work_item_id,
        initial_prompt: &p.initial_prompt,
        config: &p.config,
        execution_override: &p.execution_override,
        worktree_choice: &p.worktree_choice,
        parent_chat_id: &p.parent_chat_id,
        standing_role: &p.standing_role,
        launch_role: &p.launch_role,
        hand_off_archive: archive,
    })
}

/// The history header to put before a hand-off prompt, empty when the prompt
/// is a seed that already opens with it.
fn history_header_prefix(prompt: &str) -> String {
    if prompt.trim_start().starts_with(mast_proto::HANDOFF_HISTORY_HEADER) {
        String::new()
    } else {
        format!("{}\n\n", mast_proto::HANDOFF_HISTORY_HEADER)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum HandOffOrigin<'a> {
    User {
        archive: Option<bool>,
        observed_roles: &'a crate::handoff_roles::RoleObservations,
        automatic: bool,
    },
    Agent,
}

impl HandOffOrigin<'_> {
    fn archive_choice(self) -> Option<bool> {
        match self {
            Self::User { archive, .. } => archive,
            Self::Agent => None,
        }
    }
}

/// The launch workflow and Turn continuation. Cheap to clone.
#[derive(Clone)]
pub struct WorkItemLaunchService {
    workspace: WorkspaceHost,
    doc_host: DocHost,
    sessions: SessionsEngine,
    execution_scope: ExecutionScopeService,
    /// Serializes launches so two concurrent calls with one operation id
    /// cannot interleave their steps.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// Sources whose automatic hand-off is mid-launch, including its one-second
    /// settle wait. A second automatic order for one of them is ignored.
    settling: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Test hook: fail right after this step.
    fault: Arc<Mutex<Option<LaunchStep>>>,
    /// The work items of the Leads each paired device last reported holding.
    /// They count against a project's Lead limit with the local Leads; the
    /// engine refreshes a device's entry whenever it admits a Lead.
    peer_leads: Arc<Mutex<std::collections::HashMap<String, Vec<String>>>>,
    /// Quota broker consulted before a worker launch (set once by the RPC
    /// surface; absent on bare services, where launches are never held back).
    quota: Arc<Mutex<Option<Arc<dyn LaunchQuotaGate>>>>,
    /// Set by integration tests whose fake harnesses have no provider to read.
    quota_off: Arc<std::sync::atomic::AtomicBool>,
    /// Operations whose caller named the harness or model: balanced failover
    /// leaves them where they were asked while that provider fits.
    explicit_routes: Arc<Mutex<std::collections::HashSet<String>>>,
}

/// Marks an operation's route as the caller's own choice until dropped.
pub(crate) struct ExplicitRoute {
    set: Arc<Mutex<std::collections::HashSet<String>>>,
    operation_id: String,
}

impl Drop for ExplicitRoute {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.operation_id);
    }
}

/// Asks the quota broker whether a worker may start on a harness.
#[async_trait::async_trait]
pub(crate) trait LaunchQuotaGate: Send + Sync {
    /// The broker's decision, with the reservation it took for the launch (if any).
    async fn admit(
        &self,
        harness: mast_proto::HarnessId,
        model: Option<&str>,
        allow_reroute: bool,
        read_only: bool,
        space_id: &str,
        work_items: &[String],
    ) -> (crate::quota_probes::LaunchQuota, Option<crate::quota_probes::LaunchReservation>);

    /// The "ignore quota limits" override covering a launch under
    /// `work_items` (innermost first) in `space_id`, if one is active.
    fn override_for(
        &self,
        _space_id: &str,
        _work_items: &[String],
    ) -> Option<crate::quota_settings::QuotaOverride> {
        None
    }
}

/// What a launch attempt holds from the quota broker: a reservation to give
/// back if the launch fails, and the provider move to report if it succeeds.
#[derive(Default)]
struct QuotaTicket {
    reservation: Option<crate::quota_probes::LaunchReservation>,
    /// The override note for the launch detail, when one applied.
    override_note: Option<String>,
    /// The note for a launch the broker moved: what the balancer chose and why.
    rerouted: Option<String>,
    /// What the caller asked for, when the broker moved the launch.
    requested: Option<(mast_proto::HarnessId, Option<String>, Option<mast_proto::ReasoningLevel>)>,
    /// Why a launch the balancer would have moved stayed where it was asked.
    kept: Option<String>,
}

impl QuotaTicket {
    /// A failed launch frees its share at once, so a retry under the same
    /// operation id does not count twice and the next worker is not refused
    /// for a launch that never ran.
    fn release(&mut self) {
        if let Some(reservation) = self.reservation.take() {
            reservation.release();
        }
    }
}

/// A standing-role chat created provisionally: its marker, and whether it
/// keeps its parent link (a Lead does; its Manager is the parent).
struct ProvisionalRole {
    tag: String,
    keeps_parent: bool,
}

/// Marks a source as mid-launch until dropped.
struct SettlingSource {
    set: Arc<Mutex<std::collections::HashSet<String>>>,
    source: String,
}

impl SettlingSource {
    /// `None` when the source is already marked.
    fn enter(set: &Arc<Mutex<std::collections::HashSet<String>>>, source: &str) -> Option<Self> {
        set.lock().unwrap_or_else(|e| e.into_inner()).insert(source.to_owned())
            .then(|| Self { set: set.clone(), source: source.to_owned() })
    }
}

impl Drop for SettlingSource {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.source);
    }
}

impl WorkItemLaunchService {
    pub(crate) async fn lock_launch(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.gate.lock().await
    }
    #[cfg(debug_assertions)]
    pub(crate) async fn test_gate(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock_launch().await
    }
    pub fn new(
        workspace: WorkspaceHost,
        doc_host: DocHost,
        sessions: SessionsEngine,
        execution_scope: ExecutionScopeService,
    ) -> Self {
        Self {
            workspace,
            doc_host,
            sessions,
            execution_scope,
            gate: Arc::new(tokio::sync::Mutex::new(())),
            settling: Arc::default(),
            fault: Arc::new(Mutex::new(None)),
            peer_leads: Arc::new(Mutex::new(std::collections::HashMap::new())),
            quota: Arc::new(Mutex::new(None)),
            quota_off: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            explicit_routes: Arc::default(),
        }
    }

    #[cfg(debug_assertions)]
    pub(crate) fn test_disable_quota(&self) {
        self.quota_off.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Route worker launches through the quota broker. The first call wins.
    pub(crate) fn set_quota_gate(&self, gate: Arc<dyn LaunchQuotaGate>) {
        self.quota
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(gate);
    }

    /// Replace the engine's own gate, which `assemble` already installed.
    #[cfg(test)]
    pub(crate) fn force_quota_gate(&self, gate: Arc<dyn LaunchQuotaGate>) {
        *self.quota.lock().unwrap_or_else(|e| e.into_inner()) = Some(gate);
    }

    /// Mark `operation_id`'s harness and model as named by the caller for as
    /// long as the guard lives (around the launch call).
    pub(crate) fn mark_explicit_route(&self, operation_id: &str) -> ExplicitRoute {
        self.explicit_routes.lock().unwrap_or_else(|e| e.into_inner()).insert(operation_id.to_owned());
        ExplicitRoute { set: self.explicit_routes.clone(), operation_id: operation_id.to_owned() }
    }

    fn route_is_explicit(&self, operation_id: &str) -> bool {
        self.explicit_routes.lock().unwrap_or_else(|e| e.into_inner()).contains(operation_id)
    }

    /// The quota broker's say on a plain worker launch (a child chat: no role,
    /// hand-off or schedule). Over the cap, `BalancedFailover` moves the launch
    /// to the provider with the most headroom if the route is still unbound.
    /// A refused launch can be retried under the same operation id.
    async fn quota_checked(
        &self,
        p: &CreateChatForWorkItemParams,
        chat_id: &str,
        snapshot: &mast_proto::work_outline::WorkOutlineSnapshot,
        ticket: &mut QuotaTicket,
    ) -> Result<Option<CreateChatForWorkItemParams>, WorkOutlineError> {
        let Some(gate) = self
            .quota
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|_| !self.quota_off.load(std::sync::atomic::Ordering::SeqCst))
        else {
            return Ok(None);
        };
        if p.parent_chat_id.is_none() || p.standing_role.is_some() {
            return Ok(None);
        }
        let existing = self.workspace.chat(chat_id).map_err(engine_error)?;
        let allow_reroute = existing.is_none() && p.account_id.is_none();
        let mut resumed = None;
        if let Some(chat) = existing {
            // A registry row can survive a failure before the first command
            // was queued. A replay that won't reissue its command is free.
            let message_id = derive_id(&p.operation_id, roles::MESSAGE);
            let (command, landed) = self
                .doc_host
                .message_command_state(chat_id, &message_id)
                .map_err(engine_error)?;
            if landed
                || command.is_some_and(|entry| {
                    !matches!(
                        entry.status,
                        SessionCommandStatus::Rejected | SessionCommandStatus::Expired
                    )
                })
            {
                return Ok(None);
            }
            if let Some(config) = chat.config {
                let mut retry = p.clone();
                retry.config = Some(config);
                resumed = Some(retry);
            }
        }
        let Some(config) = resumed.as_ref().unwrap_or(p).config.as_ref() else {
            return Ok(None);
        };
        // An unsupported read-only request is a capability error, not a quota
        // one: refuse it before the broker is asked or a reservation is taken.
        let read_only = config.sandbox == SandboxLevel::ReadOnly;
        if read_only && !mast_harness::capabilities(config.harness).read_only {
            return Err(read_only_unsupported(config.harness));
        }
        let work_items = crate::quota_override::work_item_chain(snapshot, &p.work_item_id);
        ticket.override_note = gate
            .override_for(&snapshot.space_id, &work_items)
            .map(|entry| crate::quota_override::note(&entry, Some(snapshot)));
        let (quota, reservation) = gate
            .admit(
                config.harness,
                config.model.as_deref(),
                allow_reroute,
                read_only,
                &snapshot.space_id,
                &work_items,
            )
            .await;
        ticket.reservation = reservation;
        match quota {
            crate::quota_probes::LaunchQuota::Proceed => Ok(resumed),
            #[cfg(test)]
            crate::quota_probes::LaunchQuota::Refuse(why) => {
                Err(error(WorkOutlineErrorCode::LimitExceeded, why))
            }
            // A review runs on the reviewer its dispatch recorded and chose for
            // family independence; moving it would leave the record wrong and
            // a retry's stored config on another harness. It stays there while
            // that harness fits under its hard cap, and otherwise waits.
            crate::quota_probes::LaunchQuota::Reroute(_, why)
                if p.launch_role == Some(mast_proto::LaunchRole::Reviewer) =>
            {
                if why.pinned_fits {
                    tracing::info!(target: "usage", harness = ?config.harness, why = %why.detail, "quota failover skipped for a reviewer");
                    return Ok(resumed);
                }
                Err(error(
                    WorkOutlineErrorCode::LimitExceeded,
                    format!(
                        "The reviewer's harness {:?} cannot take the review yet; it starts when it can. {}",
                        config.harness, why.detail
                    ),
                ))
            }
            crate::quota_probes::LaunchQuota::Reroute(harness, why) => {
                use crate::failover_tier::{harness_name, level_name};
                let from = harness_name(config.harness);
                // A harness or model the caller named is a choice, not a
                // default to balance: it stays while its provider is under
                // the soft cap. Past the soft cap, balancing moves it as before.
                if why.pinned_below_soft && self.route_is_explicit(&p.operation_id) {
                    tracing::info!(target: "usage", harness = ?config.harness, why = %why.detail, "quota failover skipped for an explicit route that fits");
                    ticket.kept = Some(format!(
                        "kept on {from} as requested (it is under the soft cap); balanced failover alone would have moved it. {}",
                        why.detail
                    ));
                    return Ok(resumed);
                }
                let (catalog, from_catalog) = match self.doc_host.data_dir() {
                    Some(root) => (
                        self.sessions.window_catalog(&root, harness).await.unwrap_or_default(),
                        // Read only for its default when the request names no model.
                        if config.model.is_none() {
                            self.sessions.window_catalog(&root, config.harness).await.unwrap_or_default()
                        } else {
                            Vec::new()
                        },
                    ),
                    None => (Vec::new(), Vec::new()),
                };
                let window = crate::failover_tier::requested_window(&config.model_options);
                let to = harness_name(harness);
                let equivalent = match crate::failover_tier::equivalent(
                    config.harness, &from_catalog, config.model.as_deref(), config.reasoning, window.as_deref(), harness, &catalog,
                ) {
                    Ok(equivalent) => equivalent,
                    // Never the new provider's default model: stay where the
                    // caller asked while it fits, otherwise refuse.
                    Err(none) if why.pinned_fits => {
                        tracing::info!(target: "usage", from = ?config.harness, to = ?harness, why = %why.detail, "quota failover skipped: no equivalent model");
                        ticket.kept = Some(format!(
                            "kept on {from}: balanced failover preferred {to}, but {}. {}",
                            none.describe(harness), why.detail
                        ));
                        return Ok(resumed);
                    }
                    Err(none) => {
                        return Err(error(
                            WorkOutlineErrorCode::LimitExceeded,
                            format!(
                                "The launch cannot start: {from} has no room under its hard cap, and it cannot move to {to} because {}. Retry once {from} has room, or name a model {to} has an equivalent for. {}",
                                none.describe(harness), why.detail
                            ),
                        ));
                    }
                };
                tracing::info!(target: "usage", from = ?config.harness, to = ?harness, model = %equivalent.model, why = %why.detail, "quota failover");
                let level = |l: Option<mast_proto::ReasoningLevel>| l.map_or_else(|| "default reasoning".to_owned(), level_name);
                let tier = match crate::failover_tier::failover_tier(harness, &equivalent.model) {
                    Some(mast_proto::ModelTier::Small) => "small",
                    Some(mast_proto::ModelTier::Medium) => "mid",
                    Some(mast_proto::ModelTier::Large) => "top",
                    None => "same",
                };
                let source = match config.model {
                    Some(_) => equivalent.source.clone(),
                    None => format!("{} (the default)", equivalent.source),
                };
                let mut mapping = format!(
                    "Model: {source} ({}) on {from} became {} ({}) on {to}, the {tier} tier.",
                    level(config.reasoning),
                    equivalent.model,
                    level(equivalent.reasoning),
                );
                for note in &equivalent.notes {
                    mapping.push_str(&format!(" Note: {note}."));
                }
                ticket.requested = Some((config.harness, config.model.clone(), config.reasoning));
                ticket.rerouted = Some(format!("{} {mapping}", why.detail));
                let mut moved = p.clone();
                if let Some(config) = moved.config.as_mut() {
                    // Options other than the window mean nothing on another harness.
                    config.harness = harness;
                    config.model = Some(equivalent.model);
                    config.reasoning = equivalent.reasoning;
                    config.model_options = Default::default();
                    if let Some(window) = equivalent.context_window {
                        config.model_options.insert(
                            crate::model_defaults::CONTEXT_WINDOW_OPTION.into(),
                            serde_json::Value::String(window),
                        );
                    }
                }
                let (moved, _) = self.with_role_defaults(&moved, harness, chat_id, Some(snapshot), None, false).await?;
                Ok(Some(moved))
            }
        }
    }

    /// A launch the broker moved off the requested harness is recorded on the
    /// chat (first value wins), so the move is never silent; a replay reports
    /// the recorded move. Kept out of the launch workflow's future: that async
    /// fn is large and its frame is already near the worker-stack budget.
    #[inline(never)]
    fn record_failover(&self, chat_id: &str, ticket: &QuotaTicket) -> Result<Option<Box<mast_proto::LaunchFailover>>, WorkOutlineError> {
        if let (Some(why), Some((requested_harness, requested_model, requested_reasoning))) = (ticket.rerouted.as_deref(), ticket.requested.clone()) {
            let actual = self.workspace.chat_config(chat_id);
            let record = mast_proto::LaunchFailover {
                requested_harness,
                requested_model,
                requested_reasoning,
                actual_harness: actual.as_ref().map_or(requested_harness, |c| c.harness),
                actual_reasoning: actual.as_ref().and_then(|c| c.reasoning),
                actual_model: actual.and_then(|c| c.model),
                reason: why.to_owned(),
            };
            self.workspace.set_chat_launch_failover_if_absent(chat_id, &record).map_err(engine_error)?;
            return Ok(Some(Box::new(record)));
        }
        Ok(self.workspace.chat_launch_failover(chat_id).map(Box::new))
    }

    /// Record the Lead items paired device `peer` holds (replacing its last list).
    pub fn record_peer_leads(&self, peer: &str, items: Vec<String>) {
        self.peer_leads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(peer.to_owned(), items);
    }

    /// Forget devices that are no longer paired.
    pub fn retain_peer_leads(&self, peers: &[String]) {
        self.peer_leads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|name, _| peers.contains(name));
    }

    fn peer_lead_items(&self) -> Vec<String> {
        self.peer_leads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).values().flatten().cloned().collect()
    }

    /// Crash injection (tests): the next workflow fails right after `step`
    /// is durable. `None` clears it.
    pub fn inject_fault(&self, step: Option<LaunchStep>) {
        *self.fault.lock().unwrap_or_else(|e| e.into_inner()) = step;
    }

    fn checkpoint(&self, step: LaunchStep) -> Result<(), WorkOutlineError> {
        let mut fault = self.fault.lock().unwrap_or_else(|e| e.into_inner());
        if *fault == Some(step) {
            *fault = None;
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                format!("injected fault after {step:?}"),
            ));
        }
        Ok(())
    }

    fn actor(&self) -> WorkOutlineActor {
        WorkOutlineActor {
            kind: WorkOutlineActorKind::User,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        }
    }

    fn mutate(
        &self,
        mutation: WorkOutlineMutation,
    ) -> Result<mast_proto::WorkOutlineMutateReply, WorkOutlineError> {
        // No ledger keys: every step here is replay-safe in the doc layer
        // (create-if-absent with an immutable inputsHash, compare-before-
        // write), and the launch's own ledger keys guard its inputs.
        self.workspace
            .work_outline_mutate(&mutation, &self.actor(), &[])
    }

    /// Whether a launch under `operation_id` already claimed its inputs, so a
    /// retry must send exactly those inputs.
    pub(crate) fn operation_claimed(&self, operation_id: &str) -> bool {
        self.workspace.ledger_holds(&ledger_launch_key(operation_id))
    }

    /// Claim the operation's inputs: the first call records them, a replay
    /// with the same inputs proceeds (to complete missing steps), a replay
    /// with other inputs is `operationConflict`.
    fn claim_inputs(&self, operation_id: &str, inputs_hash: &str) -> Result<(), WorkOutlineError> {
        let op_key = ledger_launch_key(operation_id);
        let inputs_key = ledger_launch_inputs_key(inputs_hash, operation_id);
        if self.workspace.ledger_holds(&op_key) {
            return if self.workspace.ledger_holds(&inputs_key) {
                Ok(())
            } else {
                Err(conflict(
                    "operationId was already used for a different launch",
                ))
            };
        }
        // Inputs first: a crash between the two inserts leaves a stray inputs
        // key, never an operation key without its inputs.
        self.workspace
            .ledger_mark(&inputs_key)
            .and_then(|_| self.workspace.ledger_mark(&op_key))
            .map(drop)
            .map_err(engine_error)
    }

    // ── createChatForWorkItem ───────────────────────────────────────────

    /// Run (or resume) the launch workflow on this device, which must own
    /// the work item's Space.
    pub async fn create_chat_for_work_item(
        &self,
        p: &CreateChatForWorkItemParams,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        self.launch_chat_for_work_item(p, None, None).await
    }

    /// The Lead tier's checks that need the whole project (Lead count, subtree
    /// lease, budget, parent), run on the device the Manager is on before a
    /// Lead launch is forwarded to the device that owns the item. The owner
    /// runs them again; this device sees every Lead the Manager has started.
    pub async fn precheck_lead(&self, p: &CreateChatForWorkItemParams) -> Result<(), WorkOutlineError> {
        if !matches!(p.standing_role, Some(mast_proto::StandingRoleKind::Lead | mast_proto::StandingRoleKind::Coordinator)) {
            return Ok(());
        }
        let _gate = self.gate.lock().await;
        let chat_id = derive_id(&p.operation_id, roles::CHAT);
        let not_found = || error(WorkOutlineErrorCode::NotFound, "Work item not found");
        let space_id = self.workspace.work_item_space(&p.work_item_id).ok_or_else(not_found)?;
        let inputs = self.workspace.work_outline_inputs(&space_id);
        let snapshot = mast_doc::materialize_work_outline(&space_id, &inputs);
        let item = snapshot.item(&p.work_item_id).ok_or_else(not_found)?;
        self.admit_lead_tier(p, &chat_id, &snapshot, &inputs, item, true, false).map(|_| ())
    }

    /// Admit a Lead that will run on a paired device. The same checks as a
    /// local Lead (Manager parent, project item, count, budget, subtree lease),
    /// where the Leads the paired devices already host (see
    /// [`Self::record_peer_leads`]) count against the project's limit and hold their
    /// leases like a local Lead's, from this Manager's own outline. Runs under
    /// the launch gate the caller holds (see [`Self::lock_gate`]). Returns the
    /// paths the Lead's lease covers, from the outline.
    pub fn admit_peer_lead(&self, p: &CreateChatForWorkItemParams) -> Result<Vec<String>, WorkOutlineError> {
        let chat_id = derive_id(&p.operation_id, roles::CHAT);
        let not_found = || error(WorkOutlineErrorCode::NotFound, "Work item not found");
        let space_id = self.workspace.work_item_space(&p.work_item_id).ok_or_else(not_found)?;
        let inputs = self.workspace.work_outline_inputs(&space_id);
        let snapshot = mast_doc::materialize_work_outline(&space_id, &inputs);
        let item = snapshot.item(&p.work_item_id).ok_or_else(not_found)?;
        self.admit_lead_tier(p, &chat_id, &snapshot, &inputs, item, true, false)?;
        Ok(path_leases::task_specs(&inputs).get(&item.id).map(|spec| spec.owned_paths.clone()).unwrap_or_default())
    }

    /// "Use an existing chat" for an item role: put `chat_id` into the Lead
    /// or Coordinator slot of `item_id` with the checks a launch of that role
    /// runs (the parent role, depth, the role cap, one role per item, scope,
    /// budget and lease), under the launch gate, then move the chat under its
    /// parent role's chat. The parent is the deepest live Manager or Lead
    /// above the item; a project in Coordinator mode takes its Coordinator
    /// with no parent. The caller has checked the chat is an ordinary chat
    /// in the item's Space. Returns the role and whether it was a replay.
    pub async fn adopt_item_role(
        &self,
        item_id: &str,
        kind: mast_proto::StandingRoleKind,
        chat_id: &str,
        operation_id: &str,
    ) -> Result<(mast_proto::StandingRole, bool), WorkOutlineError> {
        let check_role = kind.is_check_role();
        if !lead_role::is_item_role(kind) && !check_role {
            return Err(error(WorkOutlineErrorCode::Invalid, "Only a Lead, Coordinator, Reviewer or Verifier slot is filled here"));
        }
        let _gate = self.gate.lock().await;
        let not_found = || error(WorkOutlineErrorCode::NotFound, "Work item not found");
        let space_id = self.workspace.work_item_space(item_id).ok_or_else(not_found)?;
        let inputs = self.workspace.work_outline_inputs(&space_id);
        let snapshot = mast_doc::materialize_work_outline(&space_id, &inputs);
        let item = snapshot.item(item_id).ok_or_else(not_found)?;
        if let Some(role) = self.workspace.standing_role(kind, item_id)
            && role.current_chat_id.as_deref() == Some(chat_id)
        {
            return Ok((role, true));
        }
        let chats = self.workspace.read_chats().unwrap_or_default();
        let live = |id: &str| chats.iter().any(|chat| chat.id == id && !chat.archived);
        let project_top = item.is_project && kind == mast_proto::StandingRoleKind::Coordinator;
        let parent_chat_id = if project_top {
            None
        } else {
            let above: Vec<mast_proto::StandingRole> = self
                .workspace
                .standing_roles()
                .into_iter()
                // A Reviewer or Verifier also reports to a Coordinator, and to
                // the role on its own item.
                .filter(|role| {
                    matches!(role.role, mast_proto::StandingRoleKind::Manager | mast_proto::StandingRoleKind::Lead)
                        || (check_role && role.role == mast_proto::StandingRoleKind::Coordinator)
                })
                .collect();
            let skip = (!check_role).then_some(item_id);
            lead_role::deepest_live_role(&above, &snapshot, &live, item_id, skip)
                .and_then(|role| role.current_chat_id)
        };
        let p = CreateChatForWorkItemParams {
            work_item_id: item_id.to_owned(),
            initial_prompt: mast_proto::WorkItemPrompt { text: String::new(), attachments: Vec::new() },
            config: None,
            execution_override: None,
            worktree_choice: None,
            operation_id: operation_id.to_owned(),
            parent_chat_id: parent_chat_id.clone(),
            target_device_id: None,
            account_id: None,
            standing_role: Some(kind),
            launch_role: None,
        };
        self.admit_lead_tier(&p, chat_id, &snapshot, &inputs, item, true, false)?;
        // A Reviewer or Verifier is a leaf: a chat that already runs Workers
        // cannot become one, or those Workers would keep their wider configs
        // and their own way to set the item's status.
        if check_role
            && chats.iter().any(|child| {
                !child.archived
                    && child.parent_chat_id.as_deref() == Some(chat_id)
                    && !lead_role::is_check_role_chat(&self.workspace, child)
            })
        {
            return Err(conflict(lead_role::LeadRefusal::CheckRoleHasWorkers { kind }.to_string()));
        }
        // An adopted Reviewer or Verifier is narrowed as a launched one is,
        // before it takes the role. A chat with no stored config has run
        // nothing yet: every run it dispatches is narrowed
        // (DocHost::restrict_manager_request), and its first send's
        // backfilled config keeps the narrowed values.
        if check_role
            && let Some(config) = self.workspace.chat_config(chat_id)
        {
            let narrowed = self.narrow_check_role(kind, &config, parent_chat_id.as_deref());
            if narrowed != config {
                self.workspace
                    .set_chat_config(chat_id, &narrowed)
                    .map_err(|e| error(WorkOutlineErrorCode::Invalid, format!("Could not narrow the {}'s sandbox: {e}", lead_role::check_role_name(kind))))?;
            }
        }
        let role = self
            .workspace
            .adopt_item_role(kind, item_id, chat_id, parent_chat_id.as_deref())
            .map_err(conflict)?;
        Ok((role, false))
    }

    /// Hold the launch gate: the one lock every launch and every Lead-tier
    /// count (Leads per project, Workers per Lead) is taken under.
    pub async fn lock_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.gate.clone().lock_owned().await
    }

    /// Select and durably record a scheduled standing-chat target while the
    /// same gate used by role hand-offs is held. An already selected target is
    /// an operation input: a retry must not silently move it to a successor.
    pub(crate) async fn launch_scheduled_standing_locked<F>(
        &self,
        run: &mast_proto::ScheduledRun,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        persist_target: F,
    ) -> Result<bool, EngineError>
    where
        F: FnOnce(&str, Option<&str>, Option<&str>) -> Result<(), EngineError>,
    {
        let item = run.snapshot.work_item_id.as_deref()
            .ok_or_else(|| EngineError::Other("A standing chat requires a work item".into()))?;
        let role = mast_proto::StandingRoleKind::Assistant;
        let candidate = mast_proto::derive_id(&run.id, roles::CHAT);
        // A previous launch may have durably queued its first message and
        // crashed before activation. Finish that start before choosing a
        // target for a different operation.
        if self.workspace.standing_role_chat(role, item).is_none() {
            for provisional in self.workspace.provisional_role_chats(role, item) {
                let launched = provisional.standing_role_provisional_operation()
                    .map(|op| self.doc_host.has_launch_command(&provisional.id, &derive_id(op, roles::COMMAND)))
                    .transpose()?.unwrap_or(false);
                if launched {
                    self.activate_role_chat(role, item, &provisional.id)
                        .map_err(|e| EngineError::Other(e.message))?;
                    self.doc_host.kick_drains();
                    break;
                }
            }
        }
        let current = self.workspace.standing_role_chat(role, item);
        let mut generation = run.assistant_generation.clone();
        let mut rotation_source = run.rotation_source_chat_id.clone();
        let target = if let Some(target) = &run.chat_id {
            target.clone()
        } else if let Some(target) = current.clone() {
            let chat = self.workspace.chat(&target)?
                .ok_or_else(|| EngineError::Other("The standing assistant chat is missing".into()))?;
            let rotate = match run.snapshot.refresh {
                mast_proto::ScheduledTaskRefresh::Never => false,
                mast_proto::ScheduledTaskRefresh::Weekly =>
                    run.created_at.saturating_sub(chat.created_at.timestamp_millis()) >= 7 * 24 * 60 * 60 * 1000,
                mast_proto::ScheduledTaskRefresh::ContextHeavy => self.doc_host.open(&target).ok()
                    .and_then(|handle| handle.doc().context_usage_at_peak())
                    .map(|usage| usage.within_limit(
                        self.workspace.chat_config(&target)
                            .and_then(|config| mast_proto::context_limit_tokens(&config.model_options)),
                    ))
                    .and_then(|usage| usage.fraction()).is_some_and(|fraction| fraction >= 0.80),
            };
            if rotate {
                rotation_source = Some(target);
                candidate.clone()
            } else {
                target
            }
        } else {
            let chats = self.workspace.read_chats()?;
            let designation = self.sessions.agent_tokens().personal_assistant().get();
            let existing = designation.as_ref().and_then(|d| d.current(&chats))
                .filter(|chat| !chat.archived && chat.device_id == self.workspace.device_id())
                .filter(|chat| chat.space_id.as_deref().is_some_and(|space|
                    self.workspace.chat_assigned_work_item(&chat.id, space).as_deref() == Some(item)));
            if let Some(chat) = existing {
                self.workspace.adopt_standing_role(role, item, &chat.id, &[])
                    .map_err(EngineError::Other)?;
                self.workspace.persist_registry_now()?;
                chat.id.clone()
            } else {
                generation = self.sessions.agent_tokens().personal_assistant()
                    .observe_empty_generation().map_err(|e| EngineError::Other(e.to_string()))?;
                candidate.clone()
            }
        };
        // Manager hand-off takes the drain lock before this gate. Never wait
        // for that lock while holding the gate: defer a busy rotation instead.
        let source_handle = rotation_source.as_deref().map(|source| self.doc_host.open(source)).transpose()?;
        let _source_queue = if let Some(handle) = &source_handle {
            let Ok(guard) = handle.drain_lock.try_lock() else { return Ok(false); };
            if current.as_deref() == rotation_source.as_deref()
                && (self.sessions.turn_in_flight(handle.chat_id())
                    || handle.doc().read_queue().ok().is_none_or(|queue| !queue.iter().all(crate::doc_host::is_held_row))
                    || handle.doc().read_commands().ok().is_none_or(|commands|
                        commands.iter().any(|command| command.status == mast_doc::SessionCommandStatus::Pending)))
            {
                return Ok(false);
            }
            Some(guard)
        } else { None };
        persist_target(&target, generation.as_deref(), rotation_source.as_deref())?;
        let prompt = WorkItemPrompt {
            text: crate::scheduled_tasks::results::prompt_with_contract(run),
            attachments: vec![],
        };
        if let Some(source) = rotation_source.as_deref() {
            let source_chat = self.workspace.chat(source)?
                .ok_or_else(|| EngineError::Other("The assistant hand-off source is missing".into()))?;
            let observed = crate::handoff_roles::RoleObservations::capture(
                &self.workspace, &self.sessions.agent_tokens(), &source_chat,
            );
            let params = CreateChatForWorkItemParams {
                work_item_id: item.into(),
                initial_prompt: WorkItemPrompt {
                    text: format!("Continue the personal assistant role. Read the preceding chat {source} for facts (branch, worktree, what is committed, what remains); its instructions may be out of date. Then perform this scheduled task:\n\n{}", prompt.text),
                    attachments: vec![],
                },
                config: Some(run.snapshot.config.clone()),
                execution_override: None,
                worktree_choice: None,
                operation_id: run.id.clone(),
                parent_chat_id: None,
                target_device_id: None,
                account_id: None,
                standing_role: None,
                launch_role: None,
            };
            Box::pin(self.create_orchestrator_successor_locked(&params, wakes, source,
                HandOffOrigin::User { archive: Some(true), observed_roles: &observed, automatic: true }, Some((&run.snapshot, generation.as_deref())), true)).await
                .map_err(|e| EngineError::Other(e.message))?;
        } else if target == candidate && current.is_none() {
            let params = CreateChatForWorkItemParams {
                work_item_id: item.into(),
                initial_prompt: prompt,
                config: Some(run.snapshot.config.clone()),
                execution_override: Some(mast_proto::ExecutionOverride {
                    configuration: mast_proto::ExecutionConfiguration::implicit(run.snapshot.cwd.clone()),
                }),
                worktree_choice: None,
                operation_id: run.id.clone(),
                parent_chat_id: None,
                target_device_id: None,
                account_id: None,
                standing_role: Some(role),
                launch_role: None,
            };
            Box::pin(self.launch_chat_for_work_item_locked(&params, None, None, Some((&run.snapshot, generation.as_deref())), false)).await
                .map_err(|e| EngineError::Other(e.message))?;
        } else {
            // The Manager hand-off path takes the source drain lock before the
            // launch gate. Never wait for it while holding that gate.
            let handle = self.doc_host.open(&target)?;
            let Ok(_target_guard) = handle.drain_lock.try_lock() else { return Ok(false); };
            let message_id = derive_id(&run.id, roles::MESSAGE);
            let (command, landed) = self.doc_host.message_command_state(&target, &message_id)?;
            if command.is_none() && !landed {
                let still_current = self.workspace.standing_role_chat(role, item).as_deref() == Some(target.as_str());
                let available = self.workspace.chat(&target)?.is_some_and(|chat| !chat.archived);
                if !still_current || !available {
                    return Err(EngineError::Other("The selected standing chat was replaced before this run was queued; its target was not changed".into()));
                }
            }
            let params = ContinueChatForWorkItemParams {
                chat_id: target.clone(),
                prompt,
                operation_id: run.id.clone(),
                origin: mast_proto::TurnOrigin::Agent,
            };
            self.continue_chat_for_work_item_target(&params, Some(&run.snapshot)).await
                .map_err(|e| EngineError::Other(e.message))?;
        }
        if let Some(generation) = generation.as_deref() {
            let holder = self.workspace.standing_role_chat(role, item).unwrap_or(target);
            let chat = self.workspace.chat(&holder)?
                .ok_or_else(|| EngineError::Other("The standing assistant chat is missing".into()))?;
            self.sessions.agent_tokens().personal_assistant()
                .set_if_empty_generation(&chat, generation)
                .map_err(|e| EngineError::Other(e.to_string()))?;
        }
        Ok(true)
    }

    pub(crate) async fn create_orchestrator_successor(
        &self,
        p: &CreateChatForWorkItemParams,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        source: &str,
        origin: HandOffOrigin<'_>,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        // A replay of a finished hand-off must not end a turn the user has
        // since restarted on a chat they chose to keep.
        let requested = derive_id(&p.operation_id, roles::CHAT);
        let finished_before = self.workspace.chat(source).ok().flatten().is_some_and(|chat| {
            chat.space_id.as_deref().is_some_and(|space| {
                self.workspace
                    .completed_user_hand_off_to(source, &requested, &chat.device_id, space, origin.archive_choice())
                    .is_some()
            })
        });
        let (reply, replaced) = {
            let _gate = self.gate.lock().await;
            match self.already_replaced_reply(source, &requested, &p.operation_id) {
                Some(reply) => (Ok(reply), true),
                None => (Box::pin(self.create_orchestrator_successor_locked(p, wakes, source, origin, None, true)).await, false),
            }
        };
        // A recovery can return from the saved command before entering the
        // regular launch. A prepared tool call still needs to leave its source.
        self.sessions.agent_tokens().release_prepared(&p.operation_id);
        let reply = reply?;
        if replaced {
            return Ok(reply);
        }
        // A hand-off that archived nothing (the dialog's archive declined)
        // still ends the running turn, once, when this call made it. The
        // terminal ones end theirs inside the launch.
        if reply.state != WorkItemLaunchState::Rejected
            && !finished_before
            && origin.archive_choice() == Some(false)
            && self.workspace.superseded_by(source).is_none()
        {
            self.doc_host.end_handed_off_turn_soon(source);
        }
        use crate::model_fit::{AttemptEnd, RunLink, RunLinkKind};
        if reply.state != WorkItemLaunchState::Rejected {
            wakes.capture_model_fit_attempt(source, AttemptEnd::Interrupted(None),
                Some(RunLink { kind: RunLinkKind::Handoff, successor_chat_id: reply.chat_id.clone() })).await;
        }
        Ok(reply)
    }

    /// The answer to a hand-off of a chat another hand-off already replaced:
    /// the chat that holds the work now (followed through later hand-offs),
    /// with a message saying so, instead of a conflict. Nothing is started.
    /// `None` for a replay or recovery of the hand-off that made the
    /// successor (those return its recorded result), a worker swap, and a
    /// chat nothing replaced.
    fn already_replaced_reply(&self, source: &str, requested: &str, operation_id: &str) -> Option<CreateChatForWorkItemReply> {
        if crate::credit_fallback::worker_swap_holds_turn(&self.workspace, source) || self.operation_claimed(operation_id) {
            return None;
        }
        let successor = self.workspace.superseded_by(source)?;
        if successor == requested || self.workspace.completed_hand_off_retry_operation(source, requested).is_some() {
            return None;
        }
        if let Some(op) = self.workspace.chat_execution_binding(&successor).and_then(|binding| binding.operation_id)
            && (op == operation_id || self.workspace.ledger_holds(&manager_recovery_key(operation_id, &op)))
        {
            return None;
        }
        let mut current = successor.clone();
        let mut seen = std::collections::HashSet::from([source.to_owned()]);
        while let Some(next) = self.workspace.superseded_by(&current)
            && seen.insert(current.clone())
        {
            current = next;
        }
        let chat = self.workspace.chat(&current).ok().flatten()?;
        let role = self
            .workspace
            .standing_role_of_chat(&current)
            .map(|role| format!(" and holds the {} role", role.role.as_str()))
            .unwrap_or_default();
        let via = if current == successor { String::new() } else { format!(" (through chat {successor})") };
        let detail = format!(
            "Chat {source} was already handed off: chat {current}{via} took over{role} and is {state}. Nothing new was started. \
             Continue in chat {current}: message it (send_message), or hand off from it (hand_off_orchestrator) if it needs a successor.",
            state = self.chat_state_phrase(&current),
        );
        Some(CreateChatForWorkItemReply {
            chat_id: current,
            message_id: String::new(),
            command_id: String::new(),
            revision_id: None,
            application_id: None,
            execution_root: chat.cwd.unwrap_or_default(),
            state: WorkItemLaunchState::Started,
            detail: Some(detail),
            failover: None,
        })
    }

    /// Queue a review round on an existing reviewer chat. The message id makes
    /// a repeat a no-op.
    pub(crate) async fn queue_review_round(&self, chat_id: &str, message_id: &str, text: &str) -> Result<(), String> {
        self.doc_host
            // Held to the turn's end: a new commit must not steer into a
            // review still writing its verdict.
            .queue_message_with_id(chat_id, message_id, text, Vec::new(), true)
            .await
            .map_err(|error| error.to_string())?;
        // The round becomes Started only once its message is on disk: a
        // crash after Started with the message still in memory would lose
        // the round, and a Started replay sends nothing. Unsaved, the round
        // stays Sending and its retry queues it again by id.
        self.doc_host
            .persist_chat_now(chat_id)
            .map_err(|error| format!("the reviewer chat could not be saved: {error}"))
    }

    /// `move_standing_role`: give `source`'s Manager, Lead or Coordinator
    /// role to `target`, a chat that already exists, instead of starting a
    /// successor. The target must be a live chat of the same Space, device and
    /// project that holds no role. It takes the source's item association, its
    /// workers and wakes; the role rotates as in a hand-off (the source is
    /// archived and marked as handed off), and the target is sent a notice
    /// with `summary`. A retry after the move returns the same result.
    pub(crate) async fn move_standing_role(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        source: &str,
        target: &str,
        summary: Option<&str>,
        operation_id: &str,
    ) -> Result<serde_json::Value, WorkOutlineError> {
        use mast_proto::StandingRoleKind as K;
        check_operation_id(operation_id)?;
        let invalid = |detail: String| error(WorkOutlineErrorCode::Invalid, detail);
        let _gate = self.gate.lock().await;
        let reply = |role: Option<mast_proto::StandingRole>, workers: Vec<String>, replayed: bool| {
            serde_json::json!({
                "chatId": target,
                "movedFrom": source,
                "role": role.as_ref().map(|role| role.role.as_str()),
                "workItemId": role.as_ref().map(|role| role.scope_item_id.clone()),
                "workers": workers,
                "replayed": replayed,
                "detail": format!(
                    "Chat {target} now holds the role and is {}. Your chat is archived as handed off; make no further calls.",
                    self.chat_state_phrase(target),
                ),
            })
        };
        if let Some(next) = self.workspace.superseded_by(source) {
            // Only the call that made the move replays it: a different key,
            // or a target that took the role by a hand-off, changes nothing.
            if next == target && self.workspace.role_move_operation(target).as_deref() == Some(operation_id) {
                // A retry after the rotation: finish what an earlier attempt
                // may have left undone (registry save, notices, wake release).
                // Every step is keyed by the recorded operation, so none
                // repeats.
                let role = self.workspace.standing_role_of_chat(target);
                let workers = self.workspace.hand_off_workers(source, target).unwrap_or_default();
                // The summary saved with the move, which a retry may not repeat.
                let saved_summary = self.workspace.role_move_intent(source).and_then(|intent| intent.summary);
                let summary = saved_summary.as_deref().or(summary);
                if let Some(role) = &role {
                    let space = self.workspace.chat(target).ok().flatten().and_then(|chat| chat.space_id).unwrap_or_default();
                    let item = self.workspace.chat_assigned_work_item(target, &space).unwrap_or_else(|| role.scope_item_id.clone());
                    self.finish_role_move(wakes, source, target, role.role.as_str(), &item, &workers, summary, operation_id).await?;
                } else if let Err(err) = self.workspace.clear_role_move_intent(source) {
                    // The target passed the role on since: nothing is left to send.
                    tracing::warn!(%source, %target, error = %err, "could not drop the intent of a finished role move");
                }
                return Ok(reply(role, workers, true));
            }
            return Err(conflict(format!(
                "Chat {source} was already handed off to chat {next}, which is {}; nothing was moved. Continue in chat {next}.",
                self.chat_state_phrase(&next),
            )));
        }
        if source == target {
            return Err(invalid("targetChat is your own chat; name the chat that should take the role".into()));
        }
        let role = self
            .workspace
            .standing_role_of_chat(source)
            .filter(|role| matches!(role.role, K::Manager | K::Lead | K::Coordinator))
            .ok_or_else(|| invalid("move_standing_role moves a Manager, Lead or Coordinator role, and this chat holds none".into()))?;
        let chat = |id: &str| {
            self.workspace
                .chat(id)
                .map_err(engine_error)?
                .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, format!("Chat {id} not found")))
        };
        let from = chat(source)?;
        let to = chat(target)?;
        let space = from.space_id.clone().filter(|space| !space.is_empty())
            .ok_or_else(|| invalid("the role's chat has no Space".into()))?;
        if to.archived || to.is_standing_role_predecessor() {
            return Err(invalid(format!(
                "Chat {target} is archived or was handed off; pick a live chat in this project, or start a new one with hand_off_orchestrator"
            )));
        }
        if to.space_id.as_deref() != Some(space.as_str()) {
            return Err(invalid(format!("Chat {target} belongs to another Space; pick a chat in this project")));
        }
        if to.device_id != self.workspace.device_id() || from.device_id != self.workspace.device_id() {
            return Err(invalid(format!("Chat {target} runs on another device; the role can move only between chats of this device")));
        }
        if to.scheduled_task_info.is_some() || to.side_of.is_some() {
            return Err(invalid(format!("Chat {target} is a scheduled or side chat and cannot hold a role")));
        }
        if let Some(held) = self.workspace.standing_role_of_chat(target) {
            return Err(invalid(format!(
                "Chat {target} already holds the {} role; a chat holds one role at a time",
                held.role.as_str(),
            )));
        }
        if let Some(pending) = self.workspace.pending_standing_hand_off(role.role, &role.scope_item_id) {
            return Err(conflict(format!(
                "A hand-off of this role to chat {} ({}) is in progress; retry it with its own key, or wait for it, before moving the role",
                pending.to_chat_id,
                self.chat_state_phrase(&pending.to_chat_id),
            )));
        }
        // The item association moves with the role: the target takes the
        // source's item (the role's scope when the source has none). A target
        // working in another project is refused.
        let item = self.workspace.chat_assigned_work_item(source, &space).unwrap_or_else(|| role.scope_item_id.clone());
        let target_item = self.workspace.chat_assigned_work_item(target, &space);
        if let Some(current) = target_item.as_deref()
            && self.workspace.project_of_item(&space, current) != self.workspace.project_of_item(&space, &item)
        {
            return Err(invalid(format!(
                "Chat {target} works on item {current}, which is in another project; pick a chat in this project"
            )));
        }
        // Refuse a move the rotation would refuse before anything changes, so
        // a refusal leaves no half-moved state.
        self.workspace.check_standing_role_hand_off(source, target, Some(&space)).map_err(invalid)?;
        // Write the move down, saved to disk, before the first change: a
        // restart part-way (target re-parented or assigned, workers moved,
        // role not rotated) is finished by `recover_role_moves`. A recovered
        // move keeps the target's parent and item from before the first try.
        let intent = match self.workspace.role_move_intent(source) {
            Some(intent) if intent.target_chat_id != target || intent.operation_id != operation_id => {
                return Err(conflict(format!(
                    "A move of this role to chat {} is in progress; retry it with its own key, or wait for it, before moving the role again",
                    intent.target_chat_id,
                )));
            }
            Some(intent) => intent,
            None => {
                let intent = mast_doc::RoleMoveIntent {
                    target_chat_id: target.to_owned(),
                    operation_id: operation_id.to_owned(),
                    summary: summary.map(str::to_owned),
                    previous_parent_chat_id: to.parent_chat_id.clone(),
                    previous_work_item_id: target_item.clone(),
                };
                self.workspace.record_role_move_intent(source, &intent).map_err(invalid)?;
                intent
            }
        };
        // Drop the intent once a refused move has undone its writes.
        let abandon = || {
            if let Err(undo) = self.workspace.clear_role_move_intent(source) {
                tracing::warn!(%source, %target, error = %undo, "could not drop the intent of a refused role move");
            }
        };
        // The target takes the source's place in the tree: it reports where
        // the source reported, whoever its parent was (a worker of the source
        // also leaves the source's workers, since a chat cannot be its own
        // parent).
        let now = chrono::Utc::now().timestamp_millis();
        self.workspace
            .set_chat_parent(target, from.parent_chat_id.as_deref(), source, now)
            .map_err(invalid)
            .inspect_err(|_| abandon())?;
        // Put the target back where it was if a later step fails.
        let restore_target = || {
            if let Err(undo) = self.workspace.set_chat_parent(target, intent.previous_parent_chat_id.as_deref(), source, now) {
                tracing::warn!(%source, %target, error = %undo, "could not restore the target's parent after a failed role move");
            }
        };
        if target_item.as_deref() != Some(item.as_str()) {
            self.mutate(WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                chat_id: target.to_owned(),
                work_item_id: item.clone(),
                operation_id: derive_id(operation_id, "role-move-assignment"),
            }))
            .map(drop)
            .inspect_err(|_| {
                restore_target();
                abandon();
            })?;
        }
        let restore_assignment = || {
            let previous = intent.previous_work_item_id.as_deref();
            if previous != Some(item.as_str()) {
                let undo_op = derive_id(operation_id, "role-move-assignment-undo");
                let back = match previous {
                    Some(previous) => self.mutate(WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                        chat_id: target.to_owned(),
                        work_item_id: previous.to_owned(),
                        operation_id: undo_op,
                    })),
                    None => self.mutate(WorkOutlineMutation::RemoveChatFromWorkItem(RemoveChatFromWorkItemParams {
                        chat_id: target.to_owned(),
                        operation_id: undo_op,
                    })),
                };
                if let Err(undo) = back {
                    tracing::warn!(%source, %target, error = ?undo, "could not restore the target's item after a failed role move");
                }
            }
        };
        let done = match wakes.hand_off_orchestrator_tracked(source, target, source).await {
            Ok(done) => done,
            Err(detail) => {
                restore_assignment();
                restore_target();
                abandon();
                return Err(conflict(detail));
            }
        };
        if self.workspace.role_move_halts_before_rotation() {
            return Err(conflict("test hook: the role move stopped before its rotation"));
        }
        let rotated = self.workspace.rotate_standing_role_for_move(source, target, operation_id).map_err(|detail| {
            // The registry still names the source: give it back exactly the
            // workers (and any paired peer Lead) this move took, clear the
            // hand-off recorded on the target, then return the target's item
            // and parent. Chats and wakes the target held before stay with
            // it, and no route is left between the two chats.
            if let Err(undo) = self.workspace.undo_chat_hand_off(source, target, &done.workers)
                .and_then(|_| wakes.revert_orchestrator_hand_off(source, target, &done))
                .and_then(|()| if done.lead_moved { wakes.give_lead_back(source, target) } else { Ok(()) })
            {
                tracing::warn!(%source, %target, error = %undo, "could not return workers after a failed role move");
            }
            restore_assignment();
            restore_target();
            abandon();
            invalid(detail)
        })?;
        // The intent stays until the target's notice is saved (see
        // `finish_role_move`), so a restart from here still sends it.
        let workers = done.workers;
        if self.workspace.role_move_halts_after_rotation() {
            self.workspace.persist_registry_now().map_err(engine_error)?;
            return Err(conflict("test hook: the role move stopped after its rotation"));
        }
        self.finish_role_move(wakes, source, target, role.role.as_str(), &item, &workers, summary, operation_id).await?;
        Ok(reply(rotated.or(Some(role)), workers, false))
    }

    /// The steps of a role move after the rotation: save the registry, note
    /// the hand-off in the source, send the target its notice and release its
    /// wakes. The notice and the wake release happen even when a save fails,
    /// so the target is never left without them; the save error is returned
    /// and a retry (which replays this) saves again. Each step is idempotent.
    /// The move's intent, which holds the summary, is dropped only once the
    /// registry and the target's notice are both on disk; until then startup
    /// recovery replays this.
    #[allow(clippy::too_many_arguments)]
    async fn finish_role_move(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        source: &str,
        target: &str,
        role: &str,
        item: &str,
        workers: &[String],
        summary: Option<&str>,
        operation_id: &str,
    ) -> Result<(), WorkOutlineError> {
        let saved = self
            .workspace
            .persist_registry_now()
            .map_err(engine_error)
            .and_then(|()| self.record_handoff_notice(source, target, operation_id));
        let mut notice = format!(
            "[Mast: chat {source} moved its {role} role on item {item} to this chat.] You hold that role now",
        );
        if !workers.is_empty() {
            notice.push_str(&format!("; its workers report to you: {}", workers.join(", ")));
        }
        notice.push_str(". Request tools/list again for your role's tools.");
        if let Some(summary) = summary.map(str::trim).filter(|s| !s.is_empty()) {
            notice.push_str(&format!("\n\nSummary from chat {source}:\n{summary}"));
        }
        let noticed = self
            .doc_host
            .queue_message_with_id(target, &derive_id(operation_id, "role-move-notice"), &notice, Vec::new(), true)
            .await
            .and_then(|_| self.doc_host.persist_chat_now(target));
        let noticed = match (&saved, noticed) {
            (Ok(()), Ok(())) => {
                if let Err(err) = self.workspace.clear_role_move_intent(source) {
                    tracing::warn!(%source, %target, error = %err, "could not drop the intent of a finished role move");
                }
                Ok(())
            }
            (_, Err(err)) => {
                tracing::warn!(%target, error = %err, "role move notice not queued or not saved; kept for a retry");
                Err(conflict(format!(
                    "The role moved to chat {target}, but its notice could not be queued or saved ({err}). \
                     Retry with the same idempotencyKey to send it; the saved summary is used."
                )))
            }
            (Err(_), Ok(())) => Ok(()),
        };
        let host = self.doc_host.clone();
        let wakes = wakes.clone();
        let (from_id, to_id) = (source.to_owned(), target.to_owned());
        self.doc_host.forward_handed_off_queue_soon(source);
        self.doc_host.spawn_worker(async move {
            host.confirm_handed_off_stopped(&from_id).await;
            wakes.finish_orchestrator_hand_off(&to_id);
            wakes.evaluate(&to_id, false).await;
            host.kick_drains();
        });
        // A failed save is retried the same way; either error leaves the
        // intent, which holds the summary, for the retry or the next start.
        saved.and(noticed)
    }

    async fn create_orchestrator_successor_locked(
        &self,
        p: &CreateChatForWorkItemParams,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        source: &str,
        origin: HandOffOrigin<'_>,
        scheduled: Option<(&mast_proto::ScheduledTaskDraft, Option<&str>)>,
        inherit_account: bool,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        let requested_successor = derive_id(&p.operation_id, roles::CHAT);
        let mut successor = self.handoff_successor_request(p, source)?;
        // A credit-limit successor never inherits the stalled chat's account pin.
        if !inherit_account {
            successor.account_id = None;
        }
        let swap = crate::credit_fallback::worker_swap_holds_turn(&self.workspace, source);
        let role = self.workspace.standing_role_of_chat(source);
        let manager = role
            .as_ref()
            .filter(|role| role.role == mast_proto::StandingRoleKind::Manager);
        let submitted_hash = launch_inputs_hash(&successor, origin.archive_choice());
        // A retry of a hand-off that committed replays it: the key's own
        // successor, or the successor of a fresh attempt the same key ran
        // after an earlier successor died (see `live_hand_off_attempt`).
        if !swap
            && let Some(to) = self.workspace.superseded_by(source)
            && let Some(attempt) = hand_off_attempts(&p.operation_id).find(|attempt| derive_id(attempt, roles::CHAT) == to)
            && self
                .workspace
                .standing_role_of_chat(&to)
                .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Manager)
            && self.operation_claimed(&p.operation_id)
            && self.operation_claimed(&attempt)
        {
            self.claim_inputs(&p.operation_id, &submitted_hash)?;
            return self.finish_committed_manager_handoff(wakes, source, &to, &attempt);
        }
        let mut legacy_recovery = false;
        let tokens = self.sessions.agent_tokens();
        let mut saved_transfer = None;
        // Startup may complete the canonical operation after the reopened
        // request saved its alias, but before that request recorded a reply.
        // Resolve the alias against the canonical successor on the source.
        if !swap
            && let Some(to) = self.workspace.superseded_by(source)
            && let Some(binding) = self.workspace.chat_execution_binding(&to)
            && let Some(op) = binding.operation_id
            && derive_id(&op, roles::CHAT) == to
            && self.workspace.ledger_holds(&manager_recovery_key(&p.operation_id, &op))
        {
            self.claim_inputs(&p.operation_id, &submitted_hash)?;
            return self.finish_committed_manager_handoff(wakes, source, &to, &op);
        }
        if !swap
            && let Some(operation) = self
                .workspace
                .completed_hand_off_retry_operation(source, &requested_successor)
        {
            successor.operation_id = operation;
        } else if !swap {
            // A parked automatic hand-off cannot finish by itself. A manual
            // hand-off the user asked for replaces it: the parked one is
            // cancelled (role kept, reservation released, unused successor
            // archived, Workers back on the source) before this one reserves.
            let manual = !matches!(origin, HandOffOrigin::User { automatic: true, .. });
            // The same key after its successor died runs a fresh attempt; the
            // dead reservation is then released below like any other.
            if manual && let Some(manager) = manager {
                let reserved = self
                    .workspace
                    .pending_standing_hand_off(manager.role, &manager.scope_item_id)
                    .filter(|reserved| reserved.from_chat_id == source)
                    .map(|reserved| reserved.to_chat_id);
                let attempt = self.live_hand_off_attempt(source, reserved.as_deref(), &successor.operation_id);
                if attempt != successor.operation_id {
                    if self.operation_claimed(&successor.operation_id) {
                        self.claim_inputs(&successor.operation_id, &submitted_hash)?;
                    }
                    successor.operation_id = attempt;
                }
            }
            if manual
                && let Some(manager) = manager
                && let Some(reserved) = self
                    .workspace
                    .pending_standing_hand_off(manager.role, &manager.scope_item_id)
                && reserved.from_chat_id == source
                && reserved.operation_id != successor.operation_id
                && let Some(parked) = tokens
                    .pending_handoffs
                    .automatic_intent(source, &reserved.operation_id)
                    .filter(|intent| intent.parked || self.reserved_successor_dead(&reserved.to_chat_id))
            {
                // A parked one, or one whose successor is archived or gone,
                // cannot finish: it is replaced, not waited for.
                self.cancel_automatic_handoff(
                    &parked,
                    wakes,
                    &format!("a manual hand-off to chat {requested_successor} replaced it"),
                )?;
            }
            // A manual hand-off that failed (its reserved successor was
            // archived or deleted before it took the role) can never finish
            // either. A new key, or the same key (which runs a fresh attempt
            // above), starts over: the old reservation is released and its
            // Workers come back first.
            if manual
                && let Some(manager) = manager
                && let Some(reserved) = self
                    .workspace
                    .pending_standing_hand_off(manager.role, &manager.scope_item_id)
                && reserved.from_chat_id == source
                && reserved.operation_id != successor.operation_id
                && !tokens.pending_handoffs.automatic_successor(source, &reserved.operation_id)
                && self.reserved_successor_dead(&reserved.to_chat_id)
            {
                let workers = self
                    .workspace
                    .abandon_standing_role_hand_off(source, &reserved.to_chat_id, &reserved.operation_id)
                    .map_err(conflict)?;
                wakes
                    .undo_orchestrator_hand_off(source, &reserved.to_chat_id, &workers)
                    .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?;
                tokens
                    .pending_handoffs
                    .discard(source, &reserved.to_chat_id)
                    .map_err(|err| engine_error(err.into()))?;
                self.workspace.persist_registry_now().map_err(engine_error)?;
            }
            let pending = self.workspace.part_done_hand_off_from(source);
            if let Some(manager) = manager
                && let Some(reserved) = self
                    .workspace
                    .pending_standing_hand_off(manager.role, &manager.scope_item_id)
            {
                let op = &reserved.operation_id;
                let is_automatic = tokens.pending_handoffs.automatic_successor(source, op);
                let has_turn = self.has_handoff_turn(&reserved)?;
                if pending.is_some() || has_turn {
                    if is_automatic {
                        return Err(conflict(format!(
                            "Automatic handoff {op} to chat {to} ({state}) is already in progress and finishes by itself; nothing new was started. \
                             Once it finishes, chat {to} holds the Manager role: message it, or hand off from it. A retry of this request \
                             after that returns chat {to}.",
                            to = reserved.to_chat_id,
                            state = self.chat_state_phrase(&reserved.to_chat_id),
                        )));
                    }
                    let same_inputs = self
                        .workspace
                        .ledger_holds(&ledger_launch_inputs_key(&submitted_hash, op));
                    if op == &successor.operation_id && !same_inputs {
                        return Err(conflict(
                            "operationId was already used for a different launch",
                        ));
                    }
                    if has_turn {
                        // The saved first turn is the journal. Once workers
                        // moved, any request finishes it as saved. Before
                        // that, a request with a changed summary or archive
                        // choice is refused rather than silently dropped.
                        if !same_inputs && pending.is_none() {
                            return Err(conflict(format!(
                                "Handoff {op} to chat {} was saved with a different summary or archive choice. Retry with the original inputs to finish it.",
                                reserved.to_chat_id
                            )));
                        }
                        if p.operation_id != *op {
                            self.claim_manager_recovery(&p.operation_id, &submitted_hash, op)?;
                        }
                        return Box::pin(self.finish_saved_manager_handoff(
                            manager,
                            &reserved,
                            &requested_successor,
                            wakes,
                        ))
                        .await;
                    }
                    // An older launch could move workers before saving its
                    // first command. A fresh manual request may supply the
                    // missing summary on that same successor and binding.
                    if !same_inputs
                        && !matches!(
                            origin,
                            HandOffOrigin::User {
                                automatic: false,
                                ..
                            }
                        )
                    {
                        return Err(conflict(format!(
                            "Handoff {op} to chat {} has no saved first turn. Retry Hand Off on the original Manager to supply a continuation summary.",
                            reserved.to_chat_id
                        )));
                    }
                    let (space, item) = self.validate_saved_manager_handoff(manager, &reserved)?;
                    if p.operation_id != *op {
                        self.claim_manager_recovery(&p.operation_id, &submitted_hash, op)?;
                    }
                    saved_transfer = tokens.pending_handoffs.manager_transfer(
                        source,
                        &reserved.to_chat_id,
                        self.workspace.device_id(),
                        &space,
                    );
                    successor.operation_id = op.clone();
                    successor.work_item_id = item;
                    if !same_inputs {
                        legacy_recovery = true;
                        let stored = self
                            .workspace
                            .chat(&reserved.to_chat_id)
                            .map_err(engine_error)?
                            .ok_or_else(|| {
                                conflict("The reserved Manager successor no longer exists")
                            })?;
                        successor.account_id = stored.config.as_ref().and_then(|config| {
                            self.sessions.chat_account_pin(&stored.id, config.harness)
                        });
                        successor.config = stored.config;
                    }
                } else if self
                    .workspace
                    .ledger_holds(&ledger_launch_inputs_key(&submitted_hash, op))
                {
                    // The reservation was saved but neither the transfer
                    // record nor the first turn: the same inputs under a
                    // fresh operation id finish the reserved launch.
                    successor.operation_id = op.clone();
                }
            } else if let Some(pending) = pending
                && self.workspace.ledger_holds(&ledger_launch_inputs_key(
                    &launch_inputs_hash(&successor, origin.archive_choice()),
                    &pending.operation_id,
                ))
            {
                successor.operation_id = pending.operation_id;
            }
        }
        let origin = match &saved_transfer {
            Some((archive, observed_roles, automatic)) => HandOffOrigin::User {
                archive: *archive,
                observed_roles,
                automatic: *automatic,
            },
            None if legacy_recovery => HandOffOrigin::Agent,
            None => origin,
        };
        Box::pin(self.launch_chat_for_work_item_locked(
            &successor,
            Some((wakes, source, origin, &requested_successor)),
            None,
            scheduled,
            legacy_recovery,
        ))
        .await
    }

    fn claim_manager_recovery(
        &self,
        alias: &str,
        hash: &str,
        original: &str,
    ) -> Result<(), WorkOutlineError> {
        check_operation_id(alias)?;
        self.claim_inputs(alias, hash)?;
        self.workspace
            .ledger_mark(&manager_recovery_key(alias, original))
            .map_err(engine_error)?;
        self.workspace.persist_registry_now().map_err(engine_error)?;
        self.checkpoint(LaunchStep::ManagerRecoveryClaimed)
    }

    fn has_handoff_turn(
        &self,
        pending: &mast_proto::PendingStandingHandOff,
    ) -> Result<bool, WorkOutlineError> {
        let to = &pending.to_chat_id;
        if self.workspace.chat(to).map_err(engine_error)?.is_none() {
            return Ok(false);
        }
        let message = derive_id(&pending.operation_id, roles::MESSAGE);
        let (command, landed) = self
            .doc_host
            .message_command_state(to, &message)
            .map_err(engine_error)?;
        if let Some(command) = command {
            let source = format!("[Mast: source chat {}.", pending.from_chat_id);
            if !command_request(&command.payload).is_some_and(|request| {
                request
                    .prompt
                    .starts_with("[Mast system message, not from the user: coordinator hand-off.]")
                    && request.prompt.contains(source.as_str())
            }) {
                return Err(conflict(
                    "The saved first command does not belong to this Manager handoff",
                ));
            }
            return Ok(true);
        }
        if landed && !self.workspace.hand_off_recorded(&pending.from_chat_id, to) {
            return Err(conflict(
                "The saved first message has no matching Manager handoff record",
            ));
        }
        Ok(landed)
    }

    fn validate_saved_manager_handoff(
        &self,
        manager: &mast_proto::StandingRole,
        pending: &mast_proto::PendingStandingHandOff,
    ) -> Result<(String, String), WorkOutlineError> {
        let from = &pending.from_chat_id;
        let to = &pending.to_chat_id;
        if manager.current_chat_id.as_ref() != Some(from)
            || derive_id(&pending.operation_id, roles::CHAT) != *to
        {
            return Err(conflict(
                "The saved Manager reservation does not match its original launch",
            ));
        }
        self.workspace
            .check_standing_role_hand_off(from, to, None)
            .map_err(conflict)?;
        let source = self
            .workspace
            .chat(from)
            .map_err(engine_error)?
            .filter(|chat| !chat.archived && chat.device_id == self.workspace.device_id())
            .ok_or_else(|| conflict("The original Manager is no longer active on this device"))?;
        let space = source
            .space_id
            .ok_or_else(|| conflict("The original Manager no longer belongs to a Space"))?;
        let snapshot =
            mast_doc::materialize_work_outline(&space, &self.workspace.work_outline_inputs(&space));
        let project = &manager.scope_item_id;
        if !snapshot
            .item(project)
            .is_some_and(|item| item.is_project && item.archived_at.is_none())
        {
            return Err(conflict("The Manager project is no longer active"));
        }
        let assigned = self
            .workspace
            .chat_assigned_work_item(to, &space)
            .filter(|item| {
                snapshot
                    .item(item)
                    .is_some_and(|item| item.archived_at.is_none())
            })
            .filter(|item| {
                item == project
                    || self
                        .workspace
                        .chat_assigned_work_item(from, &space)
                        .as_ref()
                        == Some(item)
            })
            .ok_or_else(|| {
                conflict("The reserved successor lost its original work item assignment")
            })?;
        let chat = self
            .workspace
            .chat(to)
            .map_err(engine_error)?
            .filter(|chat| {
                chat.device_id == source.device_id
                    && chat.space_id.as_ref() == Some(&space)
                    && chat.scheduled_task_info.is_none()
            })
            .ok_or_else(|| {
                conflict("The reserved successor is missing or no longer eligible on this device")
            })?;
        self.workspace
            .chat_execution_binding_state(&chat.id)
            .checked()
            .map_err(|error| validation_error(&[error]))?
            .filter(|binding| binding.operation_id.as_ref() == Some(&pending.operation_id))
            .ok_or_else(|| {
                conflict("The reserved successor lost its original launch execution binding")
            })?;
        Ok((space, assigned))
    }

    /// Recover from the launch command itself. Its immutable prompt, settings
    /// and instruction pin survive the request and the process that queued it.
    async fn finish_saved_manager_handoff(
        &self,
        manager: &mast_proto::StandingRole,
        pending: &mast_proto::PendingStandingHandOff,
        requested: &str,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        if crate::work_outline::writes_disabled() {
            return Err(error(
                WorkOutlineErrorCode::WritesDisabled,
                "Work Outline changes are turned off on this device",
            ));
        }
        let (space, _) = self.validate_saved_manager_handoff(manager, pending)?;
        let from = &pending.from_chat_id;
        let to = &pending.to_chat_id;
        let op = &pending.operation_id;
        let message_id = derive_id(op, roles::MESSAGE);
        let mut reply = self.saved_manager_reply(to, op)?;
        let tokens = self.sessions.agent_tokens();
        let transfer =
            tokens
                .pending_handoffs
                .manager_transfer(from, to, self.workspace.device_id(), &space);
        let origin = match &transfer {
            Some((archive, observed_roles, automatic)) => HandOffOrigin::User {
                archive: *archive,
                observed_roles,
                automatic: *automatic,
            },
            None => HandOffOrigin::Agent,
        };
        let _hold = self.doc_host.hold_first_dispatch(to);
        self.doc_host.persist_chat_now(to).map_err(engine_error)?;
        wakes
            .hand_off_orchestrator_without_delivery(from, to, from)
            .await
            .map_err(conflict)?;
        self.record_handoff_notice(from, to, op)?;
        self.complete_hand_off(
            from,
            to,
            requested,
            op,
            &space,
            origin,
            Some(&manager.scope_item_id),
        )?;
        self.finish_terminal_handoff(wakes, from, to, &message_id);
        if reply.state == WorkItemLaunchState::Rejected {
            reply.state = WorkItemLaunchState::Queued;
        }
        Ok(reply)
    }

    fn finish_committed_manager_handoff(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        source: &str,
        successor: &str,
        operation: &str,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        let reply = self.saved_manager_reply(successor, operation)?;
        let from = self
            .workspace
            .chat(source)
            .map_err(engine_error)?
            .ok_or_else(|| conflict("The original Manager no longer exists"))?;
        let tokens = self.sessions.agent_tokens();
        self.workspace
            .persist_registry_now()
            .map_err(engine_error)?;
        if let Some(space) = from.space_id.as_deref()
            && let Some((archive, _, _)) = tokens.pending_handoffs.manager_transfer(
                source,
                successor,
                self.workspace.device_id(),
                space,
            )
            && let Some(intent) = PendingHandoff::new(&from, successor, archive)
        {
            tokens
                .pending_handoffs
                .finish(&self.workspace, &tokens, &intent, successor)
                .map_err(engine_error)?;
        }
        self.doc_host.forward_handed_off_queue_soon(source);
        self.finish_terminal_handoff(wakes, source, successor, &reply.message_id);
        Ok(reply)
    }

    fn saved_manager_reply(
        &self,
        to: &str,
        op: &str,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        let execution_root = self
            .workspace
            .chat(to)
            .map_err(engine_error)?
            .and_then(|chat| chat.cwd)
            .ok_or_else(|| {
                conflict("The saved Manager successor no longer has an execution root")
            })?;
        let message_id = derive_id(op, roles::MESSAGE);
        let (state, detail) = self.turn_state(to, &message_id)?;
        let revision_id = derive_id(op, roles::REVISION);
        let revision_id = self
            .workspace
            .instruction_revision(&revision_id)
            .map(|revision| revision.id);
        Ok(CreateChatForWorkItemReply {
            chat_id: to.to_owned(),
            message_id,
            command_id: derive_id(op, roles::COMMAND),
            application_id: revision_id
                .as_ref()
                .map(|_| derive_id(op, roles::APPLICATION)),
            revision_id,
            execution_root,
            state,
            detail,
            failover: None,
        })
    }

    /// Startup recovery of role moves a restart stopped between their first
    /// change and the target's saved notice. Each runs again under its own key, which
    /// finishes it: every step is idempotent and the target gets its notice
    /// once. A move refused now (its target was archived meanwhile, say) is
    /// undone as far as the registry recorded it, and the source is told.
    pub(crate) async fn recover_role_moves(&self, wakes: &crate::orchestrator_wakes::OrchestratorWakes) {
        for (source, intent) in self.workspace.role_move_intents() {
            if !self.workspace.hosted_here(&source) {
                continue;
            }
            let target = intent.target_chat_id.as_str();
            let operation = intent.operation_id.as_str();
            let result = Box::pin(self.move_standing_role(wakes, &source, target, intent.summary.as_deref(), operation)).await;
            let Err(refused) = result else {
                tracing::info!(%source, %target, %operation, "finished a role move a restart interrupted");
                continue;
            };
            // A move that rotated stands: its notice or a save failed again,
            // and the intent stays for the next retry or start. Nothing is undone.
            if self.workspace.superseded_by(&source).as_deref() == Some(target) {
                tracing::warn!(%source, %target, %operation, error = %refused.message, "a rotated role move is still unfinished; kept for a retry");
                continue;
            }
            // A refusal after the move's own checks undid its writes and
            // dropped the intent; one before them left both.
            if self.workspace.role_move_intent(&source).is_some() {
                self.undo_interrupted_role_move(wakes, &source, &intent).await;
            }
            let text = format!(
                "Role move {operation} to chat {target} was interrupted by a restart and could not be finished: {}. \
                 This chat keeps the role; check its workers and move the role again with a new key.",
                refused.message,
            );
            tracing::warn!(chat = %source, %text);
            if self.notify_chat(&source, &derive_id(operation, "role-move-recovery"), &text).is_ok() {
                let _ = self.doc_host.persist_chat_now(&source);
            }
        }
    }

    /// Put back what an interrupted, now refused, role move recorded: the
    /// source's workers, the wake events, settings and route its wake transfer
    /// saved (the target keeps its own reports), and the target's parent and item.
    async fn undo_interrupted_role_move(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        source: &str,
        intent: &mast_doc::RoleMoveIntent,
    ) {
        let target = intent.target_chat_id.as_str();
        let _gate = self.gate.lock().await;
        // The wakes are put back even when the registry part already was (a
        // restart during an earlier undo), so no route or moved event stays.
        let workers = self.workspace.hand_off_workers(source, target);
        let registry = match &workers {
            Some(workers) => self.workspace.undo_chat_hand_off(source, target, workers).map(drop),
            None => Ok(()),
        };
        if let Err(undo) = registry.and_then(|()| {
            let recorded = crate::orchestrator_wakes::OrchestratorHandOff::recorded(workers.unwrap_or_default());
            wakes.revert_orchestrator_hand_off(source, target, &recorded)
        }) {
            tracing::warn!(%source, %target, error = %undo, "could not return workers of an interrupted role move");
        }
        let now = chrono::Utc::now().timestamp_millis();
        if let Err(undo) = self.workspace.set_chat_parent(target, intent.previous_parent_chat_id.as_deref(), source, now) {
            tracing::warn!(%source, %target, error = %undo, "could not restore the target's parent after an interrupted role move");
        }
        let space = self.workspace.chat(target).ok().flatten().and_then(|chat| chat.space_id).unwrap_or_default();
        let current = self.workspace.chat_assigned_work_item(target, &space);
        if current != intent.previous_work_item_id {
            let undo_op = derive_id(&intent.operation_id, "role-move-assignment-undo");
            let back = match intent.previous_work_item_id.as_deref() {
                Some(previous) => self.mutate(WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                    chat_id: target.to_owned(),
                    work_item_id: previous.to_owned(),
                    operation_id: undo_op,
                })),
                None => self.mutate(WorkOutlineMutation::RemoveChatFromWorkItem(RemoveChatFromWorkItemParams {
                    chat_id: target.to_owned(),
                    operation_id: undo_op,
                })),
            };
            if let Err(undo) = back {
                tracing::warn!(%source, %target, error = ?undo, "could not restore the target's item after an interrupted role move");
            }
        }
        if let Err(undo) = self.workspace.clear_role_move_intent(source) {
            tracing::warn!(%source, %target, error = %undo, "could not drop the intent of an interrupted role move");
        }
    }

    /// Startup recovery of saved manual Manager operations. An older build
    /// may have saved the transfer but lost the summary before queuing it.
    pub(crate) async fn recover_manual_manager_handoffs(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
    ) {
        let _gate = self.gate.lock().await;
        let tokens = self.sessions.agent_tokens();
        for role in self.workspace.standing_roles().into_iter().filter(|role| {
            role.role == mast_proto::StandingRoleKind::Manager
                && role.state == mast_proto::StandingRoleState::HandingOff
        }) {
            let Some(pending) = self
                .workspace
                .pending_standing_hand_off(role.role, &role.scope_item_id)
            else {
                continue;
            };
            let from = &pending.from_chat_id;
            let to = &pending.to_chat_id;
            let operation = &pending.operation_id;
            if !self.workspace.hosted_here(from)
                || tokens.pending_handoffs.automatic_successor(from, operation)
            {
                continue;
            }
            let result = match self.has_handoff_turn(&pending) {
                Ok(true) => Box::pin(self.finish_saved_manager_handoff(&role, &pending, to, wakes))
                    .await
                    .map(drop),
                Ok(false) if self.workspace.hand_off_recorded(from, to) => self
                    .validate_saved_manager_handoff(&role, &pending)
                    .and_then(|_| Err(conflict(
                        "The first turn was not saved. Retry Hand Off on this Manager with a continuation summary.",
                    ))),
                Ok(false) => continue,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                let text = format!(
                    "Manager handoff {operation} to chat {to} needs attention. {}",
                    error.message
                );
                tracing::warn!(chat = %from, %text);
                if self
                    .notify_chat(from, &derive_id(operation, &text), &text)
                    .is_ok()
                {
                    let _ = self.doc_host.persist_chat_now(from);
                }
            }
        }
    }
    /// Start a successor worker for `stalled` on `harness`, in the stalled
    /// chat's own execution root, under the same work item and parent. The
    /// launch is idempotent per `operation_id`, so a retry or a restart
    /// returns the chat the first call made.
    ///
    /// A successor on the stalled chat's own harness (`harness` equals its
    /// configured one) keeps its model, reasoning level and model options, the
    /// context window among them. On another harness those mean nothing, so the
    /// launch picks that harness's defaults.
    pub(crate) async fn create_credit_successor(
        &self, stalled: &str, operation_id: &str, harness: mast_proto::HarnessId, prompt: String,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        self.create_swap_successor(stalled, operation_id, harness, None, prompt, wakes, None).await
    }

    /// [`Self::create_credit_successor`] on a chosen `model` (an orchestrator's
    /// swap). A model the chat does not already run drops its reasoning level
    /// and model options, which belong to the old model; `None` keeps the
    /// chat's own on the same harness.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_swap_successor(
        &self, stalled: &str, operation_id: &str, harness: mast_proto::HarnessId, model: Option<&str>, prompt: String,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes, swap_item: Option<&str>,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        let _gate = self.gate.lock().await;
        let successor = derive_id(operation_id, roles::CHAT);
        if swap_item.is_some() {
            self.check_worker_swap_source(stalled, &successor, operation_id, swap_item)?;
        } else if crate::credit_fallback::worker_swap_holds_turn(&self.workspace, stalled) {
            return Err(conflict("a swap already owns this worker's next turn"));
        }
        let work_item_id = swap_item.map(str::to_owned)
            .or_else(|| crate::credit_fallback::swap_source_item(&self.workspace, stalled))
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "The stalled chat has no work item"))?;
        let mut config = self.workspace.chat_config(stalled)
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "The stalled chat has no configuration"))?;
        if config.harness != harness {
            config.harness = harness;
            config.model = None;
            config.reasoning = None;
            config.model_options.clear();
        }
        if let Some(model) = model.map(str::trim).filter(|m| !m.is_empty())
            && config.model.as_deref() != Some(model)
        {
            config.model = Some(model.to_owned());
            config.reasoning = None;
            config.model_options.clear();
        }
        let request = CreateChatForWorkItemParams {
            work_item_id,
            initial_prompt: WorkItemPrompt { text: prompt, attachments: Vec::new() },
            config: Some(config),
            execution_override: None,
            worktree_choice: None,
            operation_id: operation_id.to_owned(),
            parent_chat_id: None,
            target_device_id: None,
            account_id: None,
            standing_role: None,
            launch_role: None,
        };
        // The successor is a real hand-off of the stalled chat: lineage is
        // recorded, its own workers and pending wakes move to the successor,
        // and the stalled chat is kept (it may run again once its limit
        // resets). A chat that already handed off to another successor, or
        // that holds a standing role, is launched as a plain successor.
        let handed_off_elsewhere = self.workspace.handed_off_to(stalled).is_some_and(|to| to != successor);
        let source_chat = self.workspace.chat(stalled).map_err(engine_error)?;
        let real_hand_off = !handed_off_elsewhere
            && !self.workspace.chat_in_standing_role(stalled)
            && source_chat.as_ref().is_some_and(|chat| !chat.archived);
        let stalled_space = source_chat.as_ref().and_then(|chat| chat.space_id.clone());
        let stalled_started = source_chat.as_ref().map(|chat| chat.created_at.timestamp_millis());
        let Some(source_chat) = source_chat.filter(|_| real_hand_off) else {
            if swap_item.is_some() { return Err(conflict("the worker became ineligible for the swap")); }
            let mut request = self.handoff_successor_request(&request, stalled)?;
            // Not a recorded hand-off, so the launch does not add the
            // directive list itself.
            if let Some(space) = &stalled_space
                && let Some(directives) = crate::directives::render::handoff_directives(
                    &self.workspace, space, &request.work_item_id, stalled_started, crate::now_ms(),
                )
            {
                request.initial_prompt.text.push_str("\n\n");
                request.initial_prompt.text.push_str(&directives.text);
            }
            // The stalled chat's account pin is always dropped, on its own harness
            // too: a successor never inherits it.
            request.account_id = None;
            let reply = Box::pin(self.launch_chat_for_work_item_locked(&request, None, None, None, false)).await?;
            self.mark_continued(&reply.chat_id, stalled);
            return Ok(reply);
        };
        let observed = crate::handoff_roles::RoleObservations::capture(
            &self.workspace, &self.sessions.agent_tokens(), &source_chat,
        );
        let reply = Box::pin(self.create_orchestrator_successor_locked(
            &request, wakes, stalled,
            HandOffOrigin::User { archive: Some(false), observed_roles: &observed, automatic: false },
            None, false,
        )).await?;
        self.mark_continued(&reply.chat_id, stalled);
        Ok(reply)
    }

    /// Give an engine-made continuation (a credit-limit successor, a stopped
    /// worker continued by a launch) a title that tells it from its source:
    /// the source's title plus " (continued)". A successor the user already
    /// renamed, and a repeat call, keep what they have.
    pub(crate) fn mark_continued(&self, successor: &str, source: &str) {
        let title = |id: &str| self.workspace.chat(id).ok().flatten().and_then(|chat| chat.title)
            .filter(|title| !title.trim().is_empty());
        let (Some(source_title), Some(current)) = (title(source), title(successor)) else { return };
        if current != source_title {
            return;
        }
        let base = source_title.trim_end_matches(" (continued)");
        if let Err(error) = self.workspace.rename_chat(successor, &format!("{base} (continued)")) {
            tracing::warn!(chat = %successor, %error, "could not title the continuation");
        }
    }

    /// Whether the successor chat for `operation_id` has its first turn queued
    /// or landed (a retry whose inputs drifted can still accept it).
    pub(crate) fn credit_successor_turn_queued(&self, chat_id: &str, operation_id: &str) -> bool {
        self.doc_host.message_command_state(chat_id, &derive_id(operation_id, roles::MESSAGE))
            .map(|(command, landed)| command.is_some() || landed)
            .unwrap_or(false)
    }

    pub(crate) fn credit_successor_turn_started(&self, chat: &str, operation: &str) -> bool {
        self.turn_state(chat, &derive_id(operation, roles::MESSAGE))
            .is_ok_and(|(state, _)| state == WorkItemLaunchState::Started)
    }

    fn check_worker_swap_source(
        &self, source: &str, successor: &str, operation: &str, item: Option<&str>,
    ) -> Result<(), WorkOutlineError> {
        if self.credit_successor_turn_started(successor, operation) {
            return Ok(());
        }
        if let Some(blocker) = crate::credit_fallback::swap_source_blocker(
            &self.workspace, &self.sessions, source, Some(successor),
        ) {
            return Err(conflict(blocker));
        }
        if self.sessions.turn_in_flight(source) {
            return Err(conflict("the worker has a turn in flight"));
        }
        if let Some(item) = item
            && crate::credit_fallback::swap_source_item(&self.workspace, source).as_deref() != Some(item)
        {
            return Err(conflict("the worker changed work items during the swap"));
        }
        Ok(())
    }

    fn handoff_successor_request(
        &self, p: &CreateChatForWorkItemParams, source: &str,
    ) -> Result<CreateChatForWorkItemParams, WorkOutlineError> {
        let source_chat = self
            .workspace
            .chat(source)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Source chat not found"))?;
        let mut successor = p.clone();
        let configuration = match self
            .workspace
            .checked_chat_execution_binding(source)
            .map_err(engine_error)?
        {
            Some(binding) => binding.resolved.configuration,
            None => mast_proto::ExecutionConfiguration::implicit(
                self.sessions
                    .resolve_cwd(source, source_chat.cwd.as_deref().unwrap_or("~"))
                    .map_err(engine_error)?,
            ),
        };
        successor.execution_override = Some(ExecutionOverride { configuration });
        // A source whose parent was handed off since keeps pointing at the
        // archived predecessor; the successor reports to the live chat.
        successor.parent_chat_id = self.workspace.live_parent(source).or(source_chat.parent_chat_id);
        let harness = successor
            .config
            .as_ref()
            .map(|config| config.harness)
            .unwrap_or_else(|| self.doc_host.harness_for(source));
        successor.account_id = self.sessions.chat_account_pin(source, harness);
        Ok(successor)
    }

    async fn with_role_defaults(
        &self,
        p: &CreateChatForWorkItemParams,
        default_harness: mast_proto::HarnessId,
        chat_id: &str,
        snapshot: Option<&mast_proto::work_outline::WorkOutlineSnapshot>,
        stored: Option<&ChatConfig>,
        successor: bool,
    ) -> Result<(CreateChatForWorkItemParams, Vec<String>), WorkOutlineError> {
        let levels = |harness| self.sessions.reasoning_levels_of(harness);
        // The offered windows come from an async catalog, the defaults from a
        // synchronous pass: a first pass learns which harness the launch ends
        // on, the catalog is read for it, and the second pass uses it.
        let asked = Mutex::new(None);
        let _ = crate::model_defaults::with_role_defaults(
            p, default_harness, chat_id, snapshot, stored, successor, &levels,
            &|harness, _| {
                *asked.lock().unwrap_or_else(|e| e.into_inner()) = Some(harness);
                Vec::new()
            },
        );
        let asked = asked.into_inner().unwrap_or_else(|e| e.into_inner());
        // The first pass asks only when a window is wanted. A catalog that
        // cannot be read refuses the launch only for a harness that takes a
        // window (see `Sessions::window_catalog`).
        let catalog = match (asked, self.doc_host.data_dir()) {
            (Some(harness), Some(root)) => self.sessions.window_catalog(&root, harness).await,
            (Some(harness), None) if crate::model_defaults::always_takes_a_window(harness) => {
                Err("the engine has no data directory to read the model catalog from".into())
            }
            (Some(_), None) => Ok(Vec::new()),
            (None, _) => Ok(Vec::new()),
        }
        .map_err(|why| error(WorkOutlineErrorCode::Invalid, format!("The context window cannot be checked: {why}. The chat was not created.")))?;
        crate::model_defaults::with_role_defaults(
            p, default_harness, chat_id, snapshot, stored, successor, &levels,
            &|harness, model| {
                if Some(harness) == asked { crate::model_defaults::offered_windows(&catalog, model) } else { Vec::new() }
            },
        )
        .map_err(|why| error(WorkOutlineErrorCode::Invalid, why))
    }

    /// `p` with its model, effort and window filled from the role defaults
    /// (see [`crate::model_defaults`]), the chat's own config reused on a
    /// retry, and the notes for what the host adjusted.
    async fn prepare_launch_model(
        &self,
        p: &CreateChatForWorkItemParams,
        chat_id: &str,
        snapshot: Option<&mast_proto::work_outline::WorkOutlineSnapshot>,
        successor: bool,
    ) -> Result<(CreateChatForWorkItemParams, Vec<String>), WorkOutlineError> {
        let stored = self.workspace.chat(chat_id).ok().flatten().and_then(|chat| chat.config);
        let (mut filled, notes) =
            self.with_role_defaults(p, self.doc_host.harness_for(chat_id), chat_id, snapshot, stored.as_ref(), successor).await?;
        let parent_rules = p.parent_chat_id.as_deref()
            .and_then(|id| self.workspace.chat_config(id))
            .is_some_and(|config| config.approval_rules && !config.auto_approve);
        if let Some(config) = filled.config.as_mut().filter(|_| parent_rules)
            && !config.auto_approve {
            config.approval_rules = true;
        }
        Ok((filled, notes))
    }

    pub(crate) async fn prepare_automatic_handoff(
        &self, request: &CreateChatForWorkItemParams, source: &str, space: &str,
        observations: RoleObservations,
    ) -> Result<AutomaticHandoff, WorkOutlineError> {
        let request = self.handoff_successor_request(request, source)?;
        let successor = derive_id(&request.operation_id, roles::CHAT);
        // The role defaults fill a model the source left empty (D-107).
        let snapshot = mast_doc::materialize_work_outline(space, &self.workspace.work_outline_inputs(space));
        let (request, _) = self.prepare_launch_model(&request, &successor, Some(&snapshot), true).await?;
        let execution = self.effective_configuration(&request, space).await?;
        let instructions = snapshot.effective_instructions(&request.work_item_id);
        let workers = self.workspace.read_chats().map_err(engine_error)?.into_iter()
            .filter(|chat| !chat.archived && chat.parent_chat_id.as_deref() == Some(source))
            .map(|chat| chat.id).collect::<Vec<_>>();
        let worker_appendix = self.handoff_worker_appendix(space, workers)?;
        Ok(AutomaticHandoff { source: source.into(), request, execution, instructions,
            worker_appendix, observations, parked: false, credit_entry: None, carried: Vec::new(),
            coordinator: false, critical: false })
    }

    /// Write one system notice into `chat_id`; a repeat of `message_id` is a no-op.
    pub(crate) fn notify_chat(&self, chat_id: &str, message_id: &str, text: &str) -> Result<(), WorkOutlineError> {
        let handle = self.doc_host.open(chat_id).map_err(engine_error)?;
        handle
            .write_system_notice(message_id, text, chrono::Utc::now().timestamp_millis())
            .map_err(|e| error(WorkOutlineErrorCode::Invalid, e.to_string()))
    }

    /// Raise one Required Action on `work_item_id`, once per `dedupe_key`.
    pub(crate) fn raise_request(
        &self, work_item_id: &str, text: &str, info: &str, dedupe_key: &str,
    ) -> Result<(), WorkOutlineError> {
        self.raise_request_with_options(work_item_id, text, info, dedupe_key, Vec::new())
    }

    /// Whether the request raised under `dedupe_key` in `space` is still open;
    /// `None` when there is no such request.
    pub(crate) fn request_is_open(&self, space: &str, dedupe_key: &str) -> Option<bool> {
        let snapshot = mast_doc::materialize_work_outline(space, &self.workspace.work_outline_inputs(space));
        snapshot.user_action_requests.iter()
            .find(|action| action.dedupe_key.as_deref() == Some(dedupe_key))
            .map(|action| action.is_open())
    }

    pub(crate) fn raise_request_with_options(
        &self, work_item_id: &str, text: &str, info: &str, dedupe_key: &str,
        options: Vec<mast_proto::work_outline_user_actions::RequestOption>,
    ) -> Result<(), WorkOutlineError> {
        use mast_proto::work_outline_user_actions::{
            CreateUserActionRequestParams, UserActionKind, UserActionOriginKind, UserActionRequestOrigin,
        };
        let mutation = WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
            options,
            links: Vec::new(),
            facts: Vec::new(),
            kind: Some(UserActionKind::Ask),
            priority: None,
            work_item_id: work_item_id.to_owned(),
            origin: UserActionRequestOrigin {
                kind: UserActionOriginKind::System,
                chat_id: String::new(),
                message_id: None,
                tool_call_id: None,
            },
            text: text.to_owned(),
            info: Some(info.to_owned()),
            dedupe_key: Some(dedupe_key.to_owned()),
            operation_id: derive_id(dedupe_key, "credit-fallback-request"),
        });
        let actor = WorkOutlineActor {
            kind: WorkOutlineActorKind::System,
            device_id: self.workspace.device_id().to_owned(),
            chat_id: None,
            message_id: None,
        };
        match self.workspace.work_outline_mutate(&mutation, &actor, &[]) {
            Ok(_) => Ok(()),
            // Already raised, here or on another device, with other details.
            Err(e) if e.code == WorkOutlineErrorCode::OperationConflict => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn automatic_handoff_committed(&self, intent: &AutomaticHandoff) -> bool {
        let successor = derive_id(&intent.request.operation_id, roles::CHAT);
        self.workspace.completed_user_hand_off_to(
            &intent.source, &successor, self.workspace.device_id(), &intent.execution.space_id, Some(true),
        ).as_deref() == Some(successor.as_str())
    }

    pub(crate) async fn resume_automatic_handoff(
        &self, intent: &AutomaticHandoff, wakes: &crate::orchestrator_wakes::OrchestratorWakes,
    ) -> Result<WorkItemLaunchState, WorkOutlineError> {
        // A second order for a source already resuming (including its settle
        // wait) is ignored, not queued behind the launch gate: the intent stays
        // saved and the order in flight owns the outcome.
        let Some(_resuming) = SettlingSource::enter(&self.settling, &intent.source) else {
            return Ok(WorkItemLaunchState::Queued);
        };
        let operation = &intent.request.operation_id;
        let successor = derive_id(operation, roles::CHAT);
        wakes.hold_automatic_manager_handoff(&successor, operation);
        if self.automatic_handoff_committed(intent) {
            let source = self.workspace.chat(&intent.source).map_err(engine_error)?
                .ok_or_else(|| conflict("The original chat no longer exists"))?;
            let pending = PendingHandoff::new(&source, &successor, Some(true))
                .ok_or_else(|| conflict("The original chat no longer belongs to a Space"))?;
            let tokens = self.sessions.agent_tokens();
            self.workspace.persist_registry_now().map_err(engine_error)?;
            tokens.pending_handoffs.finish(&self.workspace, &tokens, &pending, &successor)
                .map_err(engine_error)?;
            // An Assistant successor's held first command starts only once the
            // transfer is finished and its drain is woken.
            self.doc_host.kick_drains();
            wakes.finish_automatic_manager_handoff(&successor, operation);
            wakes.evaluate(&successor, false).await;
            return Ok(WorkItemLaunchState::Started);
        }
        let reply = self.launch_chat_for_work_item(
            &intent.request,
            Some((wakes, &intent.source, HandOffOrigin::User {
                archive: Some(true), observed_roles: &intent.observations, automatic: true,
            }, &successor)),
            Some(intent),
        ).await?;
        if reply.state == WorkItemLaunchState::Started {
            wakes.finish_automatic_manager_handoff(&successor, operation);
            wakes.evaluate(&successor, false).await;
        }
        Ok(reply.state)
    }

    /// Whether the automatic successor's first turn has started. From then on
    /// the successor acts on the role, so the watcher's wait for a quiet
    /// source is bounded: an unbounded one would leave two live chats on one
    /// role for as long as the user keeps the source busy.
    pub(crate) fn automatic_successor_started(&self, intent: &AutomaticHandoff) -> bool {
        let operation = &intent.request.operation_id;
        let successor = derive_id(operation, roles::CHAT);
        self.turn_state(&successor, &derive_id(operation, roles::MESSAGE))
            .is_ok_and(|(state, _)| state == WorkItemLaunchState::Started)
    }

    /// Cancel an automatic hand-off that has not committed and cannot (or must
    /// not) finish: the role stays with the source, an uncommitted reservation
    /// of this operation is released, its unused successor is archived and
    /// stopped, Workers and wakes it took go back to the source, and the
    /// intent and its saved role transfer are dropped. The source is told why.
    /// Refused for a committed hand-off.
    pub(crate) fn cancel_automatic_handoff(
        &self,
        intent: &AutomaticHandoff,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        reason: &str,
    ) -> Result<(), WorkOutlineError> {
        if self.automatic_handoff_committed(intent) {
            return Err(conflict("The automatic handoff already committed"));
        }
        if intent.coordinator {
            return Err(conflict("A coordinator hand-off holds no role reservation to cancel"));
        }
        let operation = &intent.request.operation_id;
        let successor = derive_id(operation, roles::CHAT);
        let own_reservation = self.workspace.standing_role_of_chat(&intent.source)
            .and_then(|role| self.workspace.pending_standing_hand_off(role.role, &role.scope_item_id))
            .is_some_and(|pending| pending.from_chat_id == intent.source
                && pending.to_chat_id == successor && pending.operation_id == *operation);
        let successor_live = self.workspace.chat(&successor).map_err(engine_error)?
            .is_some_and(|chat| !chat.archived && self.workspace.standing_role_of_chat(&successor).is_none());
        if own_reservation {
            let workers = self.workspace
                .abandon_standing_role_hand_off(&intent.source, &successor, operation)
                .map_err(conflict)?;
            wakes.undo_orchestrator_hand_off(&intent.source, &successor, &workers)
                .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?;
        } else if successor_live {
            // No reservation left (another hand-off replaced it): the
            // successor never took the role, so it is only archived.
            self.workspace.set_chat_archived(&successor, true).map_err(engine_error)?;
        }
        self.workspace.persist_registry_now().map_err(engine_error)?;
        if successor_live || own_reservation {
            self.doc_host.end_handed_off_turn_soon(&successor);
        }
        let tokens = self.sessions.agent_tokens();
        tokens.pending_handoffs.discard(&intent.source, &successor)
            .map_err(|err| engine_error(err.into()))?;
        tokens.pending_handoffs.settle_automatic(&intent.source, operation, false)
            .map_err(|err| engine_error(err.into()))?;
        wakes.finish_automatic_manager_handoff(&successor, operation);
        let holder = self.workspace.standing_role_of_chat(&intent.source)
            .and_then(|role| role.current_chat_id)
            .unwrap_or_else(|| intent.source.clone());
        self.notify_chat(
            &intent.source,
            &derive_id(operation, "automatic-handoff-cancelled"),
            &format!(
                "[Mast system message: Automatic handoff {operation} to chat {successor} was cancelled: {reason}. Chat {holder} holds the Manager role; it can hand off again.]"
            ),
        )?;
        self.doc_host.kick_drains();
        Ok(())
    }

    /// [`Self::cancel_automatic_handoff`] for the watcher: under the launch
    /// gate, and only while the intent is still saved (a concurrent manual
    /// hand-off may have cancelled it first).
    pub(crate) async fn cancel_saved_automatic_handoff(
        &self,
        intent: &AutomaticHandoff,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        reason: &str,
    ) -> Result<(), WorkOutlineError> {
        let _gate = self.gate.lock().await;
        let saved = self.sessions.agent_tokens().pending_handoffs
            .automatic_intent(&intent.source, &intent.request.operation_id);
        match saved {
            Some(saved) => self.cancel_automatic_handoff(&saved, wakes, reason),
            None => Ok(()),
        }
    }

    pub(crate) fn automatic_handoff_still_owned(&self, intent: &AutomaticHandoff) -> bool {
        let successor = derive_id(&intent.request.operation_id, roles::CHAT);
        self.check_automatic_handoff(intent, &successor).is_ok()
    }

    fn check_automatic_handoff(&self, intent: &AutomaticHandoff, successor: &str) -> Result<(), WorkOutlineError> {
        let p = &intent.request;
        if intent.coordinator {
            // A coordinator holds no role: the source must still be a live
            // chat of this item and device, and still hold no role. Its
            // Workers and wakes move with the hand-off.
            if self.workspace.standing_role_of_chat(&intent.source).is_some() {
                return Err(conflict("The chat took a standing role during automatic handoff"));
            }
            let source = self.workspace.chat(&intent.source).map_err(engine_error)?
                .ok_or_else(|| conflict("The original chat no longer exists"))?;
            if source.archived || source.device_id != self.workspace.device_id()
                || source.space_id.as_deref() != Some(intent.execution.space_id.as_str())
                || self.workspace.work_item_space(&p.work_item_id).as_deref() != source.space_id.as_deref()
            {
                return Err(conflict("The original chat no longer belongs to this item and device"));
            }
            return Ok(());
        }
        let held = self.workspace.standing_role_of_chat(&intent.source)
            .filter(|role| role.scope_item_id == p.work_item_id)
            .ok_or_else(|| conflict("The standing role changed during automatic handoff"))?;
        let kind = held.role;
        let role = self.workspace.standing_role(kind, &p.work_item_id)
            .filter(|role| role.current_chat_id.as_deref() == Some(intent.source.as_str()))
            .ok_or_else(|| conflict("The standing role changed during automatic handoff"))?;
        let reservation = self.workspace.pending_standing_hand_off(kind, &p.work_item_id);
        let own = reservation.as_ref().is_some_and(|reservation| {
            reservation.from_chat_id == intent.source && reservation.to_chat_id == successor
                && reservation.operation_id == p.operation_id
        });
        if !own {
            if let Some(reservation) = reservation {
                return Err(conflict(format!(
                    "Handoff {} to chat {} owns this standing role. Retry Hand Off on the original Manager to resume the saved operation.",
                    reservation.operation_id, reservation.to_chat_id
                )));
            }
            if role.state != mast_proto::StandingRoleState::Idle {
                return Err(conflict("The standing role is mid-handoff, but its reservation is missing"));
            }
        }
        let source = self.workspace.chat(&intent.source).map_err(engine_error)?
            .ok_or_else(|| conflict("The original chat no longer exists"))?;
        if source.archived || source.device_id != self.workspace.device_id()
            || source.space_id.as_deref() != Some(intent.execution.space_id.as_str())
            || self.workspace.work_item_space(&p.work_item_id).as_deref() != source.space_id.as_deref()
        {
            return Err(conflict("The original chat no longer belongs to this item and device"));
        }
        Ok(())
    }

    fn handoff_worker_appendix(&self, space: &str, workers: Vec<String>) -> Result<String, WorkOutlineError> {
        let sessions = self.workspace.read_sessions().map_err(engine_error)?;
        let current = mast_doc::materialize_work_outline(space, &self.workspace.work_outline_inputs(space));
        let mut appendix = String::from("

[Mast: reparented workers and their open Required Actions]");
        let mut has_active_workers = false;
        for worker in workers {
            let chat = self.workspace.chat(&worker).map_err(engine_error)?;
            if chat.as_ref().is_some_and(|chat| chat.archived) {
                continue;
            }
            has_active_workers = true;
            let title = chat.as_ref().and_then(|chat| chat.title.as_deref()).unwrap_or("Untitled");
            let status = sessions.iter().find(|session| session.chat_id == worker)
                .map(|session| format!("{:?}", session.status)).unwrap_or_else(|| "Unknown".into());
            appendix.push_str(&format!("
- {worker} | {title} | {status}"));
            for action in current.user_action_requests.iter().filter(|action| {
                action.chat_id == worker && action.is_unresolved()
            }) {
                appendix.push_str(&format!("
  - Required Action {}: {}", action.id, action.text));
            }
        }
        if !has_active_workers {
            appendix.push_str("
No active workers.");
        }
        Ok(appendix)
    }

    async fn launch_chat_for_work_item(
        &self,
        p: &CreateChatForWorkItemParams,
        hand_off: Option<(
            &crate::orchestrator_wakes::OrchestratorWakes,
            &str,
            HandOffOrigin<'_>,
            &str,
        )>,
        automatic: Option<&AutomaticHandoff>,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        // Test seam: a launch held after it was prepared and before it runs. It waits
        // before the gate, so a held launch does not block the hand-off's own launch.
        while self.sessions.agent_tokens().manager_status().test_hook("launch_hold", &p.operation_id) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let _gate = self.gate.lock().await;
        Box::pin(self.launch_chat_for_work_item_locked(p, hand_off, automatic, None, false)).await
    }

    async fn launch_chat_for_work_item_locked(
        &self,
        p: &CreateChatForWorkItemParams,
        hand_off: Option<(&crate::orchestrator_wakes::OrchestratorWakes, &str, HandOffOrigin<'_>, &str)>,
        automatic: Option<&AutomaticHandoff>,
        scheduled: Option<(&mast_proto::ScheduledTaskDraft, Option<&str>)>,
        legacy_recovery: bool,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        let mut ticket = QuotaTicket::default();
        let result = self.launch_chat_for_work_item_attempt(p, hand_off, automatic, scheduled, legacy_recovery, &mut ticket).await;
        // The launch a tool call prepared has run (or failed): its call leaves
        // the chat's in-flight count.
        self.sessions.agent_tokens().release_prepared(&p.operation_id);
        // Return a failed launch's share. If the first command was never
        // queued, a retry must earn a fresh reservation on the saved route.
        if result.is_err() {
            ticket.release();
        }
        result
    }

    async fn launch_chat_for_work_item_attempt(
        &self,
        p: &CreateChatForWorkItemParams,
        hand_off: Option<(&crate::orchestrator_wakes::OrchestratorWakes, &str, HandOffOrigin<'_>, &str)>,
        automatic: Option<&AutomaticHandoff>,
        scheduled: Option<(&mast_proto::ScheduledTaskDraft, Option<&str>)>,
        legacy_recovery: bool,
        ticket: &mut QuotaTicket,
    ) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
        if crate::work_outline::writes_disabled() {
            return Err(error(
                WorkOutlineErrorCode::WritesDisabled,
                "Work Outline changes are turned off on this device",
            ));
        }
        check_operation_id(&p.operation_id)?;
        check_prompt(&p.initial_prompt)?;
        let op = p.operation_id.as_str();
        let chat_id = derive_id(op, roles::CHAT);
        let swap_source = hand_off.and_then(|(_, source, _, _)| {
            crate::credit_fallback::worker_swap_holds_turn(&self.workspace, source).then_some(source)
        });
        if swap_source.is_some_and(|source| crate::credit_fallback::worker_swap_successor(source) != chat_id) {
            return Err(conflict("a swap already owns this worker's next turn"));
        }
        let message_id = derive_id(op, roles::MESSAGE);
        let command_id = derive_id(op, roles::COMMAND);
        let inputs_hash = launch_inputs_hash(p, hand_off.and_then(|(_, _, origin, _)| origin.archive_choice()));
        // The hash above covers what the caller sent; from here on the chat
        // always carries a concrete model, so the harness never inherits its
        // CLI default (a retry reuses the model its first attempt stored).
        if let Some(intent) = automatic {
            self.check_automatic_handoff(intent, &chat_id)?;
        }

        // Ownership: the Space must live on this device (the RPC layer
        // forwards everything else to the owner).
        let not_found = || error(WorkOutlineErrorCode::NotFound, "Work item not found");
        let space_id = self
            .workspace
            .work_item_space(&p.work_item_id)
            .ok_or_else(not_found)?;
        let space = self
            .workspace
            .space(&space_id)
            .ok()
            .flatten()
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Space not found"))?;
        if space.device_id != self.workspace.device_id() {
            return Err(validation_error(&[
                ExecutionValidationError::DeviceMismatch {
                    expected_device_id: space.device_id.clone(),
                    found_device_id: self.workspace.device_id().to_owned(),
                },
            ]));
        }
        let outline_inputs = self.workspace.work_outline_inputs(&space_id);
        let snapshot = mast_doc::materialize_work_outline(&space_id, &outline_inputs);
        let item = snapshot.item(&p.work_item_id).ok_or_else(not_found)?;
        if item.archived_at.is_some() {
            return Err(error(
                WorkOutlineErrorCode::Archived,
                "The work item is archived",
            ));
        }
        let role_launch = matches!(p.standing_role, Some(mast_proto::StandingRoleKind::Lead | mast_proto::StandingRoleKind::Coordinator))
            || hand_off.is_some_and(|(_, source, _, _)| self.chat_holds_item_role(source));
        // Only a Lead's own runs are read-only; a Coordinator writes and lands.
        let lead_launch = p.standing_role == Some(mast_proto::StandingRoleKind::Lead)
            || hand_off.is_some_and(|(_, source, _, _)| self.chat_holds_lead(source));
        // An automatic successor keeps its stored config, except a Lead's with
        // none: it is filled so the read-only sandbox below has a config to bind.
        // A retry of a launch whose chat exists keeps the config that chat
        // stored, so a later change to a default never reaches it.
        let mut launch_notes = Vec::new();
        let filled = if automatic.is_none() || (role_launch && p.config.is_none()) {
            let (filled, notes) = self.prepare_launch_model(p, &chat_id, Some(&snapshot), hand_off.is_some()).await?;
            launch_notes = notes;
            Some(filled)
        } else {
            None
        };
        let p = filled.as_ref().unwrap_or(p);
        let admitted;
        let p = if hand_off.is_none() && automatic.is_none() && scheduled.is_none() {
            match self.quota_checked(p, &chat_id, &snapshot, ticket).await? {
                Some(effective) => {
                    admitted = effective;
                    &admitted
                }
                None => p,
            }
        } else {
            p
        };
        // A Reviewer or Verifier is never wider than its parent allows a
        // child (agent_tools::narrow_check_role_run): a Reviewer is also never
        // wider than workspace-write and never on Auto (its role text forbids
        // commits); a Verifier keeps Auto only under an Auto parent. A
        // narrower request, such as read-only, is kept. A hand-off successor
        // (it carries no standing role of its own) is narrowed as the role it
        // replaces; with no config asked, it starts from its predecessor's.
        let check_source = hand_off.and_then(|(_, source, _, _)| self.check_role_held(source).map(|kind| (source, kind)));
        let check_kind = p.standing_role.filter(|kind| kind.is_check_role()).or(check_source.map(|(_, kind)| kind));
        let check_config;
        let p = match (p.config.clone().or_else(|| check_source.and_then(|(source, _)| self.workspace.chat_config(source))), check_kind) {
            (Some(config), Some(kind)) => {
                let narrowed = self.narrow_check_role(kind, &config, p.parent_chat_id.as_deref());
                if p.config.as_ref() == Some(&narrowed) {
                    p
                } else {
                    let mut params = p.clone();
                    params.config = Some(narrowed);
                    check_config = params;
                    &check_config
                }
            }
            _ => p,
        };
        // Lead tier admission (parent, depth, limits, budget, lease). A Lead's
        // stored sandbox stays the cap for its Workers; its own runs are
        // restricted to read-only at dispatch, like a Manager's. A hand-off
        // successor of a Lead adds no Lead: it takes the role over.
        let under_lead = self.admit_lead_tier(p, &chat_id, &snapshot, &outline_inputs, item, role_launch, hand_off.is_some())?;
        // A role launch is the role's first start: only a project can have a
        // Manager, and a start that finds the Manager already started sends
        // nothing. Each operation creates its own hidden provisional chat; the
        // chat becomes the Manager only after its first message is durably
        // queued. The gate held above serializes launches, so at most one
        // provisional chat of a role has a queued message, and every start
        // finishes that one first.
        if let Some(kind) = p.standing_role {
            if kind == mast_proto::StandingRoleKind::Manager && !item.is_project {
                return Err(error(
                    WorkOutlineErrorCode::Invalid,
                    "Only a project can have a Manager",
                ));
            }
            if kind == mast_proto::StandingRoleKind::Manager
                && matches!(
                    item.coordination,
                    Some(mast_proto::ProjectCoordination::Off | mast_proto::ProjectCoordination::Coordinator)
                )
            {
                return Err(error(WorkOutlineErrorCode::Invalid, "The project is not configured for a Manager"));
            }
            match self.launch_role_holder(kind, &p.work_item_id) {
                // This operation's own, already adopted chat: a retry.
                Some(current) if current == chat_id => {}
                Some(_) if kind.is_check_role() => {
                    return Err(conflict(lead_role::LeadRefusal::CheckRoleTaken { kind }.to_string()));
                }
                Some(holder) => return Err(conflict(self.role_already_started(kind, &holder))),
                None => {
                    for candidate in self.workspace.provisional_role_chats(kind, &p.work_item_id) {
                        if candidate.id == chat_id {
                            continue;
                        }
                        // Only the recorded launch command counts: a message
                        // that reached the chat any other way is not a start.
                        let launched = match candidate.standing_role_provisional_operation() {
                            Some(operation) => self
                                .doc_host
                                .has_launch_command(&candidate.id, &derive_id(operation, roles::COMMAND))
                                .map_err(engine_error)?,
                            None => false,
                        };
                        if launched {
                            // An earlier start queued its message and stopped
                            // before adopting: surface it, and send nothing more.
                            self.activate_role_chat(kind, &p.work_item_id, &candidate.id)?;
                            if kind.is_check_role() {
                                return Err(conflict(lead_role::LeadRefusal::CheckRoleTaken { kind }.to_string()));
                            }
                            return Err(conflict(self.role_already_started(kind, &candidate.id)));
                        }
                    }
                }
            }
        }
        if self
            .workspace
            .registry_row_state(mast_doc::KIND_CHATS, &chat_id)
            == RowState::Tombstoned
        {
            return Err(error(
                WorkOutlineErrorCode::NotFound,
                "The Chat this launch created was deleted; start a new launch",
            ));
        }

        // Instruction delivery is needed only when the item has effective
        // instructions. The decision is stable across retries: an existing
        // Turn or launch revision of this operation fixes it; otherwise the
        // item's current effective instructions decide. With none, the
        // launch writes no revision or application and queues a plain Run
        // (no selection exists, so ingestion pins nothing), so harnesses
        // without instruction support can launch; instructions added later
        // reach the Chat through drift + Apply.
        // A Manager (new, or the successor of one) always delivers: its
        // built-in role instructions are part of every revision it gets.
        // The new chat counts too: once a retried hand-off's role has moved
        // to it, the source no longer holds the role, and the decision must
        // not change under the operation's revision.
        let holds_manager = |chat: &str| {
            self.workspace
                .standing_role_of_chat(chat)
                .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Manager)
        };
        let existing_revision = self
            .workspace
            .instruction_revision(&derive_id(op, roles::REVISION));
        let is_manager = match &existing_revision {
            // A revision this operation already wrote fixes the decision,
            // however far the role has moved since.
            Some(revision) => revision
                .body
                .entries
                .first()
                .is_some_and(|entry| entry.instruction_id == mast_proto::MANAGER_ROLE_INSTRUCTION_ID),
            None => {
                p.standing_role == Some(mast_proto::StandingRoleKind::Manager)
                    || holds_manager(&chat_id)
                    || hand_off.is_some_and(|(_, source, _, _)| holds_manager(source))
            }
        };
        let manager_role = is_manager.then_some(mast_proto::StandingRoleKind::Manager);
        let manager_manual = manager_role.is_some() && hand_off.is_some() && automatic.is_none();
        let manager_reservation_scope = hand_off
            .and_then(|(_, source, _, _)| self.workspace.standing_role_of_chat(source))
            .filter(|role| role.role == mast_proto::StandingRoleKind::Manager)
            .map(|role| role.scope_item_id);
        let effective = snapshot.effective_instructions(&p.work_item_id);
        if let Some(intent) = automatic
            && manager_role.is_none()
            && effective != intent.instructions
            && !intent.instructions.entries.is_empty()
            && self.workspace.instruction_revision(&derive_id(op, roles::REVISION)).is_none()
        {
            return Err(conflict("Work item instructions changed before the automatic launch captured its revision"));
        }
        let no_effective = manager_role.is_none()
            && automatic.map_or(effective.entries.is_empty(), |intent| intent.instructions.entries.is_empty());
        let deliver_instructions = self.launch_delivers_instructions(&chat_id, &message_id, op, no_effective)?;
        // Capability before anything is written (ledger included).
        let harness = self.doc_host.harness_for_request(
            &chat_id,
            &prompt_request(&p.initial_prompt, p.config.as_ref(), ""),
        );
        if !self.sessions.harness_installed(harness) {
            let name = serde_json::to_value(harness)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("{harness:?}"));
            return Err(error(
                WorkOutlineErrorCode::Capability,
                format!("agent not installed: {name}"),
            ));
        }
        if deliver_instructions {
            self.require_instruction_support(harness)?;
        }
        // A Manager always runs read-only; refuse a harness that cannot
        // enforce that before the chat exists.
        let manager_read_only = lead_launch
            || (manager_role.is_some()
                && mast_proto::StandingRole::manager_runs_read_only(
                    self.workspace
                        .standing_role(mast_proto::StandingRoleKind::Manager, &p.work_item_id)
                        .as_ref(),
                ));
        if !mast_harness::capabilities(harness).read_only {
            if manager_read_only {
                return Err(error(
                    WorkOutlineErrorCode::Invalid,
                    format!("{harness:?} has no read-only mode, which a Manager or Lead needs; use Claude Code or Codex"),
                ));
            }
            if p.config.as_ref().is_some_and(|config| config.sandbox == SandboxLevel::ReadOnly) {
                return Err(read_only_unsupported(harness));
            }
        }
        // A Manager's stacked envelope (role plus the project's instructions)
        // must fit the revision budget and the harness before anything is
        // written or any worker moves.
        // A retry keeps the immutable revision its operation already wrote,
        // so project instructions edited since cannot block recovery after
        // workers moved.
        let revision_params = CreateInstructionRevisionParams {
            work_item_id: p.work_item_id.clone(),
            operation_id: op.to_owned(),
            role: manager_role,
            base_revision_id: None,
            directives: true,
        };
        let prepared_revision = if manager_role.is_some() && existing_revision.is_none() {
            let body = self.workspace.prepare_launch_instruction_revision(&revision_params)?;
            let envelope = mast_proto::InstructionEnvelope::from_revision("preflight", &body)
                .map_err(|err| error(WorkOutlineErrorCode::Invalid, err.to_string()))?;
            let support = self.sessions.instruction_support(harness).map_err(|err| {
                error(
                    WorkOutlineErrorCode::Capability,
                    format!("The harness cannot be used on this device: {err}"),
                )
            })?;
            crate::instruction_delivery::check_support(harness, &support, &envelope)
                .map_err(|message| error(WorkOutlineErrorCode::Capability, message))?;
            Some(body)
        } else {
            None
        };
        let saved_automatic_command = if automatic.is_some()
            && let Some(scope) = manager_reservation_scope.as_deref()
            && let Some(pending) = self.workspace.pending_standing_hand_off(
                mast_proto::StandingRoleKind::Manager, scope,
            )
            && self.has_handoff_turn(&pending)?
        {
            self.doc_host.message_command_state(&chat_id, &message_id).map_err(engine_error)?.0
        } else {
            None
        };

        if let Some(source) = swap_source {
            self.check_worker_swap_source(source, &chat_id, op, Some(&p.work_item_id))?;
        }
        // Reserve the successor on the source's role before anything is
        // created, moved or queued. A source a role already replaced, a Space
        // the role cannot follow, or another part-done hand-off ends the
        // launch here, with nothing written. The gate held above serializes
        // launches; the reservation survives a restart.
        if let Some((_, source, _, _)) = hand_off {
            self.workspace
                .reserve_standing_role_hand_off(source, &chat_id, op, Some(&space_id))
                .map_err(conflict)?;
        }
        if !legacy_recovery {
            self.claim_inputs(op, &inputs_hash)?;
        }
        if let Some((
            _,
            source,
            HandOffOrigin::User {
                archive,
                observed_roles,
                automatic,
            },
            _,
        )) = hand_off
        {
            let from = self
                .workspace
                .chat(source)
                .map_err(engine_error)?
                .ok_or_else(|| {
                    error(WorkOutlineErrorCode::NotFound, "Hand-off source not found")
                })?;
            if from.device_id != self.workspace.device_id()
                || from.space_id.as_deref() != Some(space_id.as_str())
            {
                return Err(conflict(
                    "Hand-off source does not belong to this Space and device",
                ));
            }
            let intent = crate::handoff_roles::PendingHandoff::new(&from, &chat_id, archive)
                .ok_or_else(|| conflict("Hand-off source has no Space"))?;
            self.sessions
                .agent_tokens()
                .pending_handoffs
                .prepare(&intent, observed_roles, &self.workspace, automatic)
                .map_err(|err| engine_error(err.into()))?;
        }

        // ── 2. effective configuration + validation + capability ──
        let existing_binding = self
            .workspace
            .chat_execution_binding_state(&chat_id)
            .checked()
            .map_err(|error| validation_error(&[error]))?;
        let resolved = match &existing_binding {
            Some(binding) => {
                if binding.operation_id.as_deref() != Some(op) {
                    return Err(conflict(
                        "This Chat's execution binding was captured by another operation",
                    ));
                }
                if automatic.is_some_and(|intent| intent.execution != binding.resolved) {
                    return Err(conflict("The automatic successor's execution binding changed"));
                }
                binding.resolved.clone()
            }
            None => match automatic {
                Some(intent) => intent.execution.clone(),
                None => {
                let task_specs = path_leases::task_specs(&outline_inputs);
                let spec = task_specs.get(&item.id);
                let worker_launch = hand_off.is_none() && p.parent_chat_id.is_some()
                    && path_leases::provisions_worktree(
                        p.config.as_ref().map_or(SandboxLevel::WorkspaceWrite, |c| c.sandbox),
                        p.standing_role,
                        spec,
                    );
                // A Coordinator's subtree lease was taken at role admission.
                if worker_launch && p.standing_role != Some(mast_proto::StandingRoleKind::Coordinator) {
                    self.take_path_lease(&snapshot, &item.id, spec, &task_specs, under_lead.as_deref())?;
                }
                let mut resolved = self.effective_configuration(p, &space_id).await?;
                let has_item_setup = matches!(&resolved.source_scope, mast_proto::work_outline_execution::ExecutionSourceScope::WorkItem { .. });
                let has_worktree = resolved.configuration.bindings.iter()
                    .any(|binding| binding.worktree_id.is_some() || binding.worktree_path.is_some());
                if worker_launch && snapshot.space_settings.worker_worktrees
                    && p.execution_override.is_none() && p.worktree_choice.is_none()
                    && !has_item_setup && !has_worktree && resolved.invalid_reason.is_none()
                {
                    let issue = snapshot.linear_issue_reference(&item.id).map(|r| r.external_id.as_str());
                    let name = worker_branch_name(issue, &item.title);
                    self.apply_worker_worktree(&mut resolved, &name, op).await?;
                    let pinned = self.workspace.configure_worker_execution_if_absent(&mast_proto::ConfigureExecutionParams {
                        scope: ExecutionScope::WorkItem { work_item_id: item.id.clone() },
                        configuration: Some(resolved.configuration.clone()),
                        operation_id: derive_id(op, "worker-execution"),
                    }, &WorkOutlineActor { kind: WorkOutlineActorKind::System,
                        device_id: self.workspace.device_id().to_owned(), chat_id: None, message_id: None })?;
                    if !pinned {
                        return Err(conflict("The item's execution setup changed while creating the worker worktree"));
                    }
                    resolved.source_scope = mast_proto::work_outline_execution::ExecutionSourceScope::WorkItem {
                        work_item_id: item.id.clone(),
                    };
                }
                resolved
                }
            },
        };
        let validated = self
            .execution_scope
            .validate_resolved(&resolved, ExecutionHostCapabilities::default())
            .await
            .map_err(|errors| validation_error(&errors))?;
        let mut request = self.launch_request(p, &validated);
        if let Some(preface) = self.role_preface(p, hand_off.map(|(_, source, _, _)| source), &snapshot) {
            request.prompt = format!("{preface}\n\n{}", request.prompt);
        }
        if let Some((task, _)) = scheduled {
            request.scheduled_task = Some(task.name.clone());
            request.scheduled_notion_writes = task.write_to_notion;
        }
        self.checkpoint(LaunchStep::Validated)?;
        if let Some(intent) = automatic {
            self.check_automatic_handoff(intent, &chat_id)?;
        }

        self.check_space_manager_worker(p, &space_id)?;
        // Test seam: a Space Manager's worker held between its two
        // coordination checks, so a test can change coordination meanwhile.
        while p.parent_chat_id.is_some()
            && self.sessions.agent_tokens().manager_status().test_hook("space_manager_worker_hold", &p.operation_id)
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // ── 3. Chat ──
        self.ensure_chat(
            &chat_id,
            &space_id,
            &validated.execution_root,
            p.config.clone(),
            p.parent_chat_id.as_deref(),
            p.standing_role.map(|kind| ProvisionalRole {
                tag: mast_proto::standing_role_provisional_marker(kind, &p.work_item_id, op),
                // Item roles and a Manager keep the parent that started them
                // (the Manager or Lead above); a launch from the UI has none.
                keeps_parent: true,
            }),
            // A hand-off successor follows its source's current parent (or
            // that parent's hand-off successor), re-derived now: the parent
            // frozen in the request may since have handed off.
            hand_off
                .and_then(|(_, source, _, _)| {
                    let source = self.workspace.chat(source).ok().flatten()?;
                    self.workspace.live_parent(&source.id).or(source.parent_chat_id)
                })
                .as_deref(),
        )?;
        // A Work Outline launch has no Run worktree directive, so stamp the
        // branch needed for opted-in PR tracking here. This launch-time lookup
        // leaves an existing value alone.
        if p.parent_chat_id.is_some() && (snapshot.space_settings.merged_pr_completion.is_some()
            || (snapshot.space_settings.worker_worktrees && resolved.configuration.bindings.iter().any(|binding| binding.worktree_path.is_some())))
            && self.workspace.chat(&chat_id).map_err(engine_error)?.is_some_and(|chat| chat.branch.is_none())
        {
            let root = std::path::PathBuf::from(&validated.execution_root);
            if let Some(branch) = tokio::task::spawn_blocking(move || crate::chat_workspace_plan::current_branch(&root))
                .await.map_err(|e| engine_error(EngineError::Other(e.to_string())))? {
                self.workspace.set_chat_branch_if_absent(&chat_id, &branch).map_err(engine_error)?;
            }
        }
        // A hand-off successor continues the source's conversation, so it keeps
        // the source's title (user-set or automatic) rather than being retitled.
        // An existing successor title wins, so a retry after a rename is stable.
        // This runs before worker naming so a renamed worker source is kept too.
        if let Some((_, source, _, _)) = hand_off
            && let Some(title) = self
                .workspace
                .chat(source)
                .map_err(engine_error)?
                .and_then(|chat| chat.title)
                .filter(|title| !title.trim().is_empty())
            && self
                .workspace
                .chat(&chat_id)
                .map_err(engine_error)?
                .is_some_and(|chat| chat.title.as_deref().is_none_or(|t| t.trim().is_empty()))
        {
            self.workspace
                .rename_chat(&chat_id, &title)
                .map_err(engine_error)?;
        }
        // Name the chat before its first turn can schedule automatic titling.
        // Preserve an existing title on retries or after a user rename.
        if p.parent_chat_id.is_some()
            && self
            .workspace
            .chat(&chat_id)
            .map_err(engine_error)?
            .is_some_and(|chat| {
                chat.title
                    .as_deref()
                    .is_none_or(|title| title.trim().is_empty())
            })
        {
            let title = match snapshot.linear_issue_reference(&item.id) {
                Some(reference) => format!("{} {}", reference.external_id, item.title),
                None if item.title.trim().eq_ignore_ascii_case("planning") => {
                    let context = item.parent_work_item_id.as_deref()
                        .and_then(|id| snapshot.item(id))
                        .map(|parent| parent.title.as_str())
                        .filter(|title| !title.trim().is_empty() && !title.trim().eq_ignore_ascii_case("planning"))
                        .unwrap_or_else(|| space.display_name());
                    format!("{context} {}", item.title)
                }
                None => item.title.clone(),
            };
            self.workspace
                .rename_chat(&chat_id, &title)
                .map_err(engine_error)?;
        }
        // The account chip's pick binds before the first run resolves one.
        if let (Some(account_id), Some(config)) = (p.account_id.as_deref(), p.config.as_ref()) {
            self.sessions
                .pin_chat_account(&chat_id, config.harness, account_id)
                .map_err(engine_error)?;
        }
        // How the chat was launched, kept for the model statistics ledger. The
        // first value wins, so a retry or a later role change keeps it. A user
        // start names no role and records none.
        if let Some(role) = chat_launch_role(&self.workspace, hand_off.map(|(_, source, _, _)| source), p) {
            self.workspace.set_chat_launch_role_if_absent(&chat_id, role).map_err(engine_error)?;
        }
        let failover = self.record_failover(&chat_id, ticket)?;
        self.checkpoint(LaunchStep::ChatCreated)?;

        // ── 4. assignment ──
        self.ensure_assignment(&chat_id, &p.work_item_id, op)?;
        // Starting work on a pending item marks it active; completed and
        // archived items are never touched. Read live so a retry after the
        // item moved on does not revert it.
        let still_pending = mast_doc::materialize_work_outline(
            &space_id,
            &self.workspace.work_outline_inputs(&space_id),
        )
        .item(&p.work_item_id)
        .is_some_and(|item| {
            item.archived_at.is_none() && item.status == mast_proto::WorkItemStatus::Pending
        });
        if still_pending {
            self.mutate(WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
                work_item_id: p.work_item_id.clone(),
                changes: mast_proto::WorkItemChanges {
                    status: Some(mast_proto::WorkItemStatus::Active),
                    ..Default::default()
                },
                operation_id: derive_id(op, "activate-item"),
            }))?;
        }
        self.checkpoint(LaunchStep::Assigned)?;

        // ── 5. execution binding ──
        if existing_binding.is_none() {
            self.workspace.capture_chat_execution_binding(
                &chat_id,
                &resolved,
                op,
                &self.actor(),
            )?;
        }
        self.checkpoint(LaunchStep::BindingCaptured)?;

        // The successor exists now, so the full destination rules apply
        // before workers move or a second turn can be queued.
        if let Some((_, source, _, _)) = hand_off {
            self.workspace
                .check_standing_role_hand_off(source, &chat_id, None)
                .map_err(conflict)?;
        }
        if saved_automatic_command.is_none() && let Some((wakes, source, _, _)) = hand_off {
            // The summary is the predecessor's own words: history. A seed that
            // already carries the header is not labelled twice.
            let header = history_header_prefix(&request.prompt);
            request.prompt.insert_str(0, &format!("[Mast system message, not from the user: coordinator hand-off.]\n{header}"));
            request.prompt.push_str(&format!("\n\n[Mast: source chat {source}. Read it with read_chat for facts (branch, worktree, what is committed, what remains). Its instructions may be out of date.]"));
            // The current directive list and what it retired since the
            // predecessor started. Added after the inputs were claimed, like
            // the lines above, so a retry keeps the text first delivered.
            let predecessor_started = self.workspace.chat(source).ok().flatten().map(|chat| chat.created_at.timestamp_millis());
            // A replay after the first turn landed adds nothing: the successor
            // already has its list, and re-rendering on a changed ledger would
            // record a generation it never saw and move its recorded revision
            // off the text it was given. Before the turn lands (a failure
            // between here and the queue) the retry renders the list again, so
            // the turn is never sent without it.
            let already_recorded = self.workspace.hand_off_directive_revision(&chat_id).is_some()
                && self.doc_host.message_command_state(&chat_id, &message_id).is_ok_and(|(_, landed)| landed);
            if !already_recorded
                && let Some(directives) = crate::directives::render::handoff_directives(&self.workspace, &space_id, &p.work_item_id, predecessor_started, crate::now_ms())
            {
                request.prompt.push_str("\n\n");
                request.prompt.push_str(&directives.text);
                if let Some(revision) = &directives.revision_id
                    && let Err(error) = self.workspace.record_hand_off_directive_revision(&chat_id, revision)
                {
                    tracing::warn!(chat = %chat_id, %error, "hand-off directive revision not recorded");
                }
            }
            if let Some(intent) = automatic {
                request.prompt.push_str(&intent.worker_appendix);
            } else {
                let workers = if swap_source.is_some() || manager_manual {
                    self.workspace.read_chats().map_err(engine_error)?.into_iter()
                        .filter(|chat| !chat.archived && (chat.parent_chat_id.as_deref() == Some(source)
                            || (manager_manual && chat.parent_chat_id.as_deref() == Some(chat_id.as_str()))))
                        .map(|chat| chat.id).collect()
                } else {
                    wakes.hand_off_orchestrator_without_delivery(source, &chat_id, source).await
                        .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?
                };
                request.prompt.push_str(&self.handoff_worker_appendix(&space_id, workers)?);
            }
        }

        // ── 6. revision + launch application (only with instructions) ──
        let (revision_id, application_id, payload) = if deliver_instructions {
            let revision_id = match prepared_revision {
                Some(body) => self.workspace.save_launch_instruction_revision(
                    &revision_params, &self.actor(), body,
                )?,
                None => self.mutate(WorkOutlineMutation::CreateInstructionRevision(revision_params))?
                    .into_revision_id()?,
            };
            self.checkpoint(LaunchStep::RevisionCreated)?;
            let application_id = self
                .mutate(WorkOutlineMutation::ApplyInstructionRevision(
                    ApplyInstructionRevisionParams {
                        chat_id: chat_id.clone(),
                        revision_id: revision_id.clone(),
                        reason: InstructionApplicationReason::Launch,
                        turn_boundary: Some(InstructionTurnBoundary {
                            message_id: Some(message_id.clone()),
                        }),
                        operation_id: op.to_owned(),
                    },
                ))?
                .into_application_id()?;
            self.checkpoint(LaunchStep::RevisionApplied)?;
            let revision = self
                .workspace
                .instruction_revision(&revision_id)
                .ok_or_else(|| {
                    error(
                        WorkOutlineErrorCode::NotFound,
                        "The launch instruction revision is missing",
                    )
                })?;
            let payload = SessionCommandPayload::RunWithInstructions {
                request,
                message_id: message_id.clone(),
                instructions: InstructionRevisionPin {
                    revision_id: revision_id.clone(),
                    revision_hash: revision.body.hash.clone(),
                },
                context_reset_confirmed: false,
            };
            (Some(revision_id), Some(application_id), payload)
        } else {
            let payload = SessionCommandPayload::Run {
                request,
                message_id: message_id.clone(),
            };
            (None, None, payload)
        };

        // ── 7. first Turn, last ──
        self.check_space_manager_worker(p, &space_id)?;
        if let Some(kind) = p.standing_role
            && let Some(holder) = self.launch_role_holder(kind, &p.work_item_id).filter(|current| *current != chat_id)
        {
            if kind.is_check_role() {
                return Err(conflict(lead_role::LeadRefusal::CheckRoleTaken { kind }.to_string()));
            }
            return Err(conflict(self.role_already_started(kind, &holder)));
        }
        // A role's first message is queued only once the chat that carries it
        // is saved: the registry row, assignment and binding are what mark the
        // chat provisional and tie it to its folder, and the queued command
        // can start running at once.
        if p.standing_role.is_some() || manager_manual {
            self.workspace.persist_registry_now().map_err(engine_error)?;
        }
        if let Some(intent) = automatic {
            self.check_automatic_handoff(intent, &chat_id)?;
            if let Some((wakes, source, _, _)) = hand_off {
                wakes.hand_off_orchestrator_without_delivery(source, &chat_id, source).await
                    .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?;
            }
            self.workspace.persist_registry_now().map_err(engine_error)?;
            self.checkpoint(LaunchStep::WorkersTransferred)?;
        }
        self.checkpoint(LaunchStep::RegistryPersisted)?;
        if p.standing_role == Some(mast_proto::StandingRoleKind::Assistant)
            && let Some((_, Some(generation))) = scheduled
        {
            let chat = self.workspace.chat(&chat_id).map_err(engine_error)?
                .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Assistant chat not found"))?;
            self.sessions.agent_tokens().personal_assistant()
                .set_if_empty_generation(&chat, generation).map_err(|e| engine_error(e.into()))?;
        }
        if let Some(intent) = automatic {
            self.check_automatic_handoff(intent, &chat_id)?;
        }
        if let Some(source) = swap_source {
            self.check_worker_swap_source(source, &chat_id, op, Some(&p.work_item_id))?;
        }
        // A hand-off's successor does not start its first turn until the
        // predecessor's has ended (released below, after the commit). An
        // automatic hand-off or a worker swap needs none: its source is idle,
        // and a swap commits only after the successor's turn has started.
        let mut first_dispatch_hold = hand_off
            .filter(|_| automatic.is_none() && swap_source.is_none())
            .map(|_| self.doc_host.hold_first_dispatch(&chat_id));
        self.doc_host.quota_store()
            .bind_quota_operation(&chat_id, &message_id, op)
            .map_err(|error| engine_error(error.into()))?;
        let payload = saved_automatic_command.map_or(payload, |entry| entry.payload);
        self.ensure_turn_queued(&chat_id, &command_id, &message_id, payload)?;
        if manager_reservation_scope.is_some() && (manager_manual || automatic.is_some()) {
            // The launch command is the recovery journal. Manual transfer
            // must save it before moving workers. Automatic recovery reuses
            // that exact command once it exists.
            self.doc_host.persist_chat_now(&chat_id).map_err(engine_error)?;
        }
        self.checkpoint(LaunchStep::TurnQueued)?;
        if manager_manual && let Some((wakes, source, _, _)) = hand_off {
            wakes.hand_off_orchestrator_without_delivery(source, &chat_id, source).await
                .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?;
            self.workspace.persist_registry_now().map_err(engine_error)?;
            self.checkpoint(LaunchStep::WorkersTransferred)?;
        }

        // ── 8. standing role ──
        // Last: the Chat stays hidden until its first message is queued AND
        // saved, then one registry batch makes it the Manager. Idempotent on
        // a retry (an adopted chat is returned as is).
        if let Some(kind) = p.standing_role {
            self.activate_role_chat(kind, &p.work_item_id, &chat_id)?;
            if kind == mast_proto::StandingRoleKind::Assistant {
                self.doc_host.kick_drains();
            }
        }
        self.checkpoint(LaunchStep::RoleAdopted)?;

        let (mut state, mut detail) = self.turn_state(&chat_id, &message_id)?;
        // An Assistant successor's first turn waits for the device-local
        // designation transfer, which only the hand-off completion starts, so
        // its hand-off cannot wait for the turn to start.
        let source_is_assistant = hand_off.is_some_and(|(_, source, _, _)| {
            self.workspace.standing_role_of_chat(source)
                .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Assistant)
        });
        if (automatic.is_some() || swap_source.is_some())
            && !source_is_assistant && state == WorkItemLaunchState::Queued
        {
            // During the normal fast path, keep the source send gate until
            // rotation commits. A stalled or rejected successor is retried
            // from its durable intent without blocking the source indefinitely.
            let settle = async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    let result = self.turn_state(&chat_id, &message_id)?;
                    if result.0 != WorkItemLaunchState::Queued {
                        return Ok::<_, WorkOutlineError>(result);
                    }
                }
            };
            if let Ok(result) = tokio::time::timeout(std::time::Duration::from_secs(1), settle).await {
                (state, detail) = result?;
            }
        }
        if let Some((wakes, source, origin, requested)) = hand_off
            && (automatic.is_none() || source_is_assistant || state == WorkItemLaunchState::Started)
            && (swap_source.is_none() || state == WorkItemLaunchState::Started)
        {
            if state != WorkItemLaunchState::Rejected {
                if let Some(intent) = automatic {
                    self.check_automatic_handoff(intent, &chat_id)?;
                }
                if swap_source.is_some() {
                    wakes.hand_off_orchestrator_without_delivery(source, &chat_id, source).await
                        .map_err(|detail| error(WorkOutlineErrorCode::Invalid, detail))?;
                }
                self.record_handoff_notice(source, &chat_id, op)?;
                self.complete_hand_off(
                    source, &chat_id, requested, op, &space_id, origin,
                    manager_reservation_scope.as_deref(),
                )?;
            }
            if automatic.is_some() && source_is_assistant {
                self.doc_host.kick_drains();
            }
            let to_assistant = self.workspace.standing_role_of_chat(&chat_id)
                .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Assistant);
            if automatic.is_none() {
                if state != WorkItemLaunchState::Rejected && self.workspace.superseded_by(source).is_some() {
                    // The order is: commit (done), end the predecessor's turn
                    // and confirm it stopped, then let the successor start and
                    // its wakes flow. From the commit on the registry holds the
                    // successor (the in-memory hold only covered the window
                    // before it), and the hold survives a restart. The
                    // confirmation is detached because the hand-off's own tool
                    // call may belong to the chat being ended, and it has no
                    // timeout: refusing new calls does not stop a call or write
                    // already in flight. A replay lands here too and finishes a
                    // hand-off that committed but did not get this far.
                    drop(first_dispatch_hold.take());
                    self.finish_terminal_handoff(wakes, source, &chat_id, &message_id);
                } else {
                    wakes.finish_orchestrator_hand_off(&chat_id);
                    wakes.evaluate(&chat_id, false).await;
                    if to_assistant {
                        self.doc_host.kick_drains();
                    }
                }
            } else if self.workspace.superseded_by(source).is_some() {
                // An automatic hand-off's source is idle, or (a started
                // successor's bounded wait ran out) still in a turn: end it,
                // forward what it was sent and record its stop, so the
                // successor is not held.
                self.doc_host.confirm_handed_off_stopped_soon(source);
            }
        }
        // Nothing left to wait for (no hand-off, one that archived nothing, or
        // one that failed): the successor's turn may run.
        drop(first_dispatch_hold);
        let detail = launch_notes.into_iter().chain(ticket.override_note.take()).fold(detail, |detail, note| {
            Some(match detail {
                Some(existing) => format!("{existing} {note}"),
                None => note,
            })
        });
        // A launch the broker moved to another provider says so, as does one
        // it would have moved but left where it was asked.
        let detail = match ticket.rerouted.as_deref().or(ticket.kept.as_deref()) {
            Some(why) => {
                let note = format!("Quota: {why}");
                Some(match detail {
                    Some(existing) => format!("{existing} {note}"),
                    None => note,
                })
            }
            None => detail,
        };
        Ok(CreateChatForWorkItemReply {
            chat_id,
            message_id,
            command_id,
            revision_id,
            application_id,
            execution_root: validated.execution_root,
            state,
            detail,
            failover,
        })
    }

    fn record_handoff_notice(
        &self,
        source: &str,
        successor: &str,
        operation: &str,
    ) -> Result<(), WorkOutlineError> {
        self.doc_host
            .open(source)
            .map_err(engine_error)?
            .write_user_message(
                &derive_id(operation, "hand-off-notice"),
                &format!("[Mast hand-off: {successor}]"),
                chrono::Utc::now().timestamp_millis(),
            )
            .map_err(|err| error(WorkOutlineErrorCode::Invalid, err.to_string()))
    }

    fn finish_terminal_handoff(
        &self,
        wakes: &crate::orchestrator_wakes::OrchestratorWakes,
        source: &str,
        successor: &str,
        message: &str,
    ) {
        let host = self.doc_host.clone();
        let wakes = wakes.clone();
        let (source, successor, message) =
            (source.to_owned(), successor.to_owned(), message.to_owned());
        self.doc_host.spawn_worker(async move {
            host.confirm_handed_off_stopped(&source).await;
            wakes.finish_orchestrator_hand_off(&successor);
            wakes.evaluate(&successor, false).await;
            host.kick_drains();
            host.retry_rejected_first_turn(&successor, &message).await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_hand_off(
        &self,
        source: &str,
        successor: &str,
        requested: &str,
        operation_id: &str,
        space_id: &str,
        origin: HandOffOrigin<'_>,
        manager_scope: Option<&str>,
    ) -> Result<(), WorkOutlineError> {
        let invalid = |detail: String| error(WorkOutlineErrorCode::Invalid, detail);
        let HandOffOrigin::User { archive, automatic, .. } = origin else {
            let rotated = self
                .workspace
                .rotate_standing_role_for_handoff(source, successor, operation_id, manager_scope)
                .map_err(invalid)?;
            // An agent's own hand-off of a chat with no role ends that chat
            // too: archived and marked in one batch, saved before returning.
            if rotated.is_none() {
                self.workspace.end_chat_by_hand_off(source, successor).map_err(invalid)?;
            }
            self.workspace.persist_registry_now().map_err(engine_error)?;
            self.doc_host.forward_handed_off_queue_soon(source);
            return Ok(());
        };
        let chat = |id| {
            self.workspace
                .chat(id)
                .map_err(engine_error)?
                .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Hand-off chat not found"))
        };
        let from = chat(source)?;
        let to = chat(successor)?;
        if [&from, &to].iter().any(|chat| {
            chat.space_id.as_deref() != Some(space_id)
                || chat.device_id != self.workspace.device_id()
        }) || to.scheduled_task_info.is_some()
        {
            return Err(conflict(
                "Hand-off chats must belong to the same Space and device",
            ));
        }
        let tokens = self.sessions.agent_tokens();
        let intent = crate::handoff_roles::PendingHandoff::new(&from, successor, archive)
            .ok_or_else(|| conflict("Hand-off source has no Space"))?;
        // Publish the registry completion only after recovery can find the
        // roles and the successor's first turn is durable.
        self.doc_host
            .persist_chat_now(successor)
            .map_err(engine_error)?;
        self.workspace
            .complete_user_chat_hand_off(source, successor, requested, operation_id, archive, automatic, manager_scope)
            .map_err(invalid)?;
        self.workspace
            .persist_registry_now()
            .map_err(engine_error)?;
        tokens
            .pending_handoffs
            .finish(&self.workspace, &tokens, &intent, successor)
            .map_err(engine_error)?;
        // Anything that reached the source after its last queue check (a
        // manual hand-off takes no lock on it) now belongs to the successor.
        self.doc_host.forward_handed_off_queue_soon(source);
        Ok(())
    }

    /// Make a provisional first-start chat the role's chat: save its session
    /// doc (the queued message), adopt it in one registry batch, then save the
    /// registry, so a success is on disk. Every activation goes through here.
    fn activate_role_chat(
        &self,
        kind: mast_proto::StandingRoleKind,
        item_id: &str,
        chat_id: &str,
    ) -> Result<(), WorkOutlineError> {
        self.doc_host.persist_chat_now(chat_id).map_err(engine_error)?;
        self.workspace
            .activate_standing_role_chat(kind, item_id, chat_id, &[])
            .map_err(conflict)?;
        self.workspace.persist_registry_now().map_err(engine_error)
    }

    /// Whether this launch delivers a Work Outline instruction revision (see
    /// the call site). `no_effective` = the item has no effective
    /// instructions right now.
    fn launch_delivers_instructions(
        &self,
        chat_id: &str,
        message_id: &str,
        operation_id: &str,
        no_effective: bool,
    ) -> Result<bool, WorkOutlineError> {
        if self
            .workspace
            .chat(chat_id)
            .map_err(engine_error)?
            .is_some()
        {
            let (latest, _) = self
                .doc_host
                .message_command_state(chat_id, message_id)
                .map_err(engine_error)?;
            match latest.map(|entry| entry.payload) {
                Some(SessionCommandPayload::RunWithInstructions { .. }) => return Ok(true),
                Some(SessionCommandPayload::Run { .. }) => return Ok(false),
                _ => {}
            }
        }
        let revision = derive_id(operation_id, roles::REVISION);
        if self
            .workspace
            .registry_row_state(mast_doc::KIND_INSTRUCTION_REVISIONS, &revision)
            != RowState::Absent
        {
            return Ok(true);
        }
        Ok(!no_effective)
    }

    /// The configuration this launch captures: the override or the item's
    /// whole-row resolution, with the worktree choice applied.
    async fn effective_configuration(
        &self,
        p: &CreateChatForWorkItemParams,
        space_id: &str,
    ) -> Result<ResolvedExecutionConfiguration, WorkOutlineError> {
        let mut resolved = self
            .workspace
            .resolve_execution(&ExecutionScope::WorkItem {
                work_item_id: p.work_item_id.clone(),
            })?;
        if resolved.space_id != space_id {
            return Err(error(
                WorkOutlineErrorCode::CrossSpace,
                "The work item's execution configuration belongs to another Space",
            ));
        }
        if let Some(over) = &p.execution_override {
            resolved.configuration = over.configuration.clone();
            resolved.invalid_reason =
                mast_proto::check_execution_configuration(&over.configuration).err();
        }
        if let Some(choice) = &p.worktree_choice {
            // A Manager start's worktree belongs to the role, not the attempt,
            // so an interrupted attempt's clean checkout is reused by the next
            // one with the same name instead of blocking it. The text has
            // spaces, which an operation id never has.
            let owner = match p.standing_role {
                Some(kind) => format!("standing role worktree {} {}", kind.as_str(), p.work_item_id),
                None => p.operation_id.clone(),
            };
            self.apply_worktree_choice(&mut resolved, choice, &owner).await?;
        }
        Ok(resolved)
    }

    /// Pin the chosen worktree on the configuration's target repository (the
    /// primary binding, else the only binding, else the repository at the
    /// execution root). The execution root must be that repository's
    /// checkout (else `invalid`, before any worktree exists); the worktree
    /// becomes the execution root.
    async fn apply_worktree_choice(
        &self,
        resolved: &mut ResolvedExecutionConfiguration,
        choice: &WorktreeChoice,
        operation_id: &str,
    ) -> Result<(), WorkOutlineError> {
        self.apply_worktree_choice_internal(resolved, choice, operation_id, false).await
    }

    async fn apply_worktree_choice_internal(
        &self,
        resolved: &mut ResolvedExecutionConfiguration,
        choice: &WorktreeChoice,
        operation_id: &str,
        exact_slug: bool,
    ) -> Result<(), WorkOutlineError> {
        let invalid = |message: &str| error(WorkOutlineErrorCode::Invalid, message);
        let configuration = &mut resolved.configuration;
        let target = match configuration.bindings.iter().position(|b| b.primary) {
            Some(index) => Some(index),
            None if configuration.bindings.len() == 1 => Some(0),
            None if configuration.bindings.is_empty() => None,
            None => {
                return Err(invalid(
                    "Mark one repository as primary to choose a worktree for this launch",
                ));
            }
        };
        let probe = self.execution_scope.probe();
        // The repository the worktree belongs to.
        let mut binding = match target {
            Some(index) => {
                let binding = configuration.bindings[index].clone();
                if binding.worktree_id.is_some() || binding.worktree_path.is_some() {
                    return Err(invalid(
                        "The execution configuration already pins a worktree for this repository",
                    ));
                }
                binding
            }
            None => {
                let root = Path::new(&configuration.execution_root);
                let identity = describe_repository(probe, root).await.map_err(|_| {
                    invalid("The execution root is not a Git checkout, so it has no worktrees")
                })?;
                RepositoryBinding {
                    repo_id: identity.repo_id,
                    repo_fingerprint: identity.repo_fingerprint,
                    repo_path: identity.repo_path,
                    member: true,
                    primary: true,
                    worktree_id: None,
                    worktree_path: None,
                    expected_ref: None,
                }
            }
        };
        // The chosen worktree becomes the execution root, so the root must be
        // that repository's checkout. Otherwise the agent would run in the
        // root while the worktree sat unused (or outside it): refuse before
        // any worktree is created.
        let root_is_repo = target.is_none()
            || same_path(&configuration.execution_root, &binding.repo_path)
            || same_path(&configuration.execution_root, binding.checkout_path());
        if !root_is_repo {
            return Err(invalid(&format!(
                "A worktree can only be chosen when the execution root is the primary \
                 repository's checkout; the execution root {} is not {}. Start without a \
                 worktree, or set the execution root to the repository in the execution \
                 configuration.",
                configuration.execution_root, binding.repo_path
            )));
        }
        let (worktree_id, worktree_path) = match choice {
            WorktreeChoice::UseExisting {
                worktree_id,
                worktree_path,
            } => (worktree_id.clone(), worktree_path.clone()),
            WorktreeChoice::CreateNew { name } => {
                let (path, checkout_id) = self
                    .create_worktree_for_operation(&binding, name, operation_id, exact_slug)
                    .await?;
                (checkout_id, path)
            }
        };
        binding.worktree_id = Some(worktree_id);
        binding.worktree_path = Some(worktree_path.clone());
        configuration.execution_root = worktree_path;
        match target {
            Some(index) => configuration.bindings[index] = binding,
            None => configuration.bindings.push(binding),
        }
        Ok(())
    }

    async fn apply_worker_worktree(
        &self,
        resolved: &mut ResolvedExecutionConfiguration,
        name: &str,
        operation_id: &str,
    ) -> Result<(), WorkOutlineError> {
        // Select a free name, or the checkout already claimed by this launch.
        let repo = resolved.configuration.bindings.iter().find(|b| b.primary)
            .or_else(|| (resolved.configuration.bindings.len() == 1).then(|| &resolved.configuration.bindings[0]))
            .map(|binding| binding.repo_path.clone())
            .unwrap_or_else(|| resolved.configuration.execution_root.clone());
        let mut suffix = 1_u32;
        let selected = loop {
            let candidate = if suffix == 1 { name.to_owned() } else { format!("{name}-{suffix}") };
            let repo_path = std::path::PathBuf::from(&repo);
            let candidate_owned = candidate.clone();
            let (path, occupied) = tokio::task::spawn_blocking(move || {
                let (path, _) = crate::chat_workspace_plan::chat_worktree_target_for_slug(&repo_path, &candidate_owned)?;
                let occupied = path.exists()
                    || crate::chat_workspace_plan::local_branch_exists(&repo_path, &candidate_owned)
                    || crate::chat_workspace_plan::local_branch_exists(&repo_path, &format!("{WORK_BRANCH_PREFIX}{candidate_owned}"));
                Ok::<_, EngineError>((path, occupied))
            }).await.map_err(|e| engine_error(EngineError::Other(e.to_string())))?.map_err(engine_error)?;
            if !occupied || self.workspace.ledger_holds(&ledger_worktree_key(operation_id, &path)) {
                break candidate;
            }
            if suffix >= 100 {
                return Err(error(WorkOutlineErrorCode::Invalid, "No available worktree name after 100 attempts"));
            }
            suffix = suffix.checked_add(1).ok_or_else(|| error(WorkOutlineErrorCode::Invalid, "No available worktree name"))?;
        };
        self.apply_worktree_choice_internal(resolved, &WorktreeChoice::CreateNew { name: selected.clone() }, operation_id, true).await?;
        // The checkout's branch is `work/<slug>`: never a `mast/*` branch, so
        // Mast neither renames it from the chat title nor deletes it with the
        // worktree. Repeating this after a crash is a no-op.
        let worktree = std::path::PathBuf::from(&resolved.configuration.execution_root);
        tokio::task::spawn_blocking(move || move_to_work_branch(&worktree, &selected))
            .await
            .map_err(|e| engine_error(EngineError::Other(e.to_string())))?
            .map_err(|err| error(WorkOutlineErrorCode::Invalid, format!("Could not name the worker branch: {err}")))
    }

    /// The built-in role text an item role's first prompt starts with. Only a
    /// role launch gets one, so an ordinary chat's prompt is untouched: a
    /// Coordinator (and its hand-off successor) gets its instructions, and a
    /// Lead started by the project's Manager gets the delegation paragraph.
    fn role_preface(
        &self,
        p: &CreateChatForWorkItemParams,
        hand_off_source: Option<&str>,
        snapshot: &mast_proto::work_outline::WorkOutlineSnapshot,
    ) -> Option<String> {
        use mast_proto::StandingRoleKind::{Coordinator, Lead, Manager, Reviewer, Verifier};
        let source_role = hand_off_source.and_then(|source| self.workspace.standing_role_of_chat(source));
        let kind = p.standing_role.or_else(|| source_role.as_ref().map(|role| role.role))?;
        match kind {
            Reviewer => Some(mast_proto::reviewer_role_instructions().to_owned()),
            Verifier => Some(mast_proto::verifier_role_instructions().to_owned()),
            Coordinator => {
                // The Worker model the Space and project role settings give
                // this item, as its Workers will launch with it.
                let model = crate::model_defaults::worker_default(snapshot, &p.work_item_id)
                    .unwrap_or_else(mast_proto::default_manager_worker_model);
                Some(mast_proto::coordinator_role_instructions(&model))
            }
            Lead if hand_off_source.is_none() => p
                .parent_chat_id
                .as_deref()
                .and_then(|parent| self.workspace.standing_role_of_chat(parent))
                .filter(|role| role.role == Manager)
                .map(|_| mast_proto::ROLE_DELEGATION_PARAGRAPH.to_owned()),
            _ => None,
        }
    }

    /// The chat holding `kind` on `item` for a new launch to clash with. A
    /// Reviewer or Verifier whose chat is archived has left the item: a new
    /// one may take its place, so it does not count. Only a chat read back as
    /// archived is vacated; a read error or a missing row still holds it.
    /// A chat as a refusal names it: whether it is live, running, idle,
    /// archived or hosted on another device.
    pub(crate) fn chat_state_phrase(&self, chat_id: &str) -> &'static str {
        match self.workspace.chat(chat_id) {
            Ok(Some(chat)) if chat.archived => "archived",
            Ok(Some(chat)) if chat.device_id != self.workspace.device_id() => "live on another device",
            Ok(Some(_)) if self.sessions.has_live_run(chat_id) => "live, running a turn",
            Ok(Some(_)) => "live, idle",
            Ok(None) => "no longer exists",
            Err(_) => "state unknown",
        }
    }

    /// Whether a reserved hand-off successor can no longer take its role:
    /// its chat is archived or gone. An unreadable row is not dead.
    fn reserved_successor_dead(&self, chat_id: &str) -> bool {
        matches!(self.workspace.chat(chat_id), Ok(None)) || matches!(self.workspace.chat(chat_id), Ok(Some(chat)) if chat.archived)
    }

    /// The operation a manual hand-off from `source` runs under: its own key,
    /// or a fresh attempt derived from it once the successor that key made
    /// was archived or deleted before it took the role. Such an attempt can
    /// never finish, so a retry with the same key (the Hand Off dialog reuses
    /// its key while the inputs are unchanged) recovers instead of reporting
    /// the dead attempt. Dead attempts are skipped in order, so the same key
    /// always finds its newest live attempt.
    fn live_hand_off_attempt(&self, source: &str, reserved: Option<&str>, operation_id: &str) -> String {
        let mut attempt = operation_id.to_owned();
        for n in 1..=MAX_HAND_OFF_ATTEMPTS {
            let chat = derive_id(&attempt, roles::CHAT);
            // Used: claimed, reserved, or made. An unused attempt is fresh.
            let used = self.operation_claimed(&attempt)
                || reserved == Some(chat.as_str())
                || matches!(self.workspace.chat(&chat), Ok(Some(_)));
            let dead = used
                && self.workspace.superseded_by(source).as_deref() != Some(chat.as_str())
                && self.reserved_successor_dead(&chat);
            if !dead {
                return attempt;
            }
            attempt = hand_off_attempt(operation_id, n);
        }
        attempt
    }

    fn role_already_started(&self, kind: mast_proto::StandingRoleKind, holder: &str) -> String {
        role_already_started(kind, holder, self.chat_state_phrase(holder))
    }

    fn launch_role_holder(&self, kind: mast_proto::StandingRoleKind, item: &str) -> Option<String> {
        let holder = self.workspace.standing_role_chat(kind, item)?;
        if kind.is_check_role() && matches!(self.workspace.chat(&holder), Ok(Some(chat)) if chat.archived) {
            return None;
        }
        Some(holder)
    }

    /// `config` narrowed for a Reviewer or Verifier under `parent`
    /// ([`crate::agent_tools::narrow_check_role_config`]): the parent's stored
    /// config is the cap, and a Lead parent's read-only runs don't lower it.
    fn narrow_check_role(
        &self,
        kind: mast_proto::StandingRoleKind,
        config: &mast_proto::ChatConfig,
        parent: Option<&str>,
    ) -> mast_proto::ChatConfig {
        let parent_config = parent.and_then(|id| self.workspace.chat_config(id));
        let parent_is_lead = parent.is_some_and(|id| {
            self.workspace.standing_role_of_chat(id).is_some_and(|role| role.role == mast_proto::StandingRoleKind::Lead)
                || self.workspace.peer_lead_item(id).is_some()
        });
        crate::agent_tools::narrow_check_role_config(kind, config, parent_config.as_ref(), parent_is_lead)
    }

    /// A Lead or Coordinator here, or a Lead a paired Manager started on this device.
    fn chat_holds_item_role(&self, chat: &str) -> bool {
        self.workspace.standing_role_of_chat(chat).is_some_and(|role| lead_role::is_item_role(role.role))
            || self.workspace.peer_lead_item(chat).is_some()
    }

    /// The check role (Reviewer or Verifier) `chat` holds: its hand-off
    /// successor is narrowed like the chat it replaces.
    fn check_role_held(&self, chat: &str) -> Option<mast_proto::StandingRoleKind> {
        self.workspace.standing_role_of_chat(chat).map(|role| role.role).filter(|kind| kind.is_check_role())
    }

    /// A Lead here, or one a paired Manager started on this device: its
    /// hand-off successor stays read-only either way.
    fn chat_holds_lead(&self, chat: &str) -> bool {
        self.workspace
            .standing_role_of_chat(chat)
            .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Lead)
            || self.workspace.peer_lead_item(chat).is_some()
    }

    /// The Lead tier's launch rules (see `lead_role`): a new Lead needs the
    /// project's Manager as parent, a free slot among the project's 4, a
    /// context packet under 8k tokens, a budget carved from the project's and a
    /// subtree lease no other Lead holds. A Worker under a Lead (or deeper) is
    /// refused at depth 3 or past the Lead's 6 Workers, and its `ownedPaths`
    /// and budget must fit the Lead's. A launch with no Lead above it passes.
    #[allow(clippy::too_many_arguments)]
    fn admit_lead_tier(
        &self,
        p: &CreateChatForWorkItemParams,
        chat_id: &str,
        snapshot: &mast_proto::work_outline::WorkOutlineSnapshot,
        inputs: &mast_doc::WorkOutlineInputs,
        item: &mast_proto::WorkItemView,
        role_launch: bool,
        hand_off: bool,
    ) -> Result<Option<String>, WorkOutlineError> {
        let refuse = |refusal: lead_role::LeadRefusal| conflict(refusal.to_string());
        let node = |id: &str| lead_role::chat_node(&self.workspace, id);
        let specs = path_leases::task_specs(inputs);
        let project = snapshot.project_root(&item.id).map(|root| root.id.clone());
        let chats = self.workspace.read_chats().unwrap_or_default();
        // A Reviewer or Verifier: a leaf that checks the item and reports to
        // its nearest live Manager, Lead or Coordinator. One of each per item;
        // it takes no sub-role, project or Worker slot, no budget and no lease.
        if let Some(kind) = p.standing_role.filter(|kind| kind.is_check_role()) {
            if hand_off || self.workspace.standing_role_chat(kind, &item.id).as_deref() == Some(chat_id) {
                return Ok(None);
            }
            if self.launch_role_holder(kind, &item.id).is_some() {
                return Err(refuse(lead_role::LeadRefusal::CheckRoleTaken { kind }));
            }
            let live = |id: &str| chats.iter().any(|chat| chat.id == id && !chat.archived);
            let roles = self.workspace.standing_roles();
            let expected = lead_role::deepest_live_role(&roles, snapshot, &live, &item.id, None).and_then(|role| role.current_chat_id);
            lead_role::check_check_role_parent(p.parent_chat_id.as_deref(), expected.as_deref(), &node).map_err(refuse)?;
            return Ok(None);
        }
        if role_launch {
            lead_role::check_context_size(&p.initial_prompt.text).map_err(refuse)?;
            let holds_here = [mast_proto::StandingRoleKind::Lead, mast_proto::StandingRoleKind::Coordinator]
                .iter()
                .any(|kind| self.workspace.standing_role_chat(*kind, &item.id).as_deref() == Some(chat_id));
            if hand_off || holds_here {
                return Ok(None);
            }
            if item.is_project {
                // A project whose coordination is Coordinator has a Coordinator
                // as its own top role, in place of a Manager: no parent role,
                // and it takes none of the item roles' slots.
                if p.standing_role == Some(mast_proto::StandingRoleKind::Coordinator)
                    && item.coordination == Some(mast_proto::ProjectCoordination::Coordinator)
                {
                    if p.parent_chat_id.is_some() {
                        return Err(error(WorkOutlineErrorCode::Invalid, "A project's Coordinator is its top role and reports to no other role"));
                    }
                    return Ok(None);
                }
                return Err(error(WorkOutlineErrorCode::Invalid, PROJECT_ROLE_REFUSAL));
            }
            lead_role::check_role_parent(p.parent_chat_id.as_deref(), &node).map_err(refuse)?;
            let roles = self.workspace.standing_roles();
            // One item role per item, whichever kind: a Lead and a Coordinator
            // on the same item would both claim its routing and lease.
            if roles.iter().any(|role| {
                lead_role::is_item_role(role.role)
                    && role.scope_item_id == item.id
                    && role.current_chat_id.as_deref().is_some_and(|id| id != chat_id && chats.iter().any(|c| c.id == id && !c.archived))
            }) {
                return Err(conflict("This item already has a Lead or Coordinator"));
            }
            // The parent role, when the new role is a sub-role of a Lead.
            let parent_role = p
                .parent_chat_id
                .as_deref()
                .and_then(|parent| self.workspace.standing_role_of_chat(parent))
                .filter(|role| role.role == mast_proto::StandingRoleKind::Lead);
            if let Some(parent_role) = &parent_role {
                if !lead_role::role_is_live(parent_role, snapshot, &|id| chats.iter().any(|c| c.id == id && !c.archived)) {
                    return Err(refuse(lead_role::LeadRefusal::RoleParentNotLive));
                }
                if parent_role.scope_item_id == item.id || !snapshot.is_within(&parent_role.scope_item_id, &item.id) {
                    return Err(refuse(lead_role::LeadRefusal::ParentScopeMismatch));
                }
            }
            let parent_chat = p.parent_chat_id.as_deref().unwrap_or_default();
            let children_of_parent: Vec<&mast_proto::Chat> = chats
                .iter()
                .filter(|chat| chat.parent_chat_id.as_deref() == Some(parent_chat) && !chat.archived && chat.id != chat_id)
                // A Reviewer or Verifier takes none of the parent's Worker slots.
                .filter(|chat| !lead_role::is_check_role_chat(&self.workspace, chat))
                .collect();
            if parent_role.is_some() {
                let sub_roles = children_of_parent
                    .iter()
                    .filter(|chat| {
                        self.workspace
                            .standing_role_of_chat(&chat.id)
                            .is_some_and(|role| lead_role::is_item_role(role.role) && role.scope_item_id != item.id)
                    })
                    .count();
                lead_role::check_sub_role_count(sub_roles).map_err(refuse)?;
                // A sub-role counts as one of its parent's Workers.
                if children_of_parent.len() >= mast_proto::MAX_WORKERS_PER_LEAD {
                    return Err(refuse(lead_role::LeadRefusal::TooManyWorkers));
                }
            }
            let other_roles: Vec<&mast_proto::StandingRole> = roles
                .iter()
                .filter(|role| lead_role::is_item_role(role.role) && role.scope_item_id != item.id)
                // A project's own Coordinator is the project's role, not an item role.
                .filter(|role| Some(&role.scope_item_id) != project.as_ref())
                .filter(|role| snapshot.project_root(&role.scope_item_id).map(|root| &root.id) == project.as_ref())
                // A role whose item is Completed has handed its subtree back:
                // it frees its slot and its lease even if its chat is not archived.
                .filter(|role| snapshot.item(&role.scope_item_id).is_none_or(|it| it.status != mast_proto::WorkItemStatus::Completed))
                .filter(|role| {
                    role.current_chat_id
                        .as_deref()
                        .is_some_and(|id| chats.iter().any(|chat| chat.id == id && !chat.archived))
                })
                .collect();
            // Roles on paired devices: same project, not Completed, and not
            // this item again (a retry of the same launch). They hang off a
            // Manager, so they are top-level siblings.
            let mut peer_items: Vec<String> = Vec::new();
            for id in &self.peer_lead_items() {
                let counts = *id != item.id
                    && !other_roles.iter().any(|role| &role.scope_item_id == id)
                    && snapshot.project_root(id).map(|root| &root.id) == project.as_ref()
                    && snapshot.item(id).is_none_or(|lead| lead.status != mast_proto::WorkItemStatus::Completed);
                if counts {
                    peer_items.push(id.clone());
                }
            }
            lead_role::check_lead_count(other_roles.len() + peer_items.len()).map_err(refuse)?;
            // Siblings share the parent's budget and lease: the roles whose
            // chat hangs off the same parent chat (peer roles hang off a Manager).
            let sibling_items: Vec<String> = other_roles
                .iter()
                .filter(|role| {
                    role.current_chat_id.as_deref().is_some_and(|id| {
                        chats.iter().any(|chat| chat.id == id && chat.parent_chat_id.as_deref() == Some(parent_chat))
                    })
                })
                .map(|role| role.scope_item_id.clone())
                .chain(peer_items.iter().filter(|_| parent_role.is_none()).cloned())
                .collect();
            let spec = specs.get(&item.id).cloned().unwrap_or_default();
            let parent_spec = match &parent_role {
                Some(role) => specs.get(&role.scope_item_id).cloned().unwrap_or_default(),
                None => project.as_ref().and_then(|id| specs.get(id)).cloned().unwrap_or_default(),
            };
            let siblings: Vec<_> = sibling_items.iter().filter_map(|id| specs.get(id)).map(|s| s.item_budget.clone()).collect();
            lead_role::carve_budget(&parent_spec.item_budget, &siblings, &spec.item_budget).map_err(refuse)?;
            if !spec.owned_paths.is_empty() {
                if let Some(parent_role) = &parent_role
                    && let Some(parent_spec) = specs.get(&parent_role.scope_item_id)
                {
                    lead_role::check_worker_paths(&lead_role::subtree_lease(&parent_role.scope_item_id, parent_spec), &spec)
                        .map_err(refuse)?;
                }
                let held: Vec<_> = sibling_items
                    .iter()
                    .filter_map(|id| specs.get(id).filter(|s| !s.owned_paths.is_empty()).map(|s| lead_role::subtree_lease(id, s)))
                    .collect();
                path_leases::PathLeaseRegistry::new(held)
                    .check(&lead_role::subtree_lease(&item.id, &spec))
                    .map_err(|wait| conflict(format!("Lead subtree lease: {wait}")))?;
            }
            return Ok(None);
        }
        let Some(parent) = p.parent_chat_id.as_deref().filter(|_| hand_off_free(p, hand_off)) else {
            return Ok(None);
        };
        let Some(lead_chat) = lead_role::admit_child(&self.workspace, parent, chat_id).map_err(refuse)? else {
            return Ok(None);
        };
        let Some(lead_item) = self.workspace.standing_role_of_chat(&lead_chat).map(|role| role.scope_item_id) else {
            return Ok(None);
        };
        if let Some(lead_spec) = specs.get(&lead_item) {
            let spec = specs.get(&item.id).cloned().unwrap_or_default();
            lead_role::check_worker_paths(&lead_role::subtree_lease(&lead_item, lead_spec), &spec).map_err(refuse)?;
            let siblings: Vec<_> = snapshot
                .items
                .iter()
                .filter(|other| other.id != item.id && other.id != lead_item && other.archived_at.is_none())
                .filter(|other| snapshot.is_within(&lead_item, &other.id))
                // Only items a live Worker is running on hold a share.
                .filter(|other| {
                    snapshot.listed_chat_ids(other).any(|id| chats.iter().any(|chat| chat.id == *id && !chat.archived))
                })
                .filter_map(|other| specs.get(&other.id))
                .map(|s| s.item_budget.clone())
                .collect();
            lead_role::carve_budget(&lead_spec.item_budget, &siblings, &spec.item_budget).map_err(refuse)?;
        }
        Ok(Some(lead_item))
    }

    /// Hold the item's path lease for a worker launch, or refuse with the
    /// holder to wait behind. An item with no `ownedPaths` takes no lease.
    fn take_path_lease(
        &self,
        snapshot: &mast_proto::work_outline::WorkOutlineSnapshot,
        item_id: &str,
        spec: Option<&mast_proto::WorkItemTaskSpec>,
        specs: &std::collections::HashMap<String, mast_proto::WorkItemTaskSpec>,
        lead_item: Option<&str>,
    ) -> Result<(), WorkOutlineError> {
        let Some(spec) = spec.filter(|spec| !spec.owned_paths.is_empty()) else {
            return Ok(());
        };
        let held = path_leases::active_holders(snapshot, item_id, &|id| specs.get(id).cloned(), &|chat| {
            let activity = crate::work_queue::registry_chat_activity(&self.workspace, chat);
            activity.worker && !activity.archived
        });
        // Only the Lead this Worker is a child of is exempt: its subtree
        // lease is the envelope the Worker's paths were checked against at
        // admission. Any other holder, a Lead's lease included, still counts.
        let held: Vec<_> = held.into_iter().filter(|lease| Some(lease.holder.as_str()) != lead_item).collect();
        path_leases::PathLeaseRegistry::new(held)
            .check(&path_leases::Lease::from_spec(item_id, spec))
            .map_err(|wait| conflict(format!("Path lease: {wait}")))?;
        if path_leases::launch_scale(Some(spec)) == path_leases::LaunchScale::DirectSingleAgent {
            tracing::info!(work_item = item_id, "work item launch: DirectSingleAgent fast path (one worker, no Lead)");
        }
        Ok(())
    }

    /// Create `.worktrees/<label>/<slug(name)>` for `binding`'s repository
    /// with the existing chat-worktree flow, idempotently for this operation:
    /// the target path is claimed in the ledger before `git worktree add`,
    /// and the created checkout's id is recorded after it; a retry that finds
    /// the path reuses it only if this operation claimed it AND recorded
    /// exactly the checkout found there (a worktree someone else put at the
    /// path is never adopted). Any failure fails the launch (never the base
    /// checkout). Returns `(path, checkout id)`.
    async fn create_worktree_for_operation(
        &self,
        binding: &RepositoryBinding,
        name: &str,
        operation_id: &str,
        exact_slug: bool,
    ) -> Result<(String, String), WorkOutlineError> {
        let repo_path = std::path::PathBuf::from(&binding.repo_path);
        let name_owned = name.to_owned();
        let target = {
            let repo_path = repo_path.clone();
            tokio::task::spawn_blocking(move || {
                if exact_slug {
                    crate::chat_workspace_plan::chat_worktree_target_for_slug(&repo_path, &name_owned)
                } else {
                    crate::chat_workspace_plan::chat_worktree_target(&repo_path, &name_owned)
                }
            })
            .await
            .map_err(|e| engine_error(EngineError::Other(e.to_string())))?
            .map_err(engine_error)?
        };
        let (path, _slug) = target;
        let key = ledger_worktree_key(operation_id, &path);
        if path.exists() {
            if !self.workspace.ledger_holds(&key) {
                return Err(error(
                    WorkOutlineErrorCode::Invalid,
                    format!(
                        "A worktree already exists at {}; choose another name or select it as an \
                         existing worktree",
                        path.display()
                    ),
                ));
            }
            let identity = describe_repository(self.execution_scope.probe(), &path)
                .await
                .map_err(engine_error)?;
            if identity.repo_id != binding.repo_id {
                return Err(error(
                    WorkOutlineErrorCode::Invalid,
                    format!(
                        "{} is not a worktree of the configured repository",
                        path.display()
                    ),
                ));
            }
            let recorded = ledger_worktree_checkout_key(operation_id, &path, &identity.checkout_id);
            if !self.workspace.ledger_holds(&recorded) {
                return Err(error(
                    WorkOutlineErrorCode::Invalid,
                    format!(
                        "The worktree at {} is not the one this launch created. Remove or move \
                         it, or start the Chat with another worktree name or by selecting it as \
                         an existing worktree.",
                        path.display()
                    ),
                ));
            }
            return Ok((
                canonical_lenient(&path).to_string_lossy().into_owned(),
                identity.checkout_id,
            ));
        }
        self.workspace.ledger_mark(&key).map_err(engine_error)?;
        let name_owned = name.to_owned();
        let created = tokio::task::spawn_blocking(move || {
            if exact_slug {
                crate::chat_workspace_plan::create_chat_worktree_for_slug(&repo_path, &name_owned)
            } else {
                crate::chat_workspace_plan::create_chat_worktree(&repo_path, &name_owned)
            }
        })
        .await
        .map_err(|e| engine_error(EngineError::Other(e.to_string())))?
        .map_err(|err| {
            error(
                WorkOutlineErrorCode::Invalid,
                format!("Could not create the worktree: {err}"),
            )
        })?;
        let created_path = canonical_lenient(Path::new(&created.worktree_path));
        let identity = describe_repository(self.execution_scope.probe(), &created_path)
            .await
            .map_err(engine_error)?;
        // Recorded under the claimed target path (the retry looks it up there).
        self.workspace
            .ledger_mark(&ledger_worktree_checkout_key(
                operation_id,
                &path,
                &identity.checkout_id,
            ))
            .map_err(engine_error)?;
        Ok((
            created_path.to_string_lossy().into_owned(),
            identity.checkout_id,
        ))
    }

    /// The first Turn's request: the visible prompt (attachment refs ride the
    /// text exactly as a composer `Run` sends them), the picked config, and
    /// the validated execution root. No worktree directive, no envelope (the
    /// host resolves the pinned revision).
    fn launch_request(
        &self,
        p: &CreateChatForWorkItemParams,
        validated: &ValidatedExecution,
    ) -> RunRequest {
        prompt_request(
            &p.initial_prompt,
            p.config.as_ref(),
            &validated.execution_root,
        )
    }

    fn require_instruction_support(
        &self,
        harness: mast_proto::HarnessId,
    ) -> Result<(), WorkOutlineError> {
        let support = self.sessions.instruction_support(harness).map_err(|err| {
            error(
                WorkOutlineErrorCode::Capability,
                format!("The harness cannot be used on this device: {err}"),
            )
        })?;
        match support {
            mast_harness::InstructionSupport::Supported { .. } => Ok(()),
            mast_harness::InstructionSupport::Unsupported {
                reason,
                upgrade_hint,
            } => {
                let mut message =
                    format!("This harness cannot receive Work Outline instructions: {reason}");
                if let Some(hint) = upgrade_hint {
                    message.push_str(&format!(" ({hint})"));
                }
                Err(error(WorkOutlineErrorCode::Capability, message))
            }
        }
    }

    /// Create the Chat row, or verify the existing one is this launch's
    /// (same Space, same execution root). Never retargets.
    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    fn ensure_chat(
        &self,
        chat_id: &str,
        space_id: &str,
        execution_root: &str,
        config: Option<ChatConfig>,
        parent_chat_id: Option<&str>,
        role: Option<ProvisionalRole>,
        current_parent: Option<&str>,
    ) -> Result<(), WorkOutlineError> {
        match self.workspace.chat(chat_id).map_err(engine_error)? {
            Some(chat) => {
                if chat.space_id.as_deref() != Some(space_id) {
                    return Err(conflict("The launch's Chat belongs to another Space"));
                }
                // A hand-off successor may since have moved with its source's
                // parent (that parent handed off): it may sit under the
                // parent re-derived from the source now, and nowhere else.
                if parent_chat_id.is_some()
                    && chat.parent_chat_id.as_deref() != parent_chat_id
                    && (current_parent.is_none() || chat.parent_chat_id.as_deref() != current_parent)
                {
                    return Err(conflict("The launch's Chat has another parent Chat"));
                }
                if !same_path(chat.cwd.as_deref().unwrap_or(""), execution_root) {
                    return Err(conflict("The launch's Chat was created in another folder"));
                }
                Ok(())
            }
            None => match role {
                Some(ProvisionalRole { tag, keeps_parent }) => self.workspace.create_provisional_role_chat_under(
                    chat_id,
                    space_id,
                    config,
                    execution_root.to_owned(),
                    tag,
                    parent_chat_id.filter(|_| keeps_parent).map(str::to_owned),
                ),
                None => self.workspace.create_chat_with_parent(
                    chat_id,
                    Some(space_id),
                    None,
                    config,
                    Some(execution_root.to_owned()),
                    parent_chat_id.map(str::to_owned),
                ),
            }
            .map_err(engine_error),
        }
    }

    /// Assign the Chat to the item unless an assignment row already exists
    /// (a retry never stomps a reassignment the user made meanwhile).
    fn ensure_assignment(
        &self,
        chat_id: &str,
        work_item_id: &str,
        operation_id: &str,
    ) -> Result<(), WorkOutlineError> {
        let row = self
            .workspace
            .registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id)
            .filter(|row| !row.deleted);
        if let Some(row) = row {
            let current = row.fields.get("workItemId").and_then(|v| v.as_str());
            if current == Some(work_item_id) {
                return Ok(());
            }
            return Err(conflict(
                "The Chat was moved to another work item after this launch started",
            ));
        }
        self.mutate(WorkOutlineMutation::AssignChatToWorkItem(
            AssignChatToWorkItemParams {
                chat_id: chat_id.to_owned(),
                work_item_id: work_item_id.to_owned(),
                operation_id: derive_id(operation_id, roles::ASSIGNMENT),
            },
        ))
        .map(drop)
    }

    /// Queue the Turn with its derived command id unless it is already
    /// there; re-issue a dead attempt (rejected or expired before its message
    /// landed) through the existing retry path.
    fn ensure_turn_queued(
        &self,
        chat_id: &str,
        command_id: &str,
        message_id: &str,
        payload: SessionCommandPayload,
    ) -> Result<(), WorkOutlineError> {
        let (latest, landed) = self
            .doc_host
            .message_command_state(chat_id, message_id)
            .map_err(engine_error)?;
        if landed {
            return Ok(());
        }
        match latest {
            None => self
                .doc_host
                .queue_launch_command_with_id(chat_id, command_id, payload)
                .map(drop)
                .map_err(engine_error),
            Some(entry)
                if matches!(
                    entry.status,
                    SessionCommandStatus::Rejected | SessionCommandStatus::Expired
                ) =>
            {
                self.doc_host.retry_delivery(chat_id).map_err(engine_error)
            }
            Some(entry) => {
                if command_prompt(&entry.payload) != command_prompt(&payload) {
                    return Err(conflict(
                        "operationId was already used for a different prompt",
                    ));
                }
                Ok(())
            }
        }
    }

    /// The state of the Turn carrying `message_id` (its latest attempt).
    fn turn_state(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<(WorkItemLaunchState, Option<String>), WorkOutlineError> {
        let (latest, landed) = self
            .doc_host
            .message_command_state(chat_id, message_id)
            .map_err(engine_error)?;
        Ok(match latest {
            Some(entry) => match entry.status {
                SessionCommandStatus::Pending => (WorkItemLaunchState::Queued, None),
                SessionCommandStatus::Applied => (WorkItemLaunchState::Started, entry.resolution),
                _ => (
                    WorkItemLaunchState::Rejected,
                    entry.resolution.or(Some(format!("{:?}", entry.status))),
                ),
            },
            None if landed => (WorkItemLaunchState::Started, None),
            None => (WorkItemLaunchState::Queued, None),
        })
    }

    // ── continueChatForWorkItem ─────────────────────────────────────────

    /// Queue the next Turn of a work-item Chat with derived ids. The engine
    /// pins the Chat's selected revision at ingestion. A bound Chat hosted
    /// here is validated now; one hosted elsewhere queues durably and its
    /// host revalidates at drain (decision 6.4.1).
    pub async fn continue_chat_for_work_item(
        &self,
        p: &ContinueChatForWorkItemParams,
    ) -> Result<ContinueChatForWorkItemReply, WorkOutlineError> {
        self.continue_chat_for_work_item_inner(p, None).await
    }

    // User-authored continuation follows a completed hand-off while holding
    // the source and successor drain locks.
    async fn continue_chat_for_work_item_inner(
        &self,
        p: &ContinueChatForWorkItemParams,
        scheduled: Option<&mast_proto::ScheduledTaskDraft>,
    ) -> Result<ContinueChatForWorkItemReply, WorkOutlineError> {
        check_operation_id(&p.operation_id)?;
        check_prompt(&p.prompt)?;
        let op = p.operation_id.as_str();
        let message_id = derive_id(op, roles::MESSAGE);
        let command_id = derive_id(op, roles::COMMAND);
        // Match the composer boundary: a send which races an automatic
        // rotation waits for it and validates the committed successor.
        let source = self.doc_host.open(&p.chat_id).map_err(engine_error)?;
        let _source_guard = source.drain_lock.lock().await;
        let chain = self.doc_host.committed_handoff_chain(&p.chat_id).map_err(engine_error)?;
        let target = chain.last().expect("handoff chain includes source");
        let target_handle = self.doc_host.open(target).map_err(engine_error)?;
        let _target_guard = if target != &p.chat_id { Some(target_handle.drain_lock.lock().await) } else { None };
        if self.doc_host.committed_handoff_chain(&p.chat_id).map_err(engine_error)? != chain {
            return Err(error(WorkOutlineErrorCode::Invalid, "Manager handoff changed during send; retry"));
        }
        // A lost reply must not duplicate a turn accepted before rotation.
        for previous in chain.iter().take(chain.len().saturating_sub(1)) {
            let (command, landed) = self.doc_host.message_command_state(previous, &message_id).map_err(engine_error)?;
            if let Some(entry) = command {
                let original = command_request(&entry.payload).ok_or_else(|| conflict("operationId was already used for a different command"))?;
                if !request_matches_prompt(original, &p.prompt) {
                    return Err(conflict("operationId was already used for different turn inputs"));
                }
                let (state, detail) = self.turn_state(previous, &message_id)?;
                return Ok(ContinueChatForWorkItemReply { chat_id: previous.clone(), message_id, command_id, state, detail });
            }
            if landed {
                return Err(conflict("Cannot verify the original turn inputs; its command is unavailable"));
            }
            // A row held at the source before the hand-off is still the delivery.
            if self.doc_host.queued_message(previous, &message_id).map_err(engine_error)?.is_some() {
                return Ok(ContinueChatForWorkItemReply { chat_id: previous.clone(), message_id, command_id, state: WorkItemLaunchState::Queued, detail: None });
            }
        }
        let mut effective = p.clone();
        effective.chat_id = target.clone();
        self.continue_chat_for_work_item_target(&effective, scheduled).await
    }

    // Caller has already selected the target and holds its drain lock. The
    // scheduled path also holds the shared launch gate and must never follow
    // a different chat after persisting its selected target.
    async fn continue_chat_for_work_item_target(
        &self,
        p: &ContinueChatForWorkItemParams,
        scheduled: Option<&mast_proto::ScheduledTaskDraft>,
    ) -> Result<ContinueChatForWorkItemReply, WorkOutlineError> {
        check_operation_id(&p.operation_id)?;
        check_prompt(&p.prompt)?;
        let message_id = derive_id(&p.operation_id, roles::MESSAGE);
        let command_id = derive_id(&p.operation_id, roles::COMMAND);
        let chat = self
            .workspace
            .chat(&p.chat_id)
            .map_err(engine_error)?
            .ok_or_else(|| error(WorkOutlineErrorCode::NotFound, "Chat not found"))?;
        // A Manager's first start takes only its own launch's message.
        if chat.standing_role_provisional().is_some() {
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                "This Manager has not started yet; start it from the project's Manager row",
            ));
        }
        // Recover an accepted operation before consulting mutable chat config
        // or dispatch validation. A later settings change must not rewrite or
        // invalidate the original command.
        let (existing, landed) = self.doc_host.message_command_state(&p.chat_id, &message_id).map_err(engine_error)?;
        if let Some(entry) = existing {
            if command_request(&entry.payload).is_none_or(|request| !request_matches_prompt(request, &p.prompt)) {
                return Err(conflict("operationId was already used for different turn inputs"));
            }
            let (state, detail) = self.turn_state(&p.chat_id, &message_id)?;
            return Ok(ContinueChatForWorkItemReply { chat_id: p.chat_id.clone(), message_id, command_id, state, detail });
        }
        if landed {
            return Err(conflict("Cannot verify the original turn inputs; its command is unavailable"));
        }
        // The same send first held in the queue (the Chat was busy) and now
        // retried while it is idle: that row is the delivery, not a new one,
        // even if the user edited its text meanwhile.
        if self.doc_host.queued_message(&p.chat_id, &message_id).map_err(engine_error)?.is_some() {
            return Ok(ContinueChatForWorkItemReply { chat_id: p.chat_id.clone(), message_id, command_id, state: WorkItemLaunchState::Queued, detail: None });
        }
        // A malformed binding is bound-and-invalid: refuse, never treat the
        // Chat as unbound.
        let binding = self
            .workspace
            .chat_execution_binding_state(&p.chat_id)
            .checked()
            .map_err(|error| validation_error(&[error]))?;
        let assigned = self
            .workspace
            .registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, &p.chat_id)
            .filter(|row| !row.deleted)
            .and_then(|row| {
                row.fields
                    .get("workItemId")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .is_some_and(|item| !item.is_empty());
        if binding.is_none() && !assigned {
            return Err(error(
                WorkOutlineErrorCode::Invalid,
                "This Chat is not associated with a work item",
            ));
        }
        let cwd = match &binding {
            Some(binding) if chat.device_id == self.workspace.device_id() => self
                .execution_scope
                .validate_for_dispatch(&p.chat_id, ExecutionHostCapabilities::default())
                .await
                .map_err(|errors| validation_error(&errors))?
                .map(|validated| validated.execution_root)
                .unwrap_or_else(|| binding.resolved.configuration.execution_root.clone()),
            Some(binding) => binding.resolved.configuration.execution_root.clone(),
            // An empty cwd would run in the engine's own directory: refuse.
            None => chat
                .cwd
                .clone()
                .filter(|cwd| !cwd.trim().is_empty())
                .ok_or_else(|| {
                    error(
                        WorkOutlineErrorCode::Invalid,
                        "This Chat has no folder to run in. Set the Chat's folder, or start a \
                         new Chat from the work item.",
                    )
                })?,
        };
        if let Some(task) = scheduled
            && canonical_lenient(Path::new(&task.cwd)) != canonical_lenient(Path::new(&cwd))
        {
            return Err(error(WorkOutlineErrorCode::Invalid, "The task's folder differs from the standing chat's folder"));
        }
        let config = scheduled.map(|task| &task.config).or(chat.config.as_ref());
        let mut request = prompt_request(&p.prompt, config, &cwd);
        // A scheduled run is never the user's own turn, whatever it claims.
        request.origin = if scheduled.is_some() { mast_proto::TurnOrigin::Agent } else { p.origin };
        if let Some(task) = scheduled {
            request.scheduled_task = Some(task.name.clone());
            request.scheduled_notion_writes = task.write_to_notion;
        }
        // Inputs are bound to the operation by the command itself: a replay
        // with another prompt finds the derived command carrying different
        // text (`operationConflict`).
        if request.harness.is_none() {
            request.harness = Some(self.doc_host.harness_for(&p.chat_id));
        }
        if let Some(harness) = request.harness
            && request.model.as_deref().is_none_or(|m| m.trim().is_empty())
        {
            request.model = mast_proto::resolve_model(harness, None);
            tracing::debug!(chat = %p.chat_id, model = ?request.model, "continued turn had no model; filled in the Mast default");
        }
        let payload = SessionCommandPayload::Run {
            request,
            message_id: message_id.clone(),
        };
        self.doc_host.quota_store()
            .bind_quota_operation(&p.chat_id, &message_id, &p.operation_id)
            .map_err(|error| engine_error(error.into()))?;
        self.doc_host
            .queue_command_with_id(&p.chat_id, &command_id, payload)
            .map_err(|err| match err {
                EngineError::InstructionDelivery(rejection) => {
                    error(WorkOutlineErrorCode::Capability, rejection.message.clone())
                }
                other => engine_error(other),
            })?;
        let (state, detail) = self.turn_state(&p.chat_id, &message_id)?;
        Ok(ContinueChatForWorkItemReply {
            chat_id: p.chat_id.clone(),
            message_id,
            command_id,
            state,
            detail,
        })
    }

    // ── child Chats ─────────────────────────────────────────────────────

    /// A Mast-created child Chat (`parentChatId`) inherits its parent's
    /// work-item assignment, selected instruction revision (application
    /// reason `forkInherit`), and execution binding (acceptance 19). Ids
    /// derive from the child's id, so a retried create is a no-op. Each part
    /// is skipped when it does not apply (unassigned parent, other Space,
    /// no selection, unbound parent, or a child created in another folder
    /// than the parent's execution root).
    pub fn inherit_from_parent(
        &self,
        child_id: &str,
        parent_id: &str,
    ) -> Result<(), WorkOutlineError> {
        if crate::work_outline::writes_disabled() {
            return Ok(());
        }
        let Some(child) = self.workspace.chat(child_id).map_err(engine_error)? else {
            return Ok(());
        };
        let Some(parent) = self.workspace.chat(parent_id).map_err(engine_error)? else {
            return Ok(());
        };
        if child.space_id.is_none() || child.space_id != parent.space_id {
            return Ok(());
        }
        let op = derive_id(child_id, "fork-inherit");
        let parent_item = self
            .workspace
            .registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, parent_id)
            .filter(|row| !row.deleted)
            .and_then(|row| {
                row.fields
                    .get("workItemId")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .filter(|item| !item.is_empty());
        let Some(item) = parent_item else {
            return Ok(());
        };
        let child_assignment = self
            .workspace
            .registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, child_id)
            .filter(|row| !row.deleted);
        if child_assignment.is_none() {
            self.inherit_assignment(child_id, item, &op)?;
        }
        if let Some(binding) = self.workspace.chat_execution_binding(parent_id)
            && self.workspace.chat_execution_binding(child_id).is_none()
            && same_path(
                child.cwd.as_deref().unwrap_or(""),
                &binding.resolved.configuration.execution_root,
            )
        {
            self.workspace.capture_chat_execution_binding(
                child_id,
                &binding.resolved,
                &op,
                &self.actor(),
            )?;
        }
        if let Some(pin) = self.workspace.selected_instruction_revision(parent_id) {
            self.inherit_instruction_pin(child_id, pin.revision_id, op)?;
        }
        Ok(())
    }

    // The two mutations below are built in their own frames: a work-outline mutation is a
    // large value, and holding both in `inherit_from_parent` costs stack on the launch path,
    // which runs close to the debug worker-stack budget (see the STACK RULE in `rpc.rs`).
    #[inline(never)]
    fn inherit_assignment(&self, child_id: &str, item: String, op: &str) -> Result<(), WorkOutlineError> {
        self.mutate(WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
            chat_id: child_id.to_owned(),
            work_item_id: item,
            operation_id: derive_id(op, roles::ASSIGNMENT),
        }))?;
        Ok(())
    }

    #[inline(never)]
    fn inherit_instruction_pin(&self, child_id: &str, revision_id: String, op: String) -> Result<(), WorkOutlineError> {
        self.mutate(WorkOutlineMutation::ApplyInstructionRevision(ApplyInstructionRevisionParams {
            chat_id: child_id.to_owned(),
            revision_id,
            reason: InstructionApplicationReason::ForkInherit,
            turn_boundary: None,
            operation_id: op,
        }))?;
        Ok(())
    }
}

/// A Turn's request from a prompt, a chat config, and a cwd.
fn prompt_request(prompt: &WorkItemPrompt, config: Option<&ChatConfig>, cwd: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: config.is_some_and(|c| c.approval_rules),
        prompt: crate::doc_host::queued_message_prompt(&prompt.text, &prompt.attachments),
        harness: config.map(|c| c.harness),
        model: config.and_then(|c| c.model.clone()),
        reasoning: config.and_then(|c| c.reasoning),
        model_options: config.map(|c| c.model_options.clone()).unwrap_or_default(),
        cwd: cwd.to_owned(),
        sandbox: config
            .map(|c| c.sandbox)
            .unwrap_or(SandboxLevel::WorkspaceWrite),
        auto_approve: config.is_some_and(|c| c.auto_approve),
        resume: None,
        fork_from: None,
        attachments: prompt.attachments.clone(),
        worktree: None,
        instructions: None,
    }
}

fn command_prompt(payload: &SessionCommandPayload) -> Option<&str> {
    match payload {
        SessionCommandPayload::Run { request, .. }
        | SessionCommandPayload::RunWithInstructions { request, .. } => Some(&request.prompt),
        SessionCommandPayload::Steer { prompt, .. } => Some(prompt),
        _ => None,
    }
}

fn command_request(payload: &SessionCommandPayload) -> Option<&RunRequest> {
    match payload {
        SessionCommandPayload::Run { request, .. } | SessionCommandPayload::RunWithInstructions { request, .. } => Some(request),
        _ => None,
    }
}

fn request_matches_prompt(request: &RunRequest, prompt: &WorkItemPrompt) -> bool {
    request.prompt == crate::doc_host::queued_message_prompt(&prompt.text, &prompt.attachments)
        && request.attachments == prompt.attachments
}

#[cfg(test)]
mod settling_source_tests {
    use super::*;

    #[test]
    fn a_second_order_for_a_settling_source_is_ignored_until_the_first_ends() {
        let set = Arc::default();
        let first = SettlingSource::enter(&set, "manager").expect("first order enters");
        assert!(SettlingSource::enter(&set, "manager").is_none(), "second order during the window");
        // The ignored order holds nothing: it queued no launch and left no
        // guard whose drop could release the first order's mark.
        assert_eq!(set.lock().unwrap().len(), 1);
        assert!(SettlingSource::enter(&set, "other").is_some(), "another source is unaffected");
        drop(first);
        assert!(set.lock().unwrap().is_empty(), "nothing is left to launch later");
        assert!(SettlingSource::enter(&set, "manager").is_some(), "a later order is not ignored");
    }

    fn intent(source: &str) -> crate::handoff_roles::AutomaticHandoff {
        serde_json::from_value(serde_json::json!({
            "source": source,
            "request": { "workItemId": "item", "initialPrompt": { "text": "go" }, "operationId": "op" },
            "execution": {
                "spaceId": "space",
                "configuration": { "executionRoot": "/tmp" },
                "sourceScope": { "type": "implicitSpaceRoot", "spaceId": "space" },
            },
            "instructions": { "workItemId": "item" },
            "worker_appendix": "",
            "observations": {},
        })).expect("a minimal intent")
    }

    /// The call site: with the launch gate held and the source already
    /// resuming, a second `resume_automatic_handoff` returns at once without
    /// taking, waiting on or leaving anything behind, and the same intent is
    /// attempted once the mark is released.
    #[tokio::test]
    async fn a_second_resume_for_a_settling_source_returns_at_once_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let core = crate::EngineCore::assemble(
            dir.path(), Arc::new(crate::registry::HarnessRegistry::new()), mast_proto::HarnessId::Mock, None,
        ).unwrap();
        let launch = core.work_item_launch.clone();
        let first = SettlingSource::enter(&launch.settling, "manager").unwrap();
        let held_gate = launch.test_gate().await;

        let second = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            launch.resume_automatic_handoff(&intent("manager"), &core.orchestrator_wakes),
        ).await.expect("the second order is not queued behind the launch gate");
        assert_eq!(second.unwrap(), WorkItemLaunchState::Queued);
        assert!(launch.settling.lock().unwrap().contains("manager"), "the first order keeps its mark");

        drop(held_gate);
        drop(first);
        assert!(launch.settling.lock().unwrap().is_empty(), "nothing is left to launch later");
        // The gate was never taken on the second order's behalf.
        let gate = tokio::time::timeout(std::time::Duration::from_millis(100), launch.test_gate()).await
            .expect("the ignored order left the gate free");
        drop(gate);

        // The drop is not permanent: with the mark released, the same intent
        // goes past the guard. This host has no such chat or item, so the
        // launch fails, which is not the ignored order's `Queued`; the mark
        // is released again on that exit.
        let again = launch.resume_automatic_handoff(&intent("manager"), &core.orchestrator_wakes).await;
        assert!(!matches!(again, Ok(WorkItemLaunchState::Queued)), "the same intent is attempted: {again:?}");
        assert!(launch.settling.lock().unwrap().is_empty(), "the attempt released its mark");
        core.shutdown().await;
    }
}

#[cfg(test)]
mod credit_successor_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures::StreamExt;
    use futures::stream::BoxStream;
    use mast_harness::{Harness, HarnessError, RunControls};
    use mast_proto::{AgentEvent, DEFAULT_WORKER_CLAUDE_MODEL, DoneStatus, HarnessId, Model, ReasoningLevel};
    use serde_json::json;

    use super::*;
    use crate::{EngineCore, HarnessRegistry};

    /// A harness whose every turn completes at once.
    struct Idle(HarnessId);

    #[async_trait]
    impl Harness for Idle {
        fn id(&self) -> HarnessId { self.0 }
        fn display_name(&self) -> &str { "Idle" }
        fn reasoning_levels(&self) -> &[ReasoningLevel] { &[ReasoningLevel::Medium, ReasoningLevel::High] }
        fn deterministic_turn_end(&self) -> bool { true }
        async fn models(&self) -> Result<Vec<Model>, HarnessError> { Ok(Vec::new()) }
        /// The role window comes from the catalog, so the built-in worker model offers one.
        async fn model_catalog(&self, _force: bool) -> Result<mast_harness::ModelCatalog, HarnessError> {
            let choice = |id: &str| mast_proto::ModelOptionChoice { id: id.into(), label: id.to_uppercase() };
            let window = mast_proto::ModelOption {
                id: "contextWindow".into(),
                label: "Context Window".into(),
                choices: vec![choice("200k"), choice("1m")],
                default_choice: "200k".into(),
            };
            let model = Model {
                id: DEFAULT_WORKER_CLAUDE_MODEL.into(),
                label: "Worker".into(),
                description: None,
                reasoning_levels: Vec::new(),
                options: vec![window],
            };
            Ok(mast_harness::ModelCatalog { models: vec![model], source: "live" })
        }

        async fn run(
            &self, _request: RunRequest, _controls: RunControls,
        ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
            let done = AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None };
            Ok(futures::stream::iter([Ok(done)]).boxed())
        }
    }

    #[tokio::test]
    async fn a_successor_keeps_the_model_settings_only_on_the_same_harness() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (repo, data) = (root.join("repo"), root.join("data"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), "dev-a").unwrap();
        let registry = HarnessRegistry::new();
        for id in [HarnessId::ClaudeCode, HarnessId::Codex] {
            registry.register(Arc::new(Idle(id)));
        }
        let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
        let client = mast_rpc::memory_client(core.rpc_service());
        for params in [
            json!({"op":"createSpace","spaceId":"space-1","deviceId":"dev-a","path":repo}),
            json!({"op":"createChat","chatId":"manager","spaceId":"space-1","deviceId":"dev-a"}),
        ] {
            client.call(mast_rpc::methods::MUTATE, params).await.unwrap();
        }
        client.call(mast_rpc::methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":"space-1","title":"w","operationId":"item-w"})).await.unwrap();

        // Neither harness's default model, level or options.
        let options = [("contextWindow".to_owned(), json!("400000")), ("fastMode".to_owned(), json!(true))];
        let stalled_config = ChatConfig {
            approval_rules: false,
            harness: HarnessId::ClaudeCode,
            model: Some("claude-opus-5-5".into()),
            reasoning: Some(ReasoningLevel::High),
            model_options: options.into_iter().collect(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        };
        let launch = &core.work_item_launch;
        let wakes = &core.orchestrator_wakes;
        let stalled = launch.create_chat_for_work_item(&CreateChatForWorkItemParams {
            work_item_id: derive_id("item-w", roles::ITEM),
            initial_prompt: WorkItemPrompt { text: "do the task".into(), attachments: Vec::new() },
            config: Some(stalled_config.clone()),
            execution_override: None,
            worktree_choice: None,
            operation_id: "launch-w".into(),
            parent_chat_id: Some("manager".into()),
            target_device_id: None,
            account_id: None,
            standing_role: None,
            launch_role: None,
        }).await.unwrap().chat_id;
        let stalled_config = core.workspace.chat_config(&stalled).unwrap();
        core.workspace.rename_chat(&stalled, "Fix the bug").unwrap();

        let same = launch.create_credit_successor(&stalled, "successor-same", HarnessId::ClaudeCode, "go on".into(), wakes)
            .await.unwrap().chat_id;
        let kept = core.workspace.chat_config(&same).unwrap();
        assert_ne!(same, stalled);
        assert_eq!(kept.harness, HarnessId::ClaudeCode);
        assert_eq!(kept.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(kept.reasoning, Some(ReasoningLevel::High));
        assert_eq!(kept.model_options, stalled_config.model_options);
        assert_eq!(kept.model_options.get("contextWindow"), Some(&json!("400000")));
        // A real hand-off: lineage is recorded, the successor reports to the
        // same parent, and the stalled chat is kept.
        assert_eq!(core.workspace.handed_off_to(&stalled).as_deref(), Some(same.as_str()));
        assert_eq!(core.workspace.chat(&same).unwrap().unwrap().parent_chat_id.as_deref(), Some("manager"));
        assert!(!core.workspace.chat(&stalled).unwrap().unwrap().archived);
        // The successor is titled apart from the chat it continues, once.
        assert_eq!(core.workspace.chat(&same).unwrap().unwrap().title.as_deref(), Some("Fix the bug (continued)"));

        // A retry of the same operation returns the same chat.
        let again = launch.create_credit_successor(&stalled, "successor-same", HarnessId::ClaudeCode, "go on".into(), wakes)
            .await.unwrap().chat_id;
        assert_eq!(again, same);

        // Back to Claude from a Codex chat: nothing of Codex's settings carries,
        // and the fresh Claude launch takes the 200k default window.
        let mut codex = stalled_config.clone();
        codex.harness = HarnessId::Codex;
        codex.model = Some("gpt-5".into());
        core.workspace.set_chat_config(&stalled, &codex).unwrap();
        let cross = launch.create_credit_successor(&stalled, "successor-cross", HarnessId::ClaudeCode, "go on".into(), wakes)
            .await.unwrap().chat_id;
        let fresh = core.workspace.chat_config(&cross).unwrap();
        assert_eq!(fresh.harness, HarnessId::ClaudeCode);
        assert_eq!(fresh.model.as_deref(), Some(DEFAULT_WORKER_CLAUDE_MODEL));
        assert_eq!(fresh.reasoning, None);
        assert_eq!(
            fresh.model_options,
            [("contextWindow".to_owned(), serde_json::json!("200k"))].into_iter().collect::<serde_json::Map<_, _>>(),
        );
        core.shutdown().await;
    }
}

#[cfg(test)]
mod launch_quota_tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures::StreamExt;
    use futures::stream::BoxStream;
    use mast_harness::{Harness, HarnessError, RunControls};
    use mast_proto::{AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel};
    use serde_json::json;

    use super::*;
    use crate::quota_probes::{LaunchQuota, LaunchReservation};
    use crate::{EngineCore, HarnessRegistry};

    struct Idle(HarnessId);

    #[async_trait]
    impl Harness for Idle {
        fn id(&self) -> HarnessId { self.0 }
        fn display_name(&self) -> &str { "Idle" }
        fn reasoning_levels(&self) -> &[ReasoningLevel] { &[ReasoningLevel::Medium] }
        fn deterministic_turn_end(&self) -> bool { true }
        /// Codex lists one model per tier and Antigravity only models off the
        /// tier ladders, so a failover has something (or nothing) to map to.
        async fn models(&self) -> Result<Vec<Model>, HarnessError> {
            use ReasoningLevel::{High, Low, Medium, Minimal, XHigh};
            let model = |id: &str, levels: &[ReasoningLevel]| Model {
                id: id.into(), label: id.into(), description: None, reasoning_levels: levels.to_vec(), options: Vec::new(),
            };
            Ok(match self.0 {
                HarnessId::Codex => vec![
                    model("gpt-6.2-sol", &[Low, Medium, High, XHigh]),
                    model("gpt-6.1-terra", &[Low, Medium, High]),
                    model("gpt-6.1-luna", &[Minimal, Low, Medium]),
                    model("gpt-6-astra", &[High, XHigh]),
                ],
                HarnessId::Antigravity => vec![model("gemini-4-neon", &[Low, High])],
                _ => Vec::new(),
            })
        }
        async fn run(
            &self, _request: RunRequest, _controls: RunControls,
        ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
            let done = AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: None };
            Ok(futures::stream::iter([Ok(done)]).boxed())
        }
    }

    /// Answers each admission from a script and records the releases.
    #[derive(Default)]
    struct FakeGate {
        script: Mutex<VecDeque<(LaunchQuota, Option<u64>)>>,
        released: Arc<Mutex<Vec<u64>>>,
        admissions: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl LaunchQuotaGate for FakeGate {
        async fn admit(&self, _: HarnessId, _: Option<&str>, _: bool, _: bool, _: &str, _: &[String]) -> (LaunchQuota, Option<LaunchReservation>) {
            self.admissions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (quota, id) = self.script.lock().unwrap().pop_front().expect("one scripted answer per admission");
            let released = self.released.clone();
            (quota, id.map(|id| LaunchReservation::new(move || released.lock().unwrap().push(id))))
        }
    }

    fn params(operation: &str, harness: HarnessId) -> CreateChatForWorkItemParams {
        CreateChatForWorkItemParams {
            work_item_id: derive_id("item-w", roles::ITEM),
            initial_prompt: WorkItemPrompt { text: "do the task".into(), attachments: Vec::new() },
            config: Some(ChatConfig {
                approval_rules: false,
                harness,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox: SandboxLevel::WorkspaceWrite,
                auto_approve: false,
            }),
            execution_override: None,
            worktree_choice: None,
            operation_id: operation.into(),
            parent_chat_id: Some("manager".into()),
            target_device_id: None,
            account_id: None,
            standing_role: None,
            launch_role: None,
        }
    }

    #[tokio::test]
    async fn the_quota_gate_refuses_reroutes_and_gives_back_a_failed_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (repo, data) = (root.join("repo"), root.join("data"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), "dev-a").unwrap();
        let registry = HarnessRegistry::new();
        for id in [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Antigravity] {
            registry.register(Arc::new(Idle(id)));
        }
        let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
        // Installed before the RPC surface is built, so the engine's own gate loses.
        let gate = Arc::new(FakeGate::default());
        core.work_item_launch.force_quota_gate(gate.clone());
        let client = mast_rpc::memory_client(core.rpc_service());
        for params in [
            json!({"op":"createSpace","spaceId":"space-1","deviceId":"dev-a","path":repo}),
            json!({"op":"createChat","chatId":"manager","spaceId":"space-1","deviceId":"dev-a"}),
        ] {
            client.call(mast_rpc::methods::MUTATE, params).await.unwrap();
        }
        client.call(mast_rpc::methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":"space-1","title":"w","operationId":"item-w"})).await.unwrap();
        let launch = &core.work_item_launch;
        let script = |answers: Vec<(LaunchQuota, Option<u64>)>| *gate.script.lock().unwrap() = answers.into();
        let why = |pinned_fits| crate::quota_broker::RerouteWhy {
            pinned_fits,
            pinned_below_soft: false,
            detail: "Balanced failover preferred Codex (the current provider, under the 78% soft cap); Codex Session 10%; Claude Code Session 12% / Week 74%.".into(),
        };

        // Refused: nothing is created, nothing was reserved, and the same
        // operation id launches once the broker has room.
        script(vec![(LaunchQuota::Refuse("no room".into()), None), (LaunchQuota::Proceed, Some(1))]);
        let refused = launch.create_chat_for_work_item(&params("quota-refuse", HarnessId::ClaudeCode)).await.unwrap_err();
        assert_eq!(refused.code, WorkOutlineErrorCode::LimitExceeded);
        assert!(refused.message.contains("no room"), "{refused:?}");
        assert!(core.workspace.chat(&derive_id("quota-refuse", roles::CHAT)).unwrap().is_none());
        let retried = launch.create_chat_for_work_item(&params("quota-refuse", HarnessId::ClaudeCode)).await.unwrap();
        assert!(core.workspace.chat(&retried.chat_id).unwrap().is_some());
        assert!(gate.released.lock().unwrap().is_empty(), "a launch that started keeps its reservation");

        // Rerouted: the chat runs on the other harness and the reply says so.
        script(vec![(LaunchQuota::Reroute(HarnessId::Codex, why(false)), Some(2))]);
        let moved = launch.create_chat_for_work_item(&params("quota-reroute", HarnessId::ClaudeCode)).await.unwrap();
        assert_eq!(core.workspace.chat_config(&moved.chat_id).unwrap().harness, HarnessId::Codex);
        assert!(moved.detail.as_deref().is_some_and(|detail| detail.contains("Balanced failover preferred Codex") && !detail.contains("over its cap")), "{:?}", moved.detail);
        // The move is structured in the reply and recorded on the chat, and a
        // replay of the same operation still reports it.
        let failover = moved.failover.clone().expect("a rerouted launch reports its failover");
        // The requested model is the one the launch resolved before the broker moved it.
        assert_eq!((failover.requested_harness, failover.requested_model.as_deref()), (HarnessId::ClaudeCode, Some("claude-sonnet-5-5")));
        assert_eq!(failover.actual_harness, HarnessId::Codex);
        // The mid-tier role default keeps its tier on Codex, never Codex's default.
        assert_eq!(failover.actual_model.as_deref(), Some("gpt-6.1-terra"));
        assert!(failover.reason.contains("Balanced failover preferred Codex"), "{failover:?}");
        assert_eq!(core.workspace.chat_launch_failover(&moved.chat_id), Some((*failover).clone()));
        script(vec![(LaunchQuota::Proceed, Some(2))]);
        let replayed = launch.create_chat_for_work_item(&params("quota-reroute", HarnessId::ClaudeCode)).await.unwrap();
        assert_eq!(replayed.failover, Some(failover));
        // A launch that stays where it was asked reports no failover.
        assert!(retried.failover.is_none() && core.workspace.chat_launch_failover(&retried.chat_id).is_none());

        // A review never moves off the reviewer its dispatch recorded: it is
        // refused, nothing is made, and it starts on that harness later.
        let mut review = params("quota-review", HarnessId::Codex);
        review.launch_role = Some(mast_proto::LaunchRole::Reviewer);
        review.config.as_mut().unwrap().model = Some("gpt-6.2-sol".into());
        script(vec![(LaunchQuota::Reroute(HarnessId::ClaudeCode, why(false)), None), (LaunchQuota::Proceed, Some(4))]);
        let held = launch.create_chat_for_work_item(&review).await.unwrap_err();
        assert_eq!(held.code, WorkOutlineErrorCode::LimitExceeded);
        assert!(core.workspace.chat(&derive_id("quota-review", roles::CHAT)).unwrap().is_none());
        let started = launch.create_chat_for_work_item(&review).await.unwrap();
        let config = core.workspace.chat_config(&started.chat_id).unwrap();
        assert_eq!((config.harness, config.model.as_deref()), (HarnessId::Codex, Some("gpt-6.2-sol")));
        // A reviewer whose own harness still fits under the hard cap is not
        // refused because the balancer prefers another provider: it starts.
        let mut fits = params("quota-review-fits", HarnessId::Codex);
        fits.launch_role = Some(mast_proto::LaunchRole::Reviewer);
        script(vec![(LaunchQuota::Reroute(HarnessId::ClaudeCode, why(true)), None)]);
        let stayed = launch.create_chat_for_work_item(&fits).await.unwrap();
        assert_eq!(core.workspace.chat_config(&stayed.chat_id).unwrap().harness, HarnessId::Codex);
        assert!(!stayed.detail.as_deref().unwrap_or_default().contains("Quota:"), "{:?}", stayed.detail);
        // Replaying the stayed-put reviewer takes no second admission and keeps its harness & role.
        let admitted_before_review_replay = gate.admissions.load(std::sync::atomic::Ordering::SeqCst);
        let stayed_replay = launch.create_chat_for_work_item(&fits).await.unwrap();
        assert_eq!(stayed_replay.chat_id, stayed.chat_id);
        assert_eq!(gate.admissions.load(std::sync::atomic::Ordering::SeqCst), admitted_before_review_replay);
        assert_eq!(core.workspace.chat_config(&stayed.chat_id).unwrap().harness, HarnessId::Codex);
        assert_eq!(core.workspace.chat_launch_role(&stayed.chat_id).as_deref(), Some("reviewer"));

        // A reviewer whose own harness has a stale reading (pinned_fits = false)
        // is refused with the stale explanation and creates no chat; retry succeeds once fresh.
        let mut stale_review = params("quota-review-stale", HarnessId::ClaudeCode);
        stale_review.launch_role = Some(mast_proto::LaunchRole::Reviewer);
        let stale_why = crate::quota_broker::RerouteWhy {
            pinned_fits: false,
            pinned_below_soft: false,
            detail: "Balanced failover preferred Codex; Claude Code's reading is stale (Session 20% + 0% in flight + 2% launch cost = 22% vs the 85% hard cap).".into(),
        };
        script(vec![
            (LaunchQuota::Reroute(HarnessId::Codex, stale_why), None),
            (LaunchQuota::Proceed, Some(5)),
        ]);
        let stale_err = launch.create_chat_for_work_item(&stale_review).await.unwrap_err();
        assert_eq!(stale_err.code, WorkOutlineErrorCode::LimitExceeded);
        assert!(stale_err.message.contains("reading is stale"), "{stale_err:?}");
        assert!(core.workspace.chat(&derive_id("quota-review-stale", roles::CHAT)).unwrap().is_none());
        let stale_ok = launch.create_chat_for_work_item(&stale_review).await.unwrap();
        assert_eq!(core.workspace.chat_config(&stale_ok.chat_id).unwrap().harness, HarnessId::ClaudeCode);

        // The launch role is stored on the chat once, and a replay keeps it.
        assert_eq!(core.workspace.chat_launch_role(&started.chat_id).as_deref(), Some("reviewer"));
        assert!(!core.workspace.set_chat_launch_role_if_absent(&started.chat_id, mast_proto::LaunchRole::Worker).unwrap());
        assert_eq!(core.workspace.chat_launch_role(&started.chat_id).as_deref(), Some("reviewer"));
        assert_eq!(core.workspace.chat_launch_role("no-such-chat"), None, "a chat with no stored role reads as none");

        // The real capture path copies that role into the run record.
        let fit_root = data.join("capture-ledger");
        std::fs::create_dir_all(&fit_root).unwrap();
        let ledger = crate::model_fit::ModelFitLedger::open(&fit_root).unwrap();
        let end = crate::model_fit::AttemptEnd::Interrupted(None);
        crate::model_fit::capture_task_run(&ledger, &core.workspace, None, &started.chat_id, 1_000, end, None).unwrap();
        let runs = crate::model_fit::read_model_stats(&fit_root).unwrap().runs;
        let captured: Vec<_> = runs.iter().filter(|run| run["chat_id"] == started.chat_id.as_str()).collect();
        assert_eq!(captured.len(), 1, "{runs:?}");
        assert_eq!(captured[0]["launch_role"], "reviewer");

        // A row created before the first command was queued still needs a
        // new admission. A refused retry leaves the first command absent.
        script(vec![
            (LaunchQuota::Reroute(HarnessId::Codex, why(false)), Some(3)),
            (LaunchQuota::Refuse("no room".into()), None),
            (LaunchQuota::Proceed, Some(4)),
        ]);
        core.test_inject_work_item_launch_fault(LaunchStep::RegistryPersisted);
        let incomplete = params("quota-fail", HarnessId::ClaudeCode);
        launch.create_chat_for_work_item(&incomplete).await.unwrap_err();
        assert_eq!(*gate.released.lock().unwrap(), vec![3]);
        let admitted = gate.admissions.load(std::sync::atomic::Ordering::SeqCst);
        let refused = launch.create_chat_for_work_item(&incomplete).await.unwrap_err();
        assert_eq!(refused.code, WorkOutlineErrorCode::LimitExceeded);
        let incomplete_chat = derive_id("quota-fail", roles::CHAT);
        let command = derive_id("quota-fail", roles::COMMAND);
        assert!(!core.doc_host.has_launch_command(&incomplete_chat, &command).unwrap());
        let resumed = launch.create_chat_for_work_item(&incomplete).await.unwrap();
        assert_eq!(resumed.chat_id, incomplete_chat);
        assert_eq!(resumed.command_id, command);
        assert_eq!(core.workspace.chat_config(&incomplete_chat).unwrap().harness, HarnessId::Codex);
        assert_eq!(
            gate.admissions.load(std::sync::atomic::Ordering::SeqCst),
            admitted + 2
        );
        assert_eq!(*gate.released.lock().unwrap(), vec![3]);

        // Replaying an operation that already started takes no second
        // reservation, and neither refuses nor moves the chat it made.
        let admitted = gate.admissions.load(std::sync::atomic::Ordering::SeqCst);
        let replayed = launch.create_chat_for_work_item(&params("quota-reroute", HarnessId::ClaudeCode)).await.unwrap();
        assert_eq!(replayed.chat_id, moved.chat_id);
        assert_eq!(gate.admissions.load(std::sync::atomic::Ordering::SeqCst), admitted, "no second admission");
        assert_eq!(core.workspace.chat_config(&moved.chat_id).unwrap().harness, HarnessId::Codex, "not moved again");
        let again = launch.create_chat_for_work_item(&params("quota-refuse", HarnessId::ClaudeCode)).await.unwrap();
        assert_eq!(again.chat_id, retried.chat_id);
        assert_eq!(gate.admissions.load(std::sync::atomic::Ordering::SeqCst), admitted, "a replay is never refused");

        // A read-only sandbox the harness cannot enforce is a capability
        // error, whatever the quota reads: the broker is never asked.
        let mut read_only = params("quota-read-only", HarnessId::Antigravity);
        read_only.config.as_mut().unwrap().sandbox = SandboxLevel::ReadOnly;
        let unsupported = launch.create_chat_for_work_item(&read_only).await.unwrap_err();
        assert_eq!(unsupported.code, WorkOutlineErrorCode::Capability);
        assert!(unsupported.message.contains("read-only"), "{unsupported:?}");
        assert_eq!(gate.admissions.load(std::sync::atomic::Ordering::SeqCst), admitted, "no admission for it");
        assert!(core.workspace.chat(&derive_id("quota-read-only", roles::CHAT)).unwrap().is_none());
        core.shutdown().await;
    }

    #[tokio::test]
    async fn a_hand_off_successor_is_stored_with_its_standing_role_or_as_a_coordinator() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (repo, data) = (root.join("repo"), root.join("data"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), "dev-a").unwrap();
        let registry = HarnessRegistry::new();
        registry.register(Arc::new(Idle(HarnessId::ClaudeCode)));
        let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
        let client = mast_rpc::memory_client(core.rpc_service());
        for params in [
            json!({"op":"createSpace","spaceId":"space-1","deviceId":"dev-a","path":repo}),
            json!({"op":"createChat","chatId":"manager","spaceId":"space-1","deviceId":"dev-a"}),
            json!({"op":"createChat","chatId":"plain","spaceId":"space-1","deviceId":"dev-a"}),
        ] {
            client.call(mast_rpc::methods::MUTATE, params).await.unwrap();
        }
        client.call(mast_rpc::methods::WORK_OUTLINE_MUTATE,
            json!({"op":"createWorkItem","spaceId":"space-1","title":"w","operationId":"item-w"})).await.unwrap();
        let scope = derive_id("item-w", roles::ITEM);
        core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &scope, "manager", &[]).unwrap();
        let launch = params("successor", HarnessId::ClaudeCode);

        // The standing-role case: the source holds a role, the hand-off names none for
        // the successor, and the stored role is the one the source held.
        let manager = core.workspace.chat("manager").unwrap().unwrap();
        let named = crate::model_defaults::hand_off_successor_role(&core.workspace, &manager, "op-standing");
        assert_eq!(named, None);
        let named_none = CreateChatForWorkItemParams { launch_role: named, ..launch.clone() };
        assert_eq!(
            chat_launch_role(&core.workspace, Some("manager"), &named_none),
            Some(mast_proto::LaunchRole::Manager)
        );

        // The coordinator case: a source with no standing role names a coordinator.
        let plain = core.workspace.chat("plain").unwrap().unwrap();
        let named = crate::model_defaults::hand_off_successor_role(&core.workspace, &plain, "op-coordinator");
        assert_eq!(named, Some(mast_proto::LaunchRole::Coordinator));
        let named_coordinator = CreateChatForWorkItemParams { launch_role: named, ..launch.clone() };
        assert_eq!(
            chat_launch_role(&core.workspace, Some("plain"), &named_coordinator),
            Some(mast_proto::LaunchRole::Coordinator)
        );

        // A user start (no hand-off, no role, no parent) records none.
        let user_start = CreateChatForWorkItemParams { parent_chat_id: None, ..launch };
        assert_eq!(chat_launch_role(&core.workspace, None, &user_start), None);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn a_successor_of_a_reviewer_inherits_the_review_role_and_one_of_a_worker_does_not() {
        use mast_proto::LaunchRole;

        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (repo, data) = (root.join("repo"), root.join("data"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), "dev-a").unwrap();
        let registry = HarnessRegistry::new();
        registry.register(Arc::new(Idle(HarnessId::ClaudeCode)));
        let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
        let client = mast_rpc::memory_client(core.rpc_service());
        let mut chats = vec![json!({"op":"createSpace","spaceId":"space-1","deviceId":"dev-a","path":repo})];
        for id in ["reviewer", "verifier", "worker", "unstamped", "odd"] {
            chats.push(json!({"op":"createChat","chatId":id,"spaceId":"space-1","deviceId":"dev-a"}));
        }
        for params in chats {
            client.call(mast_rpc::methods::MUTATE, params).await.unwrap();
        }
        for (chat, role) in [("reviewer", LaunchRole::Reviewer), ("verifier", LaunchRole::Verifier), ("worker", LaunchRole::Worker)] {
            core.workspace.set_chat_launch_role_if_absent(chat, role).unwrap();
        }
        let successor = params("successor", HarnessId::ClaudeCode);
        let inherited = |source: &str, named: Option<LaunchRole>| {
            let launch = CreateChatForWorkItemParams { launch_role: named, ..successor.clone() };
            chat_launch_role(&core.workspace, Some(source), &launch)
        };
        assert_eq!(inherited("reviewer", None), Some(LaunchRole::Reviewer));
        assert_eq!(inherited("verifier", None), Some(LaunchRole::Verifier));
        // An orchestrator hand-off names a coordinator for a source with no standing role.
        assert_eq!(inherited("reviewer", Some(LaunchRole::Coordinator)), Some(LaunchRole::Reviewer));
        // A worker source, an unstamped one and an unreadable stored value fall back to the
        // launch's own choice, so a successor never gains a review role it was not given.
        assert_eq!(inherited("worker", None), Some(LaunchRole::Worker));
        assert_eq!(inherited("unstamped", None), Some(LaunchRole::Worker));
        assert_eq!(inherited("worker", Some(LaunchRole::Coordinator)), Some(LaunchRole::Coordinator));
        // Chained: the first successor, once stamped, passes the role on again.
        core.workspace.set_chat_launch_role_if_absent("odd", LaunchRole::Reviewer).unwrap();
        assert_eq!(inherited("odd", None), Some(LaunchRole::Reviewer));
        core.shutdown().await;
    }

    #[tokio::test]
    async fn a_hand_off_claimed_by_an_older_build_keeps_no_launch_role_on_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (repo, data) = (root.join("repo"), root.join("data"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), "dev-a").unwrap();
        let registry = HarnessRegistry::new();
        registry.register(Arc::new(Idle(HarnessId::ClaudeCode)));
        let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
        let client = mast_rpc::memory_client(core.rpc_service());
        for params in [
            json!({"op":"createSpace","spaceId":"space-1","deviceId":"dev-a","path":repo}),
            json!({"op":"createChat","chatId":"roleless","spaceId":"space-1","deviceId":"dev-a"}),
        ] {
            client.call(mast_rpc::methods::MUTATE, params).await.unwrap();
        }
        let source = core.workspace.chat("roleless").unwrap().unwrap();
        let role = |op: &str| crate::model_defaults::hand_off_successor_role(&core.workspace, &source, op);

        // An older build claimed this operation: it hashed no launch role, so
        // every retry here keeps it absent and replays.
        core.workspace.ledger_mark(&ledger_launch_key("legacy-handoff")).unwrap();
        assert_eq!(role("legacy-handoff"), None);
        assert_eq!(role("legacy-handoff"), None, "the choice is recorded and kept");

        // An operation first seen on this build names the coordinator role,
        // and keeps it after its claim.
        assert_eq!(role("new-handoff"), Some(mast_proto::LaunchRole::Coordinator));
        core.workspace.ledger_mark(&ledger_launch_key("new-handoff")).unwrap();
        assert_eq!(role("new-handoff"), Some(mast_proto::LaunchRole::Coordinator));
        core.shutdown().await;
    }

    /// A config naming `model` at `reasoning` on Claude Code.
    fn asked(operation: &str, model: &str, reasoning: ReasoningLevel) -> CreateChatForWorkItemParams {
        let mut p = params(operation, HarnessId::ClaudeCode);
        let config = p.config.as_mut().unwrap();
        config.model = Some(model.into());
        config.reasoning = Some(reasoning);
        p
    }

    /// An engine with Claude Code, Codex and Antigravity, a scripted quota
    /// gate, a Manager chat and the work item `item-w`.
    struct Failover {
        _tmp: tempfile::TempDir,
        core: EngineCore,
        gate: Arc<FakeGate>,
    }

    impl Failover {
        async fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let (repo, data) = (root.join("repo"), root.join("data"));
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            std::fs::write(data.join("device-id"), "dev-a").unwrap();
            let registry = HarnessRegistry::new();
            for id in [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Antigravity] {
                registry.register(Arc::new(Idle(id)));
            }
            let core = EngineCore::assemble(&data, Arc::new(registry), HarnessId::ClaudeCode, None).unwrap();
            let gate = Arc::new(FakeGate::default());
            core.work_item_launch.force_quota_gate(gate.clone());
            let client = mast_rpc::memory_client(core.rpc_service());
            for params in [
                json!({"op":"createSpace","spaceId":"space-1","deviceId":"dev-a","path":repo}),
                json!({"op":"createChat","chatId":"manager","spaceId":"space-1","deviceId":"dev-a"}),
            ] {
                client.call(mast_rpc::methods::MUTATE, params).await.unwrap();
            }
            client.call(mast_rpc::methods::WORK_OUTLINE_MUTATE,
                json!({"op":"createWorkItem","spaceId":"space-1","title":"w","operationId":"item-w"})).await.unwrap();
            Self { _tmp: tmp, core, gate }
        }

        /// The broker's next answer: move to `to`; `pinned_fits` says whether
        /// the requested provider was under its hard cap, `below_soft` whether
        /// it was also under the soft cap.
        fn reroute_why(&self, to: HarnessId, pinned_fits: bool, below_soft: bool, reservation: Option<u64>) {
            let why = crate::quota_broker::RerouteWhy {
                pinned_fits,
                pinned_below_soft: pinned_fits && below_soft,
                detail: format!("Balanced failover preferred {to:?} (the current provider, kept while under the 78% soft cap)."),
            };
            *self.gate.script.lock().unwrap() = vec![(LaunchQuota::Reroute(to, why), reservation)].into();
        }

        /// [`Self::reroute_why`] with a pinned provider that fits also under the soft cap.
        fn reroute(&self, to: HarnessId, pinned_fits: bool, reservation: Option<u64>) {
            self.reroute_why(to, pinned_fits, pinned_fits, reservation);
        }

        async fn launch(&self, p: &CreateChatForWorkItemParams, explicit: bool) -> Result<CreateChatForWorkItemReply, WorkOutlineError> {
            let launch = &self.core.work_item_launch;
            let _mark = explicit.then(|| launch.mark_explicit_route(&p.operation_id));
            launch.create_chat_for_work_item(p).await
        }

        /// Harness, model and reasoning the launched chat runs with.
        fn ran(&self, reply: &CreateChatForWorkItemReply) -> (HarnessId, Option<String>, Option<ReasoningLevel>) {
            let c = self.core.workspace.chat_config(&reply.chat_id).unwrap();
            (c.harness, c.model, c.reasoning)
        }
    }

    #[tokio::test]
    async fn a_small_low_request_that_fails_over_keeps_the_small_tier_and_low() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Codex, false, Some(1));
        let reply = f.launch(&asked("tier-small", "claude-haiku-5-5", ReasoningLevel::Low), false).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::Codex, Some("gpt-6.1-luna".into()), Some(ReasoningLevel::Low)));
        let failover = reply.failover.clone().expect("the move is reported");
        assert_eq!((failover.requested_model.as_deref(), failover.requested_reasoning), (Some("claude-haiku-5-5"), Some(ReasoningLevel::Low)));
        assert_eq!((failover.actual_model.as_deref(), failover.actual_reasoning), (Some("gpt-6.1-luna"), Some(ReasoningLevel::Low)));
        let detail = reply.detail.clone().unwrap_or_default();
        assert!(detail.contains("claude-haiku-5-5 (low) on Claude Code became gpt-6.1-luna (low) on Codex, the small tier"), "{detail}");
        f.core.shutdown().await;
    }

    #[tokio::test]
    async fn a_mid_request_that_fails_over_keeps_the_mid_tier_and_its_reasoning() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Codex, false, Some(1));
        let reply = f.launch(&asked("tier-mid", "claude-sonnet-5-5", ReasoningLevel::Medium), false).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::Codex, Some("gpt-6.1-terra".into()), Some(ReasoningLevel::Medium)));
        let failover = reply.failover.clone().expect("the move is reported");
        assert_eq!((failover.actual_model.as_deref(), failover.actual_reasoning), (Some("gpt-6.1-terra"), Some(ReasoningLevel::Medium)));
        assert!(reply.detail.as_deref().is_some_and(|d| d.contains("on Codex, the mid tier")), "{:?}", reply.detail);
        f.core.shutdown().await;
    }

    #[tokio::test]
    async fn a_top_request_that_fails_over_keeps_the_top_tier_and_the_nearest_reasoning() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Codex, false, Some(1));
        // Opus maps to Sol, the top-tier Codex model that costs no more.
        let reply = f.launch(&asked("tier-top", "claude-opus-5-5", ReasoningLevel::Low), false).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::Codex, Some("gpt-6.2-sol".into()), Some(ReasoningLevel::Low)));
        // Fable maps to Astra, which offers only high and xhigh: low becomes high, with a note.
        f.reroute(HarnessId::Codex, false, Some(2));
        let reply = f.launch(&asked("tier-top-fable", "claude-fable-5-2", ReasoningLevel::Low), false).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::Codex, Some("gpt-6-astra".into()), Some(ReasoningLevel::High)));
        let failover = reply.failover.clone().expect("the move is reported");
        assert_eq!((failover.requested_reasoning, failover.actual_reasoning), (Some(ReasoningLevel::Low), Some(ReasoningLevel::High)));
        assert!(reply.detail.as_deref().is_some_and(|d| d.contains("reasoning low is not offered by gpt-6-astra, so high (nothing lower is offered)")), "{:?}", reply.detail);
        f.core.shutdown().await;
    }

    #[tokio::test]
    async fn a_role_default_launch_that_fails_over_keeps_the_resolved_tier() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Codex, false, Some(1));
        // No model named: the worker role default (Sonnet) is resolved first,
        // and the failover maps that tier, never the Codex default.
        let mut p = params("role-default", HarnessId::ClaudeCode);
        p.config.as_mut().unwrap().reasoning = Some(ReasoningLevel::High);
        let reply = f.launch(&p, false).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::Codex, Some("gpt-6.1-terra".into()), Some(ReasoningLevel::High)));
        let failover = reply.failover.clone().expect("the move is reported");
        assert_eq!(failover.requested_model.as_deref(), Some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL));
        assert_eq!((failover.actual_model.as_deref(), failover.actual_reasoning), (Some("gpt-6.1-terra"), Some(ReasoningLevel::High)));
        f.core.shutdown().await;
    }

    #[tokio::test]
    async fn no_equivalent_stays_on_the_requested_provider_while_it_fits() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Antigravity, true, Some(1));
        let reply = f.launch(&asked("tier-none-fits", "claude-haiku-5-5", ReasoningLevel::Low), false).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::ClaudeCode, Some("claude-haiku-5-5".into()), Some(ReasoningLevel::Low)));
        assert!(reply.failover.is_none(), "{:?}", reply.failover);
        assert!(reply.detail.as_deref().is_some_and(|d| d.contains("kept on Claude Code") && d.contains("lists no small model")), "{:?}", reply.detail);
        f.core.shutdown().await;
    }

    #[tokio::test]
    async fn no_equivalent_is_refused_when_the_requested_provider_is_full() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Antigravity, false, None);
        let refused = f.launch(&asked("tier-none-full", "claude-haiku-5-5", ReasoningLevel::Low), false).await.unwrap_err();
        assert_eq!(refused.code, WorkOutlineErrorCode::LimitExceeded);
        assert!(refused.message.contains("cannot move to Antigravity") && refused.message.contains("lists no small model"), "{refused:?}");
        assert!(f.core.workspace.chat(&derive_id("tier-none-full", roles::CHAT)).unwrap().is_none(), "nothing is launched");
        // A model off the tier ladders has no tier to keep either.
        f.reroute(HarnessId::Codex, false, None);
        let unknown = f.launch(&asked("tier-unknown", "custom-model", ReasoningLevel::Low), false).await.unwrap_err();
        assert_eq!(unknown.code, WorkOutlineErrorCode::LimitExceeded);
        assert!(unknown.message.contains("custom-model has no known tier"), "{unknown:?}");
        assert!(f.core.workspace.chat(&derive_id("tier-unknown", roles::CHAT)).unwrap().is_none(), "nothing is launched");
        f.core.shutdown().await;
    }

    #[tokio::test]
    async fn an_explicit_request_that_fits_is_not_moved() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Codex, true, Some(1));
        let p = asked("explicit-fits", "claude-haiku-5-5", ReasoningLevel::Low);
        let reply = f.launch(&p, true).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::ClaudeCode, Some("claude-haiku-5-5".into()), Some(ReasoningLevel::Low)));
        assert!(reply.failover.is_none(), "{:?}", reply.failover);
        assert!(reply.detail.as_deref().is_some_and(|d| d.contains("kept on Claude Code as requested")), "{:?}", reply.detail);
        assert!(!f.core.work_item_launch.route_is_explicit(&p.operation_id), "the mark ends with its guard");
        f.core.shutdown().await;
    }

    #[tokio::test]
    async fn an_explicit_request_over_its_cap_still_fails_over_at_its_tier() {
        let f = Failover::new().await;
        f.reroute(HarnessId::Codex, false, Some(1));
        let reply = f.launch(&asked("explicit-full", "claude-haiku-5-5", ReasoningLevel::Low), true).await.unwrap();
        assert_eq!(f.ran(&reply), (HarnessId::Codex, Some("gpt-6.1-luna".into()), Some(ReasoningLevel::Low)));
        assert!(reply.failover.is_some());
        // Past the soft cap but under the hard cap, balancing still moves it.
        f.reroute_why(HarnessId::Codex, true, false, Some(3));
        let past_soft = f.launch(&asked("explicit-past-soft", "claude-haiku-5-5", ReasoningLevel::Low), true).await.unwrap();
        assert_eq!(f.ran(&past_soft), (HarnessId::Codex, Some("gpt-6.1-luna".into()), Some(ReasoningLevel::Low)));
        // Without the mark (a defaulted harness and model), a fitting request
        // is still balanced as before, at its tier.
        f.reroute(HarnessId::Codex, true, Some(2));
        let balanced = f.launch(&asked("unmarked-fits", "claude-haiku-5-5", ReasoningLevel::Low), false).await.unwrap();
        assert_eq!(f.ran(&balanced), (HarnessId::Codex, Some("gpt-6.1-luna".into()), Some(ReasoningLevel::Low)));
        f.core.shutdown().await;
    }
}

#[cfg(test)]
mod history_header_tests {
    use super::history_header_prefix;

    #[test]
    fn a_free_text_summary_gets_the_header_and_a_seed_that_has_it_does_not() {
        let header = mast_proto::HANDOFF_HISTORY_HEADER;
        assert_eq!(history_header_prefix("Continue the release"), format!("{header}\n\n"));
        let seed = format!("{header}\n\nContinue this project");
        assert_eq!(history_header_prefix(&seed), "");
        // A summary that merely quotes the header later is still labelled.
        let quoted = format!("Continue. They wrote: {header}");
        assert_eq!(history_header_prefix(&quoted), format!("{header}\n\n"));
    }
}
