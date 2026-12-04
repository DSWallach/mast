//! What a successor reads about the directive ledger at a hand-off (IS-T2,
//! design §4.1, §4.2, §6.1, §6.2): the `<mast_directives>` block with the
//! predecessor's retired wording, the set revision recorded for the
//! generation, the status sections Mast substitutes, and the short system
//! messages that keep a live chat current.
//!
//! The block itself is rendered by `mast_proto::directives_render`, the same
//! function the version 2 envelope uses, so the seed and the envelope agree.

use mast_proto::directives::{DirectiveSetRevision, DirectiveView, in_project_set};
use mast_proto::directives_render::{
    BlockOptions, BlockOverflow, NamedInstruction, directive_mint_key, mint_key_of_entries, render_directive_block,
};
use mast_proto::work_outline::{
    WorkOutlineActor, WorkOutlineActorKind, WorkOutlineError, WorkOutlineErrorCode,
};
use mast_proto::WorkOutlineMutation;
use mast_proto::directives::RecordDirectiveSetRevisionParams;

use crate::WorkspaceHost;

/// Marker words that may mean the user stated a directive (design §5.1).
pub const DIRECTIVE_MARKERS: [&str; 9] = [
    "instead",
    "from now on",
    "never",
    "always",
    "any more",
    "anymore",
    "replace",
    "correction",
    "stop",
];

/// One system message per completed turn at most: the marker nudge (§5.1).
pub fn marker_nudge_text() -> String {
    format!(
        "{}, not from the user: directive check]\nDavid may have stated a directive. Propose it with `directive_propose` and cite his message, or reply \"none\".",
        mast_proto::SYSTEM_MESSAGE_PREFIX,
    )
}

/// Whether `text` holds a marker word, matched on word boundaries and
/// ignoring case.
pub fn has_directive_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    let padded: String = lower
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' })
        .collect();
    let words = format!(" {} ", padded.split_whitespace().collect::<Vec<_>>().join(" "));
    DIRECTIVE_MARKERS.iter().any(|marker| words.contains(&format!(" {marker} ")))
}

/// What a hand-off adds to the successor's first prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffDirectives {
    /// Header and block, ready to put in a prompt.
    pub text: String,
    /// The set revision recorded or reused for this generation. `None` when
    /// the set is over the 60-entry revision limit or the write failed.
    pub revision_id: Option<String>,
    /// Replaces the bodies of the status Decisions and Standing preferences.
    pub status_replacement: Option<String>,
    /// What the block left out, and a line for the successor when it did.
    pub overflow: BlockOverflow,
    pub notice: Option<String>,
}

fn system_actor(device_id: &str) -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::System,
        device_id: device_id.to_owned(),
        chat_id: None,
        message_id: None,
    }
}

/// The latest recorded revision of a project's set, by generation.
fn latest_revision(
    workspace: &WorkspaceHost,
    space_id: &str,
    project: Option<&str>,
) -> Option<DirectiveSetRevision> {
    workspace
        .directive_set_revisions(space_id)
        .into_iter()
        .filter(|revision| revision.project_item_id.as_deref() == project)
        .max_by_key(|revision| revision.generation)
}

/// Record the project's set as the next generation, only when it changed
/// since the latest revision (design §4.1: no change, no new generation).
/// The operation id hashes the project, the parent revision and the mint
/// key, so a replay and a racing hand-off over the same parent collide into
/// one row, and the shared row carries no holder chat.
///
/// `Ok(None)`: nothing to record (an empty set with no history). The writer
/// recomputes the entries when it writes, so the row can be one change ahead
/// of `views`; the live chat's delivery key corrects that at its next turn.
pub fn record_generation(
    workspace: &WorkspaceHost,
    space_id: &str,
    project: Option<&str>,
    views: &[DirectiveView],
) -> Result<Option<String>, WorkOutlineError> {
    let mint = directive_mint_key(views, project);
    let latest = latest_revision(workspace, space_id, project);
    if let Some(latest) = &latest
        && mint_key_of_entries(&latest.entries) == mint
    {
        return Ok(Some(latest.id.clone()));
    }
    let has_entries = views.iter().any(|v| in_project_set(v, project) && v.entry_state().is_some());
    if latest.is_none() && !has_entries {
        return Ok(None);
    }
    let parent = latest.as_ref().map_or("none", |revision| revision.id.as_str());
    let operation_id = mast_proto::directives::text_hash(&format!(
        "directive generation\n{space_id}\n{}\n{parent}\n{mint}",
        project.unwrap_or("")
    ));
    let reply = workspace.work_outline_mutate(
        &WorkOutlineMutation::RecordDirectiveSetRevision(Box::new(RecordDirectiveSetRevisionParams {
            space_id: space_id.to_owned(),
            project_item_id: project.map(str::to_owned),
            holder_chat_id: None,
            approved: false,
            operation_id,
        })),
        &system_actor(workspace.device_id()),
        &[],
    )?;
    Ok(reply.directive_set_revision_id)
}

/// Raise one `fyi` notice on the project's item (a Needs You item) saying the
/// directive list is larger than a hand-off shows in full. One per project:
/// the dedupe key repeats it silently, and a repeat with other counts is
/// ignored rather than failing the hand-off.
pub fn raise_directive_notice(
    workspace: &WorkspaceHost,
    project_item_id: &str,
    detail: &str,
) -> Result<(), WorkOutlineError> {
    use mast_proto::work_outline_user_actions::{
        CreateUserActionRequestParams, UserActionKind, UserActionOriginKind, UserActionPriority,
        UserActionRequestOrigin,
    };
    let dedupe_key = format!("directives-overflow:{project_item_id}");
    let mutation = WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
        options: Vec::new(),
        links: Vec::new(),
        facts: Vec::new(),
        kind: Some(UserActionKind::Notice),
        priority: Some(UserActionPriority::Fyi),
        work_item_id: project_item_id.to_owned(),
        origin: UserActionRequestOrigin {
            kind: UserActionOriginKind::System,
            chat_id: String::new(),
            message_id: None,
            tool_call_id: None,
        },
        text: "The directive list is too long to show in full. Consolidate it.".to_owned(),
        info: Some(detail.to_owned()),
        dedupe_key: Some(dedupe_key.clone()),
        operation_id: mast_proto::derive_id(&dedupe_key, "directive-overflow-notice"),
    });
    match workspace.work_outline_mutate(&mutation, &system_actor(workspace.device_id()), &[]) {
        Ok(_) => Ok(()),
        Err(error) if error.code == WorkOutlineErrorCode::OperationConflict => Ok(()),
        Err(error) => Err(error),
    }
}

/// The instructions in effect for `scope_item_id` as (id, text), so an
/// override line quotes what it overrides. Read only when the project's set
/// has an override in force: the outline is materialized for it.
fn override_targets(
    workspace: &WorkspaceHost,
    space_id: &str,
    scope_item_id: &str,
    views: &[DirectiveView],
    project: Option<&str>,
) -> Vec<(String, String)> {
    let any_override = views.iter().any(|v| {
        in_project_set(v, project) && v.kind == mast_proto::directives::DirectiveKind::Override && v.has_effect()
    });
    if !any_override {
        return Vec::new();
    }
    let snapshot = mast_doc::materialize_work_outline(space_id, &workspace.work_outline_inputs(space_id));
    let global = workspace.mast_global_instructions();
    snapshot
        .effective_instructions_with_global(scope_item_id, &global)
        .entries
        .into_iter()
        .map(|entry| (entry.instruction_id, entry.text))
        .collect()
}

fn named(targets: &[(String, String)]) -> Vec<NamedInstruction<'_>> {
    targets.iter().map(|(id, text)| NamedInstruction { id, text }).collect()
}

/// Raise the overflow notice for the project of `scope_item_id` when its
/// current block leaves something out. Best effort.
pub fn note_overflow(workspace: &WorkspaceHost, space_id: &str, scope_item_id: &str, now_ms: i64) {
    let views = workspace.directive_views(space_id, now_ms);
    let (_, project) = workspace.item_ancestry(space_id, scope_item_id);
    let Some(project) = project else { return };
    // Render as the chat sees it: an override line quotes the instruction it
    // overrides, which counts toward the character budget.
    let targets = override_targets(workspace, space_id, scope_item_id, &views, Some(&project));
    let instructions = named(&targets);
    let options = BlockOptions { instructions: &instructions, ..BlockOptions::default() };
    let Some(block) = render_directive_block(&views, Some(&project), &options) else { return };
    if block.overflow.any() {
        overflow_notice(workspace, &project, &block.overflow, None);
    }
}

fn overflow_notice(
    workspace: &WorkspaceHost,
    project: &str,
    overflow: &BlockOverflow,
    entries_over_limit: Option<usize>,
) {
    let mut parts = Vec::new();
    if let Some(entries) = entries_over_limit {
        parts.push(format!(
            "The set has {entries} entries, over the {} a revision can record, so none was recorded",
            mast_proto::directives::limits::MAX_REVISION_ENTRIES
        ));
    }
    if overflow.decisions_collapsed > 0 {
        parts.push(format!("{} of the oldest decisions were collapsed into a count", overflow.decisions_collapsed));
    }
    if overflow.preferences_collapsed > 0 {
        parts.push(format!("{} preferences were collapsed into a count", overflow.preferences_collapsed));
    }
    if overflow.unapproved_hidden > 0 {
        parts.push(format!("{} unapproved directives were not shown", overflow.unapproved_hidden));
    }
    if overflow.proposed_hidden > 0 {
        parts.push(format!("{} proposals were not shown", overflow.proposed_hidden));
    }
    if overflow.rules_over_budget {
        parts.push("the overrides, focus, tasks and rules alone pass the limits".to_owned());
    }
    let detail = format!(
        "A hand-off or a live update shows at most {} entries and {} characters. {}. Retire or merge directives so the whole list fits.",
        mast_proto::directives_render::BLOCK_MAX_ENTRIES,
        mast_proto::directives_render::BLOCK_MAX_CHARS,
        parts.join("; "),
    );
    if let Err(error) = raise_directive_notice(workspace, project, &detail) {
        tracing::warn!(project, message = %error.message, "directive overflow notice not raised");
    }
}

/// The header above a block in a prompt. It says when the list was taken, so
/// a later update message or instructions block, which are newer, win.
fn header(revision_id: Option<&str>) -> String {
    let revision = revision_id.map(|id| format!(" (set revision {id})")).unwrap_or_default();
    format!(
        "[Mast directives as of this hand-off{revision}. A later directive update message, or the directive list in your instructions, replaces this list.]"
    )
}

/// Everything a hand-off adds for the successor of a chat working under
/// `scope_item_id`: the block with the predecessor's retired wording, the
/// recorded generation and the status substitution. `None` when the
/// project's ledger has nothing to show, so an empty ledger costs nothing.
/// `predecessor_started_ms` limits the Retired list to what changed since the
/// predecessor started; `None` shows the most recent.
pub fn handoff_directives(
    workspace: &WorkspaceHost,
    space_id: &str,
    scope_item_id: &str,
    predecessor_started_ms: Option<i64>,
    now_ms: i64,
) -> Option<HandoffDirectives> {
    let views = workspace.directive_views(space_id, now_ms);
    let (_, project) = workspace.item_ancestry(space_id, scope_item_id);
    let project = project.as_deref();
    let targets = override_targets(workspace, space_id, scope_item_id, &views, project);
    let instructions = named(&targets);
    let block = render_directive_block(
        &views,
        project,
        &BlockOptions { retired_since_ms: predecessor_started_ms, instructions: &instructions, ..BlockOptions::default() },
    )?;
    let (revision_id, record_error) = match record_generation(workspace, space_id, project, &views) {
        Ok(id) => (id, None),
        Err(error) => (None, Some(error)),
    };
    // Re-render with the recorded revision so the block names it.
    let block = match revision_id.as_deref() {
        Some(id) => render_directive_block(
            &views,
            project,
            &BlockOptions {
                retired_since_ms: predecessor_started_ms,
                revision_id: Some(id),
                instructions: &instructions,
                ..BlockOptions::default()
            },
        )
        .unwrap_or(block),
        None => block,
    };
    let over_limit = record_error
        .as_ref()
        .is_some_and(|error| error.code == WorkOutlineErrorCode::LimitExceeded);
    if let Some(error) = &record_error {
        tracing::warn!(space = space_id, message = %error.message, "directive generation not recorded at hand-off");
    }
    let notice = (block.overflow.any() || over_limit).then(|| {
        "Mast: the directive list is larger than a hand-off shows in full. Call `directive_list` before acting on a rule, decision or preference that is not above.".to_owned()
    });
    let status_replacement = replacement_line(&views, project);
    if let Some(project) = project
        && (block.overflow.any() || over_limit)
    {
        let entries = over_limit.then(|| {
            views.iter().filter(|v| in_project_set(v, Some(project)) && v.entry_state().is_some()).count()
        });
        overflow_notice(workspace, project, &block.overflow, entries);
    }
    let mut text = format!("{}\n{}", header(revision_id.as_deref()), block.text);
    if let Some(notice) = &notice {
        text.push_str(notice);
        text.push('\n');
    }
    Some(HandoffDirectives {
        text,
        revision_id,
        status_replacement,
        overflow: block.overflow,
        notice,
    })
}

/// The line that replaces the status Decisions and Standing preferences
/// bodies: set when the project has any directive taking full effect.
fn replacement_line(views: &[DirectiveView], project: Option<&str>) -> Option<String> {
    let labels: Vec<&str> = views
        .iter()
        .filter(|v| in_project_set(v, project) && mast_proto::directives_render::takes_full_effect(v))
        .map(|v| v.label.as_str())
        .collect();
    (!labels.is_empty()).then(|| {
        format!(
            "Replaced by Mast with the current directive set ({}; see <mast_directives>).",
            labels.join(", ")
        )
    })
}

/// [`replacement_line`] for a chat's scope item, read from the ledger now.
pub fn status_replacement(
    workspace: &WorkspaceHost,
    space_id: &str,
    scope_item_id: &str,
    now_ms: i64,
) -> Option<String> {
    let views = workspace.directive_views(space_id, now_ms);
    let (_, project) = workspace.item_ancestry(space_id, scope_item_id);
    replacement_line(&views, project.as_deref())
}

/// The block for a chat's scope item as of now, without a hand-off header or
/// a recorded generation: what a live chat is told when it changes.
pub fn current_block_text(
    workspace: &WorkspaceHost,
    space_id: &str,
    scope_item_id: &str,
    now_ms: i64,
) -> Option<String> {
    let views = workspace.directive_views(space_id, now_ms);
    let (_, project) = workspace.item_ancestry(space_id, scope_item_id);
    let targets = override_targets(workspace, space_id, scope_item_id, &views, project.as_deref());
    let instructions = named(&targets);
    render_directive_block(&views, project.as_deref(), &BlockOptions { instructions: &instructions, ..BlockOptions::default() })
        .map(|block| block.text)
}

/// A status document with the bodies of `## Decisions` and
/// `## Standing preferences` replaced by `replacement`. Headings, their
/// order and every other line stay as written, so the stored record and the
/// status validator are unchanged. Only for an old-layout seed the hand-off
/// migration could not move to the brief: a brief has neither section.
pub fn substitute_status_sections(status: &str, replacement: &str) -> String {
    const REPLACED: [&str; 2] = ["Decisions", "Standing preferences"];
    let mut out = String::with_capacity(status.len());
    let mut skipping = false;
    for line in status.split_inclusive('\n') {
        let heading = line.strip_prefix("## ").map(str::trim);
        if let Some(heading) = heading {
            // The validator accepts headings in any case; so does this.
            skipping = REPLACED.iter().any(|wanted| wanted.eq_ignore_ascii_case(heading));
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push('\n');
            }
            if skipping {
                out.push_str(replacement);
                out.push_str("\n\n");
            }
            continue;
        }
        if !skipping {
            out.push_str(line);
        }
    }
    out
}

/// The system message that brings a live chat on a harness that cannot
/// replace its instructions in place up to date (design §7.3), instead of
/// forcing a context reset. `key` is the directive delivery key it was built
/// for; the caller derives the message id from it, so a repeat is a no-op.
/// `retirements` is the IS-T4 payload (`retirement_notice`), added after the
/// block: it never changes the key or the id.
pub fn directive_update_message(block_text: &str, key: &str, retirements: Option<&str>) -> String {
    let mut text = format!(
        "{}, not from the user: directive update {}]\nThe directive list changed. This list replaces every earlier list and any rule, decision or preference it contradicts:\n{block_text}",
        mast_proto::SYSTEM_MESSAGE_PREFIX,
        &key[..key.len().min(12)],
    );
    // IS-T4: every retirement of this list in the one message the key allows.
    if let Some(retirements) = retirements {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
        text.push_str(retirements);
        text.push('\n');
    }
    text
}

/// The update message for a chat whose directive set became empty.
pub fn directive_cleared_message() -> String {
    format!(
        "{}, not from the user: directive update]\nThe directive list is now empty. Every earlier directive list you were given is retired; follow your instructions and David's latest messages.",
        mast_proto::SYSTEM_MESSAGE_PREFIX,
    )
}

/// Message id of [`directive_update_message`] for a chat and delivery key.
pub fn directive_update_message_id(chat_id: &str, key: &str) -> String {
    mast_proto::derive_id(&format!("directive update {chat_id} {key}"), "directiveUpdate")
}

/// Message id of the marker nudge for one user message.
pub fn marker_nudge_message_id(chat_id: &str, user_message_id: &str) -> String {
    mast_proto::derive_id(&format!("directive nudge {chat_id} {user_message_id}"), "directiveNudge")
}

/// Look up a directive set revision on this device. `None` until it syncs.
pub fn find_set_revision(
    workspace: &WorkspaceHost,
    space_id: &str,
    revision_id: &str,
) -> Option<DirectiveSetRevision> {
    workspace
        .directive_set_revisions(space_id)
        .into_iter()
        .find(|revision| revision.id == revision_id)
}

/// The error for a revision that never synced.
pub fn missing_set_revision_error(revision_id: &str) -> String {
    format!(
        "Directive set revision {revision_id} has not synced to this device, so the work was not \
         started (no other revision is used in its place). Check that this device is online and \
         signed in to the same workspace, then send again"
    )
}

/// Wait for the exact revision a pin names, with the instruction pin's
/// bounded backoff. Never substitutes another revision: after `wait.max` it
/// fails with a named error. Used for `LeadContextPacket.directiveRevisionId`.
// EngineError is large because of its instruction-delivery variant.
#[allow(clippy::result_large_err)]
pub async fn wait_for_set_revision(
    lookup: impl Fn() -> Option<DirectiveSetRevision>,
    revision_id: &str,
    wait: crate::instruction_delivery::RevisionWait,
) -> Result<DirectiveSetRevision, crate::EngineError> {
    let deadline = tokio::time::Instant::now() + wait.max;
    let mut attempt = 0u32;
    loop {
        if let Some(revision) = lookup() {
            return Ok(revision);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(crate::EngineError::Other(missing_set_revision_error(revision_id)));
        }
        tokio::time::sleep(wait.step(attempt).min(deadline - now)).await;
        attempt = attempt.saturating_add(1);
    }
}

#[cfg(test)]
mod tests;
