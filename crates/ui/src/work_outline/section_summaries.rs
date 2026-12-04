//! The summary chips a closed item-details section shows on its header row.
//! Each is a pure function of counts and flags, so the wording is tested
//! without drawing anything.

use crate::components::{SummaryChip, SummaryTone};

/// The first line of `text`, cut to 40 characters.
pub(crate) fn description_preview(text: &str) -> String {
    const LIMIT: usize = 40;
    let text = text.trim();
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > LIMIT || text.lines().nth(1).is_some() {
        let cut: String = line.chars().take(LIMIT).collect();
        format!("{cut}\u{2026}")
    } else {
        line.to_owned()
    }
}

/// Chats: how many are associated.
pub(crate) fn chats_summary(chat_count: usize, working: usize, needs_you: usize) -> Vec<SummaryChip> {
    let mut summary = vec![SummaryChip::neutral(chat_count.to_string())];
    if working > 0 {
        summary.push(SummaryChip::new(format!("{working} working"), SummaryTone::Success));
    }
    if needs_you > 0 {
        summary.push(SummaryChip::attention(format!("{needs_you} need you")));
    }
    summary
}

/// Items: how many children, and how many of them need the user.
pub(crate) fn items_summary(child_count: usize, needing: usize) -> Vec<SummaryChip> {
    let mut summary = vec![SummaryChip::neutral(child_count.to_string())];
    if needing > 0 {
        summary.push(SummaryChip::attention(format!("{needing} need you")));
    }
    summary
}

/// Queue: on a project, "paused" and "N queued"; on an item inside a project,
/// "queued" when it is in the queue.
pub(crate) fn queue_summary(is_project: bool, paused: bool, queued: usize, in_queue: bool) -> Vec<SummaryChip> {
    let mut summary = Vec::new();
    if is_project {
        if paused {
            summary.push(SummaryChip::new("paused", SummaryTone::Warning));
        }
        if queued > 0 {
            summary.push(SummaryChip::neutral(format!("{queued} queued")));
        }
    } else if in_queue {
        summary.push(SummaryChip::neutral("queued"));
    }
    summary
}

/// Models: how many roles have a setting at this level.
pub(crate) fn models_custom_chip(custom: usize) -> SummaryChip {
    SummaryChip::neutral(format!("{custom} custom"))
}

/// Description: its first 40 characters, or "none".
pub(crate) fn description_summary(text: Option<&str>) -> Vec<SummaryChip> {
    vec![SummaryChip::neutral(text.map_or_else(|| "none".to_owned(), description_preview))]
}

/// Instructions: how many the item owns and how many it inherits.
pub(crate) fn instructions_summary(own: usize, inherited: usize) -> Vec<SummaryChip> {
    vec![SummaryChip::neutral(format!("{own} own, {inherited} inherited"))]
}

/// The latest recorded revision's chip (`rev 3f9a21c0`): the first 8
/// characters of its id.
pub(crate) fn directives_revision_chip(revision_id: &str) -> SummaryChip {
    let short: String = revision_id.chars().take(8).collect();
    SummaryChip::neutral(format!("rev {short}"))
}

/// Directives: rows in force (approved or confirmed), then the rows that
/// await review in the attention tone (provisional, proposed), then the
/// latest revision. A count of zero is left out, except the first.
pub(crate) fn directives_summary(
    active: usize,
    provisional: usize,
    proposed: usize,
    latest_revision: Option<&str>,
) -> Vec<SummaryChip> {
    let mut summary = vec![SummaryChip::neutral(format!("{active} active"))];
    if provisional > 0 {
        summary.push(SummaryChip::attention(format!("{provisional} provisional")));
    }
    if proposed > 0 {
        summary.push(SummaryChip::attention(format!("{proposed} proposed")));
    }
    if let Some(revision) = latest_revision {
        summary.push(directives_revision_chip(revision));
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(chips: &[SummaryChip]) -> Vec<&str> {
        chips.iter().map(|chip| &*chip.label).collect()
    }

    #[test]
    fn directives_chips_count_the_rows_and_name_the_latest_revision() {
        assert_eq!(labels(&directives_summary(0, 0, 0, None)), ["0 active"]);
        let chips = directives_summary(15, 2, 1, Some("d3adb33fcafe"));
        assert_eq!(labels(&chips), ["15 active", "2 provisional", "1 proposed", "rev d3adb33f"]);
        assert_eq!(
            chips.iter().map(|chip| chip.tone).collect::<Vec<_>>(),
            [SummaryTone::Neutral, SummaryTone::Attention, SummaryTone::Attention, SummaryTone::Neutral],
            "rows awaiting review carry the attention tone"
        );
        assert_eq!(labels(&directives_summary(3, 0, 1, None)), ["3 active", "1 proposed"]);
    }

    #[test]
    fn summary_chips_show_the_counts_listed_in_section_2() {
        assert_eq!(labels(&chats_summary(0, 0, 0)), ["0"]);
        assert_eq!(labels(&chats_summary(3, 1, 1)), ["3", "1 working", "1 need you"]);

        let items = items_summary(4, 0);
        assert_eq!(labels(&items), ["4"]);
        let items = items_summary(4, 2);
        assert_eq!(labels(&items), ["4", "2 need you"]);
        assert_eq!((items[0].tone, items[1].tone), (SummaryTone::Neutral, SummaryTone::Attention));

        assert_eq!(labels(&queue_summary(true, false, 0, false)), Vec::<&str>::new());
        let queue = queue_summary(true, true, 5, false);
        assert_eq!(labels(&queue), ["paused", "5 queued"]);
        assert_eq!(queue[0].tone, SummaryTone::Warning);
        assert_eq!(labels(&queue_summary(false, false, 0, true)), ["queued"]);
        assert!(queue_summary(false, true, 7, false).is_empty(), "an item outside the queue shows nothing");

        assert_eq!(&*models_custom_chip(0).label, "0 custom");
        assert_eq!(&*models_custom_chip(2).label, "2 custom");

        assert_eq!(labels(&description_summary(None)), ["none"]);
        assert_eq!(labels(&description_summary(Some("Public HTTP API"))), ["Public HTTP API"]);
        let long = "x".repeat(60);
        let cut = description_summary(Some(long.as_str()));
        assert_eq!(cut[0].label.chars().count(), 41, "40 characters and an ellipsis");
        assert!(cut[0].label.ends_with('\u{2026}'));
        assert_eq!(labels(&description_summary(Some("first\nsecond"))), ["first\u{2026}"]);

        assert_eq!(labels(&instructions_summary(1, 2)), ["1 own, 2 inherited"]);
        assert_eq!(labels(&instructions_summary(0, 0)), ["0 own, 0 inherited"]);
    }
}
