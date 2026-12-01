use super::*;
use serde_json::json;

const DAY: i64 = 24 * 60 * 60 * 1000;
const OLD: &str = "Use desktop slots a, b and c, three at most.";
const NEW: &str = "Use desktop slots a to f, six at most.";

fn view() -> DirectiveView {
    serde_json::from_value(json!({ "id": "dir-7", "label": "D-7", "text": OLD })).unwrap()
}

fn copy() -> DirectiveCopy {
    serde_json::from_value(json!({ "id": "copy-1", "directiveId": "dir-7", "kind": "instruction", "locator": "instruction:i-1" })).unwrap()
}

fn instruction(text: &str) -> WorkItemInstructionView {
    serde_json::from_value(json!({ "id": "i-1", "spaceId": "s-1", "text": text })).unwrap()
}

fn replaced_by(id: &str, state: TerminalState) -> RetireTarget {
    RetireTarget {
        terminal_id: Some(id.into()),
        terminal_state: Some(state),
        labels: vec!["D-9".into()],
        text: NEW.into(),
    }
}

fn expired() -> RetireTarget {
    RetireTarget { terminal_id: None, terminal_state: None, labels: Vec::new(), text: "expiry time reached".into() }
}

/// A proposal of the chain, as the registry would read it back.
fn proposal(base: &str, generation: u32, status: &str, created_at: i64, supersedes: Option<&str>) -> WorkItemInstructionProposalView {
    let id = proposal_id(&operation_id("dir-7", "i-1", &text_hash(base), generation));
    serde_json::from_value(json!({
        "id": id,
        "spaceId": "s-1",
        "action": "edit",
        "instructionId": "i-1",
        "baseText": base,
        "createdAt": created_at,
        "supersedesProposalId": supersedes,
        "status": status,
    }))
    .unwrap()
}

fn rejected(mut p: WorkItemInstructionProposalView, kind: &str, reason: Option<&str>) -> WorkItemInstructionProposalView {
    p.status = InstructionProposalStatus::Rejected;
    p.review = Some(
        serde_json::from_value(json!({ "state": "rejected", "by": { "kind": kind }, "at": 1, "reason": reason })).unwrap(),
    );
    p
}

fn run(
    target: &RetireTarget,
    instruction: Option<&WorkItemInstructionView>,
    proposals: &[WorkItemInstructionProposalView],
    now_ms: i64,
) -> Plan {
    let (view, copy) = (view(), copy());
    plan(&Facts { view: &view, copy: &copy, target, instruction, proposals, now_ms })
}

fn drafted(plan: &Plan) -> &Draft {
    match &plan.next {
        Next::Propose(draft) => draft,
        other => panic!("expected a proposal, got {other:?}"),
    }
}

fn settled(plan: &Plan) -> (RetirementOutcome, &str) {
    match &plan.next {
        Next::Settle { outcome, reason } => (*outcome, reason.as_deref().unwrap_or("")),
        other => panic!("expected a settlement, got {other:?}"),
    }
}

#[test]
fn no_proposal_creates_an_edit_with_the_replacement_wording() {
    let held = instruction(OLD);
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &[], 1_000);
    let draft = drafted(&plan);
    assert_eq!(draft.action, ProposalAction::Edit);
    assert_eq!(draft.text, NEW);
    assert_eq!(draft.generation, 0);
    assert_eq!(draft.supersedes, None);
    assert!(plan.reject.is_empty());
    // The same facts name the same proposal, so a retry finds the row.
    let again = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &[], 2_000);
    assert_eq!(drafted(&again).proposal_id(), draft.proposal_id());
    assert!(draft.operation_id.chars().count() <= mast_proto::limits::MAX_OPERATION_ID_CHARS);
}

#[test]
fn only_the_directive_wording_is_replaced_inside_a_longer_instruction() {
    let held = instruction(&format!("Be brief. {OLD} Ask before merging."));
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &[], 1_000);
    assert_eq!(drafted(&plan).text, format!("Be brief. {NEW} Ask before merging."));
}

#[test]
fn an_expired_directive_or_an_expired_replacement_proposes_a_remove() {
    let held = instruction(OLD);
    let plan = run(&expired(), Some(&held), &[], 1_000);
    assert_eq!(drafted(&plan).action, ProposalAction::Remove);
    assert!(drafted(&plan).text.is_empty());
    let plan = run(&replaced_by("dir-9", TerminalState::Expired), Some(&held), &[], 1_000);
    assert_eq!(drafted(&plan).action, ProposalAction::Remove);
    assert!(drafted(&plan).rationale.contains("expired"));
}

#[test]
fn the_proposal_id_depends_on_the_base_text() {
    let a = operation_id("dir-7", "i-1", &text_hash("one"), 0);
    let b = operation_id("dir-7", "i-1", &text_hash("two"), 0);
    assert_ne!(proposal_id(&a), proposal_id(&b), "two peers with different base text never collide");
    assert_ne!(proposal_id(&a), proposal_id(&operation_id("dir-8", "i-1", &text_hash("one"), 0)));
    assert_ne!(proposal_id(&a), proposal_id(&operation_id("dir-7", "i-1", &text_hash("one"), 1)));
}

#[test]
fn a_current_pending_proposal_is_awaited_and_never_approved() {
    let held = instruction(OLD);
    let pending = proposal(OLD, 0, "pending", 1_000, None);
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), std::slice::from_ref(&pending), 1_000 + DAY);
    assert_eq!(plan.next, Next::Await { proposal_id: pending.id.clone() });
    assert!(plan.reject.is_empty());
}

#[test]
fn an_approved_proposal_reads_retired() {
    let applied = instruction(NEW);
    let approved = proposal(OLD, 0, "approved", 1_000, None);
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&applied), &[approved], 2_000);
    assert_eq!(settled(&plan).0, RetirementOutcome::Retired);
}

#[test]
fn a_rejection_by_the_user_dismisses_and_is_never_proposed_again() {
    let held = instruction(OLD);
    let no = rejected(proposal(OLD, 0, "pending", 1_000, None), "user", Some("keep it"));
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &[no], 2_000);
    assert_eq!(settled(&plan).0, RetirementOutcome::Dismissed);
}

#[test]
fn a_proposal_the_system_withdrew_is_not_the_users_decision() {
    let held = instruction(OLD);
    let withdrawn = rejected(proposal(OLD, 0, "pending", 1_000, None), "system", Some("The directive applies again"));
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &[withdrawn], 2_000);
    assert_eq!(drafted(&plan).generation, 1, "the withdrawn proposal keeps its generation");
    let replaced = rejected(
        proposal(OLD, 0, "pending", 1_000, None),
        "user",
        Some(&superseded_proposal_reason("other")),
    );
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &[replaced], 2_000);
    assert_eq!(drafted(&plan).generation, 1, "a rejection by another approval is not a refusal");
}

#[test]
fn a_lapsed_proposal_is_proposed_once_more_then_dismissed() {
    let held = instruction(OLD);
    let first = proposal(OLD, 0, "pending", 1_000, None);
    let now = 1_000 + PROPOSAL_LAPSE_MS;
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), std::slice::from_ref(&first), now);
    let draft = drafted(&plan);
    assert_eq!(draft.generation, 1);
    assert_eq!(draft.supersedes.as_deref(), Some(first.id.as_str()));
    assert_ne!(draft.proposal_id(), first.id, "the re-proposal is a new row");

    let second = proposal(OLD, 1, "pending", now, Some(&first.id));
    let chain = [first.clone(), second.clone()];
    let fresh = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &chain, now + DAY);
    assert_eq!(fresh.next, Next::Await { proposal_id: second.id.clone() });

    let lapsed_again = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &chain, now + PROPOSAL_LAPSE_MS);
    assert_eq!(settled(&lapsed_again).0, RetirementOutcome::Dismissed);
    assert_eq!(lapsed_again.reject, vec![first.id, second.id], "both pending proposals are withdrawn");
}

#[test]
fn a_stale_proposal_is_proposed_once_against_the_current_text_then_dismissed() {
    let edited = format!("{OLD} Prefer the desktop.");
    let held = instruction(&edited);
    let first = proposal(OLD, 0, "pending", 1_000, None);
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), std::slice::from_ref(&first), 2_000);
    let draft = drafted(&plan);
    assert_eq!(draft.supersedes.as_deref(), Some(first.id.as_str()));
    assert_eq!(draft.text, format!("{NEW} Prefer the desktop."));
    assert_ne!(draft.proposal_id(), first.id, "a different base text is a different proposal");

    let second = proposal(&edited, 1, "pending", 2_000, Some(&first.id));
    let edited_again = instruction(&format!("{edited} Never on Fridays."));
    let chain = [first, second];
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&edited_again), &chain, 3_000);
    assert_eq!(settled(&plan).0, RetirementOutcome::Dismissed);
    assert_eq!(plan.reject.len(), 2);
}

#[test]
fn each_cause_has_its_own_single_re_proposal() {
    let edited = format!("{OLD} Prefer the desktop.");
    let held = instruction(&edited);
    let first = proposal(OLD, 0, "pending", 1_000, None);
    let second = proposal(&edited, 1, "pending", 2_000, Some(&first.id));
    let now = 2_000 + PROPOSAL_LAPSE_MS;
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&held), &[first, second.clone()], now);
    let draft = drafted(&plan);
    assert_eq!(draft.generation, 2, "the stale re-proposal does not use up the lapse one");
    assert_eq!(draft.supersedes.as_deref(), Some(second.id.as_str()));
}

#[test]
fn nothing_is_owed_for_an_archived_missing_or_moved_on_instruction() {
    let mut archived = instruction(OLD);
    archived.archived_at = Some(5);
    let target = replaced_by("dir-9", TerminalState::InForce);
    assert_eq!(settled(&run(&target, Some(&archived), &[], 1)).0, RetirementOutcome::Retired);
    assert_eq!(settled(&run(&target, None, &[], 1)).0, RetirementOutcome::Missing);
    assert_eq!(settled(&run(&target, Some(&instruction(NEW)), &[], 1)).0, RetirementOutcome::Retired);
    let moved_on = instruction("Use desktop slots a, b, c and d, four at most.");
    assert_eq!(settled(&run(&target, Some(&moved_on), &[], 1)).0, RetirementOutcome::Retired);
    let other = instruction("Write release notes in the present tense.");
    assert_eq!(settled(&run(&target, Some(&other), &[], 1)).0, RetirementOutcome::Unrelated);
}

#[test]
fn a_copy_of_a_template_instruction_is_left_to_the_template() {
    let mut followed = instruction(OLD);
    followed.template_instruction_id = Some("rule-1".into());
    let plan = run(&replaced_by("dir-9", TerminalState::InForce), Some(&followed), &[], 1);
    assert_eq!(settled(&plan).0, RetirementOutcome::UnsupportedKind);
}

#[test]
fn a_cancelled_retirement_withdraws_only_the_pending_proposals_of_its_chain() {
    let mine = proposal(OLD, 0, "pending", 1_000, None);
    let done = proposal(OLD, 1, "approved", 1_000, None);
    let mut elsewhere = proposal(OLD, 0, "pending", 1_000, None);
    elsewhere.id = "someone-elses".into();
    let proposals = [mine.clone(), done, elsewhere];
    assert_eq!(pending_of_chain(&proposals, "dir-7", "i-1"), vec![mine.id]);
    assert!(pending_of_chain(&proposals, "dir-8", "i-1").is_empty());
}

#[test]
fn the_locator_names_the_instruction_with_or_without_a_prefix() {
    let mut c = copy();
    assert_eq!(instruction_id_of(&c).as_deref(), Some("i-1"));
    c.locator = "i-2".into();
    assert_eq!(instruction_id_of(&c).as_deref(), Some("i-2"));
    c.locator = "  ".into();
    assert_eq!(instruction_id_of(&c), None);
}
