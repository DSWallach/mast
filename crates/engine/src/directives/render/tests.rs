use super::*;

#[test]
fn marker_words_are_found_on_word_boundaries_in_any_case() {
    for text in [
        "Instead of a/b/c, use a\u{2013}f",
        "From now on, one job per slot",
        "NEVER merge on a Friday",
        "always run the targeted tests first",
        "we don't do that any more",
        "we don't do that anymore",
        "Replace the old rule",
        "Correction: it is cap 2",
        "Stop using the laptop for heavy builds",
        "ok, but stop.",
    ] {
        assert!(has_directive_marker(text), "{text}");
    }
    for text in [
        "Looks good, thanks",
        "The neverending story",
        "alwayson display",
        "a stopwatch",
        "insteadof is a git config",
        "",
    ] {
        assert!(!has_directive_marker(text), "{text}");
    }
}

#[test]
fn the_nudge_is_a_system_message_asking_for_a_proposal_or_none() {
    let text = marker_nudge_text();
    assert!(text.starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX));
    assert!(text.contains("directive_propose"));
    assert!(text.contains("\"none\""));
}

const STATUS: &str = "Updated: 2026-11-29 09:30\n\n\
## Goals and priorities\nShip v0.3.0\n\n\
## Active work items and workers\nWorker a: slot a\n\n\
## Decisions\n- Desktop slots a/b/c, cap 3 (user, 11-20)\n- Item page uses option A (user, 11-21)\n\n\
## Open questions\nNone\n\n\
## Standing preferences\n- One job per slot, cap 3 total (user, 11-20)\n\n\
## Recent user requests\n1. use cap 3\n";

#[test]
fn the_status_sections_are_replaced_and_the_headings_stay() {
    let out = substitute_status_sections(STATUS, "Replaced by Mast with the current directive set (D-3; see <mast_directives>).");
    // The old-layout validator still accepts the document.
    assert_eq!(mast_proto::validate_legacy_manager_status(&out), Ok(()), "{out}");
    let headings: Vec<&str> = out.lines().filter_map(|line| line.strip_prefix("## ")).collect();
    assert_eq!(headings, mast_proto::LEGACY_MANAGER_STATUS_SECTIONS);
    // The two bodies are gone; the others are untouched.
    assert!(!out.contains("(user, 11-20)"), "{out}");
    assert!(!out.contains("option A"), "{out}");
    assert_eq!(out.matches("Replaced by Mast with the current directive set").count(), 2);
    assert!(out.contains("Ship v0.3.0") && out.contains("Worker a: slot a"));
    // "Recent user requests" stay verbatim: history, not a directive.
    assert!(out.contains("1. use cap 3"));
}

#[test]
fn lowercase_status_headings_are_replaced_too() {
    let lower = STATUS.replace("## Decisions", "## decisions");
    let out = substitute_status_sections(&lower, "Replaced.");
    assert!(!out.contains("option A"), "{out}");
    assert!(out.contains("## decisions\nReplaced."), "{out}");
}

#[test]
fn substituting_twice_changes_nothing_more() {
    let line = "Replaced by Mast with the current directive set (D-3; see <mast_directives>).";
    let once = substitute_status_sections(STATUS, line);
    assert_eq!(substitute_status_sections(&once, line), once);
}

#[test]
fn a_status_without_those_sections_is_returned_as_written() {
    let text = "Updated: now\n\n## Goal\nship\n\n## Next steps\nwrite\n";
    assert_eq!(substitute_status_sections(text, "x"), text);
    assert_eq!(substitute_status_sections("", "x"), "");
}

#[test]
fn a_last_section_without_a_trailing_newline_still_gets_its_replacement() {
    let text = "## Decisions\nold";
    let out = substitute_status_sections(text, "new");
    assert_eq!(out, "## Decisions\nnew\n\n");
}

#[test]
fn update_message_ids_are_stable_per_chat_and_key() {
    let a = directive_update_message_id("chat-1", "key-a");
    assert_eq!(a, directive_update_message_id("chat-1", "key-a"));
    assert_ne!(a, directive_update_message_id("chat-1", "key-b"));
    assert_ne!(a, directive_update_message_id("chat-2", "key-a"));
    let nudge = marker_nudge_message_id("chat-1", "m-1");
    assert_eq!(nudge, marker_nudge_message_id("chat-1", "m-1"));
    assert_ne!(nudge, marker_nudge_message_id("chat-1", "m-2"));
    assert_ne!(nudge, a);
}

#[test]
fn the_update_message_carries_the_block_and_says_it_replaces_earlier_lists() {
    let block = "<mast_directives>\nIn force:\nD-3 [rule] x\n</mast_directives>\n";
    let text = directive_update_message(block, "0123456789abcdef", None);
    assert!(text.starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX));
    assert!(text.contains("directive update 0123456789ab]"));
    assert!(text.contains("replaces every earlier list"));
    assert!(text.contains("D-3 [rule] x"));
    assert!(!text.contains("Retirements in this list"));
}

#[test]
fn the_retirement_payload_rides_in_the_one_update_message() {
    let block = "<mast_directives>\nIn force:\nD-3 [rule] x\n</mast_directives>\n";
    let payload = "Retirements in this list:\nD-1 is replaced by D-3.\nD-2 has expired.";
    let text = directive_update_message(block, "0123456789abcdef", Some(payload));
    assert!(text.ends_with(&format!("{payload}\n")));
    assert_eq!(text.matches("directive update").count(), 1, "one message carries every retirement");
    // The payload is not part of the key or the id: a repeat is still a no-op.
    assert_eq!(
        directive_update_message_id("chat-1", "0123456789abcdef"),
        directive_update_message_id("chat-1", "0123456789abcdef")
    );
}

fn revision(id: &str) -> DirectiveSetRevision {
    DirectiveSetRevision {
        id: id.into(),
        space_id: "space".into(),
        project_item_id: None,
        generation: 3,
        entries: Vec::new(),
        hash: String::new(),
        approved_by: None,
        approved_at: None,
        holder_chat_id: None,
        created_by: None,
        created_at: 0,
        reason: None,
    }
}

#[tokio::test]
async fn a_pinned_revision_that_never_syncs_fails_without_substituting_another() {
    use crate::instruction_delivery::RevisionWait;
    use std::time::Duration;
    let wait = RevisionWait {
        max: Duration::from_millis(60),
        initial: Duration::from_millis(5),
        max_step: Duration::from_millis(20),
    };
    // A newer revision exists, but the pin names another: never used.
    let newer = revision("rev-newer");
    let result = wait_for_set_revision(
        || Some(newer.clone()).filter(|found| found.id == "rev-pinned"),
        "rev-pinned",
        wait,
    )
    .await;
    let message = result.unwrap_err().to_string();
    assert!(message.contains("rev-pinned") && message.contains("has not synced"), "{message}");
}

#[tokio::test]
async fn a_pinned_revision_is_used_once_it_syncs() {
    use crate::instruction_delivery::RevisionWait;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use std::time::Duration;
    let calls = AtomicU32::new(0);
    let wait = RevisionWait {
        max: Duration::from_secs(5),
        initial: Duration::from_millis(5),
        max_step: Duration::from_millis(20),
    };
    let found = wait_for_set_revision(
        || (calls.fetch_add(1, SeqCst) >= 2).then(|| revision("rev-pinned")),
        "rev-pinned",
        wait,
    )
    .await
    .unwrap();
    assert_eq!(found.id, "rev-pinned");
    assert_eq!(calls.load(SeqCst), 3);
}
