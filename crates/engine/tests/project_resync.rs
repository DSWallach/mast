//! Documentation re-sync (Release 1) against a real offline engine: the
//! aligned no-op, review before any write, decline, approve, stale approval,
//! and a retried apply landing exactly once. The model step is a counting
//! fake; nothing here starts a harness or touches a real home directory.

#![allow(clippy::disallowed_methods)] // spawn sites here are tests/build scripts (post-mortem P3)
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mast_engine::project_resync::ModelStep;
use mast_engine::{EngineCore, HarnessRegistry};
use mast_proto::{ArtifactView, HarnessId, derive_id, roles};
use mast_rpc::{RpcClient, methods};
use serde_json::{Value, json};

const SPACE: &str = "space-1";

fn git(dir: &Path, args: &[&str]) {
    let output = mast_harness::git_command().arg("-C").arg(dir).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

struct Rig {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    core: EngineCore,
    client: RpcClient,
    space_path: PathBuf,
    project: String,
    plan_id: String,
    calls: Arc<AtomicUsize>,
    /// What the fake model answers with next.
    answer: Arc<std::sync::Mutex<String>>,
    /// Every prompt the fake model was given.
    prompts: Arc<std::sync::Mutex<Vec<String>>>,
    pause: Arc<Pause>,
}

/// Holds the fake model mid-call so a test can act while a check is in flight.
#[derive(Default)]
struct Pause {
    armed: std::sync::atomic::AtomicBool,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

fn no_change() -> String {
    json!({"summary": "", "evidence": [], "questions": [], "newPlan": null}).to_string()
}

fn proposal(new_plan: &str) -> String {
    json!({"summary": "Two Cargo slots, not one", "evidence": ["David answered Q-3 on revision 1"],
           "questions": [], "newPlan": new_plan})
    .to_string()
}

async fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let space_path = root.join("project");
    std::fs::create_dir_all(&space_path).unwrap();
    git(&space_path, &["init", "-q", "-b", "main"]);
    git(&space_path, &["config", "user.email", "t@example.com"]);
    git(&space_path, &["config", "user.name", "t"]);
    std::fs::write(space_path.join("README.md"), "readme\n").unwrap();
    git(&space_path, &["add", "README.md"]);
    git(&space_path, &["commit", "-q", "-m", "root"]);
    let calls = Arc::new(AtomicUsize::new(0));
    let answer = Arc::new(std::sync::Mutex::new(no_change()));
    let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let pause = Arc::new(Pause::default());
    let (core, client) = connect(&root, &calls, &answer, &prompts, &pause);
    client
        .call(methods::MUTATE, json!({"op": "createSpace", "spaceId": SPACE, "deviceId": core.device_id, "path": space_path.to_string_lossy()}))
        .await
        .unwrap();
    client
        .call(methods::WORK_OUTLINE_MUTATE, json!({"op": "createWorkItem", "spaceId": SPACE, "title": "Project", "operationId": "resync-project"}))
        .await
        .unwrap();
    let project = derive_id("resync-project", roles::ITEM);
    client
        .call(methods::WORK_OUTLINE_MUTATE, json!({"op": "updateWorkItem", "workItemId": project, "changes": {"isProject": true}, "operationId": "resync-project-flag"}))
        .await
        .unwrap();
    std::fs::write(space_path.join("plan.md"), "# Plan\n\nOne Cargo slot.\n").unwrap();
    let registered: Value = client
        .call(methods::ARTIFACT_REGISTER, json!({"spaceId": SPACE, "workItemId": project, "path": "plan.md", "role": "plan"}))
        .await
        .unwrap();
    let plan_id = registered["artifactId"].as_str().unwrap().to_owned();
    client.call(methods::ARTIFACT_PIN, json!({"artifactId": plan_id, "pinned": true})).await.unwrap();
    Rig { _tmp: tmp, root, core, client, space_path, project, plan_id, calls, answer, prompts, pause }
}

/// An engine over `root/data` whose re-sync model step is the counting fake.
fn connect(
    root: &Path,
    calls: &Arc<AtomicUsize>,
    answer: &Arc<std::sync::Mutex<String>>,
    prompts: &Arc<std::sync::Mutex<Vec<String>>>,
    pause: &Arc<Pause>,
) -> (EngineCore, RpcClient) {
    let core = EngineCore::assemble(&root.join("data"), Arc::new(HarnessRegistry::new()), HarnessId::Mock, None)
        .expect("engine core assembles");
    let model: ModelStep = {
        let (calls, answer, prompts, pause) = (calls.clone(), answer.clone(), prompts.clone(), pause.clone());
        Arc::new(move |prompt: String| {
            calls.fetch_add(1, Ordering::SeqCst);
            prompts.lock().unwrap().push(prompt);
            let reply = answer.lock().unwrap().clone();
            let pause = pause.clone();
            Box::pin(async move {
                if pause.armed.swap(false, Ordering::SeqCst) {
                    pause.started.notify_one();
                    pause.release.notified().await;
                }
                Ok(reply)
            })
        })
    };
    let service = Arc::try_unwrap(core.rpc_service()).ok().expect("sole owner").with_resync_model(model);
    let client = mast_rpc::memory_client(Arc::new(service));
    (core, client)
}

/// Stop the engine, rewrite the saved job the way an interrupted run leaves
/// it, and start a new engine over the same data.
async fn restart_with_job(rig: Rig, edit: impl FnOnce(&mut Value)) -> Rig {
    let Rig { _tmp, root, core, client, space_path, project, plan_id, calls, answer, prompts, pause } = rig;
    let saved: Value = client
        .call(methods::READ_PROJECT_DOCUMENT_INVENTORY, json!({"spaceId": SPACE, "projectId": project}))
        .await
        .unwrap();
    let mut row = saved["inventory"].clone();
    edit(&mut row);
    let row: mast_proto::project_document_inventory::DocumentationInventory = serde_json::from_value(row).unwrap();
    core.workspace.flush();
    core.shutdown().await;
    drop(client);
    drop(core);
    let org = std::env::var("MAST_ORG_ID").unwrap_or_else(|_| mast_engine::DEFAULT_ORG_ID.into());
    let user = std::env::var("MAST_USER_ID").unwrap_or_else(|_| mast_engine::DEFAULT_USER_ID.into());
    let profile = mast_engine::EngineProfile::development(&root.join("data"), &org, &user);
    let storage = mast_sync::DocsStore::open(profile.store_root()).unwrap();
    let bytes = storage.load_snapshot(mast_doc::REGISTRY_DOC_ID).unwrap().unwrap();
    let mut doc = mast_doc::RegistryDoc::from_bytes(&bytes, "dev-a").unwrap();
    doc.put_project_document_inventory(SPACE, &row).unwrap();
    storage.save_snapshot(mast_doc::REGISTRY_DOC_ID, &doc.to_bytes().unwrap()).unwrap();
    drop(storage);
    let (core, client) = connect(&root, &calls, &answer, &prompts, &pause);
    Rig { _tmp, root, core, client, space_path, project, plan_id, calls, answer, prompts, pause }
}

impl Rig {
    async fn inventory(&self) {
        self.client
            .call(methods::PROJECT_DOCUMENT_INVENTORY, json!({"spaceId": SPACE, "projectId": self.project, "scan": true}))
            .await
            .unwrap();
    }

    async fn resync(&self, action: &str, proposal: Option<&str>) -> Result<Value, String> {
        self.client
            .call(methods::PROJECT_RESYNC, json!({"spaceId": SPACE, "projectId": self.project, "action": action, "proposalHash": proposal}))
            .await
            .map_err(|e| e.to_string())
    }

    fn plan(&self) -> ArtifactView {
        self.core.workspace.artifact(&self.plan_id).expect("plan artifact")
    }

    fn plan_text(&self) -> String {
        std::fs::read_to_string(self.plan().stored_path).unwrap()
    }

    fn set_answer(&self, text: String) {
        *self.answer.lock().unwrap() = text;
    }

    async fn edit_plan(&self, content: &str) -> Value {
        self.client
            .call(methods::ARTIFACT_WRITE_CONTENT, json!({"artifactId": self.plan_id, "content": content, "baseRevision": self.plan().current_revision}))
            .await
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn aligned_project_is_a_no_op_the_second_time() {
    let rig = rig().await;
    rig.inventory().await;
    let first = rig.resync("start", None).await.unwrap();
    assert_eq!(first["job"]["status"], "aligned");
    assert_eq!(first["coverageComplete"], true);
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
    let second = rig.resync("start", None).await.unwrap();
    assert_eq!(second["job"]["status"], "aligned");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1, "unchanged inputs make no model call");
    assert_eq!(rig.plan().current_revision, 1, "and no revision");
    assert_eq!(rig.plan_text(), "# Plan\n\nOne Cargo slot.\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_is_reviewed_before_anything_is_written_and_decline_changes_nothing() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    assert_eq!(ready["job"]["status"], "readyForReview");
    assert!(ready["diff"].as_array().is_some_and(|lines| lines.iter().any(|l| l["kind"] == "added")));
    assert_eq!(rig.plan().current_revision, 1, "nothing is written before approval");
    assert_eq!(rig.plan_text(), "# Plan\n\nOne Cargo slot.\n");
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();

    let declined = rig.resync("decline", Some(&hash)).await.unwrap();
    assert_eq!(declined["job"]["status"], "declined");
    assert_eq!(rig.plan().current_revision, 1);
    assert_eq!(rig.plan_text(), "# Plan\n\nOne Cargo slot.\n");
    // The same proposal is not raised again.
    let again = rig.resync("start", None).await.unwrap();
    assert_eq!(again["job"]["status"], "declined");
    assert_eq!(rig.plan().current_revision, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_publishes_one_revision_and_a_rerun_writes_nothing() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    let applied = rig.resync("approve", Some(&hash)).await.unwrap();
    assert_eq!(applied["job"]["status"], "applied");
    assert_eq!(applied["job"]["appliedRevision"], 2);
    assert_eq!(rig.plan().current_revision, 2);
    assert_eq!(rig.plan_text(), "# Plan\n\nTwo Cargo slots.\n");
    assert_eq!(rig.plan().id, rig.plan_id, "the same artifact, not a new one");

    // A second approval of the same proposal is refused and writes nothing.
    assert!(rig.resync("approve", Some(&hash)).await.is_err());
    assert_eq!(rig.plan().current_revision, 2);
    // Re-running after approval: aligned, no model call, no write.
    let calls = rig.calls.load(Ordering::SeqCst);
    let rerun = rig.resync("start", None).await.unwrap();
    assert_eq!(rerun["job"]["status"], "aligned");
    assert_eq!(rig.calls.load(Ordering::SeqCst), calls);
    assert_eq!(rig.plan().current_revision, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_after_the_plan_changed_lands_nothing() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    // Someone edits the plan after review.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    assert_eq!(rig.plan().current_revision, 2);
    let outcome = rig.resync("approve", Some(&hash)).await.unwrap();
    assert_eq!(outcome["job"]["status"], "failed");
    assert_eq!(rig.plan().current_revision, 2, "the stale proposal wrote no revision");
    assert_eq!(rig.plan_text(), "# Plan\n\nOne Cargo slot, edited.\n", "the concurrent edit survives");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_for_a_different_proposal_is_refused() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    rig.resync("start", None).await.unwrap();
    assert!(rig.resync("approve", Some("deadbeef")).await.is_err());
    assert!(rig.resync("approve", Some("../../etc")).await.is_err());
    assert_eq!(rig.plan().current_revision, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn model_output_that_breaks_the_contract_writes_nothing() {
    let rig = rig().await;
    rig.inventory().await;
    for bad in ["not json".to_owned(), json!({"summary": "s", "evidence": [], "newPlan": "# x"}).to_string(), proposal(&"x".repeat(1024 * 1024 + 1))] {
        rig.set_answer(bad);
        let outcome = rig.resync("start", None).await.unwrap();
        assert_eq!(outcome["job"]["status"], "failed");
        assert_eq!(rig.plan().current_revision, 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_double_start_runs_one_model_call() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let (a, b) = tokio::join!(rig.resync("start", None), rig.resync("start", None));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
    let status = rig.resync("status", None).await.unwrap();
    assert_eq!(status["job"]["status"], "readyForReview");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retried_write_with_the_same_operation_lands_once() {
    let rig = rig().await;
    let params = mast_proto::ArtifactWriteContentParams {
        artifact_id: rig.plan_id.clone(),
        content: "# Plan\n\nTwo Cargo slots.\n".into(),
        base_revision: Some(1),
        note: None,
        target_device_id: None,
    };
    let by = mast_proto::WorkOutlineActor::default();
    let first = rig.core.artifacts.write_content_once(&params, by.clone(), "resync-op").unwrap();
    // The reply was lost; the retry names the same operation and the old base.
    let retry = rig.core.artifacts.write_content_once(&params, by.clone(), "resync-op").unwrap();
    assert_eq!(first.revision, 2);
    assert_eq!(retry.revision, 2);
    assert_eq!(rig.plan().current_revision, 2);
    // A different operation on the stale base is refused as stale.
    let stale = rig.core.artifacts.write_content_once(&params, by, "another-op").unwrap_err();
    assert_eq!(stale.code, mast_proto::ArtifactErrorCode::Stale);
    assert_eq!(rig.plan().current_revision, 2);
    let _ = &rig.space_path;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_apply_interrupted_after_the_write_resumes_without_a_second_revision() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    // The write landed, then the engine stopped before the receipt was saved.
    let params = mast_proto::ArtifactWriteContentParams {
        artifact_id: rig.plan_id.clone(),
        content: "# Plan\n\nTwo Cargo slots.\n".into(),
        base_revision: Some(1),
        note: None,
        target_device_id: None,
    };
    let by = mast_proto::WorkOutlineActor::default();
    rig.core.artifacts.write_content_once(&params, by, &mast_engine::project_resync::apply_operation_id(&hash)).unwrap();
    let rig = restart_with_job(rig, |row| row["job"]["status"] = json!("applying")).await;
    let calls = rig.calls.load(Ordering::SeqCst);
    for expected in ["applied", "aligned"] {
        let resumed = rig.resync("start", None).await.unwrap();
        assert_eq!(resumed["job"]["status"], expected);
        assert_eq!(rig.plan().current_revision, 2, "exactly one new revision, however often it resumes");
    }
    assert_eq!(rig.calls.load(Ordering::SeqCst), calls, "resuming makes no model call");
    assert_eq!(rig.plan_text(), "# Plan\n\nTwo Cargo slots.\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_left_running_by_a_restart_starts_again() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    rig.resync("start", None).await.unwrap();
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
    let rig = restart_with_job(rig, |row| row["job"]["status"] = json!("checking")).await;
    let again = rig.resync("start", None).await.unwrap();
    assert_eq!(again["job"]["status"], "readyForReview");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 2, "the interrupted check ran again");
    assert_eq!(rig.plan().current_revision, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_project_with_unchanged_inputs_asks_the_model_nothing() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    rig.resync("decline", Some(&hash)).await.unwrap();
    let calls = rig.calls.load(Ordering::SeqCst);
    for _ in 0..2 {
        let again = rig.resync("start", None).await.unwrap();
        assert_eq!(again["job"]["status"], "declined");
    }
    assert_eq!(rig.calls.load(Ordering::SeqCst), calls, "no new model call for the same inputs");
    assert_eq!(rig.plan().current_revision, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scan_after_a_job_exists_keeps_the_job() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    rig.resync("start", None).await.unwrap();
    rig.inventory().await;
    let status = rig.resync("status", None).await.unwrap();
    assert_eq!(status["job"]["status"], "readyForReview");
}

fn proposal_files(rig: &Rig) -> usize {
    std::fs::read_dir(rig.root.join("data").join("project-resync")).map(|dir| dir.count()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_pinned_markdown_plan_passes_the_guard() {
    // (file, content, role, kind, expected kind label in the refusal)
    let refused = [
        ("flow.mmd", "graph TD\n  A-->B\n", "diagram", "mermaid", "mermaid"),
        ("page.html", "<html><body><p>x</p></body></html>", "plan", "html-page", "html"),
        ("plan.json", include_str!("../../../docs/artifact-kit/plan-example.json"), "plan", "plan", "plan"),
    ];
    for (file, content, role, kind, label) in refused {
        let rig = rig().await;
        std::fs::write(rig.space_path.join(file), content).unwrap();
        let registered: Value = rig
            .client
            .call(methods::ARTIFACT_REGISTER, json!({"spaceId": SPACE, "workItemId": rig.project, "path": file, "kind": kind, "role": role}))
            .await
            .unwrap();
        let id = registered["artifactId"].as_str().unwrap();
        rig.client.call(methods::ARTIFACT_PIN, json!({"artifactId": id, "pinned": true})).await.unwrap();
        rig.inventory().await;
        let outcome = rig.resync("start", None).await.unwrap();
        assert_eq!(outcome["job"]["status"], "failed", "{file}: {outcome}");
        assert!(outcome["job"]["failure"].as_str().is_some_and(|text| text.contains(label)), "{file}: {outcome}");
        assert_eq!(rig.calls.load(Ordering::SeqCst), 0, "{file}: no model call for a plan it cannot revise");
        assert_eq!(proposal_files(&rig), 0, "{file}");
    }
    // Control: the Markdown plan reaches the model and yields a proposal.
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    assert_eq!(ready["job"]["status"], "readyForReview");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn proposal_files_are_removed_once_nothing_can_use_them() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    assert_eq!(proposal_files(&rig), 1);
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    rig.resync("decline", Some(&hash)).await.unwrap();
    assert_eq!(proposal_files(&rig), 0, "declined");

    // A plan edit makes the next check a new run with a new proposal.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots, edited.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    assert_eq!(proposal_files(&rig), 1);
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    // The plan moves again before approval: the proposal is stale and removed.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited twice.\n").await;
    let failed = rig.resync("approve", Some(&hash)).await.unwrap();
    assert_eq!(failed["job"]["status"], "failed");
    assert_eq!(proposal_files(&rig), 0, "stale approval");

    rig.set_answer(proposal("# Plan\n\nThree Cargo slots.\n"));
    let ready = rig.resync("start", None).await.unwrap();
    assert_eq!(proposal_files(&rig), 1);
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    // The inputs change while the proposal awaits review: a new start supersedes it.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited thrice.\n").await;
    rig.set_answer(no_change());
    let again = rig.resync("start", None).await.unwrap();
    assert_eq!(again["job"]["status"], "aligned");
    assert_eq!(proposal_files(&rig), 0, "superseded by a new run");
    assert!(rig.resync("approve", Some(&hash)).await.is_err());

    rig.set_answer(proposal("# Plan\n\nFour Cargo slots.\n"));
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited again.\n").await;
    let ready = rig.resync("start", None).await.unwrap();
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    rig.resync("approve", Some(&hash)).await.unwrap();
    assert_eq!(proposal_files(&rig), 0, "applied");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_whose_proposal_file_is_gone_is_checked_again() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(proposal("# Plan\n\nTwo Cargo slots.\n"));
    rig.resync("start", None).await.unwrap();
    let dir = rig.root.join("data").join("project-resync");
    for entry in std::fs::read_dir(&dir).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let again = rig.resync("start", None).await.unwrap();
    assert_eq!(again["job"]["status"], "readyForReview");
    assert!(again["diff"].as_array().is_some_and(|lines| !lines.is_empty()), "the diff is back");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 2);
    assert_eq!(rig.plan().current_revision, 1);
}

// ── Unresolved questions surface in Needs You ──

fn asks(sources: &[&str]) -> String {
    json!({"summary": "", "evidence": [], "newPlan": null, "questions": [
        {"question": "Does the later note on Cargo slots replace the plan's limit of one?", "sources": sources}
    ]})
    .to_string()
}

impl Rig {
    /// The project's re-sync requests, oldest first.
    fn resync_requests(&self) -> Vec<mast_proto::UserActionRequestView> {
        let service = mast_engine::work_outline::WorkOutlineService::new(self.core.workspace.clone());
        let mut found: Vec<_> = service
            .snapshot(SPACE)
            .user_action_requests
            .into_iter()
            .filter(|r| r.work_item_id == self.project && r.dedupe_key.as_deref().is_some_and(|k| k.starts_with("resync:")))
            .collect();
        found.sort_by_key(|r| r.created_at);
        found
    }

    async fn dismiss_request(&self, id: &str, op: &str) {
        self.client
            .call(methods::WORK_OUTLINE_MUTATE, json!({"op": "resolveUserActionRequest", "userActionRequestId": id, "via": "card", "operationId": op}))
            .await
            .unwrap();
    }

    async fn answer_request(&self, id: &str, note: &str, op: &str) {
        self.client
            .call(methods::WORK_OUTLINE_MUTATE, json!({"op": "resolveUserActionRequest", "userActionRequestId": id, "note": note, "via": "card", "operationId": op}))
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_without_a_proposal_becomes_one_required_action_and_leaves_the_plan() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&["Plan r1: one Cargo slot", "Note r3: two Cargo slots"]));
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(view["job"]["status"], "needsDecision");
    assert_eq!(view["job"]["questions"].as_array().unwrap().len(), 1);
    let requests = rig.resync_requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].is_unresolved());
    let info = requests[0].info.as_deref().unwrap();
    assert!(info.contains("Decision needed"), "{info}");
    assert!(info.contains("Note r3: two Cargo slots"), "{info}");
    assert!(info.contains("decision evidence"), "it says what happens after the answer: {info}");
    assert!(requests[0].facts.iter().any(|f| f.label == "Primary plan" && f.value.ends_with("r1")));
    assert_eq!(rig.plan().current_revision, 1, "the plan is untouched");
    assert_eq!(rig.plan_text(), "# Plan\n\nOne Cargo slot.\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn repeating_the_check_reuses_the_open_request() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&[]));
    rig.resync("start", None).await.unwrap();
    let first = rig.resync_requests();
    // Same inputs, still waiting: no model call, no second request.
    let again = rig.resync("start", None).await.unwrap();
    assert_eq!(again["job"]["status"], "needsDecision");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.resync_requests(), first);
    let status = rig.resync("status", None).await.unwrap();
    assert_eq!(status["job"]["questions"].as_array().unwrap().len(), 1);
    // A recheck on changed documents that words the same question with other
    // case and spacing still names the same discrepancy.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.set_answer(
        json!({"summary": "", "evidence": [], "newPlan": null, "questions": [
            "  does the LATER note on cargo slots   replace the plan's limit of one? "
        ]})
        .to_string(),
    );
    rig.resync("start", None).await.unwrap();
    assert_eq!(rig.calls.load(Ordering::SeqCst), 2);
    assert_eq!(rig.resync_requests().len(), 1, "one unresolved discrepancy, one request");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_nothing_to_change_or_ask_raises_nothing() {
    let rig = rig().await;
    rig.inventory().await;
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(view["job"]["status"], "aligned");
    assert!(rig.resync_requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_with_a_question_is_reviewed_and_the_question_is_raised() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(
        json!({"summary": "Two Cargo slots", "evidence": ["David answered Q-3"], "newPlan": "# Plan\n\nTwo Cargo slots.\n",
               "questions": ["Which disk threshold applies?"]})
        .to_string(),
    );
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(view["job"]["status"], "readyForReview");
    assert_eq!(rig.resync_requests().len(), 1);
    assert_eq!(rig.plan().current_revision, 1, "the edit still waits for review");
    // Opening the review again does not raise another.
    rig.resync("start", None).await.unwrap();
    assert_eq!(rig.resync_requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answer_is_decision_evidence_for_the_next_check() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&["Note r3"]));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.answer_request(&id, "Yes: the note replaces the limit, for the v0.3.0 release only.", "answer-1").await;
    assert!(rig.resync_requests().iter().all(|r| !r.is_unresolved()));

    // All answered: the check runs again and sees the answer, with its question.
    rig.set_answer(no_change());
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(rig.calls.load(Ordering::SeqCst), 2);
    let prompt = rig.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains("Answered decisions"), "{prompt}");
    assert!(prompt.contains("for the v0.3.0 release only"), "{prompt}");
    assert!(prompt.contains("Does the later note on Cargo slots replace"), "{prompt}");
    assert_eq!(view["job"]["status"], "aligned");
    assert_eq!(rig.resync_requests().len(), 1, "an answered question is not raised again");
    assert_eq!(rig.plan().current_revision, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_again_after_its_answer_is_a_new_request() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&[]));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.answer_request(&id, "Not sure yet.", "answer-1").await;
    rig.resync("start", None).await.unwrap();
    let requests = rig.resync_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests.iter().filter(|r| r.is_unresolved()).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_retry_does_not_reopen_an_answered_question() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&[]));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.answer_request(&id, "Yes.", "answer-1").await;
    rig.set_answer("not json".into());
    let failed = rig.resync("start", None).await.unwrap();
    assert_eq!(failed["job"]["status"], "failed");
    assert_eq!(failed["job"]["questions"].as_array().unwrap().len(), 1, "the questions survive the failure");
    assert_eq!(rig.resync_requests().len(), 1);
    assert!(rig.resync_requests().iter().all(|r| !r.is_unresolved()));
}

fn asks_text(question: &str) -> String {
    json!({"summary": "", "evidence": [], "newPlan": null, "questions": [question]}).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_no_longer_asks_closes_the_stale_request_without_counting_it_as_an_answer() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&[]));
    rig.resync("start", None).await.unwrap();
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 1);
    // The documents change and the model has nothing left to ask.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.set_answer(no_change());
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(view["job"]["status"], "aligned");
    let requests = rig.resync_requests();
    assert_eq!(requests.len(), 1);
    let resolution = requests[0].resolution.as_ref().unwrap();
    assert_eq!(resolution.outcome.as_deref(), Some("superseded"));
    assert_ne!(resolution.by.kind, mast_proto::WorkOutlineActorKind::User);
    // The engine's closing is not a decision: the next check is not shown it.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited again.\n").await;
    rig.resync("start", None).await.unwrap();
    let prompt = rig.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(!prompt.contains("Answered decisions"), "{prompt}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reworded_question_replaces_the_old_request_instead_of_duplicating_it() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks_text("Does the later note replace the plan's slot limit?"));
    rig.resync("start", None).await.unwrap();
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.set_answer(asks_text("Which Cargo slot count governs, the plan's or the note's?"));
    rig.resync("start", None).await.unwrap();
    let requests = rig.resync_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests.iter().filter(|r| r.is_unresolved()).count(), 1, "only the current wording is open");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_recheck_keeps_every_open_question() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&[]));
    rig.resync("start", None).await.unwrap();
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.set_answer("not json".into());
    let failed = rig.resync("start", None).await.unwrap();
    assert_eq!(failed["job"]["status"], "failed");
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn applying_an_edit_closes_the_questions_asked_about_the_old_plan() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(
        json!({"summary": "Two Cargo slots", "evidence": ["David answered Q-3"], "newPlan": "# Plan\n\nTwo Cargo slots.\n",
               "questions": ["Which disk threshold applies?"]})
        .to_string(),
    );
    let ready = rig.resync("start", None).await.unwrap();
    let hash = ready["job"]["proposalHash"].as_str().unwrap().to_owned();
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 1);
    let applied = rig.resync("approve", Some(&hash)).await.unwrap();
    assert_eq!(applied["job"]["status"], "applied");
    assert!(applied["job"]["questions"].as_array().is_none_or(|q| q.is_empty()));
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_question_without_an_answer_does_not_ask_it_again() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&[]));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.dismiss_request(&id, "dismiss-1").await;
    // The check runs again, the model asks the same thing, and nothing is raised.
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(rig.calls.load(Ordering::SeqCst), 2);
    assert_eq!(view["job"]["status"], "aligned");
    assert_eq!(rig.resync_requests().len(), 1);
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_already_aligned_short_circuit_closes_the_stale_question() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&[]));
    rig.resync("start", None).await.unwrap();
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 1);
    // The documents are now reviewed as aligned, but the job still holds the old question.
    let rig = restart_with_job(rig, |row| {
        row["reviewedFingerprint"] = row["fingerprint"].clone();
        row["job"]["fingerprint"] = json!("older");
    })
    .await;
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(view["job"]["status"], "aligned");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1, "aligned makes no model call");
    assert!(view["job"]["questions"].as_array().is_none_or(|q| q.is_empty()));
    let requests = rig.resync_requests();
    assert_eq!(requests.iter().filter(|r| r.is_unresolved()).count(), 0, "nothing stays in Needs You");
    let resolution = requests[0].resolution.as_ref().unwrap();
    assert_eq!(resolution.outcome.as_deref(), Some("superseded"));
    assert_ne!(resolution.by.kind, mast_proto::WorkOutlineActorKind::User, "not counted as an answer");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_arrives_during_a_check_is_not_asked_again() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&["Note r3"]));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    // The documents change, so the next check runs while the question is open.
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.pause.armed.store(true, Ordering::SeqCst);
    let run = rig.resync("start", None);
    let act = async {
        rig.pause.started.notified().await;
        rig.answer_request(&id, "Yes: the note replaces the limit.", "answer-late").await;
        rig.pause.release.notify_one();
    };
    // The model, which never saw the answer, repeats the question.
    let (view, ()) = tokio::join!(run, act);
    let view = view.unwrap();
    assert_eq!(rig.resync_requests().len(), 1, "no second request for the answered question");
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 0);
    assert_ne!(view["job"]["status"], "aligned", "a check that missed the answer is not a verdict");
    assert!(view["job"]["questions"].as_array().is_none_or(|q| q.is_empty()));
    // The next start checks again with the answer as evidence.
    rig.set_answer(no_change());
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(rig.calls.load(Ordering::SeqCst), 3);
    let prompt = rig.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains("the note replaces the limit"), "{prompt}");
    assert_eq!(view["job"]["status"], "aligned");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_distinct_question_raised_alongside_an_in_flight_answer_is_still_asked() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks_text("Does the later note replace the plan's slot limit?"));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.set_answer(
        json!({"summary": "", "evidence": [], "newPlan": null, "questions": [
            "Does the later note replace the plan's slot limit?", "Which disk threshold applies to builds?"]})
        .to_string(),
    );
    rig.pause.armed.store(true, Ordering::SeqCst);
    let run = rig.resync("start", None);
    let act = async {
        rig.pause.started.notified().await;
        rig.answer_request(&id, "Yes.", "answer-late").await;
        rig.pause.release.notify_one();
    };
    let (view, ()) = tokio::join!(run, act);
    assert_eq!(view.unwrap()["job"]["status"], "needsDecision");
    let open: Vec<_> = rig.resync_requests().into_iter().filter(|r| r.is_unresolved()).collect();
    assert_eq!(open.len(), 1);
    assert!(open[0].text.contains("disk threshold"), "{}", open[0].text);
    assert_eq!(rig.resync_requests().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reworded_dismissed_question_is_not_asked_again() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(
        json!({"summary": "", "evidence": [], "newPlan": null, "questions": [
            {"question": "Does the later note on Cargo slots replace the plan's limit of one?", "sources": ["Plan r1", "Note r3"]}]})
        .to_string(),
    );
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.dismiss_request(&id, "dismiss-1").await;
    // Later checks word the same discrepancy differently.
    for (n, reworded) in ["Should the note on Cargo slots replace the plan's limit?", "Is the plan's Cargo slot limit of one replaced by the later note?"]
        .into_iter()
        .enumerate()
    {
        rig.edit_plan(&format!("# Plan\n\nOne Cargo slot, edit {n}.\n")).await;
        rig.set_answer(
            json!({"summary": "", "evidence": [], "newPlan": null, "questions": [
                {"question": reworded, "sources": ["note r3", "Plan r1"]}]})
            .to_string(),
        );
        let view = rig.resync("start", None).await.unwrap();
        assert_eq!(view["job"]["status"], "aligned", "{reworded}");
        assert!(view["job"]["questions"].as_array().is_none_or(|q| q.is_empty()));
        assert_eq!(rig.resync_requests().len(), 1, "{reworded}");
        let row: Value = rig
            .client
            .call(methods::READ_PROJECT_DOCUMENT_INVENTORY, json!({"spaceId": SPACE, "projectId": rig.project}))
            .await
            .unwrap();
        assert!(row["inventory"]["reviewedFingerprint"].is_null(), "a guessed match is not an all-clear");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_question_sharing_some_words_and_sources_is_still_asked() {
    let rig = rig().await;
    rig.inventory().await;
    let sources = ["Plan r1", "Note r3"];
    rig.set_answer(asks(&sources));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.dismiss_request(&id, "dismiss-1").await;
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    rig.set_answer(
        json!({"summary": "", "evidence": [], "newPlan": null, "questions": [
            {"question": "Should the plan's Cargo slot limit apply to the laptop too?", "sources": sources}]})
        .to_string(),
    );
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(view["job"]["status"], "needsDecision");
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_distinct_question_after_a_dismissal_is_still_asked() {
    let rig = rig().await;
    rig.inventory().await;
    rig.set_answer(asks(&["Plan r1", "Note r3"]));
    rig.resync("start", None).await.unwrap();
    let id = rig.resync_requests()[0].id.clone();
    rig.dismiss_request(&id, "dismiss-1").await;
    rig.edit_plan("# Plan\n\nOne Cargo slot, edited.\n").await;
    // Same documents named, different decision.
    rig.set_answer(
        json!({"summary": "", "evidence": [], "newPlan": null, "questions": [
            {"question": "Which disk threshold applies before a build starts?", "sources": ["Plan r1", "Note r3"]}]})
        .to_string(),
    );
    let view = rig.resync("start", None).await.unwrap();
    assert_eq!(view["job"]["status"], "needsDecision");
    assert_eq!(rig.resync_requests().iter().filter(|r| r.is_unresolved()).count(), 1);
    assert_eq!(rig.resync_requests().len(), 2);
}

// ── Multi-target patches (ArchDoc / SubsystemDoc) ──

mod multi {
    use super::*;
    use mast_engine::project_resync::{DocCheck, DocPatch, DocTarget, MultiTargetResync, PatchOutcome};
    use mast_proto::project_document_inventory::{DocumentationInventory, LivingDocClass};

    struct Docs {
        rig: Rig,
        arch: String,
        sub: String,
        multi: MultiTargetResync,
        calls: Arc<AtomicUsize>,
        answer: Arc<std::sync::Mutex<String>>,
    }

    async fn register(rig: &Rig, file: &str, text: &str) -> String {
        std::fs::write(rig.space_path.join(file), text).unwrap();
        let reply: Value = rig
            .client
            .call(methods::ARTIFACT_REGISTER, json!({"spaceId": SPACE, "workItemId": rig.project, "path": file, "role": "doc"}))
            .await
            .unwrap();
        reply["artifactId"].as_str().unwrap().to_owned()
    }

    async fn docs() -> Docs {
        let rig = rig().await;
        let arch = register(&rig, "arch.md", "# Arch\n\nOne queue.\n").await;
        let sub = register(&rig, "sub.md", "# Sub\n\nOne lock.\n").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = Arc::new(std::sync::Mutex::new(String::new()));
        let model: ModelStep = {
            let (calls, answer) = (calls.clone(), answer.clone());
            Arc::new(move |_prompt: String| {
                calls.fetch_add(1, Ordering::SeqCst);
                let reply = answer.lock().unwrap().clone();
                Box::pin(async move { Ok(reply) })
            })
        };
        let multi = MultiTargetResync::new(
            rig.core.workspace.clone(),
            rig.core.artifacts.clone(),
            rig.core.project_document_inventory_gate.clone(),
            rig.core.device_id.clone(),
            model,
        );
        Docs { rig, arch, sub, multi, calls, answer }
    }

    fn targets(d: &Docs) -> Vec<DocTarget> {
        vec![
            DocTarget { doc_id: d.arch.clone(), class: LivingDocClass::Arch },
            DocTarget { doc_id: d.sub.clone(), class: LivingDocClass::Subsystem },
        ]
    }

    fn inventory(fingerprint: &str, reviewed: Option<&str>) -> DocumentationInventory {
        DocumentationInventory {
            coverage_complete: true,
            fingerprint: fingerprint.into(),
            reviewed_fingerprint: reviewed.map(str::to_owned),
            ..Default::default()
        }
    }

    fn reply(d: &Docs) -> String {
        json!({"summary": "Two queues, two locks", "evidence": ["Decision D7"], "patches": [
            {"docId": d.arch, "newContent": "# Arch\n\nTwo queues.\n"},
            {"docId": d.sub, "newContent": "# Sub\n\nTwo locks.\n"}
        ]})
        .to_string()
    }

    fn text(d: &Docs, id: &str) -> String {
        std::fs::read_to_string(d.rig.core.workspace.artifact(id).unwrap().stored_path).unwrap()
    }

    fn revision(d: &Docs, id: &str) -> u32 {
        d.rig.core.workspace.artifact(id).unwrap().current_revision
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unchanged_fingerprint_makes_no_model_call() {
        let d = docs().await;
        *d.answer.lock().unwrap() = reply(&d);
        for _ in 0..3 {
            let checked = d.multi.check(SPACE, &inventory("fp1", Some("fp1")), &targets(&d)).await.unwrap();
            assert_eq!(checked, DocCheck::Unchanged);
        }
        assert_eq!(d.calls.load(Ordering::SeqCst), 0);
        assert_eq!(revision(&d, &d.arch), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_changed_fingerprint_patches_both_targets_once() {
        let d = docs().await;
        *d.answer.lock().unwrap() = reply(&d);
        let DocCheck::Proposed(set) = d.multi.check(SPACE, &inventory("fp2", Some("fp1")), &targets(&d)).await.unwrap() else {
            panic!("expected patches");
        };
        assert_eq!(d.calls.load(Ordering::SeqCst), 1);
        assert_eq!(set.patches.len(), 2);
        assert_eq!(revision(&d, &d.arch), 1, "checking writes nothing");
        let reports = d.multi.apply(&set.patches);
        assert!(reports.iter().all(|r| r.outcome == PatchOutcome::Applied { revision: 2 }), "{reports:?}");
        assert_eq!(text(&d, &d.arch), "# Arch\n\nTwo queues.\n");
        assert_eq!(text(&d, &d.sub), "# Sub\n\nTwo locks.\n");
        // A retry of the same patches lands nothing new.
        let again = d.multi.apply(&set.patches);
        assert!(again.iter().all(|r| r.outcome == PatchOutcome::Applied { revision: 2 }));
        assert_eq!(revision(&d, &d.arch), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_base_hash_is_rejected_without_clobbering_the_concurrent_edit() {
        let d = docs().await;
        *d.answer.lock().unwrap() = reply(&d);
        let DocCheck::Proposed(set) = d.multi.check(SPACE, &inventory("fp2", None), &targets(&d)).await.unwrap() else {
            panic!("expected patches");
        };
        // Someone edits the architecture doc after the model read it.
        d.rig
            .client
            .call(methods::ARTIFACT_WRITE_CONTENT, json!({"artifactId": d.arch, "content": "# Arch\n\nOne queue, edited.\n", "baseRevision": 1}))
            .await
            .unwrap();
        let reports = d.multi.apply(&set.patches);
        assert!(matches!(reports[0].outcome, PatchOutcome::Stale(_)), "{reports:?}");
        assert_eq!(text(&d, &d.arch), "# Arch\n\nOne queue, edited.\n", "the concurrent edit survives");
        assert_eq!(revision(&d, &d.arch), 2, "the stale patch wrote no revision");
        // The untouched document still takes its patch.
        assert_eq!(reports[1].outcome, PatchOutcome::Applied { revision: 2 });
        // A patch forged against the right revision but a wrong hash is also refused.
        let forged = DocPatch { base_hash: "0".repeat(64), base_revision: 2, ..set.patches[0].clone() };
        assert!(matches!(d.multi.apply(&[forged])[0].outcome, PatchOutcome::Stale(_)));
        assert_eq!(text(&d, &d.arch), "# Arch\n\nOne queue, edited.\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_arch_and_subsystem_targets_in_the_shown_set_are_patchable() {
        let d = docs().await;
        let spec = vec![DocTarget { doc_id: d.arch.clone(), class: LivingDocClass::Spec }];
        assert!(d.multi.check(SPACE, &inventory("fp2", None), &spec).await.is_err());
        assert_eq!(d.calls.load(Ordering::SeqCst), 0);
        *d.answer.lock().unwrap() = json!({"summary": "s", "evidence": ["e"], "patches": [{"docId": "other", "newContent": "x"}]}).to_string();
        assert!(d.multi.check(SPACE, &inventory("fp2", None), &targets(&d)).await.is_err());
        // No evidence, no patch.
        *d.answer.lock().unwrap() = json!({"summary": "s", "evidence": [], "patches": [{"docId": d.arch, "newContent": "y"}]}).to_string();
        assert!(d.multi.check(SPACE, &inventory("fp2", None), &targets(&d)).await.is_err());
        // Nothing to change is a valid answer.
        *d.answer.lock().unwrap() = json!({"summary": "", "evidence": [], "patches": []}).to_string();
        let DocCheck::Proposed(set) = d.multi.check(SPACE, &inventory("fp2", None), &targets(&d)).await.unwrap() else { panic!() };
        assert!(set.patches.is_empty());
        let wrong_class = DocPatch { class: LivingDocClass::Spec, base_revision: 1, base_hash: String::new(), doc_id: d.arch.clone(), new_content: "z".into() };
        assert!(matches!(d.multi.apply(&[wrong_class])[0].outcome, PatchOutcome::Failed(_)));
        assert_eq!(revision(&d, &d.arch), 1);
    }

    // ── ResyncService level: the reviewed fingerprint follows the outcome ──

    fn service(d: &Docs) -> Arc<mast_engine::project_resync::ResyncService> {
        let (calls, answer) = (d.calls.clone(), d.answer.clone());
        let model: ModelStep = Arc::new(move |_prompt: String| {
            calls.fetch_add(1, Ordering::SeqCst);
            let reply = answer.lock().unwrap().clone();
            Box::pin(async move { Ok(reply) })
        });
        Arc::new(mast_engine::project_resync::ResyncService::new(
            d.rig.core.workspace.clone(),
            Arc::new(mast_engine::work_outline::WorkOutlineService::new(d.rig.core.workspace.clone())),
            d.rig.core.artifacts.clone(),
            d.rig.core.project_document_inventory_gate.clone(),
            &d.rig.root.join("data"),
            d.rig.core.device_id.clone(),
            model,
        ))
    }

    async fn reviewed(d: &Docs) -> (Option<String>, String) {
        let saved: Value = d
            .rig
            .client
            .call(methods::READ_PROJECT_DOCUMENT_INVENTORY, json!({"spaceId": SPACE, "projectId": d.rig.project}))
            .await
            .unwrap();
        let row = &saved["inventory"];
        (row["reviewedFingerprint"].as_str().map(str::to_owned), row["fingerprint"].as_str().unwrap().to_owned())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn applying_nothing_marks_nothing_reviewed() {
        let d = docs().await;
        d.rig.inventory().await;
        let service = service(&d);
        assert!(service.apply_doc_patches(SPACE, &d.rig.project, &[]).unwrap().is_empty());
        assert_eq!(reviewed(&d).await.0, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fully_applied_set_marks_the_project_reviewed_and_the_next_check_is_free() {
        let d = docs().await;
        d.rig.inventory().await;
        let service = service(&d);
        *d.answer.lock().unwrap() = reply(&d);
        let DocCheck::Proposed(set) = service.resync_docs(SPACE, &d.rig.project, &targets(&d)).await.unwrap() else {
            panic!("expected patches");
        };
        assert_eq!(reviewed(&d).await.0, None, "a proposal alone reviews nothing");
        let reports = service.apply_doc_patches(SPACE, &d.rig.project, &set.patches).unwrap();
        assert!(reports.iter().all(|r| matches!(r.outcome, PatchOutcome::Applied { .. })), "{reports:?}");
        let (reviewed_fp, fingerprint) = reviewed(&d).await;
        assert_eq!(reviewed_fp.as_deref(), Some(fingerprint.as_str()));
        let calls = d.calls.load(Ordering::SeqCst);
        assert_eq!(service.resync_docs(SPACE, &d.rig.project, &targets(&d)).await.unwrap(), DocCheck::Unchanged);
        assert_eq!(d.calls.load(Ordering::SeqCst), calls, "no model call once reviewed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_patch_leaves_the_project_unreviewed_and_clobbers_nothing() {
        let d = docs().await;
        d.rig.inventory().await;
        let service = service(&d);
        *d.answer.lock().unwrap() = reply(&d);
        let DocCheck::Proposed(set) = service.resync_docs(SPACE, &d.rig.project, &targets(&d)).await.unwrap() else {
            panic!("expected patches");
        };
        d.rig
            .client
            .call(methods::ARTIFACT_WRITE_CONTENT, json!({"artifactId": d.arch, "content": "# Arch\n\nOne queue, edited.\n", "baseRevision": 1}))
            .await
            .unwrap();
        let reports = service.apply_doc_patches(SPACE, &d.rig.project, &set.patches).unwrap();
        assert!(matches!(reports[0].outcome, PatchOutcome::Stale(_)), "{reports:?}");
        assert_eq!(text(&d, &d.arch), "# Arch\n\nOne queue, edited.\n");
        assert_eq!(reviewed(&d).await.0, None, "a stale patch must not mark the project reviewed");
    }
}
