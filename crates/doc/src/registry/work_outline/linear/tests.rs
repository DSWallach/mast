//! Linear rows and operations: per-Space setting, createWorkItemFromLinear
//! (one batch, idempotent, title format), project links, modified-field
//! marking and clearing, agent refusal, and Space deletion.

use super::*;
use crate::registry::tests::space;
use mast_proto::linear::LinearIssueLink;
use mast_proto::work_outline::{
    CreateWorkItemParams, FieldPatch, RemoveWorkItemExternalReferenceParams, UpdateWorkItemParams,
    WorkItemChanges, WorkOutlineActorKind, WorkOutlineErrorCode, WorkOutlineMutateReply,
    WorkOutlineMutation, WorkOutlinePlacement, WorkOutlineSnapshot,
};
use mast_proto::{LinearProjectRef, WorkOutlineError};

const SPACE: &str = "sp-1";
const OFF_SPACE: &str = "sp-2";
const NOW: i64 = 1_700_000_000_000;

fn actor(kind: WorkOutlineActorKind) -> WorkOutlineActor {
    WorkOutlineActor {
        kind,
        device_id: "dev-a".into(),
        chat_id: None,
        message_id: None,
    }
}

fn doc() -> RegistryDoc {
    let mut doc = RegistryDoc::new("dev-a");
    doc.upsert_space(&space(SPACE, "dev-a", "/tmp/one"))
        .unwrap();
    doc.upsert_space(&space(OFF_SPACE, "dev-a", "/tmp/two"))
        .unwrap();
    doc
}

fn apply_as(
    doc: &mut RegistryDoc,
    kind: WorkOutlineActorKind,
    mutation: WorkOutlineMutation,
) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
    doc.apply_work_outline_mutation(&mutation, &actor(kind), NOW)
}

fn apply(
    doc: &mut RegistryDoc,
    mutation: WorkOutlineMutation,
) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
    apply_as(doc, WorkOutlineActorKind::User, mutation)
}

fn enable(doc: &mut RegistryDoc, space_id: &str, op: &str, enabled: bool) {
    apply(
        doc,
        WorkOutlineMutation::SetSpaceLinearEnabled(SetSpaceLinearEnabledParams {
            space_id: space_id.into(),
            enabled,
            operation_id: op.into(),
        }),
    )
    .unwrap();
}

fn issue(identifier: &str, title: &str, description: Option<&str>) -> LinearIssueLink {
    LinearIssueLink {
        id: format!("uuid-{identifier}"),
        identifier: identifier.into(),
        title: title.into(),
        description: description.map(str::to_owned),
        url: format!("https://linear.app/acme/issue/{identifier}"),
    }
}

fn from_linear(
    doc: &mut RegistryDoc,
    space_id: &str,
    op: &str,
    parent: Option<&str>,
    issue: LinearIssueLink,
) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
    apply(
        doc,
        WorkOutlineMutation::CreateWorkItemFromLinear(CreateWorkItemFromLinearParams {
            space_id: space_id.into(),
            parent_work_item_id: parent.map(str::to_owned),
            placement: WorkOutlinePlacement::Last,
            issue,
            operation_id: op.into(),
        }),
    )
}

fn plain_item(doc: &mut RegistryDoc, op: &str, title: &str, description: Option<&str>) -> String {
    apply(
        doc,
        WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
            space_id: SPACE.into(),
            parent_work_item_id: None,
            placement: WorkOutlinePlacement::Last,
            title: title.into(),
            description: description.map(str::to_owned),
            status: None,
            operation_id: op.into(),
        }),
    )
    .unwrap()
    .work_item_id
    .unwrap()
}

fn update(
    doc: &mut RegistryDoc,
    kind: WorkOutlineActorKind,
    op: &str,
    id: &str,
    changes: WorkItemChanges,
) {
    apply_as(
        doc,
        kind,
        WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: id.into(),
            changes,
            operation_id: op.into(),
        }),
    )
    .unwrap();
}

fn link_issue(doc: &mut RegistryDoc, op: &str, id: &str, identifier: &str) -> String {
    apply(
        doc,
        WorkOutlineMutation::CreateWorkItemExternalReference(
            CreateWorkItemExternalReferenceParams {
                work_item_id: id.into(),
                provider: LINEAR_PROVIDER.into(),
                reference_type: LINEAR_ISSUE_REFERENCE.into(),
                external_id: identifier.into(),
                url: format!("https://linear.app/acme/issue/{identifier}"),
                cached_title: None,
                operation_id: op.into(),
            },
        ),
    )
    .unwrap()
    .reference_id
    .unwrap()
}

fn snap(doc: &RegistryDoc) -> WorkOutlineSnapshot {
    doc.work_outline_snapshot(SPACE, true)
}

fn modified(doc: &RegistryDoc, id: &str) -> Vec<String> {
    snap(doc)
        .item(id)
        .unwrap()
        .external_sync_modified_fields
        .clone()
}

#[test]
fn worker_automation_defaults_off_and_persists_per_space() {
    use mast_proto::work_outline::{MergedPrCompletion, SetWorkerAutomationParams};
    let mut doc = doc();
    let defaults = snap(&doc).space_settings;
    assert!(!defaults.worker_worktrees);
    assert_eq!(defaults.merged_pr_completion, None);
    assert_eq!(defaults.archive_workers_after_days, None);
    apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(SetWorkerAutomationParams {
        space_id: SPACE.into(), field: None, worker_worktrees: true,
        merged_pr_completion: Some(MergedPrCompletion::Ask),
        archive_workers_after_days: Some(3), operation_id: "worker-settings".into(),
    })).unwrap();
    let settings = snap(&doc).space_settings;
    assert!(settings.worker_worktrees);
    assert_eq!(settings.merged_pr_completion, Some(MergedPrCompletion::Ask));
    assert_eq!(settings.archive_workers_after_days, Some(3));
    assert_eq!(doc.work_outline_snapshot(OFF_SPACE, true).space_settings, defaults);
    apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(SetWorkerAutomationParams {
        space_id: SPACE.into(), field: Some(mast_proto::work_outline::WorkerAutomationField::Worktrees),
        worker_worktrees: false, merged_pr_completion: None, archive_workers_after_days: None,
        operation_id: "worker-worktrees-off".into(),
    })).unwrap();
    let settings = snap(&doc).space_settings;
    assert!(!settings.worker_worktrees);
    assert_eq!(settings.merged_pr_completion, Some(MergedPrCompletion::Ask));
    assert_eq!(settings.archive_workers_after_days, Some(3));
}

#[test]
fn worker_call_nudge_setter_stores_default_as_null_and_off_as_zero() {
    use mast_proto::work_outline::SetWorkerCallNudgeParams;
    let set = |doc: &mut RegistryDoc, calls: Option<u32>, key: &str| {
        apply(doc, WorkOutlineMutation::SetWorkerCallNudge(SetWorkerCallNudgeParams {
            space_id: SPACE.into(), calls, operation_id: key.into(),
        }))
    };
    let nudge = |doc: &RegistryDoc| snap(doc).space_settings.worker_call_nudge;
    let mut doc = doc();
    set(&mut doc, None, "default-first").unwrap();
    assert_eq!(nudge(&doc), 150);
    set(&mut doc, Some(0), "off").unwrap();
    assert_eq!(nudge(&doc), 0);
    set(&mut doc, Some(250), "count").unwrap();
    assert_eq!(nudge(&doc), 250);
    set(&mut doc, None, "default-again").unwrap();
    assert_eq!(nudge(&doc), 150);
    assert_eq!(set(&mut doc, Some(7), "odd").unwrap_err().code, WorkOutlineErrorCode::Invalid);
    assert_eq!(nudge(&doc), 150);
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        let refused = apply_as(&mut doc, kind, WorkOutlineMutation::SetWorkerCallNudge(SetWorkerCallNudgeParams {
            space_id: SPACE.into(), calls: Some(0), operation_id: format!("agent-{kind:?}"),
        }));
        assert_eq!(refused.unwrap_err().code, WorkOutlineErrorCode::Unauthorized, "{kind:?}");
    }
    assert_eq!(nudge(&doc), 150);
}

#[test]
fn coordinator_handoff_setter_stores_default_as_null_and_is_user_only() {
    use mast_proto::work_outline::SetCoordinatorHandoffTokensParams;
    let set = |doc: &mut RegistryDoc, tokens: Option<u64>, key: &str| {
        apply(doc, WorkOutlineMutation::SetCoordinatorHandoffTokens(SetCoordinatorHandoffTokensParams {
            space_id: SPACE.into(), tokens, operation_id: key.into(),
        }))
    };
    let limit = |doc: &RegistryDoc| snap(doc).space_settings.coordinator_handoff_tokens;
    let mut doc = doc();
    set(&mut doc, None, "default-first").unwrap();
    assert_eq!(limit(&doc), 250_000);
    set(&mut doc, Some(0), "off").unwrap();
    assert_eq!(limit(&doc), 0);
    set(&mut doc, Some(400_000), "count").unwrap();
    assert_eq!(limit(&doc), 400_000);
    set(&mut doc, None, "default-again").unwrap();
    assert_eq!(limit(&doc), 250_000);
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        let refused = apply_as(&mut doc, kind, WorkOutlineMutation::SetCoordinatorHandoffTokens(SetCoordinatorHandoffTokensParams {
            space_id: SPACE.into(), tokens: Some(0), operation_id: format!("agent-{kind:?}"),
        }));
        assert_eq!(refused.unwrap_err().code, WorkOutlineErrorCode::Unauthorized, "{kind:?}");
    }
    assert_eq!(limit(&doc), 250_000);
}

fn role_default(
    doc: &mut RegistryDoc,
    kind: WorkOutlineActorKind,
    item: Option<&str>,
    role: mast_proto::LaunchRole,
    patch: impl FnOnce(&mut mast_proto::work_outline::SetRoleModelDefaultParams),
    op: &str,
) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
    let mut params = mast_proto::work_outline::SetRoleModelDefaultParams {
        space_id: SPACE.into(),
        work_item_id: item.map(str::to_owned),
        role,
        model: None,
        effort: None,
        context_window: None,
        dismissed: FieldPatch::Unchanged,
        operation_id: op.into(),
    };
    patch(&mut params);
    apply_as(doc, kind, WorkOutlineMutation::SetRoleModelDefault(params))
}

fn claude(name: &str) -> mast_proto::FieldSetting<mast_proto::StandingRoleModel> {
    mast_proto::FieldSetting::Value(mast_proto::StandingRoleModel {
        harness: "claude-code".into(),
        model: Some(name.into()),
    })
}

#[test]
fn a_role_model_default_is_user_only_and_validated() {
    use mast_proto::{FieldSetting, LaunchRole, StandingRoleModel};
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        let refused = role_default(&mut doc, kind, None, LaunchRole::Reviewer, |p| p.model = Some(claude("m")), "denied");
        assert_eq!(refused.unwrap_err().code, WorkOutlineErrorCode::Unauthorized, "{kind:?}");
    }
    assert!(snap(&doc).space_settings.role_model_defaults.is_empty());
    let invalid = |doc: &mut RegistryDoc, role, patch: Box<dyn FnOnce(&mut mast_proto::work_outline::SetRoleModelDefaultParams)>| {
        role_default(doc, user, None, role, patch, "bad").unwrap_err().code
    };
    assert_eq!(invalid(&mut doc, LaunchRole::Unknown, Box::new(|_| {})), WorkOutlineErrorCode::Invalid);
    assert_eq!(
        invalid(&mut doc, LaunchRole::Worker, Box::new(|p| p.context_window = Some(FieldSetting::Value(0)))),
        WorkOutlineErrorCode::Invalid
    );
    assert_eq!(
        invalid(&mut doc, LaunchRole::Worker, Box::new(|p| p.model = Some(claude("bad\nid")))),
        WorkOutlineErrorCode::Invalid,
        "a control character in the model id"
    );
    let typo = StandingRoleModel { harness: "claude_code".into(), model: None };
    assert_eq!(
        invalid(&mut doc, LaunchRole::Worker, Box::new(move |p| p.model = Some(FieldSetting::Value(typo)))),
        WorkOutlineErrorCode::Invalid,
        "unknown harness"
    );
    assert!(snap(&doc).space_settings.role_model_defaults.is_empty(), "a refused write changes nothing");

    // The assistant's default is the Space root's alone; item and unlisted
    // windows are held to the offered sizes.
    let item = plain_item(&mut doc, "item-v", "Item", None);
    let on_item = |doc: &mut RegistryDoc, role, patch: Box<dyn FnOnce(&mut mast_proto::work_outline::SetRoleModelDefaultParams)>| {
        role_default(doc, user, Some(&item), role, patch, "bad-item").unwrap_err().code
    };
    assert_eq!(
        on_item(&mut doc, LaunchRole::Assistant, Box::new(|p| p.model = Some(claude("m")))),
        WorkOutlineErrorCode::Invalid
    );
    assert_eq!(
        on_item(&mut doc, LaunchRole::Reviewer, Box::new(|p| p.context_window = Some(FieldSetting::Value(333_000)))),
        WorkOutlineErrorCode::Invalid
    );
    role_default(&mut doc, user, None, LaunchRole::Assistant, |p| p.model = Some(claude("m")), "assistant-root").unwrap();
    role_default(&mut doc, user, Some(&item), LaunchRole::Reviewer, |p| p.context_window = Some(FieldSetting::Value(128_000)), "item-win").unwrap();
    assert_eq!(
        snap(&doc).item(&item).unwrap().model_defaults.get(LaunchRole::Reviewer).unwrap().context_window,
        FieldSetting::Value(128_000)
    );
}

#[test]
fn space_role_defaults_keep_each_role_and_field_apart() {
    use mast_proto::{FieldSetting, LaunchRole, ReasoningLevel};
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    let settings = |doc: &RegistryDoc| snap(doc).space_settings;

    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(claude("claude-haiku-5-5")), "w1").unwrap();
    assert_eq!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).unwrap().model, claude("claude-haiku-5-5"));
    // An offered size is stored, any other size is refused and changes nothing.
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Value(128_000)), "win-1").unwrap();
    let unlisted = role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Value(333_000)), "win-x");
    assert_eq!(unlisted.unwrap_err().code, WorkOutlineErrorCode::Invalid);
    let worker = settings(&doc).role_model_defaults.get(LaunchRole::Worker).unwrap().clone();
    assert_eq!(worker.context_window, FieldSetting::Value(128_000));
    assert_eq!(worker.model, claude("claude-haiku-5-5"), "a window write leaves the model");
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Auto), "win-2").unwrap();
    assert_eq!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).unwrap().context_window, FieldSetting::Auto);

    // Effort and dismissal keep to their own role.
    role_default(&mut doc, user, None, LaunchRole::Reviewer, |p| p.effort = Some(FieldSetting::Value(ReasoningLevel::High)), "eff").unwrap();
    let after = settings(&doc);
    assert_eq!(after.role_model_defaults.get(LaunchRole::Reviewer).unwrap().effort, FieldSetting::Value(ReasoningLevel::High));
    assert!(after.role_model_defaults.get(LaunchRole::Worker).is_none_or(|s| s.effort.is_inherit()));
}

#[test]
fn item_and_project_role_defaults_are_stored_per_role() {
    use mast_proto::{FieldSetting, LaunchRole, ReasoningLevel};
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    let item = plain_item(&mut doc, "item-rd", "Project", None);
    apply(&mut doc, WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: item.clone(),
        changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: "mark".into(),
    })).unwrap();
    let view = |doc: &RegistryDoc| snap(doc).item(&item).unwrap().model_defaults.clone();
    role_default(&mut doc, user, Some(&item), LaunchRole::Reviewer, |p| p.effort = Some(FieldSetting::Value(ReasoningLevel::High)), "i1").unwrap();
    role_default(&mut doc, user, Some(&item), LaunchRole::Worker, |p| p.model = Some(claude("claude-haiku-5-5")), "i2").unwrap();
    assert_eq!(view(&doc).get(LaunchRole::Reviewer).unwrap().effort, FieldSetting::Value(ReasoningLevel::High));
    assert_eq!(view(&doc).get(LaunchRole::Worker).unwrap().model, claude("claude-haiku-5-5"));
    role_default(&mut doc, user, Some(&item), LaunchRole::Worker, |p| p.model = Some(FieldSetting::Inherit), "i3").unwrap();
    assert!(view(&doc).get(LaunchRole::Worker).is_none_or(|s| s.model.is_inherit()));
    role_default(&mut doc, user, Some(&item), LaunchRole::Worker, |p| p.model = Some(FieldSetting::Auto), "i4").unwrap();
    assert_eq!(view(&doc).get(LaunchRole::Worker).unwrap().model, FieldSetting::Auto);
    // A write to another role leaves the reviewer's effort alone, and the
    // item is not changed by a refused agent write.
    let refused = role_default(&mut doc, WorkOutlineActorKind::Agent, Some(&item), LaunchRole::Reviewer, |p| p.effort = Some(FieldSetting::Inherit), "i5");
    assert_eq!(refused.unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    assert_eq!(view(&doc).get(LaunchRole::Reviewer).unwrap().effort, FieldSetting::Value(ReasoningLevel::High));
    // An unknown item is refused.
    let missing = role_default(&mut doc, user, Some("nope"), LaunchRole::Worker, |p| p.model = Some(claude("m")), "i6");
    assert_eq!(missing.unwrap_err().code, WorkOutlineErrorCode::NotFound);
}

fn seed_row(doc: &mut RegistryDoc, kind: &'static str, id: &str, fields: serde_json::Value) {
    let set = fields.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    doc.commit_rows(vec![(kind, id.to_owned(), crate::registry::OpKind::Upsert, set)]).unwrap();
}

fn legacy_space_settings(doc: &mut RegistryDoc, fields: serde_json::Value) {
    let mut all = json!({ "spaceId": SPACE });
    all.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    seed_row(doc, KIND_WORK_OUTLINE_SPACE_SETTINGS, SPACE, all);
}

#[test]
fn semantic_fields_survive_a_legacy_role_blob_reset() {
    use mast_proto::{FieldSetting, LaunchRole};
    let mut doc = doc();
    legacy_space_settings(&mut doc, json!({
        "modelDefault:worker": null,
        "modelDefault:worker:model": {"value": {"harness": "codex", "model": "gpt-test"}},
        "modelDefault:worker:window": "auto"
    }));
    let setting = snap(&doc).space_settings.role_model_defaults.get(LaunchRole::Worker).cloned().unwrap();
    assert_eq!(setting.model, FieldSetting::Value(mast_proto::StandingRoleModel { harness: "codex".into(), model: Some("gpt-test".into()) }));
    assert_eq!(setting.context_window, FieldSetting::Auto);
}

#[test]
fn legacy_space_fields_fill_the_role_cells_that_are_still_inherit() {
    use mast_proto::{FieldSetting, LaunchRole};
    let mut doc = doc();
    legacy_space_settings(&mut doc, json!({
        "managerDefaultModel": "claude-sonnet-5-5", "workerDefaultModel": " claude-haiku-5-5 ", "workerContextWindow": 128_000,
    }));
    let defaults = snap(&doc).space_settings.role_model_defaults;
    assert_eq!(defaults.get(LaunchRole::Manager).unwrap().model, claude("claude-sonnet-5-5"));
    let worker = defaults.get(LaunchRole::Worker).unwrap();
    assert_eq!(worker.model, claude("claude-haiku-5-5"));
    assert_eq!(worker.context_window, FieldSetting::Value(128_000));
    assert!(defaults.get(LaunchRole::Reviewer).is_none(), "no other role gains a value");

    // A stored 0 meant no cap, which is `auto`; junk and blank values are ignored.
    let row = |fields: serde_json::Value| -> RegistryRow {
        serde_json::from_value(json!({ "kind": KIND_WORK_OUTLINE_SPACE_SETTINGS, "id": SPACE, "fields": fields })).unwrap()
    };
    let decoded = decode_space_settings(Some(&row(json!({ "workerContextWindow": 0, "workerDefaultModel": "  " }))));
    let worker = decoded.role_model_defaults.get(LaunchRole::Worker).unwrap();
    assert_eq!(worker.context_window, FieldSetting::Auto);
    assert!(worker.model.is_inherit());
    let junk = decode_space_settings(Some(&row(json!({ "workerContextWindow": "junk" }))));
    assert!(junk.role_model_defaults.get(LaunchRole::Worker).is_none_or(|s| s.context_window.is_inherit()));

    // A cell the user already set is never overwritten by an old value.
    let mut doc = self::doc();
    legacy_space_settings(&mut doc, json!({ "workerDefaultModel": "claude-haiku-5-5", "workerContextWindow": 128_000 }));
    let user = WorkOutlineActorKind::User;
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(FieldSetting::Auto), "keep-model").unwrap();
    let worker = snap(&doc).space_settings.role_model_defaults.get(LaunchRole::Worker).unwrap().clone();
    assert_eq!(worker.model, FieldSetting::Auto);
    assert_eq!(worker.context_window, FieldSetting::Value(128_000), "the untouched field still folds");
}

#[test]
fn writing_a_cell_clears_the_legacy_field_so_resetting_does_not_bring_it_back() {
    use mast_proto::{FieldSetting, LaunchRole};
    let mut doc = doc();
    legacy_space_settings(&mut doc, json!({
        "managerDefaultModel": "claude-sonnet-5-5", "workerDefaultModel": "claude-haiku-5-5", "workerContextWindow": 128_000,
    }));
    let user = WorkOutlineActorKind::User;
    let worker = |doc: &RegistryDoc| snap(doc).space_settings.role_model_defaults.get(LaunchRole::Worker).cloned().unwrap_or_default();
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(claude("claude-opus-5-5")), "m1").unwrap();
    assert_eq!(worker(&doc).model, claude("claude-opus-5-5"));
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(FieldSetting::Inherit), "m2").unwrap();
    assert!(worker(&doc).model.is_inherit(), "inherit stays inherit");
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Inherit), "w1").unwrap();
    assert!(worker(&doc).context_window.is_inherit());
    // The Manager's legacy model is untouched by Worker writes and cleared by its own.
    let manager = |doc: &RegistryDoc| snap(doc).space_settings.role_model_defaults.get(LaunchRole::Manager).cloned().unwrap_or_default();
    assert_eq!(manager(&doc).model, claude("claude-sonnet-5-5"));
    role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(FieldSetting::Inherit), "m3").unwrap();
    assert!(manager(&doc).model.is_inherit());

    // A retried operation applies once.
    role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(claude("a")), "op-1").unwrap();
    role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(claude("b")), "op-2").unwrap();
    let before = doc.batches_written();
    role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(claude("a")), "op-1").unwrap();
    assert_eq!(manager(&doc).model, claude("b"), "the replay changes nothing");
    assert_eq!(doc.batches_written(), before);
    assert!(role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(claude("different")), "op-1").is_err());
    assert_eq!(manager(&doc).model, claude("b"), "conflicting replay changes nothing");
}

#[test]
fn an_initial_noop_clear_is_recorded_before_a_later_edit() {
    use mast_proto::{FieldSetting, LaunchRole};
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(FieldSetting::Inherit), "clear").unwrap();
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(claude("later")), "set").unwrap();
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(FieldSetting::Inherit), "clear").unwrap();
    assert_eq!(snap(&doc).space_settings.role_model_defaults.get(LaunchRole::Worker).unwrap().model, claude("later"));
}

#[test]
fn a_projects_legacy_manager_worker_model_folds_into_its_worker_cell_and_is_cleared_by_a_write() {
    use mast_proto::{FieldSetting, LaunchRole, StandingRoleKind};
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    let project = plain_item(&mut doc, "item-legacy", "Project", None);
    apply(&mut doc, WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: project.clone(),
        changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: "mark".into(),
    })).unwrap();
    let role_id = mast_proto::standing_role_id(StandingRoleKind::Manager, &project);
    seed_row(&mut doc, crate::registry::standing_roles::KIND_STANDING_ROLES, &role_id, json!({
        "id": role_id, "role": StandingRoleKind::Manager, "scopeItemId": project, "chain": [],
        "workerModel": { "harness": "claude-code", "model": "claude-opus-5-5" },
    }));
    let worker = |doc: &RegistryDoc| snap(doc).item(&project).unwrap().model_defaults.get(LaunchRole::Worker).cloned().unwrap_or_default();
    assert_eq!(worker(&doc).model, claude("claude-opus-5-5"));
    let resolved = mast_proto::resolve(&snap(&doc), &project, LaunchRole::Worker, &mast_proto::ExplicitChoice::default());
    assert_eq!(resolved.model.value.and_then(|m| m.model).as_deref(), Some("claude-opus-5-5"));
    assert_eq!(resolved.model.source, mast_proto::FieldSource::Project { id: project.clone() });

    // Resetting the cell does not bring the old Manager value back.
    let before = doc.batches_written();
    role_default(&mut doc, user, Some(&project), LaunchRole::Worker, |p| p.model = Some(FieldSetting::Inherit), "reset").unwrap();
    assert_eq!(doc.batches_written(), before + 1, "legacy clear and canonical receipt share one batch");
    assert!(worker(&doc).model.is_inherit());
    // A cell the user set stays as set.
    role_default(&mut doc, user, Some(&project), LaunchRole::Worker, |p| p.model = Some(claude("claude-haiku-5-5")), "set").unwrap();
    assert_eq!(worker(&doc).model, claude("claude-haiku-5-5"));
}

#[test]
fn spaces_default_to_linear_off_and_the_setting_is_lww() {
    let mut doc = doc();
    assert!(!snap(&doc).space_settings.linear_enabled);
    assert!(!doc.space_linear_enabled(SPACE));
    // Turning off what is already off writes nothing.
    let before = doc.batches_written();
    enable(&mut doc, SPACE, "off-0", false);
    assert_eq!(doc.batches_written(), before);
    enable(&mut doc, SPACE, "on-1", true);
    assert!(snap(&doc).space_settings.linear_enabled);
    assert_eq!(doc.linear_enabled_space_ids(), vec![SPACE.to_owned()]);
    assert!(
        !doc.work_outline_snapshot(OFF_SPACE, true)
            .space_settings
            .linear_enabled
    );
    let row = doc
        .overlay_row(KIND_WORK_OUTLINE_SPACE_SETTINGS, SPACE)
        .unwrap();
    assert_eq!(row.fields["spaceId"], json!(SPACE));
    enable(&mut doc, SPACE, "off-2", false);
    assert!(!snap(&doc).space_settings.linear_enabled);
    assert!(doc.linear_enabled_space_ids().is_empty());
    // Unknown Space.
    let err = apply(
        &mut doc,
        WorkOutlineMutation::SetSpaceLinearEnabled(SetSpaceLinearEnabledParams {
            space_id: "nope".into(),
            enabled: true,
            operation_id: "x".into(),
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, WorkOutlineErrorCode::NotFound);
}

#[test]
fn create_from_linear_writes_item_and_reference_in_one_batch_and_replays() {
    let mut doc = doc();
    enable(&mut doc, SPACE, "on", true);
    let before = doc.batches_written();
    let reply = from_linear(
        &mut doc,
        SPACE,
        "op-1",
        None,
        issue("ENG-123", "Fix login", Some("Steps\n")),
    )
    .unwrap();
    assert_eq!(doc.batches_written(), before + 1, "one batch");
    let id = reply.work_item_id.clone().unwrap();
    assert_eq!(id, derive_id("op-1", roles::ITEM));
    let s = snap(&doc);
    let item = s.item(&id).unwrap();
    assert_eq!(item.title, "ENG-123 · Fix login");
    assert_eq!(item.description.as_deref(), Some("Steps"));
    assert_eq!(item.status, WorkItemStatus::Pending);
    assert!(item.external_sync_modified_fields.is_empty());
    let reference = s.linear_issue_reference(&id).unwrap();
    assert_eq!(Some(&reference.id), reply.reference_id.as_ref());
    assert_eq!(reference.external_id, "ENG-123");
    assert_eq!(reference.url, "https://linear.app/acme/issue/ENG-123");
    assert_eq!(reference.cached_title.as_deref(), Some("Fix login"));
    // Replay: same ids, no write.
    let written = doc.batches_written();
    let again = from_linear(
        &mut doc,
        SPACE,
        "op-1",
        None,
        issue("ENG-123", "Fix login", Some("Steps\n")),
    )
    .unwrap();
    assert_eq!(again, reply);
    assert_eq!(doc.batches_written(), written);
    // Same operation id, other inputs: conflict.
    let err = from_linear(&mut doc, SPACE, "op-1", None, issue("ENG-9", "x", None)).unwrap_err();
    assert_eq!(err.code, WorkOutlineErrorCode::OperationConflict);
    // Under a parent.
    let child = from_linear(
        &mut doc,
        SPACE,
        "op-2",
        Some(&id),
        issue("ENG-7", "Sub", None),
    )
    .unwrap()
    .work_item_id
    .unwrap();
    let s = snap(&doc);
    assert_eq!(
        s.item(&child).unwrap().parent_work_item_id.as_deref(),
        Some(id.as_str())
    );
    assert_eq!(s.item(&child).unwrap().description, None);
}

#[test]
fn linear_operations_are_refused_in_a_space_with_linear_off() {
    let mut doc = doc();
    let err =
        from_linear(&mut doc, OFF_SPACE, "op-1", None, issue("ENG-1", "x", None)).unwrap_err();
    assert_eq!(err.code, WorkOutlineErrorCode::Invalid);
    assert_eq!(err.message, LINEAR_DISABLED_MESSAGE);
    let item = plain_item(&mut doc, "plain", "Plain", None);
    let err = apply(
        &mut doc,
        WorkOutlineMutation::LinkLinearProject(LinkLinearProjectParams {
            work_item_id: item.clone(),
            project: LinearProjectRef {
                id: "p-1".into(),
                name: "Auth".into(),
                url: "https://linear.app/acme/project/auth".into(),
            },
            operation_id: "link".into(),
        }),
    )
    .unwrap_err();
    assert_eq!(err.message, LINEAR_DISABLED_MESSAGE);
    assert!(snap(&doc).external_references.is_empty());
}

#[test]
fn agents_cannot_run_linear_operations() {
    let mut doc = doc();
    enable(&mut doc, SPACE, "on", true);
    let mut agent = actor(WorkOutlineActorKind::Agent);
    agent.chat_id = Some("chat-1".into());
    let err = doc
        .apply_work_outline_mutation(
            &WorkOutlineMutation::SetSpaceLinearEnabled(SetSpaceLinearEnabledParams {
                space_id: SPACE.into(),
                enabled: false,
                operation_id: "agent-off".into(),
            }),
            &agent,
            NOW,
        )
        .unwrap_err();
    assert_eq!(err.code, WorkOutlineErrorCode::Unauthorized);
    assert!(doc.space_linear_enabled(SPACE));
}

#[test]
fn link_linear_project_adds_a_project_reference() {
    let mut doc = doc();
    enable(&mut doc, SPACE, "on", true);
    let item = plain_item(&mut doc, "plain", "Plain", None);
    let reply = apply(
        &mut doc,
        WorkOutlineMutation::LinkLinearProject(LinkLinearProjectParams {
            work_item_id: item.clone(),
            project: LinearProjectRef {
                id: "p-1".into(),
                name: "Auth".into(),
                url: "https://linear.app/acme/project/auth".into(),
            },
            operation_id: "link".into(),
        }),
    )
    .unwrap();
    let s = snap(&doc);
    let reference = s.linear_project_reference(&item).unwrap();
    assert_eq!(Some(&reference.id), reply.reference_id.as_ref());
    assert_eq!(reference.external_id, "p-1");
    assert_eq!(reference.cached_title.as_deref(), Some("Auth"));
    assert_eq!(
        s.nearest_linear_reference(&item, LINEAR_PROJECT_REFERENCE)
            .map(|r| r.id.clone()),
        reply.reference_id
    );
}

#[test]
fn user_edits_mark_fields_and_system_edits_do_not() {
    let mut doc = doc();
    enable(&mut doc, SPACE, "on", true);
    let id = from_linear(
        &mut doc,
        SPACE,
        "op-1",
        None,
        issue("ENG-1", "One", Some("Body")),
    )
    .unwrap()
    .work_item_id
    .unwrap();
    // The sync writer (system actor) changes text without marking.
    update(
        &mut doc,
        WorkOutlineActorKind::System,
        "sync-1",
        &id,
        WorkItemChanges {
            title: Some("ENG-1 · One v2".into()),
            description: FieldPatch::Set("Body v2".into()),
            ..Default::default()
        },
    );
    assert!(modified(&doc, &id).is_empty());
    // A user status change marks nothing.
    update(
        &mut doc,
        WorkOutlineActorKind::User,
        "status",
        &id,
        WorkItemChanges {
            status: Some(WorkItemStatus::Active),
            ..Default::default()
        },
    );
    assert!(modified(&doc, &id).is_empty());
    // Setting the same title is not an edit.
    update(
        &mut doc,
        WorkOutlineActorKind::User,
        "same",
        &id,
        WorkItemChanges {
            title: Some("ENG-1 · One v2".into()),
            ..Default::default()
        },
    );
    assert!(modified(&doc, &id).is_empty());
    // A user title edit marks title, in the same op as the title.
    let before = doc.batches_written();
    update(
        &mut doc,
        WorkOutlineActorKind::User,
        "rename",
        &id,
        WorkItemChanges {
            title: Some("My own title".into()),
            ..Default::default()
        },
    );
    assert_eq!(doc.batches_written(), before + 1);
    assert_eq!(modified(&doc, &id), vec!["title".to_owned()]);
    let row = doc.overlay_row(KIND_WORK_ITEMS, &id).unwrap();
    assert_eq!(
        row.clocks.get("title"),
        row.clocks.get(MODIFIED_FIELDS_FIELD)
    );
    // Then the description (cleared counts as an edit).
    update(
        &mut doc,
        WorkOutlineActorKind::User,
        "clear",
        &id,
        WorkItemChanges {
            description: FieldPatch::Clear,
            ..Default::default()
        },
    );
    assert_eq!(
        modified(&doc, &id),
        vec!["description".to_owned(), "title".to_owned()]
    );
    // Unlinking the issue clears the marks.
    let reference = snap(&doc).linear_issue_reference(&id).unwrap().id.clone();
    apply(
        &mut doc,
        WorkOutlineMutation::RemoveWorkItemExternalReference(
            RemoveWorkItemExternalReferenceParams {
                reference_id: reference,
                operation_id: "unlink".into(),
            },
        ),
    )
    .unwrap();
    assert!(modified(&doc, &id).is_empty());
    assert!(snap(&doc).linear_issue_reference(&id).is_none());
}

#[test]
fn edits_of_unlinked_items_mark_nothing() {
    let mut doc = doc();
    let id = plain_item(&mut doc, "plain", "Plain", None);
    update(
        &mut doc,
        WorkOutlineActorKind::User,
        "rename",
        &id,
        WorkItemChanges {
            title: Some("Renamed".into()),
            ..Default::default()
        },
    );
    assert!(modified(&doc, &id).is_empty());
}

#[test]
fn linking_an_issue_keeps_an_existing_description() {
    let mut doc = doc();
    enable(&mut doc, SPACE, "on", true);
    let with_text = plain_item(&mut doc, "a", "Mine", Some("My notes"));
    let without = plain_item(&mut doc, "b", "Bare", None);
    link_issue(&mut doc, "link-a", &with_text, "ENG-1");
    link_issue(&mut doc, "link-b", &without, "ENG-2");
    assert_eq!(modified(&doc, &with_text), vec!["description".to_owned()]);
    assert!(modified(&doc, &without).is_empty());
    // A second issue reference: removing one keeps the marks.
    let second = link_issue(&mut doc, "link-a2", &with_text, "ENG-3");
    apply(
        &mut doc,
        WorkOutlineMutation::RemoveWorkItemExternalReference(
            RemoveWorkItemExternalReferenceParams {
                reference_id: second,
                operation_id: "unlink-a2".into(),
            },
        ),
    )
    .unwrap();
    assert_eq!(modified(&doc, &with_text), vec!["description".to_owned()]);
}

#[test]
fn space_deletion_removes_the_settings_row() {
    let mut doc = doc();
    enable(&mut doc, SPACE, "on", true);
    doc.delete_space(SPACE).unwrap();
    assert_eq!(
        doc.row_state(KIND_WORK_OUTLINE_SPACE_SETTINGS, SPACE),
        RowState::Tombstoned
    );
    assert!(doc.linear_enabled_space_ids().is_empty());
}

#[test]
fn system_writes_never_overwrite_a_field_the_user_took_over() {
    let mut doc = doc();
    enable(&mut doc, SPACE, "on", true);
    let id = from_linear(
        &mut doc,
        SPACE,
        "op-1",
        None,
        issue("ENG-1", "One", Some("Body")),
    )
    .unwrap()
    .work_item_id
    .unwrap();
    update(
        &mut doc,
        WorkOutlineActorKind::User,
        "rename",
        &id,
        WorkItemChanges {
            title: Some("Mine".into()),
            ..Default::default()
        },
    );
    // A sync that read the item before the rename still sends a title.
    update(
        &mut doc,
        WorkOutlineActorKind::System,
        "sync",
        &id,
        WorkItemChanges {
            title: Some("ENG-1 · One v2".into()),
            description: FieldPatch::Set("Body v2".into()),
            ..Default::default()
        },
    );
    let s = snap(&doc);
    let item = s.item(&id).unwrap();
    assert_eq!(item.title, "Mine");
    assert_eq!(item.description.as_deref(), Some("Body v2"));
    assert_eq!(item.status, WorkItemStatus::Pending);
}

#[test]
fn space_linear_account_defaults_and_updates_independently() {
    let mut doc = doc();
    assert_eq!(snap(&doc).space_settings.linear_account_id, None);
    let set = |account_id, operation_id: &str| {
        WorkOutlineMutation::SetSpaceLinearAccount(SetSpaceLinearAccountParams {
            space_id: SPACE.into(),
            account_id,
            operation_id: operation_id.into(),
        })
    };
    apply(&mut doc, set(Some("personal".into()), "account-1")).unwrap();
    assert_eq!(
        snap(&doc).space_settings.linear_account_id.as_deref(),
        Some("personal")
    );
    assert_eq!(
        doc.work_outline_snapshot(OFF_SPACE, true)
            .space_settings
            .linear_account_id,
        None
    );
    let batches = doc.batches_written();
    apply(&mut doc, set(Some("personal".into()), "account-2")).unwrap();
    assert_eq!(doc.batches_written(), batches);
    apply(&mut doc, set(None, "account-3")).unwrap();
    assert_eq!(snap(&doc).space_settings.linear_account_id, None);
}

#[test]
fn manager_read_only_setter_is_user_only_project_only_and_replays_an_operation_once() {
    use mast_proto::work_outline::SetManagerReadOnlyParams;
    let mut doc = doc();
    let item = plain_item(&mut doc, "item-op", "Project", None);
    let set = |doc: &mut RegistryDoc, kind, read_only: bool, op: &str| {
        apply_as(doc, kind, WorkOutlineMutation::SetManagerReadOnly(SetManagerReadOnlyParams {
            work_item_id: item.clone(), read_only, operation_id: op.into(),
        }))
    };
    let setting = |doc: &RegistryDoc| mast_proto::StandingRole::manager_runs_read_only(
        snap(doc).standing_role(mast_proto::StandingRoleKind::Manager, &item));
    let user = WorkOutlineActorKind::User;

    assert_eq!(set(&mut doc, user, false, "not-yet").unwrap_err().code, WorkOutlineErrorCode::Invalid, "not a project");
    apply(&mut doc, WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: item.clone(),
        changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: "mark".into(),
    })).unwrap();
    assert!(setting(&doc), "a project that never chose is read-only");
    assert!(snap(&doc).standing_roles.is_empty());

    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        assert_eq!(set(&mut doc, kind, false, "agent").unwrap_err().code, WorkOutlineErrorCode::Unauthorized, "{kind:?}");
    }
    assert!(setting(&doc));

    set(&mut doc, user, false, "off-1").unwrap();
    assert!(!setting(&doc), "off before any Manager exists keeps a placeholder record");
    assert_eq!(snap(&doc).standing_roles[0].current_chat_id, None);
    set(&mut doc, user, true, "on-1").unwrap();
    assert!(setting(&doc));
    // A retry of an earlier operation applies nothing, even after a later change.
    set(&mut doc, user, false, "off-1").unwrap();
    assert!(setting(&doc));
    set(&mut doc, user, false, "off-2").unwrap();
    assert!(!setting(&doc));
}

#[test]
fn manager_fallback_chain_setter_validates_replays_once_and_keeps_other_settings() {
    use mast_proto::work_outline::SetManagerFallbackChainParams;
    use mast_proto::{StandingRoleKind, StandingRoleModel};
    let mut doc = doc();
    let item = plain_item(&mut doc, "item-fc", "Project", None);
    let entry = |harness: &str, model: Option<&str>| StandingRoleModel { harness: harness.into(), model: model.map(str::to_owned) };
    let set = |doc: &mut RegistryDoc, kind, chain: Vec<StandingRoleModel>, op: &str| {
        apply_as(doc, kind, WorkOutlineMutation::SetManagerFallbackChain(SetManagerFallbackChainParams {
            work_item_id: item.clone(), fallback_chain: chain, operation_id: op.into(),
        }))
    };
    let current = |doc: &RegistryDoc| snap(doc).standing_role(StandingRoleKind::Manager, &item).map(|r| r.fallback_chain.clone());
    let user = WorkOutlineActorKind::User;

    assert_eq!(set(&mut doc, user, vec![entry("codex", None)], "early").unwrap_err().code, WorkOutlineErrorCode::Invalid, "not a project");
    apply(&mut doc, WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: item.clone(),
        changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: "mark".into(),
    })).unwrap();
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        assert_eq!(set(&mut doc, kind, vec![entry("codex", None)], "agent").unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    }
    assert_eq!(set(&mut doc, user, vec![entry("", None)], "empty").unwrap_err().code, WorkOutlineErrorCode::Invalid);
    assert_eq!(set(&mut doc, user, vec![entry("claude_code", None)], "typo").unwrap_err().code, WorkOutlineErrorCode::Invalid, "unknown harness");
    let nine: Vec<_> = (0..9).map(|_| entry("codex", None)).collect();
    assert_eq!(set(&mut doc, user, nine, "nine").unwrap_err().code, WorkOutlineErrorCode::Invalid, "more than 8 entries");
    assert_eq!(current(&doc), None);

    let chain = vec![entry("codex", None), entry("claude-code", Some("claude-sonnet-5-5"))];
    set(&mut doc, user, chain.clone(), "fc-1").unwrap();
    assert_eq!(current(&doc), Some(chain.clone()));
    set(&mut doc, user, Vec::new(), "fc-2").unwrap();
    assert_eq!(current(&doc), Some(Vec::new()), "an empty chain turns the fallback off");
    set(&mut doc, user, chain, "fc-1").unwrap();
    assert_eq!(current(&doc), Some(Vec::new()), "a retried operation applies once");
}

#[test]
fn legacy_model_mutations_dispatch_once_and_change_watch_content() {
    use mast_proto::{FieldSetting, LaunchRole};
    let mut doc = doc();
    let project = plain_item(&mut doc, "legacy-project", "Project", None);
    apply(&mut doc, WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: project.clone(),
        changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: "mark".into(),
    })).unwrap();
    for wire in [
        json!({"op":"setWorkerContextWindow","spaceId":SPACE,"tokens":0,"operationId":"window"}),
        json!({"op":"setRoleDefaultModel","spaceId":SPACE,"role":"worker","model":"m","operationId":"model"}),
        json!({"op":"setManagerWorkerModel","workItemId":project,"workerModel":{"harness":"claude-code","model":"p"},"operationId":"project-model"}),
    ] {
        let mutation: WorkOutlineMutation = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&mutation).unwrap(), wire);
        let err = apply_as(&mut doc, WorkOutlineActorKind::Agent, mutation.clone()).unwrap_err();
        assert_eq!(err.code, WorkOutlineErrorCode::Unauthorized);
        let before = snap(&doc);
        let batches = doc.batches_written();
        apply(&mut doc, mutation.clone()).unwrap();
        assert!(!snap(&doc).same_content_as(&before));
        apply(&mut doc, mutation).unwrap();
        assert_eq!(doc.batches_written(), batches + 1);
    }
    let snapshot = snap(&doc);
    let space = snapshot.space_settings.role_model_defaults.get(LaunchRole::Worker).unwrap();
    assert_eq!(space.context_window, FieldSetting::Auto);
    assert_eq!(space.model, claude("m"));
    assert_eq!(snapshot.item(&project).unwrap().model_defaults.get(LaunchRole::Worker).unwrap().model, claude("p"));
}
