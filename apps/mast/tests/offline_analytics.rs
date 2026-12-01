#![cfg(unix)]
#![allow(clippy::disallowed_methods)] // The integration test invokes the built CLI.
#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

use mast_engine::{
    EngineCore, EngineProfile, HarnessRegistry,
    analytics::{
        bundle,
        export::export_local_with_gaps,
        report::compare_bundles,
        schema::{Build, ClassSource, Gap, GapKind, OutcomeProjection, OutcomeSource, TaskEvidence},
    },
    model_fit::{AttemptEnd, ModelFitLedger, RunRecord, RunUsage},
};
use mast_proto::{
    ComplexityTier, FieldPatch, TaskClass, TaskDomain, TaskRole, UpdateWorkItemParams,
    WorkItemChanges, WorkItemTaskSpec, WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation,
};
use std::{fs, process::Command, sync::Arc};

#[tokio::test(flavor = "multi_thread")]
async fn analytics_export_uses_the_local_snapshot_without_starting_mast() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let core = EngineCore::assemble_with_profile(
        EngineProfile::local(&data).unwrap(),
        Arc::new(HarnessRegistry::new()),
        mast_proto::HarnessId::Mock,
        None,
    )
    .unwrap();
    core.workspace
        .create_space(
            "fixture-space",
            &core.device_id,
            root.path().to_str().unwrap(),
            None,
            false,
        )
        .unwrap();
    core.workspace
        .create_chat("fixture-chat", Some("fixture-space"), None, None, None)
        .unwrap();
    let item_id = core
        .workspace
        .ensure_chat_work_item("fixture-chat")
        .unwrap();
    let task_class = TaskClass {
        role: TaskRole::Implementer,
        domain: TaskDomain::MechanicalRefactor,
        complexity: ComplexityTier::Standard,
    };
    core.workspace
        .work_outline_mutate(
            &WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
                work_item_id: item_id.clone(),
                operation_id: "fixture-task-spec".into(),
                changes: WorkItemChanges {
                    task_spec: FieldPatch::Set(WorkItemTaskSpec {
                        task_class,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            }),
            &WorkOutlineActor {
                kind: WorkOutlineActorKind::User,
                device_id: core.device_id.clone(),
                chat_id: None,
                message_id: None,
            },
            &[],
        )
        .unwrap();
    core.workspace
        .create_chat("unclassified-chat", Some("fixture-space"), None, None, None)
        .unwrap();
    let unclassified_id = core
        .workspace
        .ensure_chat_work_item("unclassified-chat")
        .unwrap();
    core.workspace.persist_registry_now().unwrap();
    let device_id = core.device_id.clone();
    drop(core);
    let profile = data.join("profiles").join("local");
    let stores = ["docs.sqlite3", "token-usage.sqlite3"].map(|name| profile.join(name));
    let before = stores.each_ref().map(|path| fs::read(path).unwrap());

    // A child that tries to discover a provider executable cannot find one.
    let output = root.path().join("bundle");
    let result = Command::new(env!("CARGO_BIN_EXE_mast"))
        .args(["analytics", "export", "--output"])
        .arg(&output)
        .current_dir(root.path())
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", root.path())
        .env("MAST_DATA_DIR", &data)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let bundle = bundle::read(&output).unwrap();
    assert_eq!(bundle.manifest.instance_id, device_id);
    let chat = |id| {
        bundle
            .snapshot
            .chats
            .iter()
            .find(|chat| chat.id == id)
            .unwrap()
    };
    let item = |id| {
        bundle
            .snapshot
            .work_items
            .iter()
            .find(|item| item.id == id)
            .unwrap()
    };
    assert_eq!(chat("fixture-chat").role, Some(TaskRole::Implementer));
    let recorded = item(item_id.as_str()).class.as_ref().unwrap();
    assert_eq!(recorded.class, task_class);
    assert_eq!(recorded.source, ClassSource::Recorded);
    assert_eq!(chat("unclassified-chat").role, None);
    assert!(item(unclassified_id.as_str()).class.is_none());
    assert_eq!(
        stores.each_ref().map(|path| fs::read(path).unwrap()),
        before
    );
    assert!(!data.join("logs").exists());
    assert_eq!(
        fs::read_to_string(data.join("device-id")).unwrap().trim(),
        device_id
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn analytics_export_projects_the_ledger_and_repeats_exactly_from_one_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let core = EngineCore::assemble_with_profile(
        EngineProfile::local(&data).unwrap(),
        Arc::new(HarnessRegistry::new()),
        mast_proto::HarnessId::Mock,
        None,
    )
    .unwrap();
    core.workspace
        .create_space(
            "fixture-space",
            &core.device_id,
            root.path().to_str().unwrap(),
            None,
            false,
        )
        .unwrap();
    core.workspace
        .create_chat("fixture-chat", Some("fixture-space"), None, None, None)
        .unwrap();
    let item_id = core
        .workspace
        .ensure_chat_work_item("fixture-chat")
        .unwrap();
    core.workspace.persist_registry_now().unwrap();
    let device_id = core.device_id.clone();
    drop(core);
    let profile = data.join("profiles").join("local");
    let export = |name: &str| {
        let output = root.path().join(name);
        let result = Command::new(env!("CARGO_BIN_EXE_mast"))
            .args(["analytics", "export", "--output"])
            .arg(&output)
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("PATH", root.path())
            .env("MAST_DATA_DIR", &data)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        bundle::read(&output).unwrap()
    };

    // The engine creates an empty ledger, so nothing is invented and no gap is raised.
    let bare = export("bare");
    assert!(bare.snapshot.outcomes.is_empty());
    assert!(!bare.snapshot.gaps.iter().any(|g| g.kind == GapKind::OutcomeProjectionUnavailable));

    let ledger = ModelFitLedger::open(&profile).unwrap();
    for record in ["attempt-one", "attempt-two"] {
        let class = TaskClass {
            role: TaskRole::Implementer,
            domain: TaskDomain::MechanicalRefactor,
            complexity: ComplexityTier::Standard,
        };
        assert!(
            ledger
                .record_run(&RunRecord {
                    record_id: record.into(),
                    work_item_id: item_id.to_string(),
                    chat_id: "fixture-chat".into(),
                    parent_chat_id: None,
                    at_start: 1,
                    at_end: 2,
                    task_class: class,
                    harness: "claudeCode".into(),
                    model: Some("haiku".into()),
                    version: None,
                    effort: None,
                    tier: None,
                    context_window_tokens: None,
                    peak_context_tokens: None,
                    usage: Some(RunUsage { input: Some(10), turns: 1, ..Default::default() }),
                    end: AttemptEnd::Reported("0123456".into()),
                    canary: false,
                    experiment_pinned: false,
                    link: None,
                    launch_role: Some("implementer".into()),
                })
                .unwrap()
        );
    }
    drop(ledger);

    let first = export("first");
    let second = export("second");
    assert_eq!(first.manifest.instance_id, device_id);
    assert_eq!(second.manifest.instance_id, device_id);
    assert!(!first.snapshot.gaps.iter().any(|g| g.kind == GapKind::OutcomeProjectionUnavailable));
    assert_eq!(first.snapshot.outcomes.len(), 1);
    let outcome = &first.snapshot.outcomes[0];
    assert!(outcome.observation_id.starts_with(&format!("ledger:{device_id}:")));
    assert_eq!(outcome.item_id.as_deref(), Some(item_id.as_str()));
    assert_eq!(outcome.role, Some(TaskRole::Implementer));
    // No price store, so cost is unknown rather than zero.
    assert_eq!(outcome.cost_usd_micros, None);
    assert_eq!(first.snapshot.outcomes, second.snapshot.outcomes);
    assert_eq!(first.snapshot.gaps, second.snapshot.gaps);
    assert_eq!(first.manifest.counts, second.manifest.counts);

    // Reading the second export alongside the first changes nothing.
    let alone = compare_bundles(&[root.path().join("first")]).unwrap();
    let both = compare_bundles(&[root.path().join("first"), root.path().join("second")]).unwrap();
    assert_eq!(serde_json::to_vec(&alone.cohorts).unwrap(), serde_json::to_vec(&both.cohorts).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn export_fills_task_evidence_from_the_registry_but_never_refills_a_conflict() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let core = EngineCore::assemble_with_profile(
        EngineProfile::local(&data).unwrap(),
        Arc::new(HarnessRegistry::new()),
        mast_proto::HarnessId::Mock,
        None,
    )
    .unwrap();
    core.workspace
        .create_space("fixture-space", &core.device_id, root.path().to_str().unwrap(), None, false)
        .unwrap();
    let mut items = Vec::new();
    for (chat, title, branch) in [
        ("steady-chat", "W5-T13 steady", "work/registry-steady"),
        ("split-chat", "W5-T14 split", "work/registry-split"),
    ] {
        core.workspace
            .create_chat(chat, Some("fixture-space"), None, None, None)
            .unwrap();
        core.workspace.rename_chat(chat, title).unwrap();
        core.workspace.set_chat_branch(chat, branch).unwrap();
        items.push(core.workspace.ensure_chat_work_item(chat).unwrap());
    }
    core.workspace.persist_registry_now().unwrap();
    let device_id = core.device_id.clone();
    drop(core);
    let profile = data.join("profiles").join("local");
    let row = |id: &str, item: &str| OutcomeProjection {
        observation_id: id.into(),
        item_id: Some(item.into()),
        evidence: TaskEvidence::default(),
        class: None,
        role: Some(TaskRole::Implementer),
        build: Build::default(),
        source: OutcomeSource::Ledger,
        accepted: None,
        landed: None,
        review_rounds: None,
        reopens: None,
        repair_rounds: None,
        integrated_green_ms: None,
        stronger_model_escalations: None,
        quota: None,
        cost_usd_micros: None,
    };
    let conflict = Gap {
        kind: GapKind::ConflictingOutcome,
        subject_id: Some(items[1].to_string()),
    };
    let output = root.path().join("bundle");
    export_local_with_gaps(
        &output,
        &device_id,
        &profile.join("docs.sqlite3"),
        &profile.join("token-usage.sqlite3"),
        Some(vec![row("o-steady", items[0].as_str()), row("o-split", items[1].as_str())]),
        vec![conflict.clone()],
    )
    .unwrap();
    let read = bundle::read(&output).unwrap();
    let outcome = |id: &str| read.snapshot.outcomes.iter().find(|o| o.observation_id == id).unwrap();
    // The registry supplies the task code and branch the ledger left empty.
    assert_eq!(outcome("o-steady").evidence.w_task.as_deref(), Some("W5-T13"));
    assert_eq!(outcome("o-steady").evidence.branch.as_deref(), Some("work/registry-steady"));
    // A conflicted branch stays unknown; only the task code is filled.
    assert_eq!(outcome("o-split").evidence.w_task.as_deref(), Some("W5-T14"));
    assert_eq!(outcome("o-split").evidence.branch, None);
    // Gaps from the projection reach the bundle.
    assert!(read.snapshot.gaps.contains(&conflict));
}
