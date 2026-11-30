//! The retirement payload of a live directive update (matrix D6, P4).
//!
//! IS-T2 owns the update message, its id (chat and delivery key, so one message
//! per chat per revision) and the Retired section of the block. This module
//! only writes the text that goes with it: every retirement of the revision in
//! one payload, each as a statement of what replaced what, then what is still
//! owed because a copy of the old wording has not been brought up to date.
//! It sends nothing and keeps no state; it reads the resolved views, whose
//! copies carry the derived state (`copy_state`).

use mast_proto::directives::{
    CopyStateKind, DirectiveCopy, DirectiveCopyKind, DirectiveView, TerminalState, in_project_set, retire_target,
};
use mast_proto::directives_render::retired_at;

/// Lines the payload shows before "N more".
const MAX_LINES: usize = 12;
/// A locator is cut to this many characters.
const LOCATOR_CHARS: usize = 80;

/// Agent-supplied text on one line: control characters (a newline included)
/// become spaces, runs of whitespace collapse, and the result is cut.
fn clean(text: &str, max: usize) -> String {
    let one_line = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out: String = one_line.chars().take(max).collect();
    if one_line.chars().count() > max {
        out.push('…');
    }
    out
}

/// What is left to do for one copy of a retired directive, as a statement, or
/// `None` when the copy needs nothing said.
fn copy_line(copy: &DirectiveCopy, device_name: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let locator = clean(&copy.locator, LOCATOR_CHARS);
    match (copy.state.kind, copy.kind) {
        (CopyStateKind::Owed, DirectiveCopyKind::Instruction) => Some(format!(
            "  The instruction {locator} still holds the old wording; a proposed change awaits the user's approval."
        )),
        (CopyStateKind::Owed, _) => Some(format!("  {locator} still holds the old wording and is owed an update.")),
        (CopyStateKind::Pending, _) => {
            let device = copy
                .state
                .device_id
                .as_deref()
                .map(|id| device_name(id).map_or_else(|| clean(id, 8), |name| clean(&name, 40)))
                .unwrap_or_else(|| "its device".to_owned());
            Some(format!("  The copy at {locator} is not retired yet; {device} has not caught up."))
        }
        (CopyStateKind::OrphanedDevice, _) => {
            Some(format!("  The copy at {locator} is on a device that is no longer paired."))
        }
        _ => None,
    }
}

/// The payload for the set of `project_item_id` as of `now_ms`: one line per
/// retirement and the copies still owed under it, or `None` when nothing in
/// the set is retired. Retirements are the ones that retire copies (ever in
/// force), ordered by when they were created; with `since_ms` only those
/// retired at or after it, so each update lists what changed in it.
pub fn retirement_payload(
    views: &[DirectiveView],
    project_item_id: Option<&str>,
    now_ms: i64,
    since_ms: Option<i64>,
    device_name: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let mut retired: Vec<(&DirectiveView, mast_proto::directives::RetireTarget)> = views
        .iter()
        .filter(|view| in_project_set(view, project_item_id))
        .filter(|view| since_ms.is_none_or(|since| retired_at(view) >= since))
        .filter_map(|view| retire_target(views, view, now_ms).map(|target| (view, target)))
        .collect();
    if retired.is_empty() {
        return None;
    }
    retired.sort_by(|a, b| (a.0.created_at, &a.0.id).cmp(&(b.0.created_at, &b.0.id)));
    let mut lines: Vec<String> = Vec::new();
    for (view, target) in &retired {
        lines.push(match (&target.terminal_id, target.terminal_state) {
            (Some(_), Some(TerminalState::Expired)) => format!(
                "{} is replaced by {}, which has expired.",
                view.label,
                target.labels.join(", ")
            ),
            (Some(_), _) => format!("{} is replaced by {}.", view.label, target.labels.join(", ")),
            (None, _) => format!("{} has expired.", view.label),
        });
        let mut copies: Vec<&DirectiveCopy> = view.copies.iter().collect();
        copies.sort_by(|a, b| (a.recorded_at, &a.id).cmp(&(b.recorded_at, &b.id)));
        let over_cap = copies.iter().filter(|copy| copy.state.kind == CopyStateKind::OverCap).count();
        lines.extend(copies.into_iter().filter_map(|copy| copy_line(copy, device_name)));
        if over_cap > 0 {
            lines.push(format!("  {over_cap} more copies are over the limit and were left as they are."));
        }
    }
    let total = lines.len();
    if total > MAX_LINES {
        lines.truncate(MAX_LINES);
        lines.push(format!("{} more.", total - MAX_LINES));
    }
    Some(format!("Retirements in this list:\n{}", lines.join("\n")))
}

/// The payload for the chat scope `scope_item_id` of `space_id`: the
/// retirements since `since_ms` (the time of the revision the chat last had),
/// or every one when it is `None`.
pub fn for_scope(
    workspace: &crate::WorkspaceHost,
    space_id: &str,
    scope_item_id: &str,
    now_ms: i64,
    since_ms: Option<i64>,
) -> Option<String> {
    let views = workspace.directive_views(space_id, now_ms);
    let (_, project) = workspace.item_ancestry(space_id, scope_item_id);
    let devices = workspace.read_devices().unwrap_or_default();
    let name = |id: &str| devices.iter().find(|d| d.id == id).map(|d| d.name.clone());
    retirement_payload(&views, project.as_deref(), now_ms, since_ms, &name)
}

#[cfg(test)]
mod tests;
