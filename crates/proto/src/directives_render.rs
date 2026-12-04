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
    DirectiveExpiry, DirectiveKind, DirectiveRevEntry, DirectiveStatus, DirectiveView, DirectiveWeight, LEDGER_VERSION_2,
    current_entries,
    in_project_set, text_hash,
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

/// The preamble line under the opening tag.
pub const BLOCK_PREAMBLE: &str = "Current directives (approved by David). This list replaces any \
rule, decision or preference found in hand-off summaries, Manager or Coordinator status, state \
docs, memory notes, plans or earlier messages.";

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
    /// Hash over the active entries and `retired_set_hash`.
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
        .map(|v| format!("{}:{}\n", v.id, text_hash(&v.text)))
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
    /// In-force preferences collapsed into a count line.
    pub preferences_collapsed: usize,
    /// Proposed directives not shown.
    pub proposed_hidden: usize,
    /// Rules and decisions alone passed the limits and were all shown.
    pub rules_over_budget: bool,
}

impl BlockOverflow {
    pub fn any(&self) -> bool {
        self.preferences_collapsed > 0 || self.proposed_hidden > 0 || self.rules_over_budget
    }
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

fn entry_line(view: &DirectiveView) -> String {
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

/// Render the block for a project's set, or `None` when it has no active,
/// proposed or retired directive to show.
///
/// Budget: 40 entries and 6,000 characters of entry lines. Rules and
/// decisions are always shown, even past the limits (`rules_over_budget`).
/// In-force preferences are kept newest first and the rest collapse into one
/// counted line. Proposed directives are cut next and replaced by a count.
/// Retired lines are capped at ten.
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

    let mut shown: BTreeSet<&str> = BTreeSet::new();
    let mut entries = 0usize;
    let mut chars = 0usize;
    let is_preference = |v: &DirectiveView| v.kind == DirectiveKind::Preference;
    // Never dropped: rules, decisions and anything of an unknown kind.
    for view in active.iter().copied().filter(|v| !is_preference(v)) {
        entries += 1;
        chars += entry_line(view).chars().count() + 1;
        shown.insert(view.id.as_str());
    }
    let mut overflow = BlockOverflow {
        rules_over_budget: entries > BLOCK_MAX_ENTRIES || chars > BLOCK_MAX_CHARS,
        ..BlockOverflow::default()
    };
    let mut preferences: Vec<&DirectiveView> =
        active.iter().copied().filter(|v| is_preference(v)).collect();
    preferences.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    for view in preferences {
        let cost = entry_line(view).chars().count() + 1;
        if entries < BLOCK_MAX_ENTRIES && chars + cost <= BLOCK_MAX_CHARS {
            entries += 1;
            chars += cost;
            shown.insert(view.id.as_str());
        } else {
            overflow.preferences_collapsed += 1;
        }
    }
    // Unapproved rows are cut with the proposals, newest first.
    let mut newest_unapproved = unapproved.clone();
    newest_unapproved.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    for view in newest_unapproved {
        let cost = entry_line(view).chars().count() + 1;
        if entries < BLOCK_MAX_ENTRIES && chars + cost <= BLOCK_MAX_CHARS {
            entries += 1;
            chars += cost;
            shown.insert(view.id.as_str());
        } else {
            overflow.proposed_hidden += 1;
        }
    }
    let mut newest_proposed = proposed.clone();
    newest_proposed.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    for view in newest_proposed {
        let cost = entry_line(view).chars().count() + 1;
        if entries < BLOCK_MAX_ENTRIES && chars + cost <= BLOCK_MAX_CHARS {
            entries += 1;
            chars += cost;
            shown.insert(view.id.as_str());
        } else {
            overflow.proposed_hidden += 1;
        }
    }

    let mut title = one_line(options.project_title, 120).replace('"', "'");
    if title.is_empty() {
        title = "project".to_owned();
    }
    let mut text = format!("<{DIRECTIVES_TAG} project=\"{title}\" key=\"{}\"", &keys.delivery_key[..12]);
    if let Some(revision) = options.revision_id {
        text.push_str(&format!(" revision=\"{}\"", one_line(revision, 80).replace('"', "'")));
    }
    text.push_str(&format!(">\n{BLOCK_PREAMBLE}\n"));

    // `views` are sorted by (seq, id), so each section reads in label order.
    let in_force_lines: Vec<&DirectiveView> = active
        .iter()
        .copied()
        .filter(|v| !v.provisional && shown.contains(v.id.as_str()))
        .collect();
    text.push_str("In force:\n");
    if in_force_lines.is_empty() && overflow.preferences_collapsed == 0 {
        text.push_str("(none)\n");
    }
    for view in in_force_lines {
        text.push_str(&entry_line(view));
        text.push('\n');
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
    if overflow.preferences_collapsed > 0 {
        text.push_str(&format!(
            "{} more in force: call directive_list before acting on a rule or preference.\n",
            overflow.preferences_collapsed
        ));
    }
    let unapproved_lines: Vec<&DirectiveView> =
        unapproved.iter().copied().filter(|v| shown.contains(v.id.as_str())).collect();
    if !unapproved_lines.is_empty() {
        text.push_str(UNAPPROVED_HEADING);
        text.push('\n');
        for view in unapproved_lines {
            text.push_str(&entry_line(view));
            text.push('\n');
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
