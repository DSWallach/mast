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
        archive_workers_after_days: Some(3), user_mast_mcp_in_chats: None, operation_id: "worker-settings".into(),
    })).unwrap();
    let settings = snap(&doc).space_settings;
    assert!(settings.worker_worktrees);
    assert_eq!(settings.merged_pr_completion, Some(MergedPrCompletion::Ask));
    assert_eq!(settings.archive_workers_after_days, Some(3));
    assert_eq!(doc.work_outline_snapshot(OFF_SPACE, true).space_settings, defaults);
    apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(SetWorkerAutomationParams {
        space_id: SPACE.into(), field: Some(mast_proto::work_outline::WorkerAutomationField::Worktrees),
        worker_worktrees: false, merged_pr_completion: None, archive_workers_after_days: None,
        user_mast_mcp_in_chats: None, operation_id: "worker-worktrees-off".into(),
    })).unwrap();
    let settings = snap(&doc).space_settings;
    assert!(!settings.worker_worktrees);
    assert_eq!(settings.merged_pr_completion, Some(MergedPrCompletion::Ask));
    assert_eq!(settings.archive_workers_after_days, Some(3));
}

#[test]
fn user_mast_mcp_setting_defaults_off_and_only_its_field_writes_it() {
    use mast_proto::work_outline::{SetWorkerAutomationParams, WorkerAutomationField};
    let mut doc = doc();
    assert!(!doc.keep_user_mast_servers(SPACE));
    assert!(!snap(&doc).space_settings.user_mast_mcp_in_chats);
    let params = |field, keep, op: &str| SetWorkerAutomationParams {
        space_id: SPACE.into(), field, worker_worktrees: true, merged_pr_completion: None,
        archive_workers_after_days: None, user_mast_mcp_in_chats: keep, operation_id: op.into(),
    };
    apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(params(Some(WorkerAutomationField::UserMastMcp), Some(true), "keep-mast-mcp"))).unwrap();
    let settings = snap(&doc).space_settings;
    assert!(doc.keep_user_mast_servers(SPACE));
    assert!(!doc.keep_user_mast_servers("absent-space"));
    assert!(settings.user_mast_mcp_in_chats);
    assert!(!settings.worker_worktrees, "only the named field is written");
    // A whole-row write from a client that predates the field keeps it.
    apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(params(None, None, "older-client"))).unwrap();
    let settings = snap(&doc).space_settings;
    assert!(settings.user_mast_mcp_in_chats);
    assert!(settings.worker_worktrees);
    assert!(apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(params(Some(WorkerAutomationField::UserMastMcp), None, "missing"))).is_err());
    apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(params(Some(WorkerAutomationField::UserMastMcp), Some(false), "drop-mast-mcp"))).unwrap();
    assert!(!doc.keep_user_mast_servers(SPACE));
    assert!(!snap(&doc).space_settings.user_mast_mcp_in_chats);
}

#[test]
fn worker_context_window_defaults_to_200k_for_existing_spaces_and_zero_turns_it_off() {
    use mast_proto::work_outline::SetWorkerAutomationParams;
    let mut doc = doc();
    // A Space without a settings row, and one whose row predates the field.
    assert_eq!(snap(&doc).space_settings.worker_context_window, Some(200_000));
    apply(&mut doc, WorkOutlineMutation::SetWorkerAutomation(SetWorkerAutomationParams {
        space_id: SPACE.into(), field: None, worker_worktrees: true,
        merged_pr_completion: None, archive_workers_after_days: None,
        user_mast_mcp_in_chats: None, operation_id: "older-row".into(),
    })).unwrap();
    assert_eq!(snap(&doc).space_settings.worker_context_window, Some(200_000));
    let row = |value: serde_json::Value| -> RegistryRow {
        serde_json::from_value(json!({
            "kind": KIND_WORK_OUTLINE_SPACE_SETTINGS, "id": SPACE,
            "fields": { "workerContextWindow": value },
        })).unwrap()
    };
    assert_eq!(decode_space_settings(Some(&row(json!(128_000)))).worker_context_window, Some(128_000));
    assert_eq!(decode_space_settings(Some(&row(json!(0)))).worker_context_window, None);
    assert_eq!(decode_space_settings(Some(&row(json!("junk")))).worker_context_window, Some(200_000));
}

#[test]
fn worker_context_window_setter_stores_default_as_null_and_no_cap_as_zero() {
    use mast_proto::work_outline::SetWorkerContextWindowParams;
    let set = |doc: &mut RegistryDoc, tokens: Option<u64>, key: &str| {
        apply(doc, WorkOutlineMutation::SetWorkerContextWindow(SetWorkerContextWindowParams {
            space_id: SPACE.into(), tokens, operation_id: key.into(),
        }))
    };
    let window = |doc: &RegistryDoc| snap(doc).space_settings.worker_context_window;
    let mut doc = doc();

    // Default on a Space without a row writes nothing.
    set(&mut doc, None, "default-first").unwrap();
    assert_eq!(window(&doc), Some(200_000));

    set(&mut doc, Some(0), "no-cap").unwrap();
    assert_eq!(window(&doc), None);
    // Replaying the same operation is harmless.
    set(&mut doc, Some(0), "no-cap").unwrap();
    assert_eq!(window(&doc), None);

    set(&mut doc, Some(128_000), "size").unwrap();
    assert_eq!(window(&doc), Some(128_000));

    set(&mut doc, None, "default-again").unwrap();
    assert_eq!(window(&doc), Some(200_000));
    // The other settings of the row are untouched.
    assert!(!snap(&doc).space_settings.worker_worktrees);

    // Only the offered sizes, never an arbitrary count.
    assert_eq!(set(&mut doc, Some(150_000), "odd").unwrap_err().code, WorkOutlineErrorCode::Invalid);
    assert_eq!(window(&doc), Some(200_000));
    let unknown_space = apply(&mut doc, WorkOutlineMutation::SetWorkerContextWindow(SetWorkerContextWindowParams {
        space_id: "no-such-space".into(), tokens: Some(0), operation_id: "other".into(),
    }));
    assert_eq!(unknown_space.unwrap_err().code, WorkOutlineErrorCode::NotFound);
}

#[test]
fn worker_context_window_setter_is_user_only() {
    use mast_proto::work_outline::SetWorkerContextWindowParams;
    let mut doc = doc();
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        let refused = apply_as(&mut doc, kind, WorkOutlineMutation::SetWorkerContextWindow(SetWorkerContextWindowParams {
            space_id: SPACE.into(), tokens: Some(0), operation_id: format!("agent-{kind:?}"),
        }));
        assert_eq!(
            refused.unwrap_err().code,
            WorkOutlineErrorCode::Unauthorized,
            "{kind:?} must not change the window"
        );
    }
    assert_eq!(snap(&doc).space_settings.worker_context_window, Some(200_000));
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

/// The hand-off loop reads the limit straight from the settings row; it must
/// match the full snapshot for every stored shape, pending or synced, and for
/// Spaces that are gone.
#[test]
fn coordinator_handoff_tokens_read_matches_the_snapshot() {
    use crate::registry::tests::server_round;
    use mast_proto::work_outline::SetCoordinatorHandoffTokensParams;
    let set = |doc: &mut RegistryDoc, tokens: Option<u64>, key: &str| {
        apply(doc, WorkOutlineMutation::SetCoordinatorHandoffTokens(SetCoordinatorHandoffTokensParams {
            space_id: SPACE.into(), tokens, operation_id: key.into(),
        }))
        .unwrap();
    };
    let same = |doc: &RegistryDoc, space: &str, why: &str| {
        let full = doc.work_outline_snapshot(space, true).space_settings.coordinator_handoff_tokens;
        assert_eq!(doc.space_coordinator_handoff_tokens(space), full, "{why} ({space})");
        full
    };
    let mut doc = doc();
    let mut peer = RegistryDoc::new("dev-b");
    let mut server = std::collections::HashMap::new();
    let mut seq = 0;
    assert_eq!(same(&doc, SPACE, "absent row"), 250_000);
    assert_eq!(same(&doc, "sp-unknown", "unknown Space"), 250_000);
    for (tokens, key, want) in [
        (Some(400_000), "count", 400_000),
        (Some(0), "off", 0),
        (None, "default", 250_000),
        (Some(123_456), "count-again", 123_456),
    ] {
        set(&mut doc, tokens, key);
        assert_eq!(same(&doc, SPACE, &format!("pending {key}")), want);
        server_round(&mut server, &mut seq, &mut [&mut doc, &mut peer]);
        assert_eq!(same(&doc, SPACE, &format!("synced {key}")), want);
        assert_eq!(same(&peer, SPACE, &format!("peer {key}")), want);
    }
    assert_eq!(same(&doc, OFF_SPACE, "other Space"), 250_000);

    // A malformed value falls back the same way in both reads.
    let mut row = doc.overlay_row(KIND_WORK_OUTLINE_SPACE_SETTINGS, SPACE).unwrap();
    seq += 1;
    row.seq = seq;
    row.fields.insert("coordinatorHandoffTokens".into(), json!("lots"));
    let _ = doc.apply_rows(seq, vec![row]);
    same(&doc, SPACE, "malformed value");

    doc.delete_space(SPACE).unwrap();
    assert_eq!(same(&doc, SPACE, "deleted Space"), 250_000);
}

#[test]
fn role_default_model_setter_stores_empty_as_null_and_is_user_only() {
    use mast_proto::work_outline::{DefaultModelRole, SetRoleDefaultModelParams};
    let set = |doc: &mut RegistryDoc, role, model: Option<&str>, key: &str| {
        apply(doc, WorkOutlineMutation::SetRoleDefaultModel(SetRoleDefaultModelParams {
            space_id: SPACE.into(), role, model: model.map(str::to_owned), operation_id: key.into(),
        }))
    };
    let models = |doc: &RegistryDoc| {
        let s = snap(doc).space_settings;
        (s.manager_default_model, s.worker_default_model)
    };
    let mut doc = doc();
    assert_eq!(models(&doc), (None, None));
    let before = doc.batches_written();
    set(&mut doc, DefaultModelRole::Worker, None, "noop").unwrap();
    assert_eq!(doc.batches_written(), before, "clearing an unset role writes nothing");
    set(&mut doc, DefaultModelRole::Worker, Some(" claude-haiku-5-5 "), "w").unwrap();
    assert_eq!(models(&doc), (None, Some("claude-haiku-5-5".into())));
    set(&mut doc, DefaultModelRole::Manager, Some("claude-sonnet-5-5"), "m").unwrap();
    set(&mut doc, DefaultModelRole::Worker, Some("  "), "clear").unwrap();
    assert_eq!(models(&doc), (Some("claude-sonnet-5-5".into()), None));
    assert_eq!(
        set(&mut doc, DefaultModelRole::Worker, Some("bad\nid"), "bad").unwrap_err().code,
        WorkOutlineErrorCode::Invalid
    );
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        let refused = apply_as(&mut doc, kind, WorkOutlineMutation::SetRoleDefaultModel(SetRoleDefaultModelParams {
            space_id: SPACE.into(), role: DefaultModelRole::Worker, model: Some("claude-opus-5-5".into()),
            operation_id: format!("agent-{kind:?}"),
        }));
        assert_eq!(refused.unwrap_err().code, WorkOutlineErrorCode::Unauthorized, "{kind:?}");
    }
    assert_eq!(models(&doc), (Some("claude-sonnet-5-5".into()), None));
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
fn space_role_defaults_mirror_the_legacy_fields_both_ways() {
    use mast_proto::work_outline::{DefaultModelRole, SetRoleDefaultModelParams, SetWorkerContextWindowParams};
    use mast_proto::{FieldSetting, LaunchRole, ReasoningLevel};
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    let settings = |doc: &RegistryDoc| snap(doc).space_settings;

    // A new-style write of a Claude model lands in the legacy field, not twice.
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(claude("claude-haiku-5-5")), "w1").unwrap();
    assert_eq!(settings(&doc).worker_default_model.as_deref(), Some("claude-haiku-5-5"));
    assert!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).is_none_or(|s| s.model.is_inherit()));
    // A legacy write is read back by the new store.
    apply(&mut doc, WorkOutlineMutation::SetRoleDefaultModel(SetRoleDefaultModelParams {
        space_id: SPACE.into(), role: DefaultModelRole::Manager, model: Some("claude-sonnet-5-5".into()),
        operation_id: "legacy-m".into(),
    })).unwrap();
    assert_eq!(settings(&doc).manager_default_model.as_deref(), Some("claude-sonnet-5-5"));
    // Auto takes the legacy cell back to unset; a later legacy write takes it back.
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.model = Some(FieldSetting::Auto), "w-auto").unwrap();
    assert_eq!(settings(&doc).worker_default_model, None);
    assert_eq!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).unwrap().model, FieldSetting::Auto);
    apply(&mut doc, WorkOutlineMutation::SetRoleDefaultModel(SetRoleDefaultModelParams {
        space_id: SPACE.into(), role: DefaultModelRole::Worker, model: Some("claude-opus-5-5".into()),
        operation_id: "legacy-w".into(),
    })).unwrap();
    assert_eq!(settings(&doc).worker_default_model.as_deref(), Some("claude-opus-5-5"));
    assert!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).is_none_or(|s| s.model.is_inherit()));
    // An agent-side legacy write is still refused.
    let refused = apply_as(&mut doc, WorkOutlineActorKind::Agent, WorkOutlineMutation::SetRoleDefaultModel(SetRoleDefaultModelParams {
        space_id: SPACE.into(), role: DefaultModelRole::Worker, model: Some("x".into()), operation_id: "agent".into(),
    }));
    assert_eq!(refused.unwrap_err().code, WorkOutlineErrorCode::Unauthorized);

    // The worker window: an offered size lives in the legacy field, any other
    // size is refused, and `auto` lives in the new one.
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Value(128_000)), "win-1").unwrap();
    assert_eq!(settings(&doc).worker_context_window, Some(128_000));
    let unlisted = role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Value(333_000)), "win-x");
    assert_eq!(unlisted.unwrap_err().code, WorkOutlineErrorCode::Invalid);
    assert_eq!(settings(&doc).worker_context_window, Some(128_000), "a refused size changes nothing");
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Auto), "win-2").unwrap();
    assert_eq!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).unwrap().context_window, FieldSetting::Auto);
    apply(&mut doc, WorkOutlineMutation::SetWorkerContextWindow(SetWorkerContextWindowParams {
        space_id: SPACE.into(), tokens: Some(64_000), operation_id: "legacy-win".into(),
    })).unwrap();
    assert_eq!(settings(&doc).worker_context_window, Some(64_000));
    assert!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).is_none_or(|s| s.context_window.is_inherit()));

    // Effort and dismissal keep to their own role.
    role_default(&mut doc, user, None, LaunchRole::Reviewer, |p| p.effort = Some(FieldSetting::Value(ReasoningLevel::High)), "eff").unwrap();
    let after = settings(&doc);
    assert_eq!(after.role_model_defaults.get(LaunchRole::Reviewer).unwrap().effort, FieldSetting::Value(ReasoningLevel::High));
    assert!(after.role_model_defaults.get(LaunchRole::Worker).is_none_or(|s| s.effort.is_inherit()));
}

/// The legacy window cell reads the built-in size whether or not anyone saved
/// it, so a saved built-in size lives in the role's own cell, where the panel
/// can tell it from a Space where nobody set one. The legacy cell still reads
/// that size, as older builds see it.
#[test]
fn a_saved_built_in_worker_window_is_kept_apart_from_an_unset_one() {
    use mast_proto::{FieldSetting, LaunchRole};
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    let settings = |doc: &RegistryDoc| snap(doc).space_settings;
    assert!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).is_none(), "nothing saved yet");
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Value(200_000)), "win-200k").unwrap();
    assert_eq!(settings(&doc).worker_context_window, Some(200_000));
    assert_eq!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).unwrap().context_window, FieldSetting::Value(200_000));
    // Another size moves back to the legacy cell and releases the role's.
    role_default(&mut doc, user, None, LaunchRole::Worker, |p| p.context_window = Some(FieldSetting::Value(500_000)), "win-500k").unwrap();
    assert_eq!(settings(&doc).worker_context_window, Some(500_000));
    assert!(settings(&doc).role_model_defaults.get(LaunchRole::Worker).is_none_or(|s| s.context_window.is_inherit()));
}

#[test]
fn a_role_default_operation_applies_once_even_after_a_later_change() {
    use mast_proto::LaunchRole;
    let mut doc = doc();
    let user = WorkOutlineActorKind::User;
    let model = |doc: &RegistryDoc| snap(doc).space_settings.manager_default_model;
    role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(claude("a")), "op-1").unwrap();
    role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(claude("b")), "op-2").unwrap();
    let before = doc.batches_written();
    role_default(&mut doc, user, None, LaunchRole::Manager, |p| p.model = Some(claude("a")), "op-1").unwrap();
    assert_eq!(model(&doc).as_deref(), Some("b"), "the replay changes nothing");
    assert_eq!(doc.batches_written(), before);
}

#[test]
fn item_and_project_role_defaults_are_stored_per_role_and_a_project_worker_model_is_the_managers() {
    use mast_proto::{FieldSetting, LaunchRole, ReasoningLevel, StandingRoleKind};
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
    let manager_model = |doc: &RegistryDoc| {
        snap(doc).standing_role(StandingRoleKind::Manager, &item).and_then(|r| r.worker_model.clone())
    };
    assert_eq!(manager_model(&doc).and_then(|m| m.model).as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(view(&doc).get(LaunchRole::Reviewer).unwrap().effort, FieldSetting::Value(ReasoningLevel::High));
    assert!(view(&doc).get(LaunchRole::Worker).is_none_or(|s| s.model.is_inherit()), "stored once, in the Manager's field");
    // Inherit clears it; Auto is the new store's alone.
    role_default(&mut doc, user, Some(&item), LaunchRole::Worker, |p| p.model = Some(FieldSetting::Inherit), "i3").unwrap();
    assert_eq!(manager_model(&doc), None);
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

    // The legacy direction: an agent's Manager worker-model write is refused
    // and leaves `auto`; a user's takes the cell back so its value resolves.
    let legacy = |doc: &mut RegistryDoc, kind, op: &str| {
        apply_as(doc, kind, WorkOutlineMutation::SetManagerWorkerModel(mast_proto::work_outline::SetManagerWorkerModelParams {
            work_item_id: item.clone(),
            worker_model: Some(mast_proto::StandingRoleModel { harness: "claude-code".into(), model: Some("claude-opus-5-5".into()) }),
            operation_id: op.into(),
        }))
    };
    assert_eq!(legacy(&mut doc, WorkOutlineActorKind::Agent, "agent-wm").unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    assert_eq!(view(&doc).get(LaunchRole::Worker).unwrap().model, FieldSetting::Auto);
    legacy(&mut doc, user, "user-wm").unwrap();
    assert!(view(&doc).get(LaunchRole::Worker).is_none_or(|s| s.model.is_inherit()));
    let resolved = mast_proto::resolve(&snap(&doc), &item, LaunchRole::Worker, &mast_proto::ExplicitChoice::default());
    assert_eq!(resolved.model.value.and_then(|m| m.model).as_deref(), Some("claude-opus-5-5"));
    assert_eq!(resolved.model.source, mast_proto::FieldSource::Project { id: item.clone() });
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
fn manager_worker_model_setter_keeps_read_only_replays_once_and_clears_to_default() {
    use mast_proto::work_outline::{SetManagerReadOnlyParams, SetManagerWorkerModelParams};
    use mast_proto::{StandingRoleKind, StandingRoleModel};
    let mut doc = doc();
    let item = plain_item(&mut doc, "item-wm", "Project", None);
    let model = |name: &str| StandingRoleModel { harness: "claude-code".into(), model: Some(name.into()) };
    let set = |doc: &mut RegistryDoc, kind, worker_model: Option<StandingRoleModel>, op: &str| {
        apply_as(doc, kind, WorkOutlineMutation::SetManagerWorkerModel(SetManagerWorkerModelParams {
            work_item_id: item.clone(), worker_model, operation_id: op.into(),
        }))
    };
    let current = |doc: &RegistryDoc| snap(doc).standing_role(StandingRoleKind::Manager, &item).and_then(|r| r.worker_model.clone());
    let user = WorkOutlineActorKind::User;

    assert_eq!(set(&mut doc, user, Some(model("a")), "early").unwrap_err().code, WorkOutlineErrorCode::Invalid, "not a project");
    apply(&mut doc, WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: item.clone(),
        changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: "mark".into(),
    })).unwrap();
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        assert_eq!(set(&mut doc, kind, Some(model("a")), "agent").unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    }
    let empty = StandingRoleModel { harness: String::new(), model: None };
    assert_eq!(set(&mut doc, user, Some(empty), "bad").unwrap_err().code, WorkOutlineErrorCode::Invalid);
    let typo = StandingRoleModel { harness: "claude_code".into(), model: None };
    assert_eq!(set(&mut doc, user, Some(typo), "typo").unwrap_err().code, WorkOutlineErrorCode::Invalid, "unknown harness");
    assert_eq!(current(&doc), None);

    apply(&mut doc, WorkOutlineMutation::SetManagerReadOnly(SetManagerReadOnlyParams {
        work_item_id: item.clone(), read_only: false, operation_id: "ro".into(),
    })).unwrap();
    set(&mut doc, user, Some(model("opus")), "wm-1").unwrap();
    assert_eq!(current(&doc), Some(model("opus")));
    assert_eq!(snap(&doc).standing_role(StandingRoleKind::Manager, &item).unwrap().read_only, Some(false), "read-only survives");
    set(&mut doc, user, None, "wm-2").unwrap();
    assert_eq!(current(&doc), None, "cleared to the built-in default");
    set(&mut doc, user, Some(model("opus")), "wm-1").unwrap();
    assert_eq!(current(&doc), None, "a retried operation applies once");
}

#[test]
fn manager_fallback_chain_setter_validates_replays_once_and_keeps_other_settings() {
    use mast_proto::work_outline::{SetManagerFallbackChainParams, SetManagerWorkerModelParams};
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

    apply(&mut doc, WorkOutlineMutation::SetManagerWorkerModel(SetManagerWorkerModelParams {
        work_item_id: item.clone(), worker_model: Some(entry("claude-code", Some("opus"))), operation_id: "wm".into(),
    })).unwrap();
    let chain = vec![entry("codex", None), entry("claude-code", Some("claude-sonnet-5-5"))];
    set(&mut doc, user, chain.clone(), "fc-1").unwrap();
    assert_eq!(current(&doc), Some(chain.clone()));
    let role = snap(&doc).standing_role(StandingRoleKind::Manager, &item).unwrap().clone();
    assert_eq!(role.worker_model, Some(entry("claude-code", Some("opus"))), "the worker model survives");
    set(&mut doc, user, Vec::new(), "fc-2").unwrap();
    assert_eq!(current(&doc), Some(Vec::new()), "an empty chain turns the fallback off");
    set(&mut doc, user, chain, "fc-1").unwrap();
    assert_eq!(current(&doc), Some(Vec::new()), "a retried operation applies once");
}
