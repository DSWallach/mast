//! Reconciler passes against a real `WorkspaceHost` (matrix A1, A3, A4, A10,
//! P1, P2, P3 and P5): the registry rows, the files under an injected home and
//! the living-docs store, driven one pass at a time. The device is `dev-a`; a
//! copy that names `dev-b` belongs to a peer.

use std::path::PathBuf;
use std::sync::Arc;

use mast_proto::directives::{
    DirectiveCopyKind, DirectiveDecision, DirectiveDecisionAction, DirectiveKind, DirectiveScope,
    DirectiveSource, DismissDirectiveCopyParams, ProposeDirectiveParams, RecordDirectiveCopyParams,
    RetirementOutcome, ReviewDirectivesParams, text_hash,
};
use mast_proto::{
    ApproveWorkItemInstructionProposalParams, CreateWorkItemInstructionParams, InstructionProposalStatus,
    InstructionScope, ProposalAction, RejectWorkItemInstructionProposalParams, WorkOutlineActor,
    WorkOutlineActorKind, WorkOutlineMutation,
};

use super::*;

const SPACE: &str = "sp-1";
const OLD: &str = "One job per slot a/b/c, cap 3 total.";
const NEW: &str = "Desktop slots a to f, heavy cap 2.";
const NOTE_NAME: &str = "desktop-build-capacity.md";
const NOTE: &str = "---\nname: desktop-build-capacity\n---\n\nOne job per slot a/b/c, cap 3 total. Desktop slots.\n";
const INDEX: &str = "- [Desktop build capacity](desktop-build-capacity.md) \u{2014} 4 slots (a\u{2013}d)\n- [Other](other.md) \u{2014} unrelated\n";

struct Rig {
    _dir: tempfile::TempDir,
    host: WorkspaceHost,
    reconciler: Reconciler,
    living: Arc<LivingDocStore>,
    project: PathBuf,
    memory: PathBuf,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn actor(kind: WorkOutlineActorKind, chat: Option<&str>) -> WorkOutlineActor {
    WorkOutlineActor { kind, device_id: "dev-a".into(), chat_id: chat.map(str::to_owned), message_id: None }
}

fn user() -> WorkOutlineActor {
    actor(WorkOutlineActorKind::User, None)
}

fn agent() -> WorkOutlineActor {
    actor(WorkOutlineActorKind::Agent, Some("c1"))
}

fn cited() -> DirectiveSource {
    DirectiveSource::UserMessage {
        chat_id: "c1".into(),
        message_id: "m1".into(),
        excerpt: "instead".into(),
        content_hash: text_hash("instead"),
    }
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(mast_sync::DocsStore::open(dir.path().join("store")).unwrap()),
            crate::workspace_host::WorkspaceHostConfig {
                device_id: "dev-a".into(),
                device_name: "Desktop".into(),
                platform: "linux".into(),
                org_id: "org".into(),
                user_id: "user".into(),
                edge: None,
            },
        )
        .unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join("docs")).unwrap();
        let home = dir.path().join("home");
        let memory = home.join(".claude").join("projects").join(memory::project_key(&project)).join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(memory.join(NOTE_NAME), NOTE).unwrap();
        std::fs::write(memory.join("MEMORY.md"), INDEX).unwrap();
        host.create_space(SPACE, "dev-a", &project.to_string_lossy(), None, false).unwrap();
        host.create_chat("c1", Some(SPACE), Some("dev-a"), None, None).unwrap();
        let living = Arc::new(LivingDocStore::open(&dir.path().join("living")).unwrap());
        let reconciler = Reconciler::new(host.clone(), Some(living.clone()), None, dir.path().join("data"), home);
        let memory = memory.canonicalize().unwrap();
        Rig { _dir: dir, host, reconciler, living, project, memory }
    }

    /// A pass of a reconciler that has never run: what a restart does.
    fn restarted(&self) -> Reconciler {
        Reconciler::new(
            self.host.clone(),
            Some(self.living.clone()),
            None,
            self._dir.path().join("data"),
            self._dir.path().join("home"),
        )
    }

    fn pass(&self) -> PassReport {
        self.reconciler.run_pass(now())
    }

    fn mutate(&self, who: &WorkOutlineActor, mutation: WorkOutlineMutation) -> mast_proto::WorkOutlineMutateReply {
        self.host.work_outline_mutate(&mutation, who, &[]).unwrap()
    }

    fn propose(&self, who: &WorkOutlineActor, op: &str, text: &str, supersedes: &[&str], source: Option<DirectiveSource>) -> String {
        let reply = self.mutate(
            who,
            WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                space_id: Some(SPACE.into()),
                scope: DirectiveScope::space_root(),
                kind: DirectiveKind::Rule,
                topic: String::new(),
                text: text.into(),
                source,
                supersedes: supersedes.iter().map(|s| (*s).to_owned()).collect(),
                expires_when: None,
                rationale: None,
                operation_id: op.into(),
            })),
        );
        reply.directive_id.unwrap()
    }

    /// An approved rule and a user-cited one replacing it (provisionally in force).
    fn supersession(&self) -> (String, String) {
        let old = self.propose(&user(), "op-old", OLD, &[], None);
        let new = self.propose(&agent(), "op-new", NEW, &[&old], Some(cited()));
        (old, new)
    }

    fn record_copy(&self, directive: &str, kind: DirectiveCopyKind, locator: &str, device: Option<&str>, op: &str) {
        self.mutate(
            &agent(),
            WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
                directive_id: directive.into(),
                kind,
                locator: locator.into(),
                device_id: device.map(str::to_owned),
                hash: None,
                operation_id: op.into(),
            })),
        );
    }

    fn reject(&self, directive: &str) {
        self.mutate(
            &user(),
            WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
                space_id: SPACE.into(),
                project_item_id: None,
                review_id: None,
                decisions: vec![DirectiveDecision {
                    directive_id: directive.into(),
                    action: DirectiveDecisionAction::Reject,
                    text: None,
                    supersedes: None,
                    reason: Some("wrong".into()),
                }],
                accept_all: None,
                operation_id: format!("reject-{directive}"),
            })),
        );
    }

    fn view(&self, directive: &str) -> DirectiveView {
        self.host.directive_views(SPACE, now()).into_iter().find(|v| v.id == directive).unwrap()
    }

    fn copies(&self, directive: &str) -> Vec<DirectiveCopy> {
        let mut copies = self.view(directive).copies;
        copies.sort_by(|a, b| (a.recorded_at, &a.id).cmp(&(b.recorded_at, &b.id)));
        copies
    }

    /// The recorded outcome of the first copy; a restore's tombstone reads as none.
    fn outcome(&self, directive: &str) -> Option<RetirementOutcome> {
        self.copies(directive)
            .first()
            .and_then(|c| c.retirement.as_ref())
            .map(|r| r.outcome)
            .filter(|outcome| *outcome != RetirementOutcome::Unknown)
    }

    fn approve(&self, directive: &str) {
        self.mutate(
            &user(),
            WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
                space_id: SPACE.into(),
                project_item_id: None,
                review_id: None,
                decisions: vec![DirectiveDecision {
                    directive_id: directive.into(),
                    action: DirectiveDecisionAction::Approve,
                    text: None,
                    supersedes: None,
                    reason: None,
                }],
                accept_all: None,
                operation_id: format!("approve-{directive}"),
            })),
        );
    }

    fn space(&self) -> mast_proto::Space {
        self.host.read_spaces().unwrap().remove(0)
    }

    /// A reconciler that sees another home, so the memory directories are not allowed.
    fn reconciler_with_other_home(&self) -> Reconciler {
        let other = self._dir.path().join("other-home");
        std::fs::create_dir_all(&other).unwrap();
        Reconciler::new(self.host.clone(), Some(self.living.clone()), None, self._dir.path().join("data"), other)
    }

    fn note_path(&self) -> String {
        self.memory.join(NOTE_NAME).to_string_lossy().into_owned()
    }

    fn note(&self) -> String {
        std::fs::read_to_string(self.memory.join(NOTE_NAME)).unwrap()
    }

    fn index(&self) -> String {
        std::fs::read_to_string(self.memory.join("MEMORY.md")).unwrap()
    }

    fn doc_delta_keys(&self, directive: &str, doc_id: &str) -> Vec<String> {
        let space = self.host.read_spaces().unwrap().remove(0);
        let view = self.view(directive);
        let project = ledger_project(&self.host, &space, &view, &view.copies[0]);
        self.living.delta_keys(&project, doc_id)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_retires_a_memory_copy_and_a_rejected_replacement_restores_it() {
    let rig = Rig::new();
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &rig.note_path(), None, "copy-1");
    let (note_before, index_before) = (rig.note(), rig.index());

    let report = rig.pass();
    assert_eq!(report.retired, 1);
    let note = rig.note();
    assert_eq!(memory::read_marker(&note).expect("a marker").by_id, new);
    let label = rig.view(&new).label;
    assert!(rig.index().contains(&format!("SUPERSEDED by {label}")), "{}", rig.index());
    assert!(rig.index().contains("[Other](other.md) \u{2014} unrelated"), "other lines stay");
    let stored = rig.copies(&old).remove(0);
    assert_eq!(stored.retirement.as_ref().unwrap().outcome, RetirementOutcome::Retired);
    assert_eq!(stored.retirement.as_ref().unwrap().by_device_id, "dev-a");
    assert!(stored.retired_at.is_some(), "retiredAt is written with it");

    // A second pass, and a restart's first pass, change nothing.
    assert_eq!(rig.pass().acted, 0);
    assert_eq!(rig.restarted().run_pass(now()).acted, 0);
    assert_eq!(rig.note(), note);

    // The provisional replacement is rejected: the old rule applies again.
    rig.reject(&new);
    let report = rig.pass();
    assert_eq!(report.restored, 1);
    assert_eq!((rig.note(), rig.index()), (note_before, index_before), "restored to the original bytes");
    let restored = rig.copies(&old).remove(0);
    assert!(restored.retired_at.is_none());
    assert_eq!(rig.outcome(&old), None, "only the restore's tombstone is left");
    assert_eq!(restored.state.kind, mast_proto::directives::CopyStateKind::Active);
}

#[tokio::test(flavor = "multi_thread")]
async fn retire_restore_retire_again_writes_the_third_row_and_banners_the_note_again() {
    let rig = Rig::new();
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &rig.note_path(), None, "copy-1");
    let (note0, index0) = (rig.note(), rig.index());
    rig.pass();
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Retired));
    let first_op = rig.copies(&old)[0].retirement.as_ref().unwrap().op_id.clone();

    rig.reject(&new);
    rig.pass();
    assert_eq!((rig.note(), rig.index()), (note0, index0.clone()), "restored");
    assert_eq!(rig.outcome(&old), None);

    // The same replacement is approved after all: the old rule is retired again.
    // With the first retire's operation id reused this write replayed as a no-op,
    // and the copy read pending for ever.
    rig.approve(&new);
    rig.pass();
    let again = rig.copies(&old).remove(0);
    assert_eq!(again.retirement.as_ref().unwrap().outcome, RetirementOutcome::Retired);
    assert!(again.retired_at.is_some());
    assert_ne!(again.retirement.as_ref().unwrap().op_id, first_op, "a new write, not a replay");
    assert_eq!(again.state.kind, mast_proto::directives::CopyStateKind::Retired);
    assert_eq!(memory::read_marker(&rig.note()).expect("a marker").by_id, new);
    assert_ne!(rig.index(), index0);
    assert_eq!(rig.pass().acted, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owed_document_that_is_cleared_and_owed_again_gets_its_delta_again() {
    let rig = Rig::new();
    let doc = rig.project.join("docs").join("slots.md");
    std::fs::write(&doc, format!("{OLD}\n")).unwrap();
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::RepoDoc, "repo:docs/slots.md", None, "copy-doc");
    rig.pass();
    assert_eq!(rig.doc_delta_keys(&old, "repo:docs/slots.md").len(), 1);
    rig.reject(&new);
    rig.pass();
    assert!(rig.doc_delta_keys(&old, "repo:docs/slots.md").is_empty());
    rig.approve(&new);
    rig.pass();
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Owed));
    assert_eq!(rig.doc_delta_keys(&old, "repo:docs/slots.md").len(), 1, "owed again, not stuck pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_decision_made_before_a_rejection_is_not_applied_after_it() {
    let rig = Rig::new();
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &rig.note_path(), None, "copy-1");
    // The pass decided from this view: the old rule is retired.
    let stale = rig.view(&old);
    assert!(retire_target(&rig.host.directive_views(SPACE, now()), &stale, now()).is_some());
    // The replacement is rejected before the copy is touched.
    rig.reject(&new);
    let space = rig.space();
    let roots = rig.reconciler.roots_for(&space);
    let mut report = PassReport::default();
    rig.reconciler.reconcile_memory(&roots, &space, &stale, &stale.copies[0], now(), &mut report);
    assert_eq!(rig.note(), NOTE, "no banner on a rule that applies again");
    assert!(memory::read_marker(&rig.note()).is_none());
    assert_eq!(report.failed, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_row_write_is_undone_at_once_for_a_delta_and_for_a_proposal() {
    let rig = Rig::new();
    let doc = rig.project.join("docs").join("slots.md");
    std::fs::write(&doc, format!("{OLD}\n")).unwrap();
    let instruction_id = instruction(&rig, OLD);
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::RepoDoc, "repo:docs/slots.md", None, "copy-doc");
    rig.record_copy(&old, DirectiveCopyKind::Instruction, &instruction_id, None, "copy-instruction");
    let views = rig.host.directive_views(SPACE, now());
    let stale = views.iter().find(|v| v.id == old).unwrap().clone();
    let stale_target = retire_target(&views, &stale, now()).unwrap();
    rig.reject(&new);

    let space = rig.space();
    let mut caches = Caches::default();
    let mut report = PassReport::default();
    for copy in &stale.copies {
        rig.reconciler.act(&space, &mut caches, &stale, copy, Some(&stale_target), now(), &mut report);
    }
    assert!(report.failed >= 2, "the registry refused both rows: {report:?}");
    assert!(rig.doc_delta_keys(&old, "repo:docs/slots.md").is_empty(), "the delta is withdrawn");
    let proposals = rig.host.instruction_proposals_of(&instruction_id);
    assert!(proposals.iter().all(|p| p.status == InstructionProposalStatus::Rejected), "{proposals:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reversal_the_note_cannot_be_restored_for_keeps_the_claim_and_retries() {
    let rig = Rig::new();
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &rig.note_path(), None, "copy-1");
    let (note0, index0) = (rig.note(), rig.index());
    rig.pass();
    rig.reject(&new);

    // This pass cannot see the memory directory (a root no longer allowed).
    rig.reconciler_with_other_home().run_pass(now());
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Refused), "the claim stays, with its reason");
    assert!(memory::read_marker(&rig.note()).is_some(), "the banner is still on the note");

    // Once the root is allowed again the next pass restores it.
    rig.pass();
    assert_eq!((rig.note(), rig.index()), (note0, index0));
    assert_eq!(rig.outcome(&old), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn stuck_copies_cannot_starve_the_ones_behind_them() {
    let rig = Rig::new();
    // Three directives of 32 copies each (the per-directive limit): 96 copies whose files are
    // gone, so each reads `missing` and is looked at again on every pass.
    let mut olds = Vec::new();
    for d in 0..3 {
        let old = rig.propose(&user(), &format!("op-old-{d}"), &format!("Rule number {d} about slots."), &[], None);
        for n in 0..limits::MAX_COPIES_PER_DIRECTIVE {
            let locator = rig.memory.join(format!("gone-{d}-{n}.md")).to_string_lossy().into_owned();
            rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &locator, None, &format!("copy-{d}-{n}"));
        }
        olds.push(old);
    }
    rig.propose(&agent(), "op-new", NEW, &olds.iter().map(String::as_str).collect::<Vec<_>>(), Some(cited()));
    const { assert!(3 * limits::MAX_COPIES_PER_DIRECTIVE > MAX_COPIES_PER_PASS) };
    rig.pass();
    rig.pass();
    for old in &olds {
        let missing = rig.copies(old).iter().filter(|c| c.retirement.is_some()).count();
        assert_eq!(missing, limits::MAX_COPIES_PER_DIRECTIVE, "every copy of {old} was looked at within two passes");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_owned_by_a_peer_is_left_alone() {
    let rig = Rig::new();
    let (old, _new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &rig.note_path(), Some("dev-b"), "copy-peer");
    let (note, index) = (rig.note(), rig.index());
    assert_eq!(rig.pass().acted, 0);
    assert_eq!((rig.note(), rig.index()), (note, index), "a peer writes its own files");
    assert_eq!(rig.outcome(&old), None, "the desktop never marks it retired");
    // The copy reads as pending on its device until that device's row arrives.
    assert_eq!(
        rig.copies(&old)[0].state.kind,
        mast_proto::directives::CopyStateKind::Pending
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forged_locator_outside_the_allowlist_is_refused_and_writes_nothing() {
    let rig = Rig::new();
    let (old, _new) = rig.supersession();
    let outside = rig._dir.path().join("outside.md");
    std::fs::write(&outside, NOTE).unwrap();
    rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &outside.to_string_lossy(), None, "copy-forged");
    rig.pass();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), NOTE);
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Refused));
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_beyond_the_limit_read_over_cap_and_are_untouched() {
    let rig = Rig::new();
    let (old, _new) = rig.supersession();
    let total = limits::MAX_COPIES_PER_DIRECTIVE + 2;
    for n in 0..total {
        rig.record_copy(&old, DirectiveCopyKind::ChatPacket, &format!("packet-{n}"), None, &format!("copy-{n}"));
    }
    rig.pass();
    let outcomes: Vec<RetirementOutcome> =
        rig.copies(&old).iter().filter_map(|c| c.retirement.as_ref().map(|r| r.outcome)).collect();
    assert_eq!(outcomes.len(), total);
    assert_eq!(outcomes.iter().filter(|o| **o == RetirementOutcome::UnsupportedKind).count(), limits::MAX_COPIES_PER_DIRECTIVE);
    assert_eq!(outcomes.iter().filter(|o| **o == RetirementOutcome::OverCap).count(), 2);

    // A reversal clears them all, the over-cap ones included, and then nothing is left to do.
    rig.reject(&_new);
    rig.pass();
    assert_eq!(rig.copies(&old).iter().filter(|c| rig_recorded(c)).count(), 0, "no mark is left");
    assert_eq!(rig.pass().acted, 0);
}

/// A copy with a recorded outcome (a restore's tombstone is not one).
fn rig_recorded(copy: &DirectiveCopy) -> bool {
    copy.retirement.as_ref().is_some_and(|r| r.outcome != RetirementOutcome::Unknown)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_with_a_backlog_cannot_use_up_another_spaces_budget() {
    let rig = Rig::new();
    // Space one: three directives of 32 copies whose files are gone (96 stuck copies).
    let mut olds = Vec::new();
    for d in 0..3 {
        let old = rig.propose(&user(), &format!("op-old-{d}"), &format!("Rule number {d} about slots."), &[], None);
        for n in 0..limits::MAX_COPIES_PER_DIRECTIVE {
            let locator = rig.memory.join(format!("gone-{d}-{n}.md")).to_string_lossy().into_owned();
            rig.record_copy(&old, DirectiveCopyKind::ClaudeMemory, &locator, None, &format!("copy-{d}-{n}"));
        }
        olds.push(old);
    }
    rig.propose(&agent(), "op-new", NEW, &olds.iter().map(String::as_str).collect::<Vec<_>>(), Some(cited()));

    // Space two: one retired rule with one copy.
    let other = rig._dir.path().join("other-proj");
    std::fs::create_dir_all(&other).unwrap();
    rig.host.create_space("sp-2", "dev-a", &other.to_string_lossy(), None, false).unwrap();
    let in_two = |op: &str, text: &str, supersedes: Vec<String>| {
        rig.mutate(
            &user(),
            WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                space_id: Some("sp-2".into()),
                scope: DirectiveScope::space_root(),
                kind: DirectiveKind::Rule,
                topic: String::new(),
                text: text.into(),
                source: None,
                supersedes,
                expires_when: None,
                rationale: None,
                operation_id: op.into(),
            })),
        )
        .directive_id
        .unwrap()
    };
    let lone_old = in_two("op-two-old", "Use one slot.", vec![]);
    in_two("op-two-new", "Use six slots.", vec![lone_old.clone()]);
    rig.mutate(
        &user(),
        WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
            directive_id: lone_old.clone(),
            kind: DirectiveCopyKind::ChatPacket,
            locator: "packet-1".into(),
            device_id: None,
            hash: None,
            operation_id: "copy-two".into(),
        })),
    );

    rig.pass();
    let views = rig.host.directive_views("sp-2", now());
    let lone = views.iter().find(|v| v.id == lone_old).unwrap();
    assert_eq!(
        lone.copies[0].retirement.as_ref().map(|r| r.outcome),
        Some(RetirementOutcome::UnsupportedKind),
        "the other Space's copy was handled in the first pass"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_document_copy_owes_one_update_that_clears_when_the_document_is_fixed() {
    let rig = Rig::new();
    let doc = rig.project.join("docs").join("slots.md");
    std::fs::write(&doc, format!("# Slots\n\n{OLD}\n")).unwrap();
    let (old, _new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::RepoDoc, "repo:docs/slots.md", None, "copy-doc");
    rig.pass();
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Owed));
    assert_eq!(rig.copies(&old)[0].state.kind, mast_proto::directives::CopyStateKind::Owed);
    let key = delta_key(&old);
    assert_eq!(rig.doc_delta_keys(&old, "repo:docs/slots.md"), std::slice::from_ref(&key));
    let space = rig.host.read_spaces().unwrap().remove(0);
    let view = rig.view(&old);
    let project = ledger_project(&rig.host, &space, &view, &view.copies[0]);
    let row = rig.living.ledger(&project).rows.into_iter().find(|r| r.doc_id == "repo:docs/slots.md").unwrap();
    assert_eq!(row.pending_deltas[0].line, Some(3), "the delta says where the stale wording is");
    // Another pass, or a restart, adds no second delta.
    rig.pass();
    rig.restarted().run_pass(now());
    assert_eq!(rig.doc_delta_keys(&old, "repo:docs/slots.md"), [key]);

    // The document is updated: the next pass clears the delta and reads retired.
    std::fs::write(&doc, format!("# Slots\n\n{NEW}\n")).unwrap();
    rig.pass();
    assert!(rig.doc_delta_keys(&old, "repo:docs/slots.md").is_empty());
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Retired));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reversal_clears_the_owed_update_and_a_dismissal_is_not_added_again() {
    let rig = Rig::new();
    let doc = rig.project.join("docs").join("slots.md");
    std::fs::write(&doc, format!("{OLD}\n")).unwrap();
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::RepoDoc, "repo:docs/slots.md", None, "copy-doc");
    rig.pass();
    assert_eq!(rig.doc_delta_keys(&old, "repo:docs/slots.md").len(), 1);

    // The user dismisses the owed update: the copy is dismissed first, then the delta goes.
    let copy = rig.copies(&old).remove(0);
    rig.mutate(
        &user(),
        WorkOutlineMutation::DismissDirectiveCopy(Box::new(DismissDirectiveCopyParams {
            copy_id: copy.id.clone(),
            reason: None,
            operation_id: "dismiss-1".into(),
        })),
    );
    let space = rig.host.read_spaces().unwrap().remove(0);
    let project = ledger_project(&rig.host, &space, &rig.view(&old), &copy);
    rig.living.clear_delta(&project, "repo:docs/slots.md", &delta_key(&old)).unwrap();
    rig.pass();
    assert!(rig.doc_delta_keys(&old, "repo:docs/slots.md").is_empty(), "a dismissal stays dismissed");
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Dismissed));

    // The directive applying again lets the owner clear the dismissal.
    rig.reject(&new);
    rig.pass();
    assert_eq!(rig.outcome(&old), None);
}

fn instruction(rig: &Rig, text: &str) -> String {
    rig.mutate(
        &user(),
        WorkOutlineMutation::CreateWorkItemInstruction(CreateWorkItemInstructionParams {
            space_id: SPACE.into(),
            scope: InstructionScope::SpaceRoot,
            text: text.into(),
            placement: None,
            source: None,
            operation_id: "op-instruction".into(),
        }),
    )
    .instruction_id
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instruction_copy_gets_one_edit_proposal_and_reads_retired_once_approved() {
    let rig = Rig::new();
    let instruction_id = instruction(&rig, OLD);
    let (old, _new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::Instruction, &instruction_id, None, "copy-instruction");

    rig.pass();
    let proposals = rig.host.instruction_proposals_of(&instruction_id);
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].action, ProposalAction::Edit);
    assert_eq!(proposals[0].text, NEW);
    assert_eq!(proposals[0].status, InstructionProposalStatus::Pending);
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Owed));
    assert!(rig.copies(&old)[0].retirement.as_ref().unwrap().reason.as_deref().unwrap().contains(&proposals[0].id));

    // Passes and restarts neither approve nor propose again.
    rig.pass();
    rig.restarted().run_pass(now());
    assert_eq!(rig.host.instruction_proposals_of(&instruction_id).len(), 1);
    assert_eq!(rig.host.instruction_proposals_of(&instruction_id)[0].status, InstructionProposalStatus::Pending);

    // Only the user approves; the next pass reads the result.
    rig.mutate(
        &user(),
        WorkOutlineMutation::ApproveWorkItemInstructionProposal(ApproveWorkItemInstructionProposalParams {
            proposal_id: proposals[0].id.clone(),
            approved_text: NEW.into(),
            placement: None,
            allow_stale: false,
            project_only: false,
            operation_id: "approve-1".into(),
        }),
    );
    rig.pass();
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Retired));
    assert_eq!(rig.host.instruction_proposals_of(&instruction_id).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_instruction_proposal_dismisses_the_copy_and_is_never_proposed_again() {
    let rig = Rig::new();
    let instruction_id = instruction(&rig, OLD);
    let (old, _new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::Instruction, &instruction_id, None, "copy-instruction");
    rig.pass();
    let proposal = rig.host.instruction_proposals_of(&instruction_id).remove(0);
    rig.mutate(
        &user(),
        WorkOutlineMutation::RejectWorkItemInstructionProposal(RejectWorkItemInstructionProposalParams {
            proposal_id: proposal.id.clone(),
            reason: Some("keep it".into()),
            operation_id: "reject-proposal".into(),
        }),
    );
    rig.pass();
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Dismissed));
    rig.pass();
    rig.restarted().run_pass(now());
    assert_eq!(rig.host.instruction_proposals_of(&instruction_id).len(), 1, "never proposed again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reversed_supersession_withdraws_the_pending_instruction_proposal() {
    let rig = Rig::new();
    let instruction_id = instruction(&rig, OLD);
    let (old, new) = rig.supersession();
    rig.record_copy(&old, DirectiveCopyKind::Instruction, &instruction_id, None, "copy-instruction");
    rig.pass();
    assert_eq!(rig.outcome(&old), Some(RetirementOutcome::Owed));

    rig.reject(&new);
    rig.pass();
    let proposals = rig.host.instruction_proposals_of(&instruction_id);
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].status, InstructionProposalStatus::Rejected);
    assert_eq!(proposals[0].review.as_ref().unwrap().by.kind, WorkOutlineActorKind::System);
    assert_eq!(rig.outcome(&old), None, "the copy is cleared");
}
