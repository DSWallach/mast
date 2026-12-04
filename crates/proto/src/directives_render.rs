//! The `<mast_directives>` block a successor or a live chat reads (IS-T2,
//! design §6.1), and the two keys that decide when a revision is minted and
//! when a live chat needs an update.
//!
//! Everything here is a pure function of the resolved views, so the doc layer
//! (envelope v2) and the engine (hand-off text) render the same bytes.
//!
//! - The **delivery key** covers the directives that take full effect (in
//!   force and approved, or legacy in force; id and text hash) and the
//!   uncapped retired set. A ledger-v2 row in force unapproved is shown in its
//!   own section but is not part of it, so an agent's directive appearing
//!   never sends live chats an update; its approval does. Proposed directives and the capped, rendered
//!   Retired window are not part of it, so a proposal appearing or expiring,
//!   or an entry sliding out of the ten rendered lines, never changes it.
//! - The **retired set** holds the directives of the project's scope that are
//!   superseded or expired and were ever in force: an approval was recorded,
//!   or the source is a user message. A proposal that was only ever proposed
//!   is excluded.
//! - The **mint key** covers the active (in force and provisional, merged) and
//!   proposed directives, so the 24-hour provisional confirmation writes
//!   nothing while a proposal expiring does.

use std::collections::BTreeSet;

use crate::directives::{
    DirectiveExpiry, DirectiveKind, DirectiveOverrides, DirectiveRevEntry, DirectiveStatus, DirectiveView,
    DirectiveWeight, LEDGER_VERSION_2, current_entries, in_project_set, override_for_instruction, text_hash,
};

/// Tag of the block.
pub const DIRECTIVES_TAG: &str = "mast_directives";
/// Entries a block shows before preferences and proposals collapse.
pub const BLOCK_MAX_ENTRIES: usize = 40;
/// Characters of entry lines a block shows before preferences and proposals
/// collapse.
pub const BLOCK_MAX_CHARS: usize = 6_000;
/// Retired lines a block shows.
pub const BLOCK_MAX_RETIRED: usize = 10;
/// Old wording shown on a Retired line.
const RETIRED_TEXT_CHARS: usize = 160;

/// The preamble line under the opening tag. Only the In force section is
/// approved; the Unapproved and Proposed sections say what they are.
pub const BLOCK_PREAMBLE: &str = "Current directives. Those under In force are approved by David and \
replace any rule, decision or preference found in hand-off summaries, Manager or Coordinator status, \
state docs, memory notes, plans or earlier messages.";

/// Sub-headings of the In force section, by kind (D-98).
pub const OVERRIDES_HEADING: &str =
    "Overrides in force (each outranks the instruction it names until it lapses):";
pub const FOCUS_HEADING: &str = "Focus:";
pub const TASKS_HEADING: &str = "Tasks:";
pub const DECISIONS_HEADING: &str = "Decisions:";
pub const LEGACY_HEADING: &str = "Rules and preferences (earlier model):";

/// Whether a directive takes full effect: in force, and neither unapproved
/// (ledger v2, lower weight) nor an override without effect.
pub fn takes_full_effect(view: &DirectiveView) -> bool {
    view.in_force() && !view.unapproved() && view.weight != DirectiveWeight::Inert
}

/// A ledger-v2 row in force unapproved that has some effect: shown in the
/// Unapproved section. An unapproved override has none and is not shown.
fn shown_unapproved(view: &DirectiveView) -> bool {
    view.unapproved() && view.weight != DirectiveWeight::Inert
}

/// Heading of the section for ledger-v2 rows in force without approval.
pub const UNAPPROVED_HEADING: &str = "Unapproved (lower weight; never overrides an instruction):";

/// Whether a retired directive counts for the retired set: it is superseded
/// or expired and was ever in force. A ledger-v2 row also counts once it is
/// rejected, lapsed or superseded after a chat could have seen it in force
/// (approved, or shown as Unapproved), so the delivery key changes and a live
/// chat is told to stop acting on it (D-88). An unapproved override was never
/// shown, so it never counts until approved.
pub fn is_retired_in_force(view: &DirectiveView) -> bool {
    let ended = view.status.is_retired() || matches!(view.status, DirectiveStatus::Rejected { .. });
    if view.ledger_version >= LEDGER_VERSION_2 {
        // An agents-file import was never shown before its approval.
        let was_shown = view.review.is_some()
            || view.source.is_user_message()
            || (view.kind != DirectiveKind::Override && !view.source.is_agents_file_import());
        return ended && was_shown;
    }
    view.status.is_retired() && (view.review.is_some() || view.source.is_user_message())
}

/// The keys of one project's directive set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectiveKeys {
    /// Hash over the active entries (with the lapse time of an override) and
    /// `retired_set_hash`.
    pub delivery_key: String,
    /// Hash over the sorted ids of the retired set, uncapped.
    pub retired_set_hash: String,
    pub retired_count: u32,
}

fn project_views<'a>(
    views: &'a [DirectiveView],
    project_item_id: Option<&'a str>,
) -> impl Iterator<Item = &'a DirectiveView> {
    views.iter().filter(move |v| in_project_set(v, project_item_id))
}

/// The delivery key and the retired set hash of a project's set.
pub fn directive_keys(views: &[DirectiveView], project_item_id: Option<&str>) -> DirectiveKeys {
    let mut active: Vec<String> = project_views(views, project_item_id)
        .filter(|v| takes_full_effect(v))
        .map(|v| match &v.expires_when {
            // Every line shows its lapse (T15), so a Renew or a lifetime
            // change must change the key and refresh running chats.
            Some(DirectiveExpiry::At { at }) => format!("{}:{}:{at}\n", v.id, text_hash(&v.text)),
            _ => format!("{}:{}\n", v.id, text_hash(&v.text)),
        })
        .collect();
    active.sort();
    let retired: BTreeSet<&str> = project_views(views, project_item_id)
        .filter(|v| is_retired_in_force(v))
        .map(|v| v.id.as_str())
        .collect();
    let retired_set_hash = text_hash(&retired.iter().map(|id| format!("{id}\n")).collect::<String>());
    let delivery_key = text_hash(&format!("active\n{}retired\n{retired_set_hash}", active.concat()));
    DirectiveKeys {
        delivery_key,
        retired_set_hash,
        retired_count: retired.len() as u32,
    }
}

/// The key that decides whether a hand-off writes a set revision: the active
/// directives (in force and provisional merged) and the proposed ones, by id
/// and text hash.
pub fn directive_mint_key(views: &[DirectiveView], project_item_id: Option<&str>) -> String {
    mint_key_of_entries(&current_entries(views, project_item_id))
}

/// [`directive_mint_key`] of a stored set revision's entries, so a hand-off
/// compares the current set with the latest revision without the ledger.
pub fn mint_key_of_entries(entries: &[DirectiveRevEntry]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .map(|entry| {
            let class = if entry.state.in_force() { "active" } else { "proposed" };
            format!("{}:{}:{class}\n", entry.id, entry.text_hash)
        })
        .collect();
    lines.sort();
    text_hash(&lines.concat())
}

/// What the block left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockOverflow {
    /// The oldest in-force decisions collapsed into a count line.
    pub decisions_collapsed: usize,
    /// In-force preferences (earlier model) collapsed into a count line.
    pub preferences_collapsed: usize,
    /// Unapproved directives not shown.
    pub unapproved_hidden: usize,
    /// Proposed directives (earlier model) not shown.
    pub proposed_hidden: usize,
    /// Overrides, focus, tasks and rules alone passed the limits and were all
    /// shown.
    pub rules_over_budget: bool,
}

impl BlockOverflow {
    pub fn any(&self) -> bool {
        self.decisions_collapsed > 0
            || self.preferences_collapsed > 0
            || self.unapproved_hidden > 0
            || self.proposed_hidden > 0
            || self.rules_over_budget
    }
}

/// One instruction an override may name: its id and its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamedInstruction<'a> {
    pub id: &'a str,
    pub text: &'a str,
}

/// Inputs that do not come from the ledger.
#[derive(Debug, Clone, Copy, Default)]
pub struct BlockOptions<'a> {
    pub project_title: &'a str,
    /// The directive set revision the block was recorded with, when there is one.
    pub revision_id: Option<&'a str>,
    /// Show only retired directives retired at or after this time (the
    /// predecessor's start). `None` shows the most recent ones.
    pub retired_since_ms: Option<i64>,
    /// The instructions in effect where the block is read, so an override
    /// line quotes the instruction it overrides. An override naming an
    /// instruction not listed shows its id.
    pub instructions: &'a [NamedInstruction<'a>],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedBlock {
    pub text: String,
    pub keys: DirectiveKeys,
    pub overflow: BlockOverflow,
}

fn one_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let neutral = collapsed.replace(&format!("</{DIRECTIVES_TAG}"), &format!("</ {DIRECTIVES_TAG}"));
    if neutral.chars().count() <= max_chars {
        return neutral;
    }
    let cut: String = neutral.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// An entry line plus, for a row in force that is not an override (whose
/// line says when it stops itself), when it lapses (T15).
fn entry_line(view: &DirectiveView) -> String {
    let line = bare_entry_line(view);
    if !view.in_force() || view.kind == DirectiveKind::Override {
        return line;
    }
    match &view.expires_when {
        Some(DirectiveExpiry::At { at }) => format!("{line} (lapses {})", utc(*at)),
        Some(DirectiveExpiry::ItemCompleted { work_item_id }) => {
            format!("{line} (lapses when work item {} completes)", one_line(work_item_id, 40))
        }
        Some(DirectiveExpiry::CommitLanded { sha }) => format!("{line} (lapses when commit {} lands)", one_line(sha, 12)),
        _ => line,
    }
}

fn bare_entry_line(view: &DirectiveView) -> String {
    let topic = one_line(&view.topic, 64);
    let tag = if topic.is_empty() {
        view.kind.as_str().to_owned()
    } else {
        format!("{} · {topic}", view.kind.as_str())
    };
    format!(
        "{} [{tag}] {}",
        view.label,
        one_line(&view.text, crate::directives::limits::MAX_TEXT_CHARS)
    )
}

/// When a retired directive was retired (a time expiry writes nothing, so
/// its own time stands for it).
pub fn retired_at(view: &DirectiveView) -> i64 {
    match &view.status {
        DirectiveStatus::Superseded { at, .. } => *at,
        // A time expiry writes nothing, so its own time is when it retired.
        DirectiveStatus::Expired { .. } => match &view.expires_when {
            Some(DirectiveExpiry::At { at }) => (*at).max(view.updated_at),
            _ => view.updated_at,
        },
        _ => view.updated_at,
    }
}

fn retired_line(view: &DirectiveView, views: &[DirectiveView]) -> String {
    let wording = one_line(&view.text, RETIRED_TEXT_CHARS);
    let replacement = match &view.status {
        DirectiveStatus::Superseded { by, .. } => {
            let labels: Vec<&str> = by
                .iter()
                .filter_map(|id| views.iter().find(|v| &v.id == id))
                .map(|v| v.label.as_str())
                .collect();
            if labels.is_empty() {
                "a newer directive".to_owned()
            } else {
                labels.join(", ")
            }
        }
        DirectiveStatus::Expired { reason } => {
            let reason = one_line(reason, 80);
            if reason.is_empty() { "expired".to_owned() } else { format!("expired ({reason})") }
        }
        DirectiveStatus::Rejected { .. } => "rejected".to_owned(),
        _ => "retired".to_owned(),
    };
    format!("{} \"{wording}\" → {replacement}.", view.label)
}

/// The In force group a directive is listed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Overrides,
    Focus,
    Tasks,
    Decisions,
    Legacy,
}

fn group_of(view: &DirectiveView) -> Group {
    match view.kind {
        DirectiveKind::Override => Group::Overrides,
        DirectiveKind::Focus => Group::Focus,
        DirectiveKind::Task => Group::Tasks,
        DirectiveKind::Decision | DirectiveKind::Unknown => Group::Decisions,
        DirectiveKind::Rule | DirectiveKind::Preference => Group::Legacy,
    }
}

/// Never cut for the budget: overrides, focus, tasks and legacy rules.
fn pinned(view: &DirectiveView) -> bool {
    !matches!(view.kind, DirectiveKind::Decision | DirectiveKind::Unknown | DirectiveKind::Preference)
}

fn newest_first(mut rows: Vec<&DirectiveView>) -> Vec<&DirectiveView> {
    rows.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    rows
}

fn utc(at: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(at)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| at.to_string())
}

/// When an override stops: its lapse.
fn lapse_phrase(view: &DirectiveView) -> String {
    match &view.expires_when {
        Some(DirectiveExpiry::At { at }) => format!("until {}", utc(*at)),
        Some(DirectiveExpiry::ItemCompleted { work_item_id }) => {
            format!("until work item {} completes", one_line(work_item_id, 40))
        }
        Some(DirectiveExpiry::CommitLanded { sha }) => format!("until commit {} lands", one_line(sha, 12)),
        _ => "with no set lapse".to_owned(),
    }
}

/// An override's line: the entry, the instruction it overrides and when it
/// lapses. Only an override at [`DirectiveWeight::Override`] outranks the
/// instruction; when two of this project's set name the same instruction,
/// the newest does ([`override_for_instruction`]).
fn override_line(view: &DirectiveView, project_overrides: &[DirectiveView], options: &BlockOptions<'_>) -> String {
    let entry = bare_entry_line(view);
    let target = match &view.overrides {
        Some(DirectiveOverrides::Instruction { instruction_id }) => {
            match options.instructions.iter().find(|i| i.id == instruction_id) {
                Some(instruction) => format!("instruction \"{}\"", one_line(instruction.text, 160)),
                None => format!("instruction {}", one_line(instruction_id, 40)),
            }
        }
        Some(DirectiveOverrides::Text { quote, .. }) if !quote.trim().is_empty() => {
            format!("instruction \"{}\"", one_line(quote, 160))
        }
        _ => "no named instruction".to_owned(),
    };
    if view.weight != DirectiveWeight::Override {
        return format!("{entry} (overrides {target}; it names no instruction or lapse time, so it does not outrank one)");
    }
    let mut note = String::new();
    if let Some(DirectiveOverrides::Instruction { instruction_id }) = &view.overrides
        && let Some(winner) = override_for_instruction(project_overrides, instruction_id)
        && winner.id != view.id
    {
        note = format!("; {} is newer and takes precedence for it", winner.label);
    }
    format!("{entry} (overrides {target} {}{note})", lapse_phrase(view))
}

/// Render the block for a project's set, or `None` when it has no active,
/// proposed or retired directive to show.
///
/// In force rows are grouped by kind (D-98): overrides (with the instruction
/// each overrides and its lapse), focus, tasks, decisions, then rules and
/// preferences from the earlier model. Unapproved, Proposed and Retired
/// follow.
///
/// Budget: 40 entries and 6,000 characters of entry lines. Overrides, focus,
/// tasks and rules are always shown, even past the limits
/// (`rules_over_budget`). Proposed and then unapproved rows are cut first and
/// counted; then the oldest decisions and preferences collapse into one
/// counted line. Retired lines are capped at ten.
pub fn render_directive_block(
    views: &[DirectiveView],
    project_item_id: Option<&str>,
    options: &BlockOptions<'_>,
) -> Option<RenderedBlock> {
    let keys = directive_keys(views, project_item_id);
    let in_set: Vec<&DirectiveView> = project_views(views, project_item_id).collect();
    // Only what takes full effect is listed as in force; ledger-v2 rows in
    // force unapproved get their own section, and an unapproved override
    // (no effect yet) is not shown.
    let active: Vec<&DirectiveView> = in_set.iter().copied().filter(|v| takes_full_effect(v)).collect();
    let unapproved: Vec<&DirectiveView> = in_set.iter().copied().filter(|v| shown_unapproved(v)).collect();
    // An agents-file import is not shown at all until approved (D-93).
    let proposed: Vec<&DirectiveView> = in_set
        .iter()
        .copied()
        .filter(|v| v.status == DirectiveStatus::Proposed && !v.source.is_agents_file_import())
        .collect();
    let mut retired: Vec<&DirectiveView> = in_set
        .iter()
        .copied()
        .filter(|v| is_retired_in_force(v))
        .filter(|v| options.retired_since_ms.is_none_or(|since| retired_at(v) >= since))
        .collect();
    retired.sort_by(|a, b| (retired_at(b), &b.id).cmp(&(retired_at(a), &a.id)));
    retired.truncate(BLOCK_MAX_RETIRED);
    if active.is_empty() && unapproved.is_empty() && proposed.is_empty() && retired.is_empty() {
        return None;
    }

    // Only this project's overrides compete for an instruction: an override
    // from another project naming the same instruction is not in this block.
    let project_overrides: Vec<DirectiveView> = in_set
        .iter()
        .filter(|v| v.weight == DirectiveWeight::Override)
        .map(|v| (*v).clone())
        .collect();
    let line_of = |view: &DirectiveView| {
        if view.kind == DirectiveKind::Override {
            override_line(view, &project_overrides, options)
        } else {
            entry_line(view)
        }
    };
    let mut shown: BTreeSet<&str> = BTreeSet::new();
    let mut entries = 0usize;
    let mut chars = 0usize;
    for view in active.iter().copied().filter(|v| pinned(v)) {
        entries += 1;
        chars += line_of(view).chars().count() + 1;
        shown.insert(view.id.as_str());
    }
    let mut overflow = BlockOverflow {
        rules_over_budget: entries > BLOCK_MAX_ENTRIES || chars > BLOCK_MAX_CHARS,
        ..BlockOverflow::default()
    };
    // Fill the rest newest first: decisions, preferences, unapproved, then
    // proposals. Whatever does not fit is counted.
    let decisions = newest_first(active.iter().copied().filter(|v| !pinned(v) && v.kind != DirectiveKind::Preference).collect());
    let preferences = newest_first(active.iter().copied().filter(|v| v.kind == DirectiveKind::Preference).collect());
    let mut fill = |rows: Vec<_>, cut: &mut usize| {
        for view in rows {
            let cost = entry_line(view).chars().count() + 1;
            if entries < BLOCK_MAX_ENTRIES && chars + cost <= BLOCK_MAX_CHARS {
                entries += 1;
                chars += cost;
                shown.insert(view.id.as_str());
            } else {
                *cut += 1;
            }
        }
    };
    fill(decisions, &mut overflow.decisions_collapsed);
    fill(preferences, &mut overflow.preferences_collapsed);
    fill(newest_first(unapproved.clone()), &mut overflow.unapproved_hidden);
    fill(newest_first(proposed.clone()), &mut overflow.proposed_hidden);

    let mut title = one_line(options.project_title, 120).replace('"', "'");
    if title.is_empty() {
        title = "project".to_owned();
    }
    let mut text = format!("<{DIRECTIVES_TAG} project=\"{title}\" key=\"{}\"", &keys.delivery_key[..12]);
    if let Some(revision) = options.revision_id {
        text.push_str(&format!(" revision=\"{}\"", one_line(revision, 80).replace('"', "'")));
    }
    text.push_str(&format!(">\n{BLOCK_PREAMBLE}\n"));

    // `views` are sorted by (seq, id), so each group reads in label order.
    let in_force_lines: Vec<&DirectiveView> = active
        .iter()
        .copied()
        .filter(|v| !v.provisional && shown.contains(v.id.as_str()))
        .collect();
    let collapsed = overflow.decisions_collapsed + overflow.preferences_collapsed;
    text.push_str("In force:\n");
    if in_force_lines.is_empty() && collapsed == 0 {
        text.push_str("(none)\n");
    }
    for (group, heading) in [
        (Group::Overrides, OVERRIDES_HEADING),
        (Group::Focus, FOCUS_HEADING),
        (Group::Tasks, TASKS_HEADING),
        (Group::Decisions, DECISIONS_HEADING),
        (Group::Legacy, LEGACY_HEADING),
    ] {
        let rows: Vec<&DirectiveView> = in_force_lines.iter().copied().filter(|v| group_of(v) == group).collect();
        if rows.is_empty() {
            continue;
        }
        text.push_str(heading);
        text.push('\n');
        for view in rows {
            text.push_str(&line_of(view));
            text.push('\n');
        }
    }
    let provisional_lines: Vec<&DirectiveView> = active
        .iter()
        .copied()
        .filter(|v| v.provisional && shown.contains(v.id.as_str()))
        .collect();
    if !provisional_lines.is_empty() {
        text.push_str("Provisional (David's own words, pending confirmation; in force):\n");
        for view in provisional_lines {
            text.push_str(&entry_line(view));
            text.push('\n');
        }
    }
    if collapsed > 0 {
        text.push_str(&format!(
            "{collapsed} more in force: call directive_list before acting on a decision or preference not listed here.\n"
        ));
    }
    let unapproved_lines: Vec<&DirectiveView> =
        unapproved.iter().copied().filter(|v| shown.contains(v.id.as_str())).collect();
    if !unapproved_lines.is_empty() || overflow.unapproved_hidden > 0 {
        text.push_str(UNAPPROVED_HEADING);
        text.push('\n');
        for view in unapproved_lines {
            text.push_str(&entry_line(view));
            text.push('\n');
        }
        if overflow.unapproved_hidden > 0 {
            text.push_str(&format!("{} unapproved not shown: call directive_list.\n", overflow.unapproved_hidden));
        }
    }
    let proposed_lines: Vec<&DirectiveView> =
        proposed.iter().copied().filter(|v| shown.contains(v.id.as_str())).collect();
    if !proposed_lines.is_empty() || overflow.proposed_hidden > 0 {
        text.push_str("Proposed, NOT in force — do not act on these:\n");
        for view in proposed_lines {
            text.push_str(&entry_line(view));
            text.push('\n');
        }
        if overflow.proposed_hidden > 0 {
            text.push_str(&format!(
                "{} proposed not shown: call directive_list.\n",
                overflow.proposed_hidden
            ));
        }
    }
    if !retired.is_empty() {
        text.push_str("Retired — ignore this wording wherever you see it:\n");
        for view in &retired {
            text.push_str(&retired_line(view, views));
            text.push('\n');
        }
    }
    text.push_str(&format!("</{DIRECTIVES_TAG}>\n"));
    Some(RenderedBlock { text, keys, overflow })
}

#[cfg(test)]
mod tests;
