//! Rules the automatic hand-off applies to a coordinating chat: when its
//! context is too large, what it is asked to write first, and the point at
//! which it may be handed off.
//!
//! A coordinator is a Manager, a Lead, or any other chat that has live workers
//! it started. A chat hands off at whichever comes first of the percentage
//! thresholds of its context limit (80% asks for a status, 92% hands off at
//! once) and the Space's absolute token limit.

use mast_proto::{ContextUsage, StandingRoleKind};

use crate::agent_tools::chat_has_running_command;
use crate::orchestrator_wakes::OrchestratorWakes;
use crate::sessions::SessionsEngine;
use crate::{WorkspaceHost, doc_host::ChatDocHandle};

/// Role of the artifact a coordinating chat publishes its status under.
pub(crate) const COORDINATOR_STATUS_ROLE: &str = "coordinator-status";
/// Title of the artifact a coordinating chat publishes its status under.
pub(crate) const STATUS_TITLE: &str = "Coordinator status";

/// Fraction of the context limit at which a status is asked for.
pub(crate) const WARN_FRACTION: f64 = 0.80;
/// Fraction of the context limit at which the hand-off happens at once.
pub(crate) const CRITICAL_FRACTION: f64 = 0.92;

/// Which rule made a chat's context too large.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// Under both rules.
    None,
    /// The Space's absolute token limit was reached.
    Absolute,
    /// 80% or more of the chat's context limit.
    Percentage,
}

impl Trigger {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Absolute => "absolute",
            Self::Percentage => "percentage",
        }
    }
}

/// The verdict on one chat's context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    /// The status should be asked for (or the chat handed off, for a chat
    /// that writes none).
    pub warn: bool,
    /// Hand off now, from whatever status exists.
    pub critical: bool,
    /// The rule that fired first, `None` when `warn` is false.
    pub trigger: Trigger,
}

/// Judge `usage`, already measured against the chat's own limit, and the raw
/// token count against `absolute` (`0` turns the absolute rule off). A role
/// that is not a coordinator passes `absolute = 0`.
pub(crate) fn judge(usage: Option<ContextUsage>, absolute: u64) -> Verdict {
    let fraction = usage.and_then(|usage| usage.fraction());
    let critical = fraction.is_some_and(|fraction| fraction >= CRITICAL_FRACTION);
    let percentage = fraction.is_some_and(|fraction| fraction >= WARN_FRACTION);
    let tokens = usage.and_then(|usage| usage.tokens);
    let over = absolute > 0 && tokens.is_some_and(|tokens| tokens >= absolute);
    // A chat that ignores the request for its status must still stop growing.
    let critical = critical || (absolute > 0 && tokens.is_some_and(|tokens| tokens >= ceiling(absolute)));
    // Both can hold at once; the absolute limit is named only when it fired
    // before the percentage did.
    let trigger = if percentage {
        Trigger::Percentage
    } else if over {
        Trigger::Absolute
    } else {
        Trigger::None
    };
    Verdict { warn: percentage || over || critical, critical, trigger }
}

/// Whether the harness compacted a chat after it crossed the status threshold:
/// `peak` (measured against the chat's limit) reached [`WARN_FRACTION`] and
/// the current count has since dropped below it. Claude Code compacts below
/// [`CRITICAL_FRACTION`] of its auto-compact window, so without this a chat
/// that ignores the status request compacts forever and never hands off.
pub(crate) fn compacted_past_warn(peak: Option<ContextUsage>, current: Option<u64>) -> bool {
    let Some(peak) = peak else { return false };
    let crossed = peak.fraction().is_some_and(|f| f >= WARN_FRACTION);
    let dropped = ContextUsage { tokens: current, ..peak }.fraction().is_some_and(|f| f < WARN_FRACTION);
    crossed && dropped
}

/// The tokens at which a chat is handed off at once whatever it has answered:
/// 1.2 times the limit, held to 300k unless the limit itself is higher.
pub(crate) fn ceiling(absolute: u64) -> u64 {
    (absolute.saturating_mul(6) / 5).min(HARD_CEILING_TOKENS).max(absolute)
}

/// The most a limit below it is allowed to grow to before the hand-off is forced.
const HARD_CEILING_TOKENS: u64 = 300_000;

/// The absolute limit that applies to a holder of `role`: only coordinating
/// roles have one.
pub(crate) fn absolute_limit(role: StandingRoleKind, setting: u64) -> u64 {
    match role {
        StandingRoleKind::Manager
        | StandingRoleKind::Lead
        | StandingRoleKind::Coordinator
        | StandingRoleKind::SpaceManager => setting,
        _ => 0,
    }
}

/// The newest Coordinator status that `source` itself wrote, as its revision
/// and text. The artifact is shared by every chat on the item, so only
/// revisions written by the chat that was asked are trusted: a worker on the
/// same item can not put words in a coordinator's mouth.
pub(crate) fn status_of(
    artifacts: &crate::artifacts::ArtifactsService, workspace: &WorkspaceHost, space: &str, item: &str, source: &str,
) -> Option<(u32, String)> {
    status_of_at(artifacts, workspace, space, item, source).map(|(revision, _, text)| (revision, text))
}

/// [`status_of`] with the epoch milliseconds the revision was published.
pub(crate) fn status_of_at(
    artifacts: &crate::artifacts::ArtifactsService, workspace: &WorkspaceHost, space: &str, item: &str, source: &str,
) -> Option<(u32, i64, String)> {
    status_revision(artifacts, workspace, space, item, Some(source))
}

/// Whether any agent-written Coordinator status revision on `item`, from any
/// chat, is a brief: once one is, the item's coordinators never publish free
/// text again (D-94). Read newest first, stopping at the first brief.
pub(crate) fn status_briefed(
    artifacts: &crate::artifacts::ArtifactsService, workspace: &WorkspaceHost, space: &str, item: &str,
) -> bool {
    status_artifact(workspace, space, item).is_some_and(|artifact| {
        let agent: Vec<u32> = artifact.revisions.iter()
            .filter(|revision| revision.by.kind == mast_proto::WorkOutlineActorKind::Agent)
            .map(|revision| revision.id)
            .collect();
        crate::briefing::any_brief(artifacts, &artifact, agent)
    })
}

/// The Coordinator status artifact on `item`. The fixed title and role
/// together name it; a look-alike under the role alone (a file publish) is
/// never the status.
fn status_artifact(workspace: &WorkspaceHost, space: &str, item: &str) -> Option<mast_proto::artifacts::ArtifactView> {
    workspace.artifacts_of_space(space).into_iter().find(|artifact| {
        artifact.archived_at.is_none()
            && artifact.work_item_id.as_deref() == Some(item)
            && artifact.role.as_deref().is_some_and(|role| role.trim().eq_ignore_ascii_case(COORDINATOR_STATUS_ROLE))
            && mast_proto::artifacts::normalize_title(&artifact.title) == mast_proto::artifacts::normalize_title(STATUS_TITLE)
    })
}

fn status_revision(
    artifacts: &crate::artifacts::ArtifactsService, workspace: &WorkspaceHost, space: &str, item: &str,
    source: Option<&str>,
) -> Option<(u32, i64, String)> {
    let artifact = status_artifact(workspace, space, item)?;
    let (revision, at) = artifact.revisions.iter()
        .filter(|revision| revision.by.kind == mast_proto::WorkOutlineActorKind::Agent
            && source.is_none_or(|source| revision.by.chat_id.as_deref() == Some(source)))
        .map(|revision| (revision.id, revision.at)).max()?;
    let bytes = artifacts.revision_bytes(&crate::briefing::pinned_to(artifact, revision)).ok()?;
    // The publish refuses a document over MANAGER_STATUS_MAX_BYTES, so nothing is cut here.
    Some((revision, at, String::from_utf8_lossy(&bytes).into_owned()))
}

/// Whether `chat` has live workers it started: a chat that is not archived
/// and was started by it.
pub(crate) fn has_live_workers(workspace: &WorkspaceHost, chat: &str) -> bool {
    workspace.read_chats().is_ok_and(|chats| {
        chats.iter().any(|worker| !worker.archived && worker.parent_chat_id.as_deref() == Some(chat))
    })
}

/// The quiet point: the chat is between turns with nothing queued or pending
/// (as the standing roles already required), no command it started is still
/// running, and no worker report is being delivered to it. A chat past its
/// critical threshold may have commands running: a chat that keeps relaunching
/// long watchers would otherwise never be handed off. A landing is a git
/// operation the merge queue records, not a state of the chat, and its report
/// reaches the coordinator as a worker report, so it needs no check of its own.
pub(crate) fn at_quiet_point(
    sessions: &SessionsEngine, wakes: &OrchestratorWakes, handle: &ChatDocHandle, critical: bool,
) -> bool {
    quiet(crate::automatic_manager_handoff::source_ready(sessions, handle), handle.chat_id(), wakes, critical)
}

fn quiet(ready: bool, chat: &str, wakes: &OrchestratorWakes, critical: bool) -> bool {
    ready && (critical || !chat_has_running_command(chat)) && !wakes.report_in_flight(chat)
}

/// Whether a wake for a chat still stands between its report and its turn.
/// `phase` is `None` with no wake, `Some(false)` queued and `Some(true)` once
/// dispatched. A dispatched wake whose session is idle was missed or errored:
/// no turn will finish it, so it must not hold a hand-off.
pub(crate) fn wake_in_flight(phase: Option<bool>, session_busy: bool) -> bool {
    match phase {
        None => false,
        Some(false) => true,
        Some(true) => session_busy,
    }
}

/// What a coordinating chat is asked for at the warning threshold.
pub(crate) fn status_nudge_text(baseline_revision: u32) -> String {
    let basis = if baseline_revision == 0 {
        "none exists yet".to_owned()
    } else {
        format!("your latest revision is {baseline_revision}")
    };
    format!(
        "{} for the Coordinator status]\nThis chat's context is large and Mast will hand it off to a fresh chat at the next quiet point. \
Publish your Coordinator status brief now with `artifact_publish`: `role: \"{COORDINATOR_STATUS_ROLE}\"`, `title: \"Coordinator status\"`, the whole brief as inline `content` (no `path`), a one-line `note` and an `idempotencyKey` ({basis}). \
{shape} {ledger} The successor starts from this brief and the hand-off packet, not from this chat's transcript. {checkpoint} Then stop; do not do other work in this turn.",
        mast_proto::SYSTEM_MESSAGE_PREFIX,
        checkpoint = mast_proto::DIRECTIVE_CHECKPOINT_SENTENCE,
        shape = mast_proto::STATUS_BRIEF_SHAPE,
        ledger = mast_proto::STATUS_BRIEF_LEDGER,
    )
}

/// The successor's first prompt, from the predecessor's Coordinator status.
pub(crate) fn successor_prompt(
    source: &str, status: Option<&str>, trigger: Trigger, running: &[(String, std::path::PathBuf)],
) -> String {
    let basis = match trigger {
        Trigger::Absolute => "its context reached the Space's token limit for coordinators",
        _ => "its context neared the window",
    };
    let mut prompt = match status {
        Some(status) => format!(
            "{header}\n\nContinue as the coordinator of the workers now reporting to you. The previous chat ({source}) was handed off because {basis}. \
Start from its Coordinator status, quoted below as the predecessor's brief, not its transcript.\n\n{brief}\n\n{status}",
            header = mast_proto::HANDOFF_HISTORY_HEADER,
            brief = crate::handoff_packet::BRIEF_HEADING,
            status = crate::handoff_packet::quote_brief(status),
        ),
        None => format!(
            "{header}\n\nContinue as the coordinator of the workers now reporting to you. The previous chat ({source}) was handed off because {basis}, \
and it published no Coordinator status. {facts} Use the read_chat tool for that. Then pick up where it left off.",
            header = mast_proto::HANDOFF_HISTORY_HEADER,
            facts = mast_proto::HANDOFF_READ_FOR_FACTS,
        ),
    };
    // The exit of a command the predecessor started wakes the successor through
    // the recorded hand-off; the logs are named so it can read output sooner.
    if !running.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(crate::handoff_packet::RUNNING_HEADING);
        prompt.push_str("\n\n[Mast: the previous chat started these commands and they are still running. Each one's exit will wake you with its result; the logs are listed if you want the output sooner.]");
        for (run, log) in running {
            prompt.push_str(&format!("\n- run {run}: {}", log.display()));
        }
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(tokens: u64, window: u64) -> Option<ContextUsage> {
        Some(ContextUsage { tokens: Some(tokens), window: Some(window) })
    }

    #[test]
    fn the_absolute_limit_fires_before_the_percentage() {
        // 250k of a 1M window is 25%.
        let verdict = judge(usage(250_000, 1_000_000), 250_000);
        assert!(verdict.warn && !verdict.critical);
        assert_eq!(verdict.trigger, Trigger::Absolute);
    }

    #[test]
    fn the_percentage_fires_before_the_absolute_limit() {
        // 80% of a 200k window is 160k, under a 250k limit.
        let verdict = judge(usage(160_000, 200_000), 250_000);
        assert!(verdict.warn && !verdict.critical);
        assert_eq!(verdict.trigger, Trigger::Percentage);
        assert!(judge(usage(190_000, 200_000), 250_000).critical);
    }

    #[test]
    fn a_compaction_after_the_status_threshold_forces_the_hand_off() {
        // A 250k chat the CLI compacted at 218k, measured at its peak.
        let peak = Some(ContextUsage { tokens: Some(218_000), window: Some(1_000_000) }.within_limit(Some(250_000)));
        assert!(judge(peak, 0).warn && !judge(peak, 0).critical, "87% alone only asks for a status");
        assert!(compacted_past_warn(peak, Some(17_000)));
        // Still at or above the threshold: no compaction to act on.
        assert!(!compacted_past_warn(peak, Some(218_000)));
        assert!(!compacted_past_warn(peak, Some(205_000)), "a dip that stays past 80% is not a compaction");
        // A compaction that happened below the threshold is not a crossing.
        let low = Some(ContextUsage { tokens: Some(150_000), window: Some(250_000) });
        assert!(!compacted_past_warn(low, Some(20_000)));
        assert!(!compacted_past_warn(None, Some(20_000)));
        assert!(!compacted_past_warn(peak, None));
    }

    #[test]
    fn a_chat_that_ignores_the_request_is_forced_at_the_ceiling() {
        assert_eq!(ceiling(250_000), 300_000);
        assert_eq!(ceiling(100_000), 120_000);
        assert_eq!(ceiling(400_000), 400_000);
        assert!(!judge(usage(299_999, 1_000_000), 250_000).critical);
        let forced = judge(usage(300_000, 1_000_000), 250_000);
        assert!(forced.critical && forced.trigger == Trigger::Absolute);
        assert!(!judge(usage(900_000, 1_000_000), 0).critical);
    }

    #[test]
    fn a_dispatched_wake_on_an_idle_session_is_not_in_flight() {
        assert!(!wake_in_flight(None, true));
        assert!(wake_in_flight(Some(false), false), "a queued wake is still owed");
        assert!(wake_in_flight(Some(true), true));
        assert!(!wake_in_flight(Some(true), false));
    }

    #[test]
    fn neither_rule_firing_leaves_the_chat_alone() {
        assert_eq!(judge(usage(249_999, 1_000_000), 250_000).trigger, Trigger::None);
        assert!(!judge(usage(249_999, 1_000_000), 250_000).warn);
    }

    #[test]
    fn a_zero_limit_leaves_only_the_percentage_rule() {
        assert!(judge(usage(900_000, 1_000_000), 0).warn);
        assert_eq!(judge(usage(500_000, 1_000_000), 0).trigger, Trigger::None);
    }

    #[test]
    fn tokens_without_a_window_still_meet_the_absolute_limit() {
        let verdict = judge(Some(ContextUsage { tokens: Some(280_000), window: None }), 250_000);
        assert_eq!((verdict.warn, verdict.critical, verdict.trigger), (true, false, Trigger::Absolute));
        assert!(!judge(None, 250_000).warn);
    }

    #[test]
    fn only_coordinating_roles_have_an_absolute_limit() {
        assert_eq!(absolute_limit(StandingRoleKind::Manager, 250_000), 250_000);
        assert_eq!(absolute_limit(StandingRoleKind::Lead, 250_000), 250_000);
        assert_eq!(absolute_limit(StandingRoleKind::Coordinator, 250_000), 250_000);
        assert_eq!(absolute_limit(StandingRoleKind::Assistant, 250_000), 0);
    }

    #[test]
    fn coordinator_status_request_asks_for_the_brief() {
        let text = status_nudge_text(2);
        assert!(text.contains(mast_proto::DIRECTIVE_CHECKPOINT_SENTENCE));
        assert!(text.contains(mast_proto::STATUS_BRIEF_LEDGER) && text.contains("1,500"));
        for section in mast_proto::MANAGER_STATUS_SECTIONS {
            assert!(text.contains(section), "{section}");
        }
        for old in ["(user, <date>)", "Decisions", "Next steps", "Workers and what each is doing"] {
            assert!(!text.contains(old), "{old}");
        }
    }

    #[test]
    fn the_successor_is_told_to_start_from_the_status() {
        let text = successor_prompt("chat-a", Some("## Goal\nShip"), Trigger::Absolute, &[]);
        assert!(text.contains("## Goal\nShip") && text.contains("token limit"));
        assert!(text.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
        let bare = successor_prompt("chat-a", None, Trigger::Percentage, &[]);
        assert!(bare.contains("read_chat") && bare.contains(mast_proto::HANDOFF_READ_FOR_FACTS));
        assert!(bare.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
        assert!(!bare.contains("conversation and decisions"));
        let running = [("run-7".to_owned(), std::path::PathBuf::from("/runs/run-7.log"))];
        let listed = successor_prompt("chat-a", None, Trigger::Percentage, &running);
        assert!(listed.contains("run-7") && listed.contains("/runs/run-7.log"));
    }
}
