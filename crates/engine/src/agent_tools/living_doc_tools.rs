//! `living_doc_register`: a Manager, a Lead of the project or an admin chat
//! registers, updates or unregisters a project's Living Doc row and links it
//! to the pinned plan's `REQ` ids. The ledger lives on the Space's owning
//! device; any other device answers an error naming that device. The core is
//! `living_docs::register`, shared with the `RegisterLivingDoc` RPC.

use mast_proto::AgentRoleProfile;
use mast_proto::project_document_inventory::RegisterLivingDocParams;
use serde::Deserialize;
use serde_json::Value;

use super::{AgentToolError, AgentToolErrorCode, AgentToolsService, CallContext, non_empty, parse_args};
use crate::living_docs::{env::LedgerEnv, register};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    op: Option<String>,
    doc: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    linked_req_ids: Option<Vec<String>>,
    #[serde(default)]
    watch_globs: Vec<String>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

fn refuse(code: AgentToolErrorCode, message: impl Into<String>) -> AgentToolError {
    AgentToolError::refused(code, message.into())
}

impl AgentToolsService {
    pub(super) fn living_doc_register(&self, context: &CallContext<'_>, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: Args = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        let space = context.grant.space_id.clone();
        let snapshot = self.work_outline.snapshot(&space);
        let named = non_empty(args.project_id).map(|id| self.resolve_work_item_id(context, &id)).transpose()?;
        let current_root = context
            .current_item_id()
            .and_then(|item| snapshot.project_root(&item).map(|root| root.id.clone()));
        let project = named
            .or_else(|| context.manager_scope.clone())
            .or(current_root.clone())
            .ok_or_else(|| refuse(AgentToolErrorCode::Invalid, "name the projectId"))?;
        if !snapshot.item(&project).is_some_and(|item| item.is_project && item.archived_at.is_none()) {
            return Err(refuse(AgentToolErrorCode::Invalid, "that item is not a live project"));
        }
        let admin = context.admin_space.as_deref() == Some(space.as_str());
        let manager = context.manager_scope.as_deref() == Some(project.as_str());
        let lead = self.catalog_role(context) == Some(AgentRoleProfile::Lead) && current_root.as_deref() == Some(project.as_str());
        if !(admin || manager || lead) {
            return Err(refuse(
                AgentToolErrorCode::Forbidden,
                "only the project's Manager, a Lead of the project or an admin chat can register Living Docs",
            ));
        }
        let exempting = args.op.as_deref().map(str::trim) == Some("exempt");
        if exempting && !(admin || manager) {
            return Err(refuse(
                AgentToolErrorCode::Forbidden,
                "only the project's Manager or an admin chat can exempt a land from doc debt",
            ));
        }
        crate::living_docs::env::require_hosting(&self.workspace, &space)
            .map_err(|message| refuse(AgentToolErrorCode::Unsupported, message))?;
        let store = self
            .tokens
            .pending_handoffs
            .living_docs()
            .ok_or_else(|| refuse(AgentToolErrorCode::Unsupported, "the living-docs ledger is unavailable on this engine"))?;
        if exempting {
            let reason = non_empty(args.reason).ok_or_else(|| refuse(AgentToolErrorCode::Invalid, "an exemption needs a reason"))?;
            let commit = non_empty(args.commit).ok_or_else(|| refuse(AgentToolErrorCode::Invalid, "name the commit that lands (commit)"))?;
            let doc_id = register::normalize_doc_id(&args.doc).map_err(|message| refuse(AgentToolErrorCode::Invalid, message))?;
            let applies = store
                .record_exempt(&project, &doc_id, &commit, &reason)
                .map_err(|message| refuse(AgentToolErrorCode::Invalid, message))?;
            // A land whose doc-debt apply failed is released without applying (D-3).
            let released = store.release_failed_apply(&project, &commit);
            return Ok(serde_json::json!({ "docId": doc_id, "commit": commit, "exempt": true, "applies": applies, "releasedLand": released }));
        }
        let artifacts = super::lock(&self.artifacts)
            .clone()
            .ok_or_else(|| refuse(AgentToolErrorCode::Unsupported, "planning artifacts are not available on this engine"))?;
        let env = LedgerEnv { workspace: &self.workspace, artifacts: &artifacts, snapshot: &snapshot, space_id: &space };
        let params = RegisterLivingDocParams {
            space_id: space.clone(),
            project_id: project,
            op: args.op.unwrap_or_default(),
            doc_id: args.doc,
            owner_scope_item_id: match non_empty(args.owner) {
                Some(owner) => self.resolve_work_item_id(context, &owner)?,
                None => String::new(),
            },
            linked_req_ids: args.linked_req_ids,
            watch_globs: args.watch_globs,
            operation_id,
        };
        let reply = register::apply(&store, &env, &params)
            .map_err(|message| refuse(AgentToolErrorCode::Invalid, message))?;
        serde_json::to_value(reply).map_err(|e| AgentToolError::invalid(e.to_string()))
    }

    /// The item's ancestors up to and including its project root, nearest
    /// first (the item itself excluded). Empty outside a project.
    pub(super) fn project_ancestors(&self, space_id: &str, item: Option<&str>) -> Vec<String> {
        let snapshot = self.work_outline.snapshot(space_id);
        let Some(root) = item.and_then(|id| snapshot.project_root(id)).map(|root| root.id.clone()) else {
            return Vec::new();
        };
        if item == Some(root.as_str()) {
            return Vec::new();
        }
        let mut chain = Vec::new();
        let mut cursor = item.and_then(|id| snapshot.item(id)).and_then(|i| i.parent_work_item_id.clone());
        while let Some(id) = cursor {
            if chain.len() > snapshot.items.len() {
                break;
            }
            let at_root = id == root;
            cursor = if at_root { None } else { snapshot.item(&id).and_then(|i| i.parent_work_item_id.clone()) };
            chain.push(id);
        }
        chain
    }

    /// The caller scoped to the decision sheet's own item when that item is
    /// an ancestor or a descendant of the caller's (a Manager or Lead
    /// reading a child's sheet, a Worker reading its project's). Otherwise
    /// the caller unchanged, so the usual scope check refuses it.
    pub(super) fn decision_sheet_reader(&self, service: &crate::artifacts::ArtifactsService, caller: &crate::artifacts::AgentCaller, arguments: &serde_json::Value) -> crate::artifacts::AgentCaller {
        let Some(mine) = caller.work_item_id.as_deref() else { return caller.clone() };
        let Some(sheet_item) = arguments.get("artifactId").and_then(serde_json::Value::as_str)
            .and_then(|id| service.workspace().artifact(id))
            .filter(|artifact| artifact.space_id == caller.space_id)
            .and_then(|artifact| artifact.work_item_id) else { return caller.clone() };
        if sheet_item == mine {
            return caller.clone();
        }
        let snapshot = self.work_outline.snapshot(&caller.space_id);
        let above = |from: &str, target: &str| {
            let mut cursor = snapshot.item(from).and_then(|item| item.parent_work_item_id.clone());
            let mut steps = 0;
            while let Some(id) = cursor {
                if id == target { return true; }
                steps += 1;
                if steps > snapshot.items.len() { return false; }
                cursor = snapshot.item(&id).and_then(|item| item.parent_work_item_id.clone());
            }
            false
        };
        if above(&sheet_item, mine) || above(mine, &sheet_item) {
            crate::artifacts::AgentCaller { work_item_id: Some(sheet_item), ..caller.clone() }
        } else {
            caller.clone()
        }
    }

    /// The Living Doc ledger rows of the caller's project, for `artifact_get_plan`.
    /// A Lead, Manager or admin sees every row of the project; any other role
    /// only the rows owned by its own item or an ancestor. `None` outside a
    /// project or when this engine hosts no ledger. Read only: registering
    /// stays with `living_doc_register`.
    pub(super) fn readable_living_docs(
        &self,
        space_id: &str,
        role: Option<AgentRoleProfile>,
        item: Option<&str>,
        ancestors: &[String],
    ) -> Option<Value> {
        let snapshot = self.work_outline.snapshot(space_id);
        let project = snapshot.project_root(item?)?.id.clone();
        let store = self.tokens.pending_handoffs.living_docs()?;
        let full = matches!(role, Some(AgentRoleProfile::Lead | AgentRoleProfile::Manager | AgentRoleProfile::Admin | AgentRoleProfile::SpaceManager));
        let rows: Vec<_> = store
            .ledger(&project)
            .rows
            .into_iter()
            .filter(|row| {
                full || row.owner_scope_item_id == item.unwrap_or_default() || ancestors.contains(&row.owner_scope_item_id)
            })
            .collect();
        Some(serde_json::json!({ "projectId": project, "rows": rows }))
    }
}
