//! The spec loop end to end against a mock world: S0 to S7, a seeded REQ gap
//! the auditor catches and a remediation loop fixes, chats archived with their
//! Work Items left visible, and exactly one "Ready to merge".

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mast_engine::archivable::{ArchivableInput, WorktreeState, plan_closeout};
use mast_engine::project_resync::{DocCheck, DocPatch, DocPatchSet, DocTarget, PatchOutcome, PatchReport};
use mast_engine::review_dispatch::parse_audit_verdict;
use mast_engine::spec_orchestrator::*;
use mast_proto::plan::Plan;
use mast_proto::{
    Chat, ChatIndicator, DocDriftStatus, ExecutionScale, LivingDocClass, LivingDocRow, MAX_AUDIT_REMEDIATIONS,
    OrchestrationState, SpecStage, WorkItemView,
};
use serde_json::json;

const SPEC: &str = "# Spec\nREQ-1 orders list.\nREQ-2 orders export.\n";

fn plan(with_matrix: bool) -> Plan {
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/artifact-kit/plan-example.json")).unwrap();
    if with_matrix {
        for i in 0..v["tickets"].as_array().unwrap().len() {
            v["tickets"][i]["contextPacket"] = json!({"tier": 2, "estimatedTokens": 4000});
        }
        v["requirements"] = json!([
            {"id":"REQ-1","text":"list","tickets":["T1","T2"],"acceptanceCommands":["cargo test"],"docRequirements":["docs/a.md"]},
            {"id":"REQ-2","text":"export","tickets":["T3"],"acceptanceCommands":["cargo clippy"],"docRequirements":["docs/b.md"]}
        ]);
    }
    Plan::parse(&v.to_string()).unwrap()
}

/// The example plan cut down to `tickets` tickets, every requirement traced to
/// the tickets that remain.
fn scaled_plan(tickets: usize, lines: [u64; 2]) -> Plan {
    scaled_plan_at(tickets, lines, &["app/orders/views.py"])
}

/// [`scaled_plan`] with every ticket touching exactly `paths`.
fn scaled_plan_at(tickets: usize, lines: [u64; 2], paths: &[&str]) -> Plan {
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/artifact-kit/plan-example.json")).unwrap();
    let kept: Vec<serde_json::Value> = v["tickets"].as_array().unwrap().iter().take(tickets).cloned().collect();
    let ids: Vec<String> = kept.iter().map(|t| t["id"].as_str().unwrap().to_owned()).collect();
    v["tickets"] = json!(kept);
    for i in 0..tickets {
        v["tickets"][i]["contextPacket"] = json!({"tier": 2, "estimatedTokens": 4000});
        v["tickets"][i]["size"] = json!({"label": "S", "lines": lines});
        v["tickets"][i]["contract"] = json!(null);
        v["tickets"][i]["dependsOn"] = json!([]);
        v["tickets"][i]["status"] = json!({"state": "buildable", "questions": []});
        v["tickets"][i]["where"] = json!(paths.iter().map(|path| json!({"path": path, "line": 1, "status": "measured"})).collect::<Vec<_>>());
    }
    v["contracts"] = json!([]);
    v["questions"] = json!([]);
    v["requirements"] = json!([
        {"id":"REQ-1","text":"list","tickets":[ids[0]],"acceptanceCommands":["cargo test"],"docRequirements":["docs/a.md"]},
        {"id":"REQ-2","text":"export","tickets":[ids[ids.len() - 1]],"acceptanceCommands":["cargo clippy"],"docRequirements":["docs/b.md"]}
    ]);
    Plan::parse(&v.to_string()).unwrap()
}

fn chat(id: &str, item: &str) -> Chat {
    let _ = item;
    serde_json::from_value(json!({
        "id": id, "deviceId": "d", "createdAt": "2026-10-01T00:00:00Z",
        "archived": false, "spaceId": "s", "lastMessageAt": "2026-11-01T00:00:00Z",
    }))
    .unwrap()
}

fn work_item(id: &str) -> WorkItemView {
    serde_json::from_value(json!({
        "id": id, "spaceId": "s", "title": id, "status": "completed",
        "effectiveStatus": "completed", "archivedAt": null,
    }))
    .unwrap()
}

#[derive(Default)]
pub(crate) struct Inner {
    spec: String,
    blockers: Vec<String>,
    answered: bool,
    sheets: u32,
    implemented: BTreeSet<String>,
    gap_forever: bool,
    audits: u32,
    executes: Vec<Vec<String>>,
    owed: bool,
    /// A land is still being checked for doc debt.
    apply_pending: bool,
    archived: Vec<String>,
    handoffs: BTreeMap<String, String>,
    /// What `decompose` returns instead of the default plan.
    plan: Option<Plan>,
    merges: u32,
    scales: Vec<ExecutionScale>,
    consolidations: u32,
    /// No auditor from another family can run.
    no_auditor: bool,
    required_actions: BTreeMap<String, String>,
    /// Worktrees as git reports them at closeout.
    worktrees: Vec<WorktreeState>,
    closeouts: u32,
    fail_execute: bool,
    /// `execute` waits here until notified.
    pub(crate) gate: Option<Arc<tokio::sync::Notify>>,
    /// What `worktrees` fails with (a worktree whose gitdir is stale).
    worktrees_error: Option<String>,
    /// The next audits answer `Pending` (auditors still running).
    pending_audits: u32,
    /// What the next Lead merges answer instead of `Merged`.
    leads_waiting: Option<String>,
    /// `execute` answers `Waiting` (workers still busy).
    waiting: bool,
    /// Every call to `execute`, waiting or not.
    execute_calls: u32,
}

#[derive(Clone)]
pub(crate) struct World(Arc<Mutex<Inner>>);

impl World {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Inner { spec: SPEC.into(), ..Default::default() })))
    }
    pub(crate) fn with<T>(&self, f: impl FnOnce(&mut Inner) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
}

#[async_trait]
impl SpecWorld for World {
    async fn read_spec(&self, _: &str) -> Result<String, String> {
        Ok(self.with(|w| w.spec.clone()))
    }
    async fn blockers(&self, _: &str) -> Result<Vec<String>, String> {
        Ok(self.with(|w| w.blockers.clone()))
    }
    async fn raise_decision_sheet(&self, _: &[String]) -> Result<(), String> {
        self.with(|w| w.sheets += 1);
        Ok(())
    }
    async fn decisions_answered(&self) -> Result<bool, String> {
        Ok(self.with(|w| w.answered))
    }
    async fn decompose(&self, _: &str) -> Result<Plan, String> {
        Ok(self.with(|w| w.plan.clone()).unwrap_or_else(|| plan(true)))
    }
    async fn execute(&self, req_ids: &[String], gaps: &[String], scale: ExecutionScale) -> Result<Executed, String> {
        self.with(|w| w.execute_calls += 1);
        if let Some(gate) = self.with(|w| w.gate.clone()) {
            gate.notified().await;
        }
        if self.with(|w| w.fail_execute) {
            return Err("the harness is not signed in".into());
        }
        if self.with(|w| w.waiting) {
            return Ok(Executed::Waiting("2 work item(s) are not completed".into()));
        }
        self.with(|w| {
            w.scales.push(scale);
            w.executes.push(gaps.to_vec());
            if gaps.is_empty() {
                // The first pass misses REQ-2: the seeded gap.
                w.implemented.insert("REQ-1".into());
            } else {
                for gap in gaps {
                    w.implemented.insert(gap.split(':').next().unwrap().to_owned());
                }
            }
            let _ = req_ids;
        });
        Ok(Executed::Complete)
    }
    async fn merge_leads(&self) -> Result<LeadMerge, String> {
        Ok(self.with(|w| {
            w.merges += 1;
            w.leads_waiting.clone().map_or(LeadMerge::Merged, LeadMerge::Waiting)
        }))
    }
    async fn consolidate_docs(&self, _: &Integrated) -> Result<(), String> {
        self.with(|w| w.consolidations += 1);
        Ok(())
    }
    async fn raise_required_action(&self, key: &str, text: &str) -> Result<String, String> {
        Ok(self.with(|w| {
            let next = format!("action-{}", w.required_actions.len() + 1);
            w.required_actions.entry(key.to_owned()).or_insert(text.to_owned());
            next
        }))
    }
    async fn worktrees(&self) -> Result<Vec<WorktreeState>, String> {
        if let Some(error) = self.with(|w| w.worktrees_error.clone()) {
            return Err(error);
        }
        Ok(self.with(|w| w.worktrees.clone()))
    }
    async fn integrate(&self) -> Result<Integrated, String> {
        self.with(|w| w.owed = w.owed || w.audits == 0 && w.executes.len() == 1);
        Ok(Integrated {
            sha: format!("abc{:04}", self.with(|w| w.executes.len())),
            doc_targets: vec![DocTarget { doc_id: "artifact:arch".into(), class: LivingDocClass::Arch }],
        })
    }
    async fn doc_apply_block(&self, action: &str) -> Result<Option<String>, String> {
        Ok(self.with(|w| w.apply_pending).then(|| mast_engine::living_docs::debt_gate::pending_text(action)))
    }
    async fn living_docs(&self) -> Result<Vec<LivingDocRow>, String> {
        let status = if self.with(|w| w.owed) { DocDriftStatus::OwedUpdate } else { DocDriftStatus::Fresh };
        Ok(vec![LivingDocRow { doc_id: "artifact:arch".into(), drift_status: status, ..Default::default() }])
    }
    async fn audit(&self, spec: &str, req_ids: &[String], integrated: &Integrated) -> Result<AuditResult, String> {
        if self.with(|w| w.no_auditor) {
            return Ok(AuditResult::NoIndependentAuditor("only the implementer's family is signed in".into()));
        }
        if self.with(|w| w.pending_audits > 0 && { w.pending_audits -= 1; true }) {
            return Ok(AuditResult::Pending("1 of 1 auditor(s) have not reported".into()));
        }
        assert_eq!(spec, SPEC, "the auditor reads the spec verbatim");
        assert!(integrated.sha.starts_with("abc"));
        let report = self.with(|w| {
            w.audits += 1;
            let mut lines: Vec<String> = req_ids
                .iter()
                .filter(|req| w.gap_forever || !w.implemented.contains(*req))
                .map(|req| format!("GAP {req}: not implemented"))
                .collect();
            lines.push(if lines.is_empty() { "VERDICT: CLEAR" } else { "VERDICT: GAPS" }.into());
            lines.join("\n")
        });
        Ok(AuditResult::Verdict(parse_audit_verdict(&report)))
    }
    async fn closeout(&self) -> Result<Closeout, String> {
        let chats: Vec<(Chat, WorkItemView)> =
            (1..=3).map(|n| (chat(&format!("c{n}"), &format!("i{n}")), work_item(&format!("i{n}")))).collect();
        let now: DateTime<Utc> = "2026-11-02T00:00:00Z".parse().unwrap();
        let inputs: Vec<ArchivableInput<'_>> = chats
            .iter()
            .map(|(chat, item)| ArchivableInput {
                chat,
                indicator: ChatIndicator::Idle,
                queued: false,
                item: Some(item),
                requests: Vec::new(),
                pr_states: Vec::new(),
                now,
            })
            .collect();
        let plan = plan_closeout(&inputs);
        self.with(|w| {
            w.closeouts += 1;
            w.archived = plan.archive.clone();
        });
        Ok(Closeout { archived_chats: plan.archive, kept_chats: plan.keep, pruned_worktrees: vec![".worktrees/p/a".into()], kept_worktrees: vec![] })
    }
    async fn raise_ready_to_merge(&self, key: &str, _: &str) -> Result<String, String> {
        Ok(self.with(|w| {
            let next = format!("handoff-{}", w.handoffs.len() + 1);
            w.handoffs.entry(key.to_owned()).or_insert(next).clone()
        }))
    }
}

/// Re-sync that patches the owed document, or finds nothing when `stuck`.
pub(crate) struct Resync {
    pub(crate) world: World,
    pub(crate) stuck: bool,
}

#[async_trait]
impl DocResync for Resync {
    async fn check(&self, _: &[DocTarget]) -> Result<DocCheck, String> {
        if !self.world.with(|w| w.owed) || self.stuck {
            return Ok(DocCheck::Unchanged);
        }
        Ok(DocCheck::Proposed(DocPatchSet {
            summary: "arch".into(),
            evidence: vec![],
            patches: vec![DocPatch {
                doc_id: "artifact:arch".into(),
                class: LivingDocClass::Arch,
                base_revision: 1,
                base_hash: "h".into(),
                new_content: "new".into(),
            }],
        }))
    }
    fn apply(&self, patches: &[DocPatch]) -> Result<Vec<PatchReport>, String> {
        self.world.with(|w| w.owed = false);
        Ok(patches
            .iter()
            .map(|p| PatchReport { doc_id: p.doc_id.clone(), outcome: PatchOutcome::Applied { revision: 2 } })
            .collect())
    }
}

#[derive(Default)]
pub(crate) struct Memory(Mutex<BTreeMap<String, OrchestrationState>>);

impl StateStore for Memory {
    fn load(&self, project: &str) -> Result<Option<OrchestrationState>, String> {
        Ok(self.0.lock().unwrap().get(project).cloned())
    }
    fn save(&self, state: &OrchestrationState) -> Result<(), String> {
        self.0.lock().unwrap().insert(state.project_id.clone(), state.clone());
        Ok(())
    }
}

fn orchestrator(store: &Arc<Memory>, world: &World, stuck: bool) -> SpecOrchestrator {
    SpecOrchestrator::new(store.clone(), Arc::new(world.clone()), Arc::new(Resync { world: world.clone(), stuck }))
}

fn started() -> (Arc<Memory>, World) {
    let store = Arc::new(Memory::default());
    let world = World::new();
    orchestrator(&store, &world, false).begin("s", "p", "spec-artifact").unwrap();
    (store, world)
}

#[tokio::test]
async fn s0_to_s7_remediates_a_seeded_gap_archives_chats_and_raises_one_handoff() {
    let (store, world) = started();
    let orchestrator = orchestrator(&store, &world, false);
    let mut stages = vec![store.load("p").unwrap().unwrap().stage];
    loop {
        match orchestrator.step("p").await.unwrap() {
            Step::Advanced(next) => stages.push(next),
            Step::Finished => break,
            Step::Blocked(reason) | Step::Pending(reason) => panic!("blocked: {reason}"),
        }
    }
    use SpecStage::*;
    assert_eq!(
        stages,
        [
            S0IngestSpec, S1ClarifyBlockers, S2DecomposeAndTrace, S3ExecuteAndTrack, S4LeadSubtreeMerge,
            S5ProjectIntegrate, S6SpecAudit,
            // The audit caught REQ-2 missing and sent the work back once.
            S3ExecuteAndTrack, S4LeadSubtreeMerge, S5ProjectIntegrate, S6SpecAudit, S7CloseoutArchive,
        ]
    );
    let state = store.load("p").unwrap().unwrap();
    assert_eq!((state.stage, state.audit_loops), (Done, 1));
    assert_eq!(state.req_ids, ["REQ-1", "REQ-2"]);
    assert_eq!(state.spec_sha256, mast_proto::artifacts::content_hash(SPEC.as_bytes()));
    assert!(state.open_gaps.is_empty());
    world.with(|w| {
        assert_eq!(w.audits, 2);
        assert_eq!(w.scales, [ExecutionScale::HierarchicalSwarm; 2]);
        assert_eq!(w.merges, 2, "a hierarchical run merges its Lead subtrees");
        assert_eq!(w.consolidations, 2, "the consolidation runs at every S5");
        assert_eq!(w.executes, [vec![], vec!["REQ-2: not implemented".to_owned()]]);
        // Every child chat is archived; closeout names chats only, so the
        // child Work Items (all completed, none archived) stay visible.
        assert_eq!(w.archived, ["c1", "c2", "c3"]);
        assert_eq!(w.handoffs.len(), 1, "exactly one Ready to merge");
    });
    assert_eq!(state.ready_handoff_id.as_deref(), Some("handoff-1"));
    // Running again does nothing more.
    assert_eq!(orchestrator.run("p").await.unwrap(), Step::Finished);
    assert_eq!(world.with(|w| w.handoffs.len()), 1);
}

#[tokio::test]
async fn a_rotated_manager_resumes_from_the_saved_stage() {
    let (store, world) = started();
    // A new orchestrator (a successor Manager) for every single step.
    loop {
        match orchestrator(&store, &world, false).step("p").await.unwrap() {
            Step::Finished => break,
            Step::Advanced(_) => {}
            Step::Blocked(reason) | Step::Pending(reason) => panic!("blocked: {reason}"),
        }
    }
    let state = store.load("p").unwrap().unwrap();
    assert_eq!((state.stage, state.audit_loops), (SpecStage::Done, 1));
    assert_eq!(world.with(|w| (w.audits, w.handoffs.len())), (2, 1));
    // `begin` on a started project returns what was saved.
    assert_eq!(orchestrator(&store, &world, false).begin("s", "p", "other").unwrap(), state);
}

#[tokio::test]
async fn owed_documentation_hard_blocks_the_audit_until_it_is_fresh() {
    let (store, world) = started();
    // Stop at S6, then owe a document.
    while store.load("p").unwrap().unwrap().stage != SpecStage::S6SpecAudit {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.owed = true);
    let blocked = orchestrator(&store, &world, true).run("p").await.unwrap();
    assert!(matches!(&blocked, Step::Blocked(reason) if reason.contains("artifact:arch") && reason.contains("no override") && reason.contains("publish")), "{blocked:?}");
    assert_eq!(world.with(|w| w.audits), 0, "no audit while a row is owed");
    let state = store.load("p").unwrap().unwrap();
    assert_eq!(state.stage, SpecStage::S6SpecAudit);
    assert!(state.blocked.is_some());
    // A re-sync that patches the document unblocks the same stage.
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
    assert!(store.load("p").unwrap().unwrap().blocked.is_none());
}

#[tokio::test]
async fn owed_documentation_hard_blocks_closeout_with_the_reason() {
    let (store, world) = started();
    while store.load("p").unwrap().unwrap().stage != SpecStage::S7CloseoutArchive {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.owed = true);
    let blocked = orchestrator(&store, &world, true).step("p").await.unwrap();
    assert!(matches!(&blocked, Step::Blocked(reason) if reason.contains("artifact:arch") && reason.contains("project closeout") && reason.contains("exempt")), "{blocked:?}");
    assert_eq!(store.load("p").unwrap().unwrap().stage, SpecStage::S7CloseoutArchive);
}

#[tokio::test]
async fn a_land_pending_its_doc_apply_blocks_the_audit_and_closeout() {
    let (store, world) = started();
    while store.load("p").unwrap().unwrap().stage != SpecStage::S6SpecAudit {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.apply_pending = true);
    let blocked = orchestrator(&store, &world, true).run("p").await.unwrap();
    assert!(matches!(&blocked, Step::Blocked(reason) if reason.contains("the spec audit") && reason.contains("still being checked for doc debt")), "{blocked:?}");
    assert_eq!(world.with(|w| w.audits), 0, "no audit while a land is pending");
    world.with(|w| w.apply_pending = false);
    while store.load("p").unwrap().unwrap().stage != SpecStage::S7CloseoutArchive {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.apply_pending = true);
    let blocked = orchestrator(&store, &world, true).step("p").await.unwrap();
    assert!(matches!(&blocked, Step::Blocked(reason) if reason.contains("project closeout") && reason.contains("retry shortly")), "{blocked:?}");
    assert_eq!(store.load("p").unwrap().unwrap().stage, SpecStage::S7CloseoutArchive);
}

#[tokio::test]
async fn the_audit_sends_work_back_at_most_three_times() {
    let (store, world) = started();
    world.with(|w| w.gap_forever = true);
    let result = orchestrator(&store, &world, false).run("p").await.unwrap();
    assert!(matches!(&result, Step::Blocked(reason) if reason.contains("3 remediation loops")), "{result:?}");
    let state = store.load("p").unwrap().unwrap();
    assert_eq!(state.audit_loops, MAX_AUDIT_REMEDIATIONS);
    assert_eq!(state.stage, SpecStage::S6SpecAudit);
    assert_eq!(world.with(|w| (w.audits, w.handoffs.len())), (4, 0));
}

#[tokio::test]
async fn one_decision_sheet_is_raised_and_the_loop_waits_for_it() {
    let (store, world) = started();
    world.with(|w| w.blockers = vec!["Which export format?".into()]);
    let first = orchestrator(&store, &world, false).run("p").await.unwrap();
    assert!(matches!(first, Step::Blocked(_)));
    // Resuming while unanswered neither re-raises nor advances.
    assert!(matches!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Blocked(_)));
    assert_eq!(world.with(|w| w.sheets), 1);
    assert_eq!(store.load("p").unwrap().unwrap().stage, SpecStage::S1ClarifyBlockers);
    world.with(|w| w.answered = true);
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
    assert_eq!(world.with(|w| w.sheets), 1);
}

#[tokio::test]
async fn a_changed_spec_stops_the_run() {
    let (store, world) = started();
    orchestrator(&store, &world, false).step("p").await.unwrap(); // S0 pins
    world.with(|w| w.spec.push_str("REQ-3 sneaked in.\n"));
    let error = orchestrator(&store, &world, false).run("p").await.unwrap_err();
    assert!(error.contains("spec changed"), "{error}");
    assert_eq!(store.load("p").unwrap().unwrap().stage, SpecStage::S1ClarifyBlockers);
}

#[test]
fn the_trace_needs_a_requirements_matrix() {
    assert_eq!(check_trace(&plan(true)).unwrap(), ["REQ-1", "REQ-2"]);
    assert!(check_trace(&plan(false)).unwrap_err().contains("no requirements matrix"));
}

async fn run_to_end(store: &Arc<Memory>, world: &World) -> Vec<SpecStage> {
    let mut stages = Vec::new();
    loop {
        match orchestrator(store, world, false).step("p").await.unwrap() {
            Step::Advanced(next) => stages.push(next),
            Step::Finished => return stages,
            Step::Blocked(reason) | Step::Pending(reason) => panic!("blocked: {reason}"),
        }
    }
}

#[test]
fn the_scale_follows_the_plan() {
    assert_eq!(classify_scale(&scaled_plan(1, [20, 80])), ExecutionScale::DirectSingleAgent);
    assert_eq!(classify_scale(&scaled_plan(1, [100, 400])), ExecutionScale::FlatSwarm);
    assert_eq!(classify_scale(&scaled_plan(3, [20, 80])), ExecutionScale::FlatSwarm);
    assert_eq!(classify_scale(&plan(true)), ExecutionScale::HierarchicalSwarm);
}

#[test]
fn files_at_the_repository_root_belong_to_no_subsystem() {
    // Two root files are not two subsystems: this stays a one-ticket direct run.
    let roots = scaled_plan_at(1, [20, 80], &["Cargo.toml", "README.md"]);
    assert_eq!(classify_scale(&roots), ExecutionScale::DirectSingleAgent);
    // A root file beside one subsystem is still one subsystem.
    let one = scaled_plan_at(3, [20, 80], &["Cargo.toml", "crates/engine/src/a.rs"]);
    assert_eq!(classify_scale(&one), ExecutionScale::FlatSwarm);
    // Two real subsystems still split into Leads.
    let two = scaled_plan_at(3, [20, 80], &["crates/engine/src/a.rs", "crates/proto/src/b.rs"]);
    assert_eq!(classify_scale(&two), ExecutionScale::HierarchicalSwarm);
}

#[tokio::test]
async fn a_direct_or_flat_run_creates_no_lead_and_skips_the_lead_merge() {
    use SpecStage::*;
    for (tickets, lines, scale) in
        [(1, [20, 80], ExecutionScale::DirectSingleAgent), (3, [20, 80], ExecutionScale::FlatSwarm)]
    {
        let (store, world) = started();
        world.with(|w| w.plan = Some(scaled_plan(tickets, lines)));
        let stages = run_to_end(&store, &world).await;
        assert!(!stages.contains(&S4LeadSubtreeMerge), "{scale:?} has no Lead subtree: {stages:?}");
        // The audit still finds the seeded gap and sends the work back once.
        assert_eq!(stages[..4], [S1ClarifyBlockers, S2DecomposeAndTrace, S3ExecuteAndTrack, S5ProjectIntegrate]);
        assert_eq!(store.load("p").unwrap().unwrap().execution_scale, scale);
        world.with(|w| {
            assert_eq!(w.merges, 0, "{scale:?} never asks for a Lead merge");
            assert_eq!(w.scales, [scale; 2]);
            assert_eq!(w.handoffs.len(), 1);
        });
    }
}

#[tokio::test]
async fn an_audit_with_no_independent_family_blocks_and_never_clears() {
    let (store, world) = started();
    while store.load("p").unwrap().unwrap().stage != SpecStage::S6SpecAudit {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.no_auditor = true);
    for _ in 0..2 {
        let blocked = orchestrator(&store, &world, false).step("p").await.unwrap();
        assert!(matches!(&blocked, Step::Blocked(reason) if reason.contains("only the implementer")), "{blocked:?}");
    }
    let state = store.load("p").unwrap().unwrap();
    assert_eq!((state.stage, state.audit_loops), (SpecStage::S6SpecAudit, 0));
    world.with(|w| {
        assert_eq!(w.audits, 0, "no same-family audit ran");
        assert_eq!(w.required_actions.len(), 1, "one Required Action however often it is retried");
        assert_eq!(w.handoffs.len(), 0);
    });
    // Another family signs in: the same stage audits and the run finishes.
    world.with(|w| w.no_auditor = false);
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
    assert_eq!(world.with(|w| w.handoffs.len()), 1);
}

#[tokio::test]
async fn a_pending_audit_keeps_s6_and_is_not_a_remediation_loop() {
    let (store, world) = started();
    while store.load("p").unwrap().unwrap().stage != SpecStage::S6SpecAudit {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.pending_audits = 2);
    for _ in 0..2 {
        let step = orchestrator(&store, &world, false).step("p").await.unwrap();
        assert!(matches!(&step, Step::Pending(reason) if reason.contains("in progress")), "{step:?}");
        let state = store.load("p").unwrap().unwrap();
        assert_eq!((state.stage, state.audit_loops), (SpecStage::S6SpecAudit, 0));
        assert!(state.blocked.as_deref().is_some_and(|b| b.contains("in progress")), "status shows the wait");
    }
    assert_eq!(world.with(|w| (w.audits, w.required_actions.len())), (0, 0));
    // The auditors report: the same stage resolves the verdict.
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
}

#[tokio::test]
async fn lead_branches_not_on_main_block_s4_without_another_execution_round() {
    let (store, world) = started();
    world.with(|w| w.leads_waiting = Some("Lead integration branch(es) not on main yet: lead".into()));
    let step = orchestrator(&store, &world, false).run("p").await.unwrap();
    assert!(matches!(&step, Step::Blocked(reason) if reason.contains("not on main")), "{step:?}");
    let state = store.load("p").unwrap().unwrap();
    assert_eq!((state.stage, state.execution_rounds), (SpecStage::S4LeadSubtreeMerge, 1));
    // A repeat stays at S4 and starts no execution round.
    orchestrator(&store, &world, false).step("p").await.unwrap();
    let state = store.load("p").unwrap().unwrap();
    assert_eq!((state.stage, state.execution_rounds), (SpecStage::S4LeadSubtreeMerge, 1));
    // Once promoted, the next run carries on from S4 to the end.
    world.with(|w| w.leads_waiting = None);
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
}

/// A store whose row cannot be read.
struct Unreadable;

impl StateStore for Unreadable {
    fn load(&self, _: &str) -> Result<Option<OrchestrationState>, String> {
        Err("the saved orchestration state cannot be read".into())
    }
    fn save(&self, _: &OrchestrationState) -> Result<(), String> {
        panic!("nothing may be written over an unreadable row");
    }
}

#[tokio::test]
async fn an_unreadable_state_is_an_error_and_is_never_overwritten() {
    let world = World::new();
    let store: Arc<dyn StateStore> = Arc::new(Unreadable);
    let orchestrator = SpecOrchestrator::new(store, Arc::new(world.clone()), Arc::new(Resync { world, stuck: false }));
    assert!(orchestrator.begin("s", "p", "spec").unwrap_err().contains("cannot be read"));
    assert!(orchestrator.step("p").await.unwrap_err().contains("cannot be read"));
}

#[tokio::test]
async fn a_stage_from_a_newer_build_stops_without_saving() {
    let (store, world) = started();
    let mut state = store.load("p").unwrap().unwrap();
    state.stage = SpecStage::Unknown;
    store.save(&state).unwrap();
    let step = orchestrator(&store, &world, false).step("p").await.unwrap();
    assert!(matches!(step, Step::Blocked(_)));
    assert_eq!(store.load("p").unwrap().unwrap(), state, "the row is left as it was");
}

#[tokio::test]
async fn closeout_is_held_while_a_worktree_has_unlanded_work() {
    let (store, world) = started();
    while store.load("p").unwrap().unwrap().stage != SpecStage::S7CloseoutArchive {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| {
        w.worktrees =
            vec![WorktreeState { path: ".worktrees/p/a".into(), dirty: true, unlanded_commits: 2 }];
    });
    let held = orchestrator(&store, &world, false).step("p").await.unwrap();
    assert!(matches!(&held, Step::Blocked(reason) if reason.contains(".worktrees/p/a")), "{held:?}");
    assert_eq!(store.load("p").unwrap().unwrap().stage, SpecStage::S7CloseoutArchive);
    world.with(|w| assert_eq!((w.closeouts, w.handoffs.len()), (0, 0), "nothing archived or handed off"));
    // Landed and clean: the same stage closes out.
    world.with(|w| w.worktrees.clear());
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
    assert_eq!(world.with(|w| (w.closeouts, w.handoffs.len())), (1, 1));
}

#[tokio::test]
async fn a_worktree_git_cannot_read_raises_one_required_action_and_holds_closeout() {
    let (store, world) = started();
    while store.load("p").unwrap().unwrap().stage != SpecStage::S7CloseoutArchive {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.worktrees_error = Some("fatal: not a git repository: /gone/.git/worktrees/a".into()));
    for _ in 0..3 {
        let held = orchestrator(&store, &world, false).step("p").await.unwrap();
        assert!(matches!(&held, Step::Blocked(reason) if reason.contains("cannot be read")), "{held:?}");
    }
    world.with(|w| {
        assert_eq!(w.required_actions.len(), 1, "one Required Action however often it is retried");
        assert!(w.required_actions.keys().all(|key| key.starts_with("closeout-worktrees:")));
        assert_eq!((w.closeouts, w.handoffs.len()), (0, 0), "nothing archived or handed off");
    });
    assert_eq!(store.load("p").unwrap().unwrap().stage, SpecStage::S7CloseoutArchive);
    // Repaired: the same stage closes out.
    world.with(|w| w.worktrees_error = None);
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
}

#[tokio::test]
async fn a_failed_execute_does_not_use_up_a_round() {
    let (store, world) = started();
    while store.load("p").unwrap().unwrap().stage != SpecStage::S3ExecuteAndTrack {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.fail_execute = true);
    for _ in 0..(MAX_EXECUTION_ROUNDS + 2) {
        assert!(orchestrator(&store, &world, false).step("p").await.is_err());
    }
    let state = store.load("p").unwrap().unwrap();
    assert_eq!((state.stage, state.execution_rounds), (SpecStage::S3ExecuteAndTrack, 0));
    world.with(|w| w.fail_execute = false);
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
}

// ---- the driver (T8, T9) ----------------------------------------------------

use mast_engine::spec_loop_driver::{LoopNotifier, OrchestratorFactory, SpecLoopDriver, Started};

#[derive(Default)]
struct Lines(Mutex<Vec<String>>);

impl LoopNotifier for Lines {
    fn notify(&self, _: &str, line: &str) {
        self.0.lock().unwrap().push(line.to_owned());
    }
}

pub(crate) fn driver_for(store: &Arc<Memory>, world: &World) -> Arc<SpecLoopDriver> {
    driver_with_lines(store, world, Arc::new(Lines::default()))
}

fn driver_with_lines(store: &Arc<Memory>, world: &World, lines: Arc<Lines>) -> Arc<SpecLoopDriver> {
    let (s, w) = (store.clone(), world.clone());
    let factory: OrchestratorFactory = Arc::new(move |_, _| Arc::new(orchestrator(&s, &w, false)));
    Arc::new(SpecLoopDriver::new(factory, store.clone(), lines))
}

async fn settle(driver: &SpecLoopDriver, project: &str) {
    for _ in 0..400 {
        if !driver.is_running(project) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the loop did not settle");
}

#[tokio::test]
async fn the_driver_never_starts_by_itself() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    let driver = driver_for(&store, &world);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let status = driver.status("p").unwrap();
    assert!(!status.running && status.state.is_none(), "no row and no task before a Manager calls start");
    assert!(driver.start("s", "p", None).is_err(), "the first start names the spec");
    assert!(store.load("p").unwrap().is_none());
    // A saved row of an earlier run is not resumed by constructing a driver either.
    let (saved_store, saved_world) = started();
    let idle = driver_for(&saved_store, &saved_world);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(saved_store.load("p").unwrap().unwrap().stage, SpecStage::S0IngestSpec);
    assert!(!idle.is_running("p"));
}

#[tokio::test]
async fn start_runs_the_loop_to_done_and_tells_the_manager_once() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    world.with(|w| w.answered = true);
    let lines = Arc::new(Lines::default());
    let driver = driver_with_lines(&store, &world, lines.clone());
    assert!(matches!(driver.start("s", "p", Some("spec-artifact")).unwrap(), Started::Started(_)));
    settle(&driver, "p").await;
    let state = store.load("p").unwrap().unwrap();
    assert!(state.stage == SpecStage::Done || state.blocked.is_some(), "{state:?}");
    assert_eq!(lines.0.lock().unwrap().len(), 1, "one line when the loop stops");
}

#[tokio::test]
async fn stop_halts_after_the_current_stage_and_only_start_resumes() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    world.with(|w| w.gate = Some(gate.clone()));
    let lines = Arc::new(Lines::default());
    let driver = driver_with_lines(&store, &world, lines.clone());
    driver.start("s", "p", Some("spec-artifact")).unwrap();
    // Wait for the loop to sit inside S3 (execute), then ask it to stop.
    for _ in 0..400 {
        if store.load("p").unwrap().is_some_and(|s| s.stage == SpecStage::S3ExecuteAndTrack) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(matches!(driver.start("s", "p", None).unwrap(), Started::AlreadyRunning(_)), "never two tasks");
    assert!(driver.stop("p").unwrap().running);
    gate.notify_one();
    settle(&driver, "p").await;
    let halted = store.load("p").unwrap().unwrap();
    assert!(halted.halted, "{halted:?}");
    assert!(halted.stage > SpecStage::S3ExecuteAndTrack, "the stage in flight finished and was saved: {halted:?}");
    assert!(lines.0.lock().unwrap()[0].contains("stopped"));
    // Stepping a halted row does nothing.
    let orchestrator = orchestrator(&store, &world, false);
    assert!(matches!(orchestrator.step("p").await.unwrap(), mast_engine::spec_orchestrator::Step::Blocked(_)));
    assert_eq!(store.load("p").unwrap().unwrap().stage, halted.stage);
    // Start resumes from the saved stage.
    world.with(|w| w.gate = None);
    driver.start("s", "p", None).unwrap();
    settle(&driver, "p").await;
    let after = store.load("p").unwrap().unwrap();
    assert!(!after.halted && after.stage > halted.stage || after.blocked.is_some(), "{after:?}");
}

#[tokio::test]
async fn stop_with_no_task_marks_the_row_halted() {
    let (store, world) = started();
    let driver = driver_for(&store, &world);
    let status = driver.stop("p").unwrap();
    assert!(!status.running && status.state.unwrap().halted);
    assert!(store.load("p").unwrap().unwrap().halted);
}

#[tokio::test]
async fn start_after_stop_cancels_the_pending_stop_and_the_loop_carries_on() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    world.with(|w| w.gate = Some(gate.clone()));
    let driver = driver_for(&store, &world);
    driver.start("s", "p", Some("spec-artifact")).unwrap();
    for _ in 0..400 {
        if store.load("p").unwrap().is_some_and(|s| s.stage == SpecStage::S3ExecuteAndTrack) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(driver.stop("p").unwrap().running);
    assert!(matches!(driver.start("s", "p", None).unwrap(), Started::Resumed(_)), "the stop is cancelled, not dropped silently");
    assert!(matches!(driver.start("s", "p", None).unwrap(), Started::AlreadyRunning(_)), "and a second start has nothing left to cancel");
    world.with(|w| w.gate = None);
    gate.notify_one();
    settle(&driver, "p").await;
    let state = store.load("p").unwrap().unwrap();
    assert!(!state.halted, "{state:?}");
    assert!(state.stage > SpecStage::S3ExecuteAndTrack, "the loop went on past the stage in flight: {state:?}");
}

#[tokio::test]
async fn a_stop_with_no_task_saves_halted_while_start_cannot_interleave() {
    // stop() holds the registry lock across its load and save, so a start that
    // follows sees the saved halted row and clears it; the row is never left
    // halted behind a running task.
    let (store, world) = started();
    let driver = driver_for(&store, &world);
    assert!(driver.stop("p").unwrap().state.unwrap().halted);
    driver.start("s", "p", None).unwrap();
    assert!(!store.load("p").unwrap().unwrap().halted, "start clears the flag before the task runs");
    settle(&driver, "p").await;
    let after = store.load("p").unwrap().unwrap();
    assert!(!after.halted, "{after:?}");
}

#[test]
fn start_without_an_async_runtime_is_refused_and_leaves_nothing_behind() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    let driver = driver_for(&store, &world);
    let err = driver.start("s", "p", Some("spec-artifact")).unwrap_err();
    assert!(matches!(&err, mast_engine::spec_loop_driver::LoopError::Internal(m) if m.contains("no async runtime")), "{err}");
    assert!(store.load("p").unwrap().is_none());
    assert!(!driver.is_running("p"));
}

fn driver_polling(store: &Arc<Memory>, world: &World, lines: Arc<Lines>, poll: std::time::Duration) -> Arc<SpecLoopDriver> {
    let (s, w) = (store.clone(), world.clone());
    let factory: OrchestratorFactory = Arc::new(move |_, _| Arc::new(orchestrator(&s, &w, false)));
    Arc::new(SpecLoopDriver::new(factory, store.clone(), lines).with_pending_poll(poll))
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn a_running_loop_asks_a_pending_audit_again_until_it_reports() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    world.with(|w| w.pending_audits = 3);
    let lines = Arc::new(Lines::default());
    let driver = driver_polling(&store, &world, lines.clone(), std::time::Duration::from_millis(10));
    assert!(matches!(driver.start("s", "p", Some("spec-artifact")).unwrap(), Started::Started(_)));
    settle(&driver, "p").await;
    let state = store.load("p").unwrap().unwrap();
    assert_eq!((state.stage, state.blocked.clone()), (SpecStage::Done, None), "{state:?}");
    assert_eq!(world.with(|w| w.pending_audits), 0, "every pending answer was asked again");
    let lines = lines.0.lock().unwrap();
    assert_eq!(lines.len(), 1, "a pending audit is not a stop: {lines:?}");
    assert!(lines[0].contains("finished"), "{lines:?}");
}

#[tokio::test]
async fn a_stop_wakes_a_pending_audit_wait_at_once() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    world.with(|w| w.pending_audits = u32::MAX);
    let lines = Arc::new(Lines::default());
    let driver = driver_polling(&store, &world, lines.clone(), std::time::Duration::from_secs(3600));
    driver.start("s", "p", Some("spec-artifact")).unwrap();
    wait_until("the audit to be pending", || {
        store.load("p").unwrap().is_some_and(|s| s.blocked.as_deref().is_some_and(|b| b.contains("in progress")))
    })
    .await;
    assert!(driver.status("p").unwrap().running, "a pending audit keeps the task");
    assert!(driver.stop("p").unwrap().running);
    settle(&driver, "p").await;
    let state = store.load("p").unwrap().unwrap();
    assert!(state.halted && state.stage == SpecStage::S6SpecAudit, "{state:?}");
    assert!(lines.0.lock().unwrap()[0].contains("stopped"));
}

#[tokio::test]
async fn a_start_while_the_stage_ends_on_a_block_retries_it_and_is_never_lost() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    world.with(|w| w.gate = Some(gate.clone()));
    let lines = Arc::new(Lines::default());
    let driver = driver_with_lines(&store, &world, lines.clone());
    driver.start("s", "p", Some("spec-artifact")).unwrap();
    wait_until("S3", || store.load("p").unwrap().is_some_and(|s| s.stage == SpecStage::S3ExecuteAndTrack)).await;
    wait_until("execute to be called", || world.with(|w| w.execute_calls == 1)).await;
    world.with(|w| {
        w.gate = None;
        w.waiting = true;
    });
    // The start lands while the stage is in flight, and that stage blocks.
    assert!(matches!(driver.start("s", "p", None).unwrap(), Started::AlreadyRunning(_)));
    gate.notify_one();
    settle(&driver, "p").await;
    assert_eq!(world.with(|w| w.execute_calls), 2, "the stage was retried for the start");
    assert_eq!(lines.0.lock().unwrap().len(), 1);
    // Once the task has said where it stopped, it is gone: a start begins a new one.
    assert!(matches!(driver.start("s", "p", None).unwrap(), Started::Started(_)));
    settle(&driver, "p").await;
}

#[tokio::test]
async fn the_registry_entry_is_gone_before_the_stop_line_is_sent() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    world.with(|w| w.waiting = true);
    let driver_slot: Arc<std::sync::OnceLock<std::sync::Weak<SpecLoopDriver>>> = Arc::default();
    struct Restart(Arc<std::sync::OnceLock<std::sync::Weak<SpecLoopDriver>>>, Mutex<Vec<bool>>);
    impl LoopNotifier for Restart {
        fn notify(&self, project: &str, _: &str) {
            let driver = self.0.get().and_then(std::sync::Weak::upgrade).unwrap();
            self.1.lock().unwrap().push(driver.is_running(project));
        }
    }
    let notifier = Arc::new(Restart(driver_slot.clone(), Mutex::new(Vec::new())));
    let (s, w) = (store.clone(), world.clone());
    let factory: OrchestratorFactory = Arc::new(move |_, _| Arc::new(orchestrator(&s, &w, false)));
    let driver = Arc::new(SpecLoopDriver::new(factory, store.clone(), notifier.clone()));
    driver_slot.set(Arc::downgrade(&driver)).unwrap();
    driver.start("s", "p", Some("spec-artifact")).unwrap();
    wait_until("the stop line", || !notifier.1.lock().unwrap().is_empty()).await;
    assert_eq!(*notifier.1.lock().unwrap(), [false], "not running when the Manager hears it stopped");
}

#[tokio::test]
async fn a_stop_while_the_stage_ends_on_a_block_is_saved_as_halted() {
    let (store, world) = (Arc::new(Memory::default()), World::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    world.with(|w| w.gate = Some(gate.clone()));
    let lines = Arc::new(Lines::default());
    let driver = driver_with_lines(&store, &world, lines.clone());
    driver.start("s", "p", Some("spec-artifact")).unwrap();
    wait_until("execute to be called", || world.with(|w| w.execute_calls == 1)).await;
    world.with(|w| {
        w.gate = None;
        w.waiting = true;
    });
    assert!(driver.stop("p").unwrap().running);
    gate.notify_one();
    settle(&driver, "p").await;
    let status = driver.status("p").unwrap();
    let state = status.state.unwrap();
    assert!(!status.running && state.halted, "a stop is never lost to a block: {state:?}");
    assert_eq!(state.stage, SpecStage::S3ExecuteAndTrack);
    assert!(lines.0.lock().unwrap()[0].contains("stopped"));
}
