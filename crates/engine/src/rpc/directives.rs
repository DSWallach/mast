//! The directive ledger RPCs (capabilities `directive-ledger-v1` and
//! `directive-retire-v1`). Writes are the local user's `WorkOutlineMutate`
//! ops (so only the user reviews or dismisses); reads answer from the local
//! registry replica. Boxed so `handle`'s future stays small (the STACK RULE
//! on `EngineRpc::handle`): every arm lives behind this plain fn.
//!
//! Authorization is by transport: these methods exist only on the control RPC
//! surface; an agent token reaches the agent-tool path, which exposes none of
//! them. `ImportDirectives` only authorizes and starts the scanner, which
//! writes as the system actor, so imported rows stay `proposed`.

use super::*;
use mast_proto::directives::{
    CompareDirectiveSetsParams, DismissDirectiveCopyParams, DismissOwedUpdateParams,
    GetDirectiveSetParams, ImportDirectivesParams, ListDirectivesParams, ProposeDirectiveParams,
    ListDirectivesReply, RecordDirectiveCopyParams, ReviewDirectivesParams, ReviewDirectivesReply,
    ReviewedDirectiveState, text_hash,
};

fn failed(error: mast_proto::WorkOutlineError) -> RpcError {
    RpcError::Failed(error.to_wire_message())
}

/// The reply of `DismissOwedUpdate`.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DismissOwedUpdateReply {
    removed: bool,
}

/// `listDirectives`: the ledger rows, orphan marks and conflict pairs.
fn list_directives(
    workspace: &crate::WorkspaceHost,
    service: &crate::work_outline::WorkOutlineService,
    p: &ListDirectivesParams,
    now: i64,
) -> Result<ListDirectivesReply, mast_proto::WorkOutlineError> {
    let mut reply = crate::directives::ledger::list(workspace, p, now)?;
    crate::directives::ledger::mark_orphaned_copies(workspace, &mut reply.directives);
    let instructions = service.snapshot(&p.space_id).instructions;
    reply.conflict_pairs = crate::directives::import::conflict_pairs(&reply.directives, &instructions);
    Ok(reply)
}

/// The reviewed project's list and current set after the review (D-118 F3);
/// `None` when either read fails (the UI then reloads).
fn reviewed_state(
    workspace: &crate::WorkspaceHost,
    service: &crate::work_outline::WorkOutlineService,
    p: &ReviewDirectivesParams,
    now: i64,
) -> Option<ReviewedDirectiveState> {
    let list = ListDirectivesParams {
        space_id: p.space_id.clone(),
        work_item_id: p.project_item_id.clone(),
        status: Some("all".to_owned()),
        topic: None,
    };
    let set = GetDirectiveSetParams {
        space_id: p.space_id.clone(),
        project_item_id: p.project_item_id.clone(),
        revision_id: None,
    };
    Some(ReviewedDirectiveState {
        list: list_directives(workspace, service, &list, now).ok()?,
        set: crate::directives::ledger::get_set(workspace, &set, now).ok()?,
    })
}

impl EngineRpc {
    pub(super) fn directive_rpc<'a>(
        &'a self,
        method: &'a str,
        params: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RpcReply, RpcError>> + Send + 'a>> {
        Box::pin(async move {
            let now = chrono::Utc::now().timestamp_millis();
            let mutation = match method {
                methods::PROPOSE_DIRECTIVE => {
                    mast_proto::WorkOutlineMutation::ProposeDirective(Box::new(parse_params::<ProposeDirectiveParams>(params)?))
                }
                methods::REVIEW_DIRECTIVES => {
                    mast_proto::WorkOutlineMutation::ReviewDirectives(Box::new(parse_params::<ReviewDirectivesParams>(params)?))
                }
                methods::RECORD_DIRECTIVE_COPY => mast_proto::WorkOutlineMutation::RecordDirectiveCopy(Box::new(
                    parse_params::<RecordDirectiveCopyParams>(params)?,
                )),
                methods::DISMISS_DIRECTIVE_COPY => mast_proto::WorkOutlineMutation::DismissDirectiveCopy(Box::new(
                    parse_params::<DismissDirectiveCopyParams>(params)?,
                )),
                methods::LIST_DIRECTIVES => {
                    let p: ListDirectivesParams = parse_params(params)?;
                    return RpcReply::value(&list_directives(&self.workspace, &self.work_outline, &p, now).map_err(failed)?);
                }
                methods::GET_DIRECTIVE_SET => {
                    let p: GetDirectiveSetParams = parse_params(params)?;
                    return RpcReply::value(&crate::directives::ledger::get_set(&self.workspace, &p, now).map_err(failed)?);
                }
                methods::COMPARE_DIRECTIVE_SETS => {
                    let p: CompareDirectiveSetsParams = parse_params(params)?;
                    return RpcReply::value(&crate::directives::diff::compare(&self.workspace, &p, now).map_err(failed)?);
                }
                methods::DISMISS_OWED_UPDATE => {
                    let p: DismissOwedUpdateParams = parse_params(params)?;
                    return self.dismiss_owed_update(p, now).await;
                }
                methods::IMPORT_DIRECTIVES => {
                    let p: ImportDirectivesParams = parse_params(params)?;
                    return self.import_directives(p, now).await;
                }
                other => return Err(RpcError::Failed(format!("{other} is not a directive method"))),
            };
            let service = self.work_outline.clone();
            let workspace = self.workspace.clone();
            let reply = tokio::task::spawn_blocking(move || match &mutation {
                // An Accept resolves the ledger off the registry lock first,
                // so the mutation finds the resolve cached (D-118 F7), and
                // the card is brought up to date in the same call (F6).
                // The reply carries the project's state after the commit
                // (F3), so the card needs no reload.
                mast_proto::WorkOutlineMutation::ReviewDirectives(p) => {
                    let (reply, _) = crate::directives::card::review_and_reconcile(&service, &workspace, p, now)?;
                    Ok(ReviewDirectivesReply { reply, state: reviewed_state(&workspace, &service, p, now) })
                }
                // Without a state the reply serializes as the plain mutation reply.
                _ => service.mutate(&mutation).map(|reply| ReviewDirectivesReply { reply, state: None }),
            })
                .await
                .map_err(|e| RpcError::Failed(e.to_string()))?
                .map_err(failed)?;
            RpcReply::value(&reply)
        })
    }

    /// `DismissOwedUpdate`: the user leaves the document as it is. The copies
    /// of that directive that name the document are dismissed first, so the
    /// reconcile does not record the delta again, then the delta is removed
    /// from the ledger of this engine. A document whose ledger is on another
    /// device is refused here: the caller addresses the hosting device.
    fn dismiss_owed_update(
        &self,
        p: DismissOwedUpdateParams,
        now: i64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RpcReply, RpcError>> + Send + '_>> {
        Box::pin(async move {
            let store = self.sessions.agent_tokens().pending_handoffs.living_docs();
            let service = self.work_outline.clone();
            let workspace = self.workspace.clone();
            let removed = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                let store = store.ok_or("directives/notHostedHere: the documentation ledger is not available on this device")?;
                let device = workspace.device_id().to_owned();
                let owed = p.key.strip_prefix("directive:");
                let directive_id = owed.or_else(|| p.key.strip_prefix("directive-restored:")).unwrap_or_default();
                let views = workspace.directive_views(&p.space_id, now);
                let names_doc = |copy: &mast_proto::directives::DirectiveCopy| {
                    copy.device_id.as_deref() == Some(device.as_str())
                        && crate::directives::retire::doc_id_for(copy, &device).as_deref() == Some(p.doc_id.as_str())
                };
                // A document is hosted here when its delta is in this ledger, or when
                // this device owns a copy of that directive that names it (so a
                // second dismissal, after the delta is gone, changes nothing and
                // still answers).
                let hosted = store.delta_keys(&p.project_item_id, &p.doc_id).contains(&p.key)
                    || views.iter().filter(|v| v.id == directive_id).any(|v| v.copies.iter().any(&names_doc));
                if !hosted {
                    return Err("directives/notHostedHere: this device does not host that document's ledger".to_owned());
                }
                // Dismissing the owed update dismisses its copies first, so the
                // reconcile does not record the delta again. A "back in force"
                // note has no copy to dismiss.
                if owed.is_some() {
                    for view in views.iter().filter(|v| v.id == directive_id) {
                        for copy in view.copies.iter().filter(|c| names_doc(c)) {
                            let dismiss = mast_proto::WorkOutlineMutation::DismissDirectiveCopy(Box::new(
                                DismissDirectiveCopyParams {
                                    copy_id: copy.id.clone(),
                                    reason: Some("The owed update was dismissed".to_owned()),
                                    operation_id: format!("dismiss-owed:{}", &text_hash(&format!("{}|{}", copy.id, p.key))[..40]),
                                },
                            ));
                            service.mutate(&dismiss).map_err(|e| e.to_wire_message())?;
                        }
                    }
                }
                store.clear_delta(&p.project_item_id, &p.doc_id, &p.key)
            })
            .await
            .map_err(|e| RpcError::Failed(e.to_string()))?
            .map_err(RpcError::Failed)?;
            RpcReply::value(&DismissOwedUpdateReply { removed })
        })
    }

    /// `ImportDirectives`: gather what this device can read (instructions,
    /// each project's Manager status, memory notes inside the allowlist) and
    /// write proposals as the system actor.
    fn import_directives(
        &self,
        p: ImportDirectivesParams,
        now: i64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RpcReply, RpcError>> + Send + '_>> {
        Box::pin(async move {
            let service = self.work_outline.clone();
            let workspace = self.workspace.clone();
            let artifacts = self.artifacts.clone();
            let data_dir = self.repos.data_dir().to_path_buf();
            let home = crate::repos::home_dir();
            let reply = tokio::task::spawn_blocking(move || -> Result<_, String> {
                let space = workspace
                    .read_spaces()
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .find(|s| s.id == p.space_id)
                    .ok_or("work-outline/notFound: Space not found")?;
                let snapshot = service.snapshot(&p.space_id);
                let mut sources = crate::directives::import::instruction_sources(&snapshot.instructions);
                let mut projects: Vec<String> = match &p.project_item_id {
                    Some(project) => vec![project.clone()],
                    None => snapshot
                        .items
                        .iter()
                        .filter_map(|item| workspace.item_ancestry(&p.space_id, &item.id).1)
                        .collect(),
                };
                projects.sort();
                projects.dedup();
                for project in &projects {
                    if let Some(status) = crate::automatic_manager_handoff::manager_status(&artifacts, &p.space_id, project) {
                        sources.extend(crate::directives::import::parse_status(project, &status));
                    }
                }
                let roots = crate::directives::retire::space_memory_roots(workspace.device_id(), &space, &data_dir, &home);
                sources.extend(crate::directives::import::memory_sources(
                    &roots,
                    &mast_proto::directives::DirectiveScope::space_root(),
                ));
                Ok(crate::directives::import::run(&service, &workspace, &p.space_id, &sources, now))
            })
            .await
            .map_err(|e| RpcError::Failed(e.to_string()))?
            .map_err(RpcError::Failed)?;
            RpcReply::value(&reply)
        })
    }

    /// A message when `method` is a copy-retirement call addressed to a device
    /// that does not advertise `directive-retire-v1`. A plain synchronous
    /// check, so `handle`'s frame gains no future.
    pub(super) fn retire_capability_gap(&self, method: &str, target: &str) -> Option<String> {
        if !matches!(
            method,
            methods::DISMISS_DIRECTIVE_COPY | methods::DISMISS_OWED_UPDATE | methods::IMPORT_DIRECTIVES
        ) {
            return None;
        }
        let device = self.workspace.read_devices().ok()?.into_iter().find(|d| d.id == target)?;
        (!device.supports(mast_proto::capabilities::DIRECTIVE_RETIRE_V1))
            .then(|| "Update Mast on that device to retire directive copies.".to_owned())
    }
}
