//! The spec loop end to end against a mock world: S0 to S7, a seeded REQ gap
//! the auditor catches and a remediation loop fixes, chats archived with their
//! Work Items left visible, and exactly one "Ready to merge".

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mast_engine::archivable::{ArchivableInput, plan_closeout};
use mast_engine::project_resync::{DocCheck, DocPatch, DocPatchSet, DocTarget, PatchOutcome, PatchReport};
use mast_engine::review_dispatch::{AuditVerdict, parse_audit_verdict};
use mast_engine::spec_orchestrator::*;
use mast_proto::plan::Plan;
use mast_proto::{
    Chat, ChatIndicator, DocDriftStatus, LivingDocClass, LivingDocRow, MAX_AUDIT_REMEDIATIONS,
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
struct Inner {
    spec: String,
    blockers: Vec<String>,
    answered: bool,
    sheets: u32,
    implemented: BTreeSet<String>,
    gap_forever: bool,
    audits: u32,
    executes: Vec<Vec<String>>,
    owed: bool,
    archived: Vec<String>,
    handoffs: BTreeMap<String, String>,
    visited: Vec<SpecStage>,
}

#[derive(Clone)]
struct World(Arc<Mutex<Inner>>);

impl World {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Inner { spec: SPEC.into(), ..Default::default() })))
    }
    fn with<T>(&self, f: impl FnOnce(&mut Inner) -> T) -> T {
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
        Ok(plan(true))
    }
    async fn execute(&self, req_ids: &[String], gaps: &[String]) -> Result<Executed, String> {
        self.with(|w| {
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
        Ok(LeadMerge::Merged)
    }
    async fn integrate(&self) -> Result<Integrated, String> {
        self.with(|w| w.owed = w.owed || w.audits == 0 && w.executes.len() == 1);
        Ok(Integrated {
            sha: format!("abc{:04}", self.with(|w| w.executes.len())),
            doc_targets: vec![DocTarget { doc_id: "artifact:arch".into(), class: LivingDocClass::Arch }],
        })
    }
    async fn living_docs(&self) -> Result<Vec<LivingDocRow>, String> {
        let status = if self.with(|w| w.owed) { DocDriftStatus::OwedUpdate } else { DocDriftStatus::Fresh };
        Ok(vec![LivingDocRow { doc_id: "artifact:arch".into(), drift_status: status, ..Default::default() }])
    }
    async fn audit(&self, spec: &str, req_ids: &[String], integrated: &Integrated) -> Result<AuditVerdict, String> {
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
        Ok(parse_audit_verdict(&report))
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
        self.with(|w| w.archived = plan.archive.clone());
        Ok(Closeout { archived_chats: plan.archive, kept_chats: plan.keep, pruned_worktrees: vec![".worktrees/p/a".into()] })
    }
    async fn raise_ready_to_merge(&self, key: &str, _: &str) -> Result<String, String> {
        Ok(self.with(|w| {
            let next = format!("handoff-{}", w.handoffs.len() + 1);
            w.handoffs.entry(key.to_owned()).or_insert(next).clone()
        }))
    }
}

/// Re-sync that patches the owed document, or finds nothing when `stuck`.
struct Resync {
    world: World,
    stuck: bool,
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
struct Memory(Mutex<BTreeMap<String, OrchestrationState>>);

impl StateStore for Memory {
    fn load(&self, project: &str) -> Option<OrchestrationState> {
        self.0.lock().unwrap().get(project).cloned()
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
    let mut stages = vec![store.load("p").unwrap().stage];
    loop {
        match orchestrator.step("p").await.unwrap() {
            Step::Advanced(next) => stages.push(next),
            Step::Finished => break,
            Step::Blocked(reason) => panic!("blocked: {reason}"),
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
    let state = store.load("p").unwrap();
    assert_eq!((state.stage, state.audit_loops), (Done, 1));
    assert_eq!(state.req_ids, ["REQ-1", "REQ-2"]);
    assert_eq!(state.spec_sha256, mast_proto::artifacts::content_hash(SPEC.as_bytes()));
    assert!(state.open_gaps.is_empty());
    world.with(|w| {
        assert_eq!(w.audits, 2);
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
            Step::Blocked(reason) => panic!("blocked: {reason}"),
        }
    }
    let state = store.load("p").unwrap();
    assert_eq!((state.stage, state.audit_loops), (SpecStage::Done, 1));
    assert_eq!(world.with(|w| (w.audits, w.handoffs.len())), (2, 1));
    // `begin` on a started project returns what was saved.
    assert_eq!(orchestrator(&store, &world, false).begin("s", "p", "other").unwrap(), state);
}

#[tokio::test]
async fn owed_documentation_hard_blocks_the_audit_until_it_is_fresh() {
    let (store, world) = started();
    // Stop at S6, then owe a document.
    while store.load("p").unwrap().stage != SpecStage::S6SpecAudit {
        orchestrator(&store, &world, false).step("p").await.unwrap();
    }
    world.with(|w| w.owed = true);
    let blocked = orchestrator(&store, &world, true).run("p").await.unwrap();
    assert!(matches!(&blocked, Step::Blocked(reason) if reason.contains("artifact:arch")), "{blocked:?}");
    assert_eq!(world.with(|w| w.audits), 0, "no audit while a row is owed");
    let state = store.load("p").unwrap();
    assert_eq!(state.stage, SpecStage::S6SpecAudit);
    assert!(state.blocked.is_some());
    // A re-sync that patches the document unblocks the same stage.
    assert_eq!(orchestrator(&store, &world, false).run("p").await.unwrap(), Step::Finished);
    assert!(store.load("p").unwrap().blocked.is_none());
}

#[tokio::test]
async fn the_audit_sends_work_back_at_most_three_times() {
    let (store, world) = started();
    world.with(|w| w.gap_forever = true);
    let result = orchestrator(&store, &world, false).run("p").await.unwrap();
    assert!(matches!(&result, Step::Blocked(reason) if reason.contains("3 remediation loops")), "{result:?}");
    let state = store.load("p").unwrap();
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
    assert_eq!(store.load("p").unwrap().stage, SpecStage::S1ClarifyBlockers);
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
    assert_eq!(store.load("p").unwrap().stage, SpecStage::S1ClarifyBlockers);
}

#[test]
fn the_trace_needs_a_requirements_matrix() {
    assert_eq!(check_trace(&plan(true)).unwrap(), ["REQ-1", "REQ-2"]);
    assert!(check_trace(&plan(false)).unwrap_err().contains("no requirements matrix"));
}
