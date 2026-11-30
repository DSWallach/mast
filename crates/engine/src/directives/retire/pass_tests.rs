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
            Arc::new(mast_sync::DocsStore::open(&dir.path().join("store")).unwrap()),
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

    fn outcome(&self, directive: &str) -> Option<RetirementOutcome> {
        self.copies(directive).first().and_then(|c| c.retirement.as_ref()).map(|r| r.outcome)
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
    assert!(restored.retirement.is_none() && restored.retired_at.is_none());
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
    assert_eq!(rig.doc_delta_keys(&old, "repo:docs/slots.md"), [key.clone()]);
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
