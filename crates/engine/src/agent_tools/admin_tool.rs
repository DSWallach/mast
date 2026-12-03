//! `work_outline_admin`: a batch of Work Outline changes anywhere in the
//! Space of an admin chat (a live user grant), with a dry-run preview, a
//! user-approved confirmation for bulk batches, per-action audit entries with
//! inverses, and a per-call grant re-check.
//!
//! Steps are plain JSON objects with an `op`; items created earlier in the
//! batch are addressed as `"$<ref>"` (the step's `ref`). See `STEP_OPS`.

use std::collections::{HashMap, HashSet};

use mast_proto::agent_tools::{self, tools};
use mast_proto::work_outline::{derive_id, roles};
use mast_proto::{
    ADMIN_BULK_DEDUPE_PREFIX, ADMIN_BULK_THRESHOLD,
    ArchiveWorkItemInstructionParams, ArchiveWorkItemParams, AssignChatToWorkItemParams,
    CreateUserActionRequestParams, CreateWorkItemInstructionParams, CreateWorkItemParams,
    DescendantArchivePolicy, FieldPatch, InstructionScope, MoveWorkItemParams,
    RejectWorkItemInstructionProposalParams, RemoveChatFromWorkItemParams,
    ResolveUserActionRequestParams, RestoreWorkItemParams, UpdateWorkItemInstructionParams,
    UpdateWorkItemParams, UserActionRequestOrigin, WorkItemChanges, WorkItemStatus,
    WorkOutlineMutation, WorkOutlinePlacement, WorkOutlineSnapshot,
    ApproveWorkItemInstructionProposalParams,
};
use mast_proto::work_outline_container_templates::{
    ApplyContainerTemplateParams, ContainerTemplate, SetContainerTemplateParams,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{AgentToolError, AgentToolErrorCode, AgentToolsService, CallContext, non_empty, resolve_id};

/// Most steps (after `group` expansion) one call may carry.
const MAX_STEPS: usize = 200;
/// Preview lines returned and put in the Required Action detail.
const PREVIEW_LINES: usize = 40;

/// The step vocabulary, shown in tool errors.
pub const STEP_OPS: &str = "create{parentId?,title,description?,status?,ref?} | \
rename{itemId,title} | describe{itemId,description|null} | \
move{itemId,parentId|null,position?:first|last|{before|after:id}} | \
group{title,itemIds[],parentId?,ref?} | status{itemId,status:active|completed} | \
archive{itemId} | restore{itemId} | project{itemId,isProject} | \
destination{itemId,destinationId|null} | convert_to_project{itemId,destinationId?} | \
assign_chat{chatId,itemId|null} | instruction_add{itemId|null,text} | \
instruction_edit{instructionId,text} | instruction_remove{instructionId} | \
proposal_accept{proposalId,text?,allowStale?} | proposal_dismiss{proposalId,reason?} | \
resolve_request{requestId,note?} | \
reparent_chat{chatId,parentChatId|null} | adopt_manager{projectId,chatId} (own call) | \
template_set{itemId,template|null} | template_apply{itemId (a container: all its children; a child: just it)} | \
setProjectCoordination{workItemId,coordination,operationId,userMessageId?} (single step)";

fn invalid(message: impl Into<String>) -> AgentToolError {
    AgentToolError::invalid(message.into())
}

fn forbidden(message: impl Into<String>) -> AgentToolError {
    AgentToolError::refused(AgentToolErrorCode::Forbidden, message)
}

/// One built action: what it does, how to say it, and how to take it back.
struct Built {
    kind: &'static str,
    summary: String,
    mutation: WorkOutlineMutation,
    inverse: Option<WorkOutlineMutation>,
    /// The step's `ref` when it creates an item.
    creates_ref: Option<String>,
}

struct Ctx<'a> {
    snapshot: &'a WorkOutlineSnapshot,
    space_id: &'a str,
    /// ref name → real item id (apply) or the placeholder `$name` (preview).
    refs: HashMap<String, String>,
    dry: bool,
    /// "by admin chat <title> (granted by Mikey)".
    who: String,
}

impl Ctx<'_> {
    fn title(&self, id: &str) -> String {
        match self.snapshot.item(id) {
            Some(item) => format!("\"{}\"", item.title),
            None => match id.strip_prefix('$') {
                Some(name) => format!("new item {name}"),
                None => id.to_owned(),
            },
        }
    }

    /// An item id argument: a real id, or `$ref` resolved through `refs`.
    fn item(&self, step: &Map<String, Value>, key: &str) -> Result<String, AgentToolError> {
        let raw = text(step, key)?;
        self.resolve(&raw)
    }

    fn resolve(&self, raw: &str) -> Result<String, AgentToolError> {
        match raw.strip_prefix('$') {
            Some(name) => self
                .refs
                .get(name)
                .cloned()
                .ok_or_else(|| invalid(format!("unknown ref ${name}: define it with an earlier create/group step"))),
            None => match resolve_id(raw, self.snapshot.items.iter().map(|item| item.id.as_str()), "work item") {
                Err(AgentToolError::Refused { ref message, .. }) if message.contains("not found") => Ok(raw.to_owned()),
                result => result,
            },
        }
    }

    /// An optional nullable parent: absent key is an error for `move`.
    fn parent(&self, step: &Map<String, Value>, key: &str, required: bool) -> Result<Option<String>, AgentToolError> {
        match step.get(key) {
            None if required => Err(invalid(format!("{key} is required (null = the Space root)"))),
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Value::String(s)) => self.resolve(s.trim()).map(Some),
            Some(_) => Err(invalid(format!("{key} must be an item id or null"))),
        }
    }

    fn placement(&self, step: &Map<String, Value>) -> Result<WorkOutlinePlacement, AgentToolError> {
        Ok(match step.get("position") {
            None | Some(Value::Null) => WorkOutlinePlacement::Last,
            Some(Value::String(s)) if s == "last" => WorkOutlinePlacement::Last,
            Some(Value::String(s)) if s == "first" => WorkOutlinePlacement::First,
            Some(Value::Object(o)) => {
                if let Some(Value::String(id)) = o.get("before") {
                    WorkOutlinePlacement::Before { sibling_work_item_id: self.resolve(id)? }
                } else if let Some(Value::String(id)) = o.get("after") {
                    WorkOutlinePlacement::After { sibling_work_item_id: self.resolve(id)? }
                } else {
                    return Err(invalid("position object needs before or after"));
                }
            }
            Some(_) => return Err(invalid("position must be first, last, {before:id} or {after:id}")),
        })
    }

    /// Where `id` sits now, as a placement that puts it back.
    fn old_placement(&self, id: &str) -> (Option<String>, WorkOutlinePlacement) {
        let Some(item) = self.snapshot.item(id) else {
            return (None, WorkOutlinePlacement::Last);
        };
        let parent = item.parent_work_item_id.clone();
        let siblings: &[String] = match &parent {
            Some(p) => self.snapshot.item(p).map_or(&[], |p| p.child_ids.as_slice()),
            None => self.snapshot.root_work_item_ids.as_slice(),
        };
        let placement = match siblings.iter().position(|s| s == id) {
            Some(0) | None => WorkOutlinePlacement::First,
            Some(i) => WorkOutlinePlacement::After { sibling_work_item_id: siblings[i - 1].clone() },
        };
        (parent, placement)
    }
}

fn text(step: &Map<String, Value>, key: &str) -> Result<String, AgentToolError> {
    match step.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.trim().to_owned()),
        _ => Err(invalid(format!("{key} is required"))),
    }
}

fn opt_text(step: &Map<String, Value>, key: &str) -> Option<String> {
    step.get(key).and_then(Value::as_str).map(str::to_owned).filter(|s| !s.trim().is_empty())
}

fn status_of(step: &Map<String, Value>) -> Result<WorkItemStatus, AgentToolError> {
    match step.get("status").and_then(Value::as_str) {
        Some("active") => Ok(WorkItemStatus::Active),
        Some("completed") => Ok(WorkItemStatus::Completed),
        other => Err(invalid(format!("status must be active or completed, not {other:?}"))),
    }
}

fn status_name(s: WorkItemStatus) -> &'static str {
    match s {
        WorkItemStatus::Active => "active",
        WorkItemStatus::Completed => "completed",
        WorkItemStatus::Pending => "pending",
    }
}

fn update(item: &str, changes: WorkItemChanges, op: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: item.to_owned(),
        changes,
        operation_id: op.to_owned(),
    })
}

/// Build one step. `op` = the forward operation id; the inverse's id derives
/// from it.
fn build(ctx: &Ctx, step: &Map<String, Value>, op: &str) -> Result<Built, AgentToolError> {
    let kind = step.get("op").and_then(Value::as_str).unwrap_or_default();
    let undo_op = derive_id(op, "admin-undo");
    let snap = ctx.snapshot;
    let made = |kind: &'static str, summary: String, mutation, inverse| Built {
        kind,
        summary,
        mutation,
        inverse,
        creates_ref: None,
    };
    match kind {
        "create" => {
            let parent = ctx.parent(step, "parentId", false)?;
            let title = text(step, "title")?;
            let name = opt_text(step, "ref");
            let id = if ctx.dry { name.as_ref().map(|n| format!("${n}")) } else { None };
            let _ = id;
            let status = match step.get("status").and_then(Value::as_str) {
                Some("active") => Some(WorkItemStatus::Active),
                None | Some("pending") => None,
                Some(o) => return Err(invalid(format!("status must be pending or active, not {o:?}"))),
            };
            let new_id = derive_id(op, roles::ITEM);
            let mutation = WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                space_id: ctx.space_id.to_owned(),
                parent_work_item_id: parent.clone(),
                placement: ctx.placement(step)?,
                title: title.clone(),
                description: opt_text(step, "description"),
                status,
                operation_id: op.to_owned(),
            });
            let under = parent.as_deref().map_or("the Space root".to_owned(), |p| ctx.title(p));
            let mut built = made(
                "create",
                format!("Create \"{title}\" under {under}"),
                mutation,
                Some(WorkOutlineMutation::ArchiveWorkItem(ArchiveWorkItemParams {
                    work_item_id: new_id,
                    descendant_archive_policy: DescendantArchivePolicy::ArchiveDescendants,
                    operation_id: undo_op,
                })),
            );
            built.creates_ref = name;
            Ok(built)
        }
        "rename" => {
            let item = ctx.item(step, "itemId")?;
            let title = text(step, "title")?;
            let old = snap.item(&item).map(|i| i.title.clone());
            Ok(made(
                "rename",
                format!("Rename {} to \"{title}\"", ctx.title(&item)),
                update(&item, WorkItemChanges { title: Some(title), ..Default::default() }, op),
                old.map(|t| update(&item, WorkItemChanges { title: Some(t), ..Default::default() }, &undo_op)),
            ))
        }
        "describe" => {
            let item = ctx.item(step, "itemId")?;
            let patch = match opt_text(step, "description") {
                Some(d) => FieldPatch::Set(d),
                None => FieldPatch::Clear,
            };
            let old = snap.item(&item).map(|i| match &i.description {
                Some(d) => FieldPatch::Set(d.clone()),
                None => FieldPatch::Clear,
            });
            Ok(made(
                "describe",
                format!("Change the description of {}", ctx.title(&item)),
                update(&item, WorkItemChanges { description: patch, ..Default::default() }, op),
                old.map(|d| update(&item, WorkItemChanges { description: d, ..Default::default() }, &undo_op)),
            ))
        }
        "move" => {
            let item = ctx.item(step, "itemId")?;
            let parent = ctx.parent(step, "parentId", true)?;
            let (old_parent, old_place) = ctx.old_placement(&item);
            let dest = parent.as_deref().map_or("the Space root".to_owned(), |p| ctx.title(p));
            let existed = snap.item(&item).is_some();
            Ok(made(
                "move",
                format!("Move {} under {dest}", ctx.title(&item)),
                WorkOutlineMutation::MoveWorkItem(MoveWorkItemParams {
                    work_item_id: item.clone(),
                    destination_parent_work_item_id: parent,
                    placement: ctx.placement(step)?,
                    operation_id: op.to_owned(),
                }),
                existed.then(|| {
                    WorkOutlineMutation::MoveWorkItem(MoveWorkItemParams {
                        work_item_id: item,
                        destination_parent_work_item_id: old_parent,
                        placement: old_place,
                        operation_id: undo_op,
                    })
                }),
            ))
        }
        "status" => {
            let item = ctx.item(step, "itemId")?;
            let status = status_of(step)?;
            let old = snap.item(&item).map(|i| i.status);
            Ok(made(
                "status",
                format!("Mark {} {}", ctx.title(&item), status_name(status)),
                update(&item, WorkItemChanges { status: Some(status), ..Default::default() }, op),
                old.map(|s| update(&item, WorkItemChanges { status: Some(s), ..Default::default() }, &undo_op)),
            ))
        }
        "archive" | "restore" => {
            let item = ctx.item(step, "itemId")?;
            let archive = kind == "archive";
            let archive_m = |op: &str| {
                WorkOutlineMutation::ArchiveWorkItem(ArchiveWorkItemParams {
                    work_item_id: item.clone(),
                    descendant_archive_policy: DescendantArchivePolicy::ArchiveDescendants,
                    operation_id: op.to_owned(),
                })
            };
            let restore_m = |op: &str| {
                WorkOutlineMutation::RestoreWorkItem(RestoreWorkItemParams {
                    work_item_id: item.clone(),
                    operation_id: op.to_owned(),
                })
            };
            Ok(if archive {
                made("archive", format!("Archive {}", ctx.title(&item)), archive_m(op), Some(restore_m(&undo_op)))
            } else {
                made("restore", format!("Restore {}", ctx.title(&item)), restore_m(op), Some(archive_m(&undo_op)))
            })
        }
        "project" | "convert_to_project" => {
            let item = ctx.item(step, "itemId")?;
            let on = if kind == "project" {
                step.get("isProject").and_then(Value::as_bool).ok_or_else(|| invalid("isProject (bool) is required"))?
            } else {
                true
            };
            let old = snap.item(&item).map(|i| i.is_project);
            let mut changes = WorkItemChanges { is_project: Some(on), ..Default::default() };
            let mut summary = format!(
                "{} {}",
                if on { "Make project:" } else { "Stop being a project:" },
                ctx.title(&item)
            );
            if kind == "convert_to_project"
                && let Some(dest) = opt_text(step, "destinationId")
            {
                let dest = ctx.resolve(&dest)?;
                summary.push_str(&format!(" with worker destination {}", ctx.title(&dest)));
                changes.worker_destination = FieldPatch::Set(dest);
            }
            Ok(made(
                if kind == "project" { "project" } else { "convert to project" },
                summary,
                update(&item, changes, op),
                old.map(|o| update(&item, WorkItemChanges { is_project: Some(o), ..Default::default() }, &undo_op)),
            ))
        }
        "destination" => {
            let item = ctx.item(step, "itemId")?;
            let dest = ctx.parent(step, "destinationId", true)?;
            let old = snap.item(&item).and_then(|i| i.worker_destination_id.clone());
            let patch = |d: Option<String>| match d {
                Some(d) => FieldPatch::Set(d),
                None => FieldPatch::Clear,
            };
            Ok(made(
                "worker destination",
                format!(
                    "Set worker destination of {} to {}",
                    ctx.title(&item),
                    dest.as_deref().map_or("none".to_owned(), |d| ctx.title(d))
                ),
                update(&item, WorkItemChanges { worker_destination: patch(dest), ..Default::default() }, op),
                Some(update(&item, WorkItemChanges { worker_destination: patch(old), ..Default::default() }, &undo_op)),
            ))
        }
        "assign_chat" => {
            let chat = text(step, "chatId")?;
            let item = ctx.parent(step, "itemId", true)?;
            let old = snap
                .assignments
                .iter()
                .find(|a| a.chat_id == chat && a.state == mast_proto::WorkItemChatAssignmentState::Associated)
                .and_then(|a| a.work_item_id.clone());
            let assign = |item: Option<String>, op: &str| match item {
                Some(work_item_id) => WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
                    chat_id: chat.clone(),
                    work_item_id,
                    operation_id: op.to_owned(),
                }),
                None => WorkOutlineMutation::RemoveChatFromWorkItem(RemoveChatFromWorkItemParams {
                    chat_id: chat.clone(),
                    operation_id: op.to_owned(),
                }),
            };
            Ok(made(
                "move chat",
                format!(
                    "Move chat {chat} to {}",
                    item.as_deref().map_or("Unassociated".to_owned(), |i| ctx.title(i))
                ),
                assign(item, op),
                Some(assign(old, &undo_op)),
            ))
        }
        "instruction_add" => {
            let item = ctx.parent(step, "itemId", true)?;
            let body = text(step, "text")?;
            let scope = match &item {
                Some(work_item_id) => InstructionScope::WorkItem { work_item_id: work_item_id.clone() },
                None => InstructionScope::SpaceRoot,
            };
            Ok(made(
                "instruction add",
                format!(
                    "Add instruction to {}: {}",
                    item.as_deref().map_or("the Space root".to_owned(), |i| ctx.title(i)),
                    clip(&body)
                ),
                WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
                    space_id: ctx.space_id.to_owned(),
                    scope,
                    text: body,
                    placement: None,
                    source: None,
                    operation_id: op.to_owned(),
                }),
                Some(WorkOutlineMutation::ArchiveWorkItemInstruction(ArchiveWorkItemInstructionParams {
                    instruction_id: derive_id(op, roles::INSTRUCTION),
                    operation_id: undo_op,
                })),
            ))
        }
        "instruction_edit" => {
            let id = text(step, "instructionId")?;
            let body = text(step, "text")?;
            let old = snap.instructions.iter().find(|i| i.id == id).map(|i| i.text.clone());
            Ok(made(
                "instruction edit",
                format!("Edit instruction {id}: {}", clip(&body)),
                WorkOutlineMutation::UpdateWorkItemInstruction(UpdateWorkItemInstructionParams {
                    instruction_id: id.clone(),
                    text: body,
                    operation_id: op.to_owned(),
                }),
                old.map(|t| {
                    WorkOutlineMutation::UpdateWorkItemInstruction(UpdateWorkItemInstructionParams {
                        instruction_id: id,
                        text: t,
                        operation_id: undo_op,
                    })
                }),
            ))
        }
        "instruction_remove" => {
            let id = text(step, "instructionId")?;
            let old = snap.instructions.iter().find(|i| i.id == id).cloned();
            let inverse = old.map(|i| {
                WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
                    space_id: ctx.space_id.to_owned(),
                    scope: match i.work_item_id {
                        Some(work_item_id) => InstructionScope::WorkItem { work_item_id },
                        None => InstructionScope::SpaceRoot,
                    },
                    text: i.text,
                    placement: None,
                    source: None,
                    operation_id: undo_op.clone(),
                })
            });
            Ok(made(
                "instruction remove",
                format!("Remove instruction {id}"),
                WorkOutlineMutation::ArchiveWorkItemInstruction(ArchiveWorkItemInstructionParams {
                    instruction_id: id,
                    operation_id: op.to_owned(),
                }),
                inverse,
            ))
        }
        "proposal_accept" => {
            let id = text(step, "proposalId")?;
            let approved = opt_text(step, "text")
                .or_else(|| snap.instruction_proposals.iter().find(|p| p.id == id).map(|p| p.text.clone()))
                .unwrap_or_default();
            Ok(made(
                "accept proposal",
                format!("Accept instruction proposal {id}: {}", clip(&approved)),
                WorkOutlineMutation::ApproveWorkItemInstructionProposal(
                    ApproveWorkItemInstructionProposalParams {
                        proposal_id: id,
                        approved_text: approved,
                        placement: None,
                        allow_stale: step.get("allowStale").and_then(Value::as_bool).unwrap_or(false),
                        project_only: false,
                        operation_id: op.to_owned(),
                    },
                ),
                None,
            ))
        }
        "proposal_dismiss" => {
            let id = text(step, "proposalId")?;
            Ok(made(
                "dismiss proposal",
                format!("Dismiss instruction proposal {id}"),
                WorkOutlineMutation::RejectWorkItemInstructionProposal(
                    RejectWorkItemInstructionProposalParams {
                        proposal_id: id,
                        reason: opt_text(step, "reason"),
                        operation_id: op.to_owned(),
                    },
                ),
                None,
            ))
        }
        "template_set" => {
            let item = ctx.item(step, "itemId")?;
            let template = match step.get("template") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let t: ContainerTemplate = serde_json::from_value(v.clone())
                        .map_err(|e| invalid(format!("template is not a valid ContainerTemplate: {e}")))?;
                    Some(t)
                }
            };
            let old = snap.item(&item).map(|i| i.container_template.clone());
            let set = |template: Option<ContainerTemplate>, op: &str| {
                WorkOutlineMutation::SetContainerTemplate(SetContainerTemplateParams {
                    operation_id: op.to_owned(),
                    space_id: ctx.space_id.to_owned(),
                    work_item_id: item.clone(),
                    template,
                })
            };
            let summary = match &template {
                Some(t) => format!(
                    "Set the container template of {} ({} rule nodes)",
                    ctx.title(&item),
                    t.root.node_count()
                ),
                None => format!("Clear the container template of {}", ctx.title(&item)),
            };
            Ok(made(
                "container template",
                summary,
                set(template, op),
                old.map(|o| set(o, &undo_op)),
            ))
        }
        "template_apply" => {
            let item = ctx.item(step, "itemId")?;
            let kids = snap.item(&item).filter(|i| i.container_template.is_some()).map(|i| i.child_ids.len());
            let summary = match kids {
                Some(n) => format!("Apply the template of {} to its {n} children", ctx.title(&item)),
                None => format!("Make {} follow its parent's template", ctx.title(&item)),
            };
            Ok(made(
                "apply template",
                summary,
                WorkOutlineMutation::ApplyContainerTemplate(ApplyContainerTemplateParams {
                    operation_id: op.to_owned(),
                    space_id: ctx.space_id.to_owned(),
                    work_item_id: item,
                }),
                None,
            ))
        }
        "resolve_request" => {
            let raw = text(step, "requestId")?;
            let id = match resolve_id(&raw, snap.user_action_requests.iter().map(|request| request.id.as_str()), "request") {
                Err(AgentToolError::Refused { ref message, .. }) if message.contains("not found") => {
                    let open = snap.user_action_requests.iter().filter(|request| request.is_open()).map(|request| request.id.as_str()).collect::<Vec<_>>().join(", ");
                    return Err(invalid(format!("request not found; open requests in your scope: {}", if open.is_empty() { "(none)" } else { &open })));
                }
                result => result?,
            };
            let about = snap
                .user_action_requests
                .iter()
                .find(|r| r.id == id)
                .map_or(id.clone(), |r| format!("\"{}\"", clip(&r.text)));
            Ok(made(
                "resolve request",
                format!("Resolve Required Action {about}"),
                WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
                    outcome: None,
                    values: None,
                    via: None,
                    user_action_request_id: id,
                    note: Some(match opt_text(step, "note") {
                        Some(n) => format!("{n} ({})", ctx.who),
                        None => format!("Resolved {}", ctx.who),
                    }),
                    answer: None,
                    operation_id: op.to_owned(),
                }),
                None,
            ))
        }
        other => Err(invalid(format!("unknown op {other:?}; steps are: {STEP_OPS}"))),
    }
}

fn clip(s: &str) -> String {
    let s = s.trim().replace('\n', " ");
    if s.chars().count() > 80 {
        format!("{}…", s.chars().take(80).collect::<String>())
    } else {
        s
    }
}

/// Expand `group` into a create plus one move per item, so each is audited,
/// counted and undone on its own.
fn expand(steps: &[Value], snapshot: &WorkOutlineSnapshot) -> Result<Vec<Map<String, Value>>, AgentToolError> {
    let mut out = Vec::new();
    for (i, raw) in steps.iter().enumerate() {
        let Some(step) = raw.as_object() else {
            return Err(invalid(format!("step {i} is not an object")));
        };
        if step.get("op").and_then(Value::as_str) != Some("group") {
            out.push(step.clone());
            continue;
        }
        let ids: Vec<String> = step
            .get("itemIds")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        if ids.is_empty() {
            return Err(invalid(format!("step {i}: group needs itemIds")));
        }
        let name = opt_text(step, "ref").unwrap_or_else(|| format!("group{i}"));
        let parent = match step.get("parentId") {
            Some(v) => v.clone(),
            None => snapshot
                .item(&ids[0])
                .and_then(|item| item.parent_work_item_id.clone())
                .map_or(Value::Null, Value::String),
        };
        let mut create = Map::new();
        create.insert("op".into(), json!("create"));
        create.insert("title".into(), step.get("title").cloned().unwrap_or(Value::Null));
        create.insert("parentId".into(), parent);
        create.insert("ref".into(), json!(name));
        out.push(create);
        for id in ids {
            let mut mv = Map::new();
            mv.insert("op".into(), json!("move"));
            mv.insert("itemId".into(), json!(id));
            mv.insert("parentId".into(), json!(format!("${name}")));
            out.push(mv);
        }
    }
    Ok(out)
}

fn is_chat_op(step: &Map<String, Value>) -> bool {
    matches!(step.get("op").and_then(Value::as_str), Some("reparent_chat" | "adopt_manager"))
}

impl AgentToolsService {
    /// Chat-ownership steps (`reparent_chat`, `adopt_manager`). They change the
    /// chat registry, not the outline, so they run apart from the outline
    /// pipeline. A Manager acts inside its own project and needs no approval.
    /// An admin chat may reparent anywhere in the Space, but every such call is
    /// held until the user themself approves it (nothing auto-approves, and
    /// `skip_bulk_confirmation` does not apply).
    fn chat_ops(
        &self,
        context: &CallContext,
        space: &str,
        manager_root: Option<&str>,
        actions: &[Map<String, Value>],
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        use crate::manager_controls::{Actor, adopt_manager_chat, reparent_chat};
        let key = non_empty(arguments.get("idempotencyKey").and_then(Value::as_str).map(str::to_owned))
            .ok_or_else(|| invalid("idempotencyKey is required for work_outline_admin"))?;
        let op_for = |i: usize| agent_tools::operation_id(&context.grant.chat_id, &format!("{key}#{i}"));
        let caller = context.grant.chat_id.as_str();
        let title = |id: &str| {
            self.workspace.chat(id).ok().flatten().and_then(|chat| chat.title).filter(|t| !t.is_empty()).map_or_else(|| id.to_owned(), |t| format!("{t} ({id})"))
        };
        enum Op { Reparent(mast_proto::ReparentChatParams), Adopt(mast_proto::AdoptManagerChatParams) }
        let mut ops = Vec::new();
        let mut lines = Vec::new();
        // An admin grant covers one Space: every chat it moves, and every new
        // parent, must live in it.
        let in_admin_space = |id: &str| manager_root.is_some() || self.workspace.chat(id).ok().flatten().is_some_and(|chat| chat.space_id.as_deref() == Some(space));
        for (i, step) in actions.iter().enumerate() {
            let at = |e: AgentToolError| step_error(i, e);
            let chat_id = text(step, "chatId").map_err(at)?;
            if !in_admin_space(&chat_id) {
                return Err(step_error(i, forbidden(format!("chat {chat_id} is not in this admin chat's Space"))));
            }
            if let Some(Value::String(parent)) = step.get("parentChatId")
                && !in_admin_space(parent)
            {
                return Err(step_error(i, forbidden(format!("parent chat {parent} is not in this admin chat's Space"))));
            }
            if step.get("op").and_then(Value::as_str) == Some("adopt_manager") {
                let project = text(step, "projectId").map_err(at)?;
                lines.push(format!("Make chat {} the Manager of {}", title(&chat_id), project));
                ops.push(Op::Adopt(mast_proto::AdoptManagerChatParams { project_item_id: project, chat_id, operation_id: op_for(i), target_device_id: None, role: None }));
            } else {
                let parent = match step.get("parentChatId") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(p)) => Some(p.clone()),
                    Some(_) => return Err(at(invalid("parentChatId must be a chat id or null"))),
                };
                let old = self.workspace.chat(&chat_id).ok().flatten().and_then(|chat| chat.parent_chat_id);
                lines.push(format!(
                    "Move chat {} from {} to {}",
                    title(&chat_id),
                    old.as_deref().map_or("no parent".to_owned(), &title),
                    parent.as_deref().map_or("no parent".to_owned(), &title),
                ));
                ops.push(Op::Reparent(mast_proto::ReparentChatParams { chat_id, parent_chat_id: parent, operation_id: op_for(i), target_device_id: None }));
            }
        }
        let who = if manager_root.is_some() { crate::admin::manager_attribution(&context.chat_title) } else { crate::admin::attribution(&context.chat_title) };
        let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(actions).unwrap_or_default()));
        let exec_key = format!("{caller}:{key}:{}", &hash[..16]);
        let admin = self.tokens.admin();
        let mut claimed: Option<String> = None;
        if manager_root.is_none() {
            // Admin: ownership changes anywhere need the user's approval.
            if ops.iter().any(|op| matches!(op, Op::Adopt(_))) {
                return Err(forbidden("an admin chat cannot adopt a Manager; the user does that from the project's Details tab"));
            }
            let preview_hash = format!("{:x}", Sha256::digest(lines.join("\n")));
            let dry_run = arguments.get("dryRun").and_then(Value::as_bool).unwrap_or(false);
            let Some(token) = non_empty(arguments.get("confirmToken").and_then(Value::as_str).map(str::to_owned)) else {
                if dry_run {
                    return Ok(json!({ "dryRun": true, "needsApproval": true, "count": ops.len(), "preview": lines }));
                }
                return self.open_bulk_approval(context, &exec_key, &preview_hash, ops.len(), &lines, true, None);
            };
            let (request_id, _, _) = admin.peek_approval(&token, caller, &exec_key, &preview_hash).map_err(forbidden)?;
            let snapshot = self.work_outline.snapshot(space);
            let approved = snapshot.user_action_requests.iter().find(|r| r.id == request_id).is_some_and(|r| {
                !r.is_open()
                    && r.resolution.as_ref().is_some_and(|res| res.by.kind == mast_proto::WorkOutlineActorKind::User && res.outcome.as_deref() == Some("approved"))
            });
            if !approved {
                return Err(forbidden(
                    "The user has not approved this ownership change yet: the Required Action \"Approve ownership change\" must be approved by the user themself (an agent's resolve does not count). Ask them, then retry with the same confirmToken.",
                ));
            }
            if dry_run {
                return Ok(json!({ "dryRun": true, "approved": true, "count": ops.len(), "preview": lines }));
            }
            admin.claim_approval(&token, caller, &exec_key, &preview_hash, None, &[]).map_err(forbidden)?;
            claimed = Some(token);
        }
        let mut results = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            let still_allowed = match manager_root {
                Some(root) => self.manager_scope_now(caller).as_deref() == Some(root),
                None => self.space_admin_still_live(context, caller, space),
            };
            if !still_allowed {
                return Err(forbidden(format!("admin or the manager role was revoked or handed off after {i} of {} steps", ops.len())));
            }
            let outcome = match op {
                Op::Reparent(p) => {
                    let actor = if manager_root.is_some() { Actor::Chat(caller) } else { Actor::ApprovedAdmin };
                    reparent_chat(&self.workspace, &self.work_outline, actor, p).map(|r| json!({ "chatId": r.chat_id, "parentChatId": r.parent_chat_id, "replayed": r.replayed })).map_err(|e| e.to_string())
                }
                Op::Adopt(p) => adopt_manager_chat(&self.workspace, &self.work_outline, Actor::Chat(caller), p).map(|r| json!({ "projectId": p.project_item_id, "chatId": p.chat_id, "replayed": r.replayed })).map_err(|e| e.to_string()),
            };
            let value = outcome.map_err(|e| invalid(format!("step {i} ({}) failed after {i} applied: {e}", lines[i])))?;
            admin.record_action(&context.grant.run_id, caller, &context.chat_title, space, "chat ownership", lines[i].clone(), None, &who);
            results.push(json!({ "summary": lines[i], "result": value }));
        }
        if let Some(token) = &claimed {
            admin.complete_approval(token);
        }
        Ok(json!({ "applied": results.len(), "results": results, "attribution": who }))
    }

    /// `work_outline_admin`.
    pub(super) fn admin(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        // An admin grant (the whole Space) outranks a manager's project.
        let (space, manager_root) = match (&context.admin_space, &context.manager_scope) {
            (Some(space), _) => (space.clone(), None),
            (None, Some(root)) => (context.grant.space_id.clone(), Some(root.clone())),
            (None, None) => {
                return Err(forbidden(
                    "This chat is not an admin chat (or its grant expired or was revoked) and \
                     does not hold a project manager role. Only the user can grant admin, from \
                     the chat's menu: \"Grant admin for this Space…\"",
                ));
            }
        };
        let who = || match manager_root {
            Some(_) => crate::admin::manager_attribution(&context.chat_title),
            None if context.space_manager_space.is_some() => crate::admin::space_manager_attribution(&context.chat_title),
            None => crate::admin::attribution(&context.chat_title),
        };
        let admin = self.tokens.admin();
        let snapshot = self.work_outline.snapshot(&space);

        // Read-only view of the whole Space.
        if arguments.get("read").is_some() {
            let depth = arguments
                .get("maxDepth")
                .and_then(Value::as_u64)
                .unwrap_or(3)
                .clamp(1, 8) as usize;
            fn walk(s: &WorkOutlineSnapshot, id: &str, depth: usize, count: &mut usize) -> Value {
                let Some(item) = s.item(id) else { return Value::Null };
                *count += 1;
                let children: Vec<Value> = if depth > 1 && *count < 400 {
                    item.child_ids.iter().map(|c| walk(s, c, depth - 1, count)).collect()
                } else {
                    Vec::new()
                };
                json!({
                    "id": item.id, "title": item.title, "status": item.status,
                    "archived": item.archived_at.is_some(), "isProject": item.is_project,
                    "childCount": item.child_ids.len(), "children": children,
                })
            }
            let mut count = 0usize;
            let roots: Vec<Value> = match &manager_root {
                Some(root) => vec![walk(&snapshot, root, depth, &mut count)],
                None => snapshot
                    .root_work_item_ids
                    .iter()
                    .map(|id| walk(&snapshot, id, depth, &mut count))
                    .collect(),
            };
            let in_scope = |item: &str| manager_root.as_deref().is_none_or(|root| snapshot.is_within(root, item));
            return Ok(json!({
                "spaceId": space,
                "roots": roots,
                "openRequests": snapshot.user_action_requests.iter().filter(|r| r.is_open() && !r.deduped && in_scope(&r.work_item_id))
                    .take(100).map(|r| json!({"id": r.id, "workItemId": r.work_item_id, "text": r.text, "chatId": r.chat_id}))
                    .collect::<Vec<_>>(),
                // Proposals are the user's to judge; a manager does not see them.
                "proposals": snapshot.instruction_proposals.iter().filter(|p| manager_root.is_none() && p.status == mast_proto::InstructionProposalStatus::Pending)
                    .take(100).map(|p| json!({"id": p.id, "text": p.text, "action": p.action}))
                    .collect::<Vec<_>>(),
            }));
        }

        let steps = arguments
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid(format!("steps (array) is required; each step is one of: {STEP_OPS}")))?;
        let actions = expand(steps, &snapshot)?;
        if actions.is_empty() {
            return Err(invalid("steps is empty"));
        }
        if actions.len() > MAX_STEPS {
            return Err(invalid(format!("at most {MAX_STEPS} steps per call (got {})", actions.len())));
        }
        if actions.iter().any(|step| step.get("op").and_then(Value::as_str) == Some("setProjectCoordination")) {
            if actions.len() != 1 {
                return Err(invalid("Submit setProjectCoordination as the only admin step"));
            }
            let step = &actions[0];
            let ctx = Ctx {
                snapshot: &snapshot,
                space_id: &space,
                refs: HashMap::new(),
                dry: false,
                who: who(),
            };
            let item = ctx.item(step, "workItemId")?;
            if manager_root.as_ref().is_some_and(|root| !snapshot.is_within(root, &item)) {
                return Err(forbidden("Project is outside this Manager's scope"));
            }
            let coordination = serde_json::from_value(step.get("coordination").cloned().unwrap_or_default())
                .map_err(|error| invalid(format!("Invalid coordination: {error}")))?;
            let operation_id = text(step, "operationId")?;
            mast_doc::registry::work_outline::check_operation_id(&operation_id)?;
            if arguments.get("dryRun").and_then(Value::as_bool) == Some(true) {
                return Ok(json!({"dryRun": true, "workItemId": item, "coordination": coordination}));
            }
            let guard = manager_root.as_ref().map(|root| crate::work_outline::ManagerGuard {
                chat_id: context.grant.chat_id.clone(),
                root: root.clone(),
                inside: vec![item.clone()],
                ..Default::default()
            });
            return self.change_project_coordination(
                &context.grant.chat_id,
                mast_proto::SetProjectCoordinationParams {
                    work_item_id: item,
                    coordination,
                    operation_id: agent_tools::operation_id(&context.grant.chat_id, &operation_id),
                },
                step.get("userMessageId").and_then(Value::as_str),
                Some(&space),
                guard.as_ref(),
            );
        }

        if actions.iter().any(is_chat_op) {
            if !actions.iter().all(is_chat_op) {
                return Err(invalid("reparent_chat and adopt_manager steps must be in their own call, apart from outline steps"));
            }
            return self.chat_ops(context, &space, manager_root.as_deref(), &actions, arguments);
        }
        let manager_targets: Vec<StepTargets> = match &manager_root {
            Some(root) => check_manager_scope(&snapshot, root, &actions)?,
            None => Vec::new(),
        };
        let key = non_empty(arguments.get("idempotencyKey").and_then(Value::as_str).map(str::to_owned))
            .ok_or_else(|| invalid("idempotencyKey is required for work_outline_admin"))?;
        let steps_hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&actions).unwrap_or_default()));
        let op_for = |i: usize| agent_tools::operation_id(&context.grant.chat_id, &format!("{key}#{i}"));

        // Preview: price every step in order against a scratch copy of the
        // registry, so what an earlier step sets up (a template, a new item)
        // is in the cost of the later ones, and nothing is written before the
        // whole batch is known to be within what may run.
        let exec_key = format!("{}:{key}:{}", context.grant.chat_id, &steps_hash[..16]);
        let sequence = self.preview_sequence(context, &space, &actions, &key, &who())?;
        let preview = sequence.lines;
        let dry_run = arguments.get("dryRun").and_then(Value::as_bool).unwrap_or(false);
        let grant = admin.live(&context.grant.chat_id);
        // A user's admin grant outranks the Space Manager role: its own
        // choice applies. Otherwise a Space Manager reads the user's choice
        // from the live role row on every call.
        let skip_bulk = match grant.as_ref() {
            Some(g) => g.skip_bulk_confirmation,
            None => context
                .space_manager_space
                .as_deref()
                .is_some_and(|space| self.workspace.space_manager_skips_bulk_confirmation(space)),
        };
        let weight: usize = sequence.weights.iter().sum();
        let mut claimed_token: Option<String> = None;
        // A manager batch keeps a durable record: its remaining allowance and the
        // per-step plan the user approved. One that already committed steps but
        // has lost its record cannot prove what it spent, so it is not started
        // over (the admission below enforces this atomically too).
        // A Space Manager's batch keeps the same record: the bulk threshold is
        // its only guard, so retries and restarts must not reset it. When
        // the user lets it skip the confirmation there is no threshold to
        // keep; the writer still re-checks the live role on every step.
        let space_manager = manager_root.is_none() && context.space_manager_space.as_deref() == Some(space.as_str());
        let budgeted = manager_root.is_some() || (space_manager && !skip_bulk);
        let stored = budgeted.then(|| admin.batch_state(&exec_key)).flatten();
        let resumed = sequence.committed > 0 && sequence.committed < actions.len();
        if budgeted && stored.is_none() && resumed {
            return Err(forbidden(
                "this batch already committed some steps but its budget record is gone, so what it \
                 spent cannot be proven: start it again under a new idempotencyKey",
            ));
        }
        // What may still run without asking: the batch's remaining allowance
        // (the default threshold for a new batch), and only the plan the user
        // approved. If the unfinished steps no longer match that plan the user
        // is asked again, whatever they cost.
        let allowance = stored.as_ref().map_or(ADMIN_BULK_THRESHOLD, |(remaining, _)| *remaining);
        let plan_drift = stored.as_ref().is_some_and(|(_, plan)| {
            sequence
                .digests
                .iter()
                .zip(plan.iter())
                .any(|(now, approved)| !now.is_empty() && !approved.is_empty() && now != approved)
        });
        let bulk = (weight > allowance || plan_drift) && !skip_bulk;
        let shown: Vec<&String> = preview.iter().take(PREVIEW_LINES).collect();

        let confirm = non_empty(arguments.get("confirmToken").and_then(Value::as_str).map(str::to_owned));
        if dry_run && confirm.is_none() && !bulk {
            return Ok(json!({ "dryRun": true, "count": actions.len(), "preview": shown, "bulk": false }));
        }
        if bulk {
            match confirm {
                None => return self.open_bulk_approval(context, &exec_key, &sequence.hash, weight, &preview, false, first_target_item(&actions).as_deref()),
                Some(token) => {
                    // Checks only: nothing is claimed until the user has approved
                    // and the batch is about to run (not for a dry run).
                    let (request_id, _, _) = admin
                        .peek_approval(&token, &context.grant.chat_id, &exec_key, &sequence.hash)
                        .map_err(forbidden)?;
                    let approved = snapshot.user_action_requests.iter().find(|r| r.id == request_id).is_some_and(|r| {
                        !r.is_open()
                            && r.resolution
                                .as_ref()
                                .is_some_and(|res| res.by.kind == mast_proto::WorkOutlineActorKind::User && res.outcome.as_deref() == Some("approved"))
                    });
                    if !approved {
                        return Err(forbidden(
                            "The user has not approved this bulk change yet: the Required Action \
                             \"Approve bulk change\" must be approved by the user themself (an \
                             agent's resolve does not count). Ask them, then retry with the same \
                             confirmToken.",
                        ));
                    }
                    if dry_run {
                        return Ok(json!({ "dryRun": true, "approved": true, "count": actions.len(), "preview": shown }));
                    }
                    claimed_token = Some(token);
                }
            }
        }

        // Apply, re-checking the grant before every step so a revoke stops
        // the sweep at once.
        let turn_id = context.grant.run_id.clone();
        let mut refs: HashMap<String, String> = HashMap::new();
        let mut results = Vec::new();
        // Admit the batch: one durable record shared by its steps, its retries
        // and restarts, created here with the plan that was previewed.
        let budget = if budgeted {
            Some(
                admin
                    .admit_batch(&exec_key, ADMIN_BULK_THRESHOLD, &sequence.digests, resumed)
                    .map_err(forbidden)?,
            )
        } else {
            None
        };
        // Claim the approval and install what it allows and the plan it
        // approved (what is left to do, on top of what is already spent) as
        // one step.
        if let Some(token) = &claimed_token {
            admin
                .claim_approval(token, &context.grant.chat_id, &exec_key, &sequence.hash, budget.as_deref(), &sequence.digests)
                .map_err(forbidden)?;
        }
        // Steps are validated against the approved plan, which is retained
        // across partial runs and restarts, not against a fresh preview.
        let approved_plan: Vec<String> = budget.as_ref().map(|b| b.plan()).unwrap_or_default();
        for (i, step) in actions.iter().enumerate() {
            let still_allowed = match &manager_root {
                Some(root) => self.manager_scope_now(&context.grant.chat_id).as_ref() == Some(root),
                None => self.space_admin_still_live(context, &context.grant.chat_id, &space),
            };
            if !still_allowed {
                return Err(forbidden(format!(
                    "admin or the manager role was revoked, expired or handed off after {i} of {} steps; those are in the audit log",
                    actions.len()
                )));
            }
            let ctx = Ctx { snapshot: &snapshot, space_id: &space, refs: refs.clone(), dry: false, who: who() };
            let built = build(&ctx, step, &op_for(i)).map_err(|e| step_error(i, e))?;
            let guard = manager_root.as_ref().map(|root| {
                let resolve = |raw: &String| match raw.strip_prefix('$') {
                    Some(name) => refs.get(name).cloned(),
                    None => Some(raw.clone()),
                };
                let (mut inside, mut strict) = (Vec::new(), Vec::new());
                for (raw, must_be_strict) in &manager_targets[i].items {
                    if let Some(id) = resolve(raw) {
                        if *must_be_strict { strict.push(id) } else { inside.push(id) }
                    }
                }
                let op = step.get("op").and_then(Value::as_str).unwrap_or_default();
                // Every step is charged: its first target is what it acts on
                // (the parent, for a create).
                let effects = vec![(
                    op.to_owned(),
                    manager_targets[i].items.first().and_then(|(raw, _)| resolve(raw)).unwrap_or_default(),
                    approved_plan.get(i).cloned().unwrap_or_default(),
                )];
                crate::work_outline::ManagerGuard {
                    chat_id: context.grant.chat_id.clone(),
                    root: root.clone(),
                    inside,
                    strict,
                    chats: manager_targets[i].chats.clone(),
                    effects,
                    budget: budget.clone(),
                    ..Default::default()
                }
            }).or_else(|| space_manager.then(|| {
                // The whole Space is in reach: the writer re-checks the live
                // role, the step's plan and the batch budget.
                let (op, item) = step_target(&snapshot, &with_refs(step, &refs));
                crate::work_outline::ManagerGuard {
                    chat_id: context.grant.chat_id.clone(),
                    effects: vec![(op, item.unwrap_or_default(), approved_plan.get(i).cloned().unwrap_or_default())],
                    budget: budget.clone(),
                    space_manager: true,
                    ..Default::default()
                }
            }));
            let actor = self.work_outline.agent_actor(&context.grant.chat_id, None);
            let (reply, committed) = self.work_outline.mutate_guarded_with_receipt(
                &built.mutation, &actor, Some(&space), guard.as_ref()
            ).map_err(|e| {
                invalid(format!(
                    "step {i} ({}) failed after {i} applied: {}",
                    built.summary,
                    e.to_wire_message()
                ))
            })?;
            if committed {
                context.admin_committed.set(true);
                if self.tokens.manager_status().test_hook("admin_after_commit", &context.grant.chat_id) {
                    return Err(invalid("injected interruption after committed admin step"));
                }
            }
            if let (Some(name), Some(id)) = (built.creates_ref.clone(), reply.work_item_id.clone()) {
                refs.insert(name, id);
            }
            admin.record_action(
                &turn_id,
                &context.grant.chat_id,
                &context.chat_title,
                &space,
                built.kind,
                built.summary.clone(),
                built.inverse,
                &who(),
            );
            results.push(json!({ "summary": built.summary, "workItemId": reply.work_item_id }));
        }
        if let Some(budget) = &budget {
            budget.finish();
        }
        if let Some(token) = &claimed_token {
            admin.complete_approval(token);
        }
        Ok(json!({
            "applied": results.len(),
            "results": results,
            "turnId": turn_id,
            "attribution": who(),
            "note": "Recorded in the outline's Recent Changes; the user can undo this whole turn.",
        }))
    }

    /// Whether a Space-wide caller (an admin grant, or a live Space Manager
    /// role, which inherits every admin power in its Space) still holds it,
    /// re-read before every step.
    fn space_admin_still_live(&self, context: &CallContext, chat: &str, space: &str) -> bool {
        self.tokens.admin().live(chat).is_some_and(|g| g.space_id == space)
            || (context.space_manager_space.as_deref() == Some(space)
                && self.workspace.space_manager_space_of_chat(chat).as_deref() == Some(space))
    }

    #[allow(clippy::too_many_arguments)]
    fn open_bulk_approval(
        &self,
        context: &CallContext,
        exec_key: &str,
        preview_hash: &str,
        count: usize,
        preview: &[String],
        ownership: bool,
        first_target: Option<&str>,
    ) -> Result<Value, AgentToolError> {
        // A manager's approval belongs to the project it manages, wherever
        // the manager chat itself is filed.
        let manager_item = context.manager_scope.clone().filter(|_| context.admin_space.is_none());
        // A Space Manager has no item of its own: its approval is filed on
        // the project of the batch's first target (or that item itself).
        let space_manager_item = context
            .space_manager_space
            .as_deref()
            .filter(|_| manager_item.is_none() && context.current_item_id().is_none())
            .and_then(|space| {
                let target = first_target?;
                Some(self.workspace.item_ancestry(space, target).1.unwrap_or_else(|| target.to_owned()))
            });
        let item = match manager_item.clone().or(space_manager_item) {
            Some(root) => root,
            // Every target is a `$ref` (or none is named): there is no
            // existing item to file the approval on.
            None if context.space_manager_space.is_some() && context.current_item_id().is_none() => {
                return Err(invalid(
                    "this bulk change names no existing work item to file its approval on: name an \
                     existing parent (for example create the new items under an existing item), or \
                     split it into batches of at most 10 changes",
                ));
            }
            None => context.require_item("requesting approval for a bulk change")?,
        };
        let mut detail = preview
            .iter()
            .take(PREVIEW_LINES)
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        if preview.len() > PREVIEW_LINES {
            detail.push_str(&format!("\n… and {} more", preview.len() - PREVIEW_LINES));
        }
        // One decision per holder: a successor after a hand-off asks again
        // rather than sharing its predecessor's pending request.
        let holder = if manager_item.is_some() {
            format!("-{}", context.grant.chat_id.chars().take(12).collect::<String>())
        } else {
            String::new()
        };
        // The request's identity is this execution and the resolved preview it
        // shows (targets and counts): a preview that changed is its own
        // request, and a distinct execution of the same steps never reuses
        // an approval given to another.
        let ident = format!("{:x}", Sha256::digest(format!("{exec_key}|{preview_hash}")));
        let dedupe = format!("{ADMIN_BULK_DEDUPE_PREFIX}{}{holder}", &ident[..16]);
        let op = agent_tools::operation_id(&context.grant.chat_id, &format!("bulk-approval:{}", &ident[..24]));
        let request_text = format!(
            "{} {}",
            if ownership {
                let space_name = context
                    .admin_space
                    .as_deref()
                    .and_then(|id| self.workspace.space(id).ok().flatten())
                    .map(|space| {
                        let name = space.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| space.path.rsplit('/').find(|part| !part.is_empty()).unwrap_or(&space.path).to_owned());
                        format!(" in Space \"{name}\"")
                    })
                    .unwrap_or_default();
                format!("Approve ownership change: {count} chat parent change{}{space_name}", if count == 1 { "" } else { "s" })
            } else {
                format!("Approve bulk change: {count} outline changes")
            },
            if context.space_manager_space.is_some() {
                crate::admin::space_manager_attribution(&context.chat_title)
            } else if context.admin_space.is_some() {
                crate::admin::attribution(&context.chat_title)
            } else {
                crate::admin::manager_attribution(&context.chat_title)
            }
        );
        let request = WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
            options: Vec::new(),
            links: Vec::new(),
            facts: Vec::new(),
            kind: Some(mast_proto::work_outline_user_actions::UserActionKind::Approve),
            priority: None,
                work_item_id: item.clone(),
                origin: UserActionRequestOrigin {
                    kind: Default::default(),
                    chat_id: context.grant.chat_id.clone(),
                    message_id: None,
                    tool_call_id: None,
                },
                text: request_text,
                info: Some(detail),
                dedupe_key: Some(dedupe),
                operation_id: op,
            });
        // The project item may sit above the manager chat's own item, so the
        // request is written under the same holder and target re-check.
        // A Space Manager has no item of its own: its request is raised on
        // the target's item under the same live-role re-check.
        let space_manager_guard = (manager_item.is_none() && context.space_manager_space.is_some())
            .then(|| crate::work_outline::ManagerGuard {
                chat_id: context.grant.chat_id.clone(), request_item: Some(item.clone()), space_manager: true, ..Default::default()
            });
        let guard = manager_item.as_ref().map(|root| crate::work_outline::ManagerGuard {
            chat_id: context.grant.chat_id.clone(), root: root.clone(),
            inside: vec![root.clone()], request_item: Some(root.clone()), ..Default::default()
        }).or(space_manager_guard);
        let actor = self.work_outline.agent_actor(&context.grant.chat_id, None);
        let admin_space = if manager_item.is_some() { Some(context.grant.space_id.as_str()) } else { context.admin_space.as_deref() };
        let (reply, committed) = self.work_outline.mutate_guarded_with_receipt(&request, &actor, admin_space, guard.as_ref())?;
        if committed { context.admin_committed.set(true); }
        let request_id = reply
            .user_action_request_id
            .ok_or_else(|| invalid("the approval request was not created"))?;
        let token = self.tokens.admin().open_approval(&context.grant.chat_id, exec_key, preview_hash, &request_id, count);
        Ok(json!({
            "needsApproval": true,
            "count": count,
            "preview": preview.iter().take(PREVIEW_LINES).collect::<Vec<_>>(),
            "confirmToken": token,
            "requestId": request_id,
            "note": "Nothing was changed. A Required Action \"Approve bulk change\" now waits on \
                     the user. Tell them in chat, then wait. When they approve it themself, call \
                     work_outline_admin again with the SAME steps and this confirmToken (valid \
                     30 minutes, one use).",
        }))
    }

    /// `AdminUndoTurn`: apply the stored inverses of one admin turn, newest
    /// first, as the local user. Steps whose target changed are skipped.
    pub fn admin_undo_turn(&self, turn_id: &str) -> Result<mast_proto::AdminUndoTurnReply, AgentToolError> {
        let steps = self
            .tokens
            .admin()
            .take_turn_for_undo(turn_id)
            .ok_or_else(|| invalid("unknown or already undone admin turn"))?;
        let mut reply = mast_proto::AdminUndoTurnReply::default();
        for (summary, inverse) in steps {
            match inverse {
                None => reply.skipped.push(format!("{summary} (cannot be undone)")),
                Some(m) => match self.work_outline.mutate(&m) {
                    Ok(_) => reply.undone += 1,
                    Err(e) => reply.skipped.push(format!("{summary} ({})", e.to_wire_message())),
                },
            }
        }
        Ok(reply)
    }
}

/// What a batch looks like when priced in order.
struct Sequence {
    lines: Vec<String>,
    /// Items each step affects at the point it runs (0 = already committed).
    weights: Vec<usize>,
    /// `step_plan_digest` of each step at the point it runs ("" = committed).
    digests: Vec<String>,
    /// Steps an earlier attempt already committed.
    committed: usize,
    /// Digest of the resolved steps and weights: what the user is shown.
    hash: String,
}

/// The first existing item a batch names, for filing its approval.
fn first_target_item(actions: &[Map<String, Value>]) -> Option<String> {
    actions.iter().find_map(|step| {
        ["itemId", "workItemId", "parentId", "destinationId"]
            .iter()
            .find_map(|key| step.get(*key).and_then(Value::as_str))
            .or_else(|| step.get("itemIds").and_then(Value::as_array).and_then(|ids| ids.first()).and_then(Value::as_str))
            .filter(|id| !id.is_empty() && !id.starts_with('$'))
            .map(str::to_owned)
    })
}

/// `step` with every `$ref` that an earlier step created replaced by its id.
fn with_refs(step: &Map<String, Value>, refs: &HashMap<String, String>) -> Map<String, Value> {
    step.iter()
        .map(|(key, value)| {
            let resolved = value
                .as_str()
                .and_then(|text| text.strip_prefix('$'))
                .and_then(|name| refs.get(name))
                .map_or_else(|| value.clone(), |id| json!(id));
            (key.clone(), resolved)
        })
        .collect()
}

impl AgentToolsService {
    /// Price `actions` in order on a scratch copy of the registry: each step
    /// is built and counted against the state the earlier ones leave, then
    /// applied to the copy. A step an earlier attempt already committed costs
    /// nothing and only supplies its `$ref`. Nothing is written.
    fn preview_sequence(
        &self,
        context: &CallContext,
        space: &str,
        actions: &[Map<String, Value>],
        key: &str,
        who: &str,
    ) -> Result<Sequence, AgentToolError> {
        let actor = self.work_outline.agent_actor(&context.grant.chat_id, None);
        let synced = self.workspace.registry_synced();
        let now = chrono::Utc::now().timestamp_millis();
        let op_for = |i: usize| agent_tools::operation_id(&context.grant.chat_id, &format!("{key}#{i}"));
        self.workspace
            .stage(|doc| -> Result<Sequence, AgentToolError> {
                let mut refs: HashMap<String, String> = HashMap::new();
                let (mut lines, mut weights, mut digests, mut canon) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                let mut committed = 0usize;
                for (i, step) in actions.iter().enumerate() {
                    let snapshot = doc.work_outline_snapshot(space, synced);
                    let ctx = Ctx { snapshot: &snapshot, space_id: space, refs: refs.clone(), dry: false, who: who.to_owned() };
                    let built = build(&ctx, step, &op_for(i)).map_err(|e| step_error(i, e))?;
                    lines.push(built.summary.clone());
                    if let Some(reply) = self.work_outline.committed_reply(&built.mutation) {
                        if let (Some(name), Some(id)) = (built.creates_ref.clone(), reply.work_item_id) {
                            refs.insert(name, id);
                        }
                        weights.push(0);
                        digests.push(String::new());
                        committed += 1;
                        continue;
                    }
                    let resolved = with_refs(step, &refs);
                    let weight = step_weight(&snapshot, &resolved);
                    let digest = match step_target(&snapshot, &resolved) {
                        (op, Some(id)) => crate::work_outline::step_plan_digest(&snapshot, &op, &id),
                        _ => String::new(),
                    };
                    let reply = doc
                        .with_admin_scope(Some(space), |doc| doc.apply_work_outline_mutation(&built.mutation, &actor, now))
                        .map_err(|e| step_error(i, invalid(e.to_wire_message())))?;
                    if let (Some(name), Some(id)) = (built.creates_ref.clone(), reply.work_item_id.clone()) {
                        refs.insert(name, id);
                    }
                    weights.push(weight);
                    // The plan the user is shown: what is displayed, what runs and
                    // which items it touches.
                    canon.push(json!({
                        "step": i, "mutation": built.mutation, "weight": weight,
                        "summary": built.summary, "affects": digest,
                    }));
                    digests.push(digest);
                }
                let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&canon).unwrap_or_default()));
                Ok(Sequence { lines, weights, digests, committed, hash })
            })
            .map_err(invalid)?
    }
}

/// Items one manager step names: resolved ids (or `$ref` names, resolved once
/// the creating step has run) and whether each must be strictly below the
/// project item.
#[derive(Default)]
struct StepTargets {
    items: Vec<(String, bool)>,
    /// Chats the step reassigns (each must be in the project at write time).
    chats: Vec<String>,
}

/// A project manager's steps may only name items inside its project. The
/// project item itself is a container: a step may create or move things under
/// it, but may not edit, move, archive or re-flag it. Every id a step names is
/// checked against the outline as it is now, and returned so the registry
/// writer can re-check it under its own lock; `$ref` items are inside because
/// the create that made them was checked.
fn check_manager_scope(snap: &WorkOutlineSnapshot, root: &str, actions: &[Map<String, Value>]) -> Result<Vec<StepTargets>, AgentToolError> {
    let mut created: HashSet<String> = HashSet::new();
    let mut all: Vec<StepTargets> = Vec::with_capacity(actions.len());
    let outside = |what: &str| forbidden(format!("{what} is outside your project; a project manager can only change items and chats inside its own project"));
    for (i, step) in actions.iter().enumerate() {
        let targets: std::cell::RefCell<StepTargets> = std::cell::RefCell::new(StepTargets::default());
        let at = |e: AgentToolError| step_error(i, e);
        let inside = |raw: Option<&str>, strict: bool, what: &str| -> Result<(), AgentToolError> {
            let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
                return Err(at(invalid(format!("{what} is required"))));
            };
            if let Some(name) = raw.strip_prefix('$') {
                return if created.contains(name) {
                    targets.borrow_mut().items.push((raw.to_owned(), strict));
                    Ok(())
                } else {
                    Err(at(invalid(format!("unknown ref ${name}"))))
                };
            }
            let id = resolve_id(raw, snap.items.iter().map(|item| item.id.as_str()), "work item").map_err(at)?;
            if snap.item(&id).is_none() || !snap.is_within(root, &id) {
                Err(at(outside(&format!("item {id}"))))
            } else if strict && id == root {
                Err(at(forbidden("the project item itself is the user's: a manager can add under it but not edit, move, archive or re-flag it")))
            } else {
                targets.borrow_mut().items.push((id, strict));
                Ok(())
            }
        };
        let get = |key: &str| step.get(key).and_then(Value::as_str);
        match get("op").unwrap_or_default() {
            "create" => {
                inside(get("parentId"), false, "parentId")?;
                if let Some(name) = get("ref") {
                    created.insert(name.to_owned());
                }
            }
            "rename" | "describe" | "status" | "template_set" | "template_apply" => inside(get("itemId"), true, "itemId")?,
            "move" => {
                inside(get("itemId"), true, "itemId")?;
                inside(get("parentId"), false, "parentId")?;
                if let Some(position) = step.get("position").and_then(Value::as_object) {
                    for key in ["before", "after"] {
                        if let Some(sibling) = position.get(key) {
                            inside(sibling.as_str(), true, key)?;
                        }
                    }
                }
            }
            "archive" | "restore" | "project" | "convert_to_project" | "destination" => {
                inside(get("itemId"), true, "itemId")?;
                if let Some(dest) = get("destinationId") {
                    inside(Some(dest), false, "destinationId")?;
                }
            }
            "assign_chat" => {
                inside(get("itemId"), false, "itemId")?;
                let chat = get("chatId").unwrap_or_default().trim();
                let assigned = snap
                    .assignments
                    .iter()
                    .find(|a| a.chat_id == chat)
                    .and_then(|a| a.work_item_id.as_deref())
                    .filter(|item| snap.is_within(root, item));
                if assigned.is_none() {
                    return Err(at(outside(&format!("chat {chat}"))));
                }
                targets.borrow_mut().chats.push(chat.to_owned());
            }
            "instruction_add" => inside(get("itemId"), true, "itemId")?,
            "instruction_edit" | "instruction_remove" => {
                let id = resolve_id(get("instructionId").unwrap_or_default(), snap.instructions.iter().map(|i| i.id.as_str()), "instruction").map_err(at)?;
                let item = snap.instructions.iter().find(|i| i.id == id).and_then(|i| i.work_item_id.as_deref());
                inside(item, true, "the instruction's item")?;
            }
            "resolve_request" => {
                let id = resolve_id(get("requestId").unwrap_or_default(), snap.user_action_requests.iter().map(|r| r.id.as_str()), "request").map_err(at)?;
                let item = snap.user_action_requests.iter().find(|r| r.id == id).map(|r| r.work_item_id.as_str());
                inside(item, false, "the request's item")?;
            }
            other => {
                return Err(at(forbidden(format!(
                    "step {other:?} is not available to a project manager (instruction proposals are the user's to judge)"
                ))));
            }
        }
        all.push(targets.take());
    }
    Ok(all)
}

/// The op a step runs and the item it acts on (a create acts on its parent),
/// resolved the way execution resolves ids (a unique prefix counts).
fn step_target(snapshot: &WorkOutlineSnapshot, action: &Map<String, Value>) -> (String, Option<String>) {
    let op = action.get("op").and_then(Value::as_str).unwrap_or_default().to_owned();
    let key = if op == "create" { "parentId" } else { "itemId" };
    let id = action.get(key).and_then(Value::as_str).map(|raw| {
        resolve_id(raw, snapshot.items.iter().map(|item| item.id.as_str()), "work item")
            .unwrap_or_else(|_| raw.trim().to_owned())
    });
    (op, id)
}

/// Items one step really changes, for the bulk threshold and the manager's
/// write-time budget (see `crate::work_outline::step_effects`).
fn step_weight(snapshot: &WorkOutlineSnapshot, action: &Map<String, Value>) -> usize {
    match step_target(snapshot, action) {
        (op, Some(id)) => crate::work_outline::step_effects(snapshot, &op, &id),
        _ => 1,
    }
}

fn step_error(i: usize, e: AgentToolError) -> AgentToolError {
    invalid(format!("step {i}: {}", e.to_wire_message()))
}

// Silence the aliased import used only to keep the grouped `use` tidy.
#[allow(unused)]
const _: () = {
    let _ = tools::ADMIN;
};
