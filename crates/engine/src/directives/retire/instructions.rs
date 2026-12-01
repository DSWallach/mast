//! Instruction copies of a retired directive (matrix P5, R5).
//!
//! A Work Outline instruction that holds a retired directive's wording is
//! never rewritten by the engine: the reconcile proposes an edit (the
//! replacement's wording) or a remove (the directive expired, or its
//! replacement did), and only the user approves it. The pure part is
//! [`plan`]; `Reconciler::reconcile_instruction` applies it.
//!
//! The proposal id derives from the retiring directive, the instruction, the
//! hash of the instruction's text the proposal is made against and a
//! generation, so a retry finds the row and two peers with different base
//! text never collide. The generation lets a re-proposal differ from the
//! lapsed one it replaces. The state of the chain is read from the proposals
//! themselves; nothing else stores it.
//!
//! | Proposals of this directive and instruction | Copy |
//! |---|---|
//! | one is approved, or the instruction is archived or no longer holds the wording | `retired` |
//! | none | create one, `owed` |
//! | one is pending and current | `owed`, no approval is ever automatic |
//! | the user rejected one | `dismissed`, never proposed again |
//! | the pending one lapsed | one re-proposal, a second lapse reads `dismissed` |
//! | the pending one is stale against the current text | one re-proposal, a second stale reads `dismissed` |

use mast_proto::directives::{
    DirectiveCopy, DirectiveView, RetireTarget, RetirementOutcome, TerminalState, limits, text_hash,
};
use mast_proto::work_outline::roles;
use mast_proto::{
    InstructionProposalStatus, InstructionProposalTarget, ProposalAction, ProposeWorkItemInstructionParams,
    RejectWorkItemInstructionProposalParams, WorkItemInstructionProposalView, WorkItemInstructionView,
    WorkOutlineActorKind, WorkOutlineMutation, derive_id, superseded_proposal_reason,
};

use super::super::conflicts::{JACCARD_THRESHOLD, jaccard, tokens};
use super::holds_stale_wording;

/// A pending proposal this old counts as lapsed. The registry has no expiry
/// for instruction proposals, so this is the window an unreviewed directive
/// proposal lasts.
pub const PROPOSAL_LAPSE_MS: i64 = limits::UNREVIEWED_EXPIRY_MS;
/// Proposals one (directive, instruction) pair may ever have: the first, the
/// stale and the lapse re-proposal, and one spare for a cancelled one.
const MAX_GENERATIONS: u32 = 4;
/// Each cause gets one re-proposal.
const MAX_RE_PROPOSALS_PER_CAUSE: usize = 1;
/// A reason shown to the user is cut here.
const REASON_CHARS: usize = 200;

/// The instruction id a copy's locator names (`instruction:<id>` or bare).
pub fn instruction_id_of(copy: &DirectiveCopy) -> Option<String> {
    let locator = copy.locator.trim();
    let id = locator.strip_prefix("instruction:").unwrap_or(locator).trim();
    (!id.is_empty()).then(|| id.to_owned())
}

/// The operation id of one proposal of the chain.
pub fn operation_id(retiring_id: &str, instruction_id: &str, base_hash: &str, generation: u32) -> String {
    let key = format!("{retiring_id}|{instruction_id}|{base_hash}|{generation}");
    format!("retire-instruction:{}", &text_hash(&key)[..40])
}

/// The proposal id `operation_id` produces.
pub fn proposal_id(operation_id: &str) -> String {
    derive_id(operation_id, roles::PROPOSAL)
}

/// The operation id of the system's rejection of one proposal.
pub fn reject_operation_id(proposal_id: &str) -> String {
    format!("retire-reject:{}", &text_hash(proposal_id)[..40])
}

/// The generation of `proposal` when it belongs to the chain of
/// (`retiring_id`, `instruction_id`), else `None`.
fn generation_of(proposal: &WorkItemInstructionProposalView, retiring_id: &str, instruction_id: &str) -> Option<u32> {
    let base = text_hash(proposal.base_text.as_deref()?);
    (0..MAX_GENERATIONS).find(|g| proposal_id(&operation_id(retiring_id, instruction_id, &base, *g)) == proposal.id)
}

/// A proposal the system withdrew, or one another approval replaced: not the
/// user's decision about this pair.
fn is_withdrawn(proposal: &WorkItemInstructionProposalView) -> bool {
    proposal.status == InstructionProposalStatus::Rejected
        && proposal.review.as_ref().is_some_and(|review| {
            review.by.kind == WorkOutlineActorKind::System
                || review
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.starts_with(superseded_proposal_reason("").as_str()))
        })
}

/// The proposals of the chain, lowest generation first.
fn chain<'a>(
    proposals: &'a [WorkItemInstructionProposalView],
    retiring_id: &str,
    instruction_id: &str,
) -> Vec<(u32, &'a WorkItemInstructionProposalView)> {
    let mut ours: Vec<_> = proposals
        .iter()
        .filter_map(|p| generation_of(p, retiring_id, instruction_id).map(|g| (g, p)))
        .collect();
    ours.sort_by(|a, b| (a.0, &a.1.id).cmp(&(b.0, &b.1.id)));
    ours
}

/// The pending proposals of the chain: what a cancelled retirement rejects.
pub fn pending_of_chain(
    proposals: &[WorkItemInstructionProposalView],
    retiring_id: &str,
    instruction_id: &str,
) -> Vec<String> {
    chain(proposals, retiring_id, instruction_id)
        .into_iter()
        .filter(|(_, p)| p.status == InstructionProposalStatus::Pending)
        .map(|(_, p)| p.id.clone())
        .collect()
}

/// A proposal to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub action: ProposalAction,
    /// The new wording (empty for a remove).
    pub text: String,
    pub generation: u32,
    pub operation_id: String,
    pub supersedes: Option<String>,
    pub rationale: String,
}

impl Draft {
    pub fn proposal_id(&self) -> String {
        proposal_id(&self.operation_id)
    }

    pub fn mutation(&self, instruction: &WorkItemInstructionView) -> WorkOutlineMutation {
        WorkOutlineMutation::ProposeWorkItemInstruction(ProposeWorkItemInstructionParams {
            space_id: Some(instruction.space_id.clone()),
            target: InstructionProposalTarget::default(),
            origin: Default::default(),
            text: self.text.clone(),
            action: self.action,
            instruction_id: Some(instruction.id.clone()),
            rationale: Some(self.rationale.clone()),
            supersedes_proposal_id: self.supersedes.clone(),
            operation_id: self.operation_id.clone(),
        })
    }
}

/// What the copy should do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Write this outcome.
    Settle { outcome: RetirementOutcome, reason: Option<String> },
    /// Create the proposal, then write `owed`.
    Propose(Draft),
    /// A current proposal waits for the user: write `owed`.
    Await { proposal_id: String },
}

/// The decision for one instruction copy, and the proposals to reject first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub reject: Vec<String>,
    pub next: Next,
}

fn settle(outcome: RetirementOutcome, reason: &str) -> Plan {
    Plan {
        reject: Vec::new(),
        next: Next::Settle { outcome, reason: Some(reason.to_owned()) },
    }
}

/// Everything [`plan`] reads.
pub struct Facts<'a> {
    pub view: &'a DirectiveView,
    pub copy: &'a DirectiveCopy,
    pub target: &'a RetireTarget,
    /// The instruction the locator names, when it is in this Space.
    pub instruction: Option<&'a WorkItemInstructionView>,
    pub proposals: &'a [WorkItemInstructionProposalView],
    pub now_ms: i64,
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The decision for `facts`.
pub fn plan(facts: &Facts<'_>) -> Plan {
    let Some(instruction) = facts.instruction else {
        return settle(RetirementOutcome::Missing, "the instruction was not found in this Space");
    };
    if instruction.template_instruction_id.is_some() {
        return settle(
            RetirementOutcome::UnsupportedKind,
            "the instruction follows a child template; change the template rule",
        );
    }
    let ours = chain(facts.proposals, &facts.view.id, &instruction.id);
    if ours.iter().any(|(_, p)| p.status == InstructionProposalStatus::Approved) {
        return settle(RetirementOutcome::Retired, "the proposal was approved and applied");
    }
    if instruction.archived() {
        return settle(RetirementOutcome::Retired, "the instruction is archived");
    }
    let replaced_in_force = facts.target.terminal_id.is_some()
        && facts.target.terminal_state == Some(TerminalState::InForce)
        && !facts.target.text.trim().is_empty();
    if replaced_in_force && collapse(&instruction.text) == collapse(&facts.target.text) {
        return settle(RetirementOutcome::Retired, "the instruction already holds the new wording");
    }
    let holds = holds_stale_wording(&instruction.text, &facts.view.text)
        || facts.copy.hash.as_deref() == Some(text_hash(&instruction.text).as_str());
    if !holds {
        let related = jaccard(&tokens(&instruction.text), &tokens(&facts.view.text)) >= JACCARD_THRESHOLD;
        return if related {
            settle(RetirementOutcome::Retired, "the instruction no longer holds the retired wording")
        } else {
            settle(RetirementOutcome::Unrelated, "the instruction does not hold the retired wording")
        };
    }
    if ours.iter().any(|(_, p)| p.status == InstructionProposalStatus::Rejected && !is_withdrawn(p)) {
        return settle(RetirementOutcome::Dismissed, "the user rejected the proposal");
    }

    let pending: Vec<_> = ours.iter().filter(|(_, p)| p.status == InstructionProposalStatus::Pending).collect();
    let next_generation = ours.last().map_or(0, |(g, _)| g + 1);
    let Some((_, head)) = pending.last().map(|entry| **entry) else {
        return propose(facts, instruction, replaced_in_force, next_generation, None);
    };
    let (stale_used, lapse_used) = re_proposals_used(&ours);
    let stale = head.is_stale_against(instruction);
    let lapsed = facts.now_ms.saturating_sub(head.created_at) >= PROPOSAL_LAPSE_MS;
    let (needed, used, why) = if stale {
        (true, stale_used, "the proposal was stale and its replacement was too")
    } else {
        (lapsed, lapse_used, "the proposal lapsed unreviewed and its replacement did too")
    };
    if !needed {
        return Plan { reject: Vec::new(), next: Next::Await { proposal_id: head.id.clone() } };
    }
    if used >= MAX_RE_PROPOSALS_PER_CAUSE {
        return Plan {
            reject: pending.iter().map(|(_, p)| p.id.clone()).collect(),
            next: Next::Settle { outcome: RetirementOutcome::Dismissed, reason: Some(why.to_owned()) },
        };
    }
    propose(facts, instruction, replaced_in_force, next_generation, Some(head.id.clone()))
}

/// Re-proposals already made for each cause. A proposal that supersedes
/// another of the chain was made because that one was stale when its base
/// text differs from this one's, else because it lapsed.
fn re_proposals_used(ours: &[(u32, &WorkItemInstructionProposalView)]) -> (usize, usize) {
    let (mut stale, mut lapse) = (0, 0);
    for (_, p) in ours {
        let Some(previous) = p
            .supersedes_proposal_id
            .as_deref()
            .and_then(|id| ours.iter().find(|(_, q)| q.id == id))
        else {
            continue;
        };
        if previous.1.base_text == p.base_text {
            lapse += 1;
        } else {
            stale += 1;
        }
    }
    (stale, lapse)
}

fn propose(
    facts: &Facts<'_>,
    instruction: &WorkItemInstructionView,
    replaced_in_force: bool,
    generation: u32,
    supersedes: Option<String>,
) -> Plan {
    if generation >= MAX_GENERATIONS {
        return settle(RetirementOutcome::Dismissed, "the proposals for this instruction were withdrawn too often");
    }
    let label = &facts.view.label;
    let (action, text, rationale) = if replaced_in_force {
        let new_text = if instruction.text.contains(&facts.view.text) {
            instruction.text.replacen(&facts.view.text, &facts.target.text, 1)
        } else {
            facts.target.text.clone()
        };
        (
            ProposalAction::Edit,
            new_text,
            format!("{label} is replaced by {}.", facts.target.labels.join(", ")),
        )
    } else if facts.target.terminal_id.is_some() {
        (
            ProposalAction::Remove,
            String::new(),
            format!("{label} was replaced by {}, which has expired.", facts.target.labels.join(", ")),
        )
    } else {
        (
            ProposalAction::Remove,
            String::new(),
            format!("{label} expired: {}.", cut(&facts.target.text, 120)),
        )
    };
    if action == ProposalAction::Edit {
        if text.chars().count() > mast_proto::limits::MAX_INSTRUCTION_TEXT_CHARS {
            return settle(RetirementOutcome::Refused, "the new wording is too long for an instruction");
        }
        if text.trim().is_empty() || text == instruction.text {
            return settle(RetirementOutcome::Retired, "the instruction already holds the new wording");
        }
    }
    let operation_id = operation_id(&facts.view.id, &instruction.id, &text_hash(&instruction.text), generation);
    Plan {
        reject: Vec::new(),
        next: Next::Propose(Draft { action, text, generation, operation_id, supersedes, rationale }),
    }
}

/// The system's rejection of a pending proposal of a retirement that no
/// longer applies.
pub fn reject_mutation(proposal_id: &str, reason: &str) -> WorkOutlineMutation {
    WorkOutlineMutation::RejectWorkItemInstructionProposal(RejectWorkItemInstructionProposalParams {
        proposal_id: proposal_id.to_owned(),
        reason: Some(cut(reason, REASON_CHARS)),
        operation_id: reject_operation_id(proposal_id),
    })
}

/// The reason a copy waiting on a proposal carries.
pub fn awaiting_reason(proposal_id: &str) -> String {
    format!("awaiting approval of proposal {proposal_id}")
}

#[cfg(test)]
mod tests;
