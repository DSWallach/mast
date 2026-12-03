//! Reviewer and Verifier rows: one of each per item, and a new holder may
//! take over only once the previous one's chat is archived.

use super::*;
use crate::registry::tests::role_doc;

#[test]
fn a_check_role_is_taken_over_only_after_its_holder_is_archived() {
    let (mut doc, item) = role_doc(&["first", "second", "lead"]);
    for kind in [StandingRoleKind::Reviewer, StandingRoleKind::Verifier] {
        let first = format!("{}-first", kind.as_str());
        let second = format!("{}-second", kind.as_str());
        for id in [&first, &second] {
            let mut row = crate::registry::tests::chat(id, "dev-a");
            row.space_id = Some("space".into());
            doc.upsert_chat(&row).unwrap();
        }
        doc.adopt_standing_role(kind, &item, &first, &[]).unwrap();
        // A Reviewer and a Verifier sit beside each other and beside a Lead.
        let refused = doc.adopt_standing_role(kind, &item, &second, &[]).unwrap_err();
        assert!(refused.contains("rotate it instead"), "{refused}");
        doc.set_chat_archived(&first, true).unwrap();
        let taken = doc.adopt_standing_role(kind, &item, &second, &[]).unwrap();
        assert_eq!(taken.current_chat_id.as_deref(), Some(second.as_str()));
        assert_eq!(taken.chain, vec![second.clone()]);
        assert!(doc.standing_role_of_chat(&first).is_none());
    }
    doc.adopt_standing_role(StandingRoleKind::Lead, &item, "lead", &[]).unwrap();
    // A Lead's archived holder is not taken over this way: it hands off.
    doc.set_chat_archived("lead", true).unwrap();
    let refused = doc.adopt_standing_role(StandingRoleKind::Lead, &item, "first", &[]).unwrap_err();
    assert!(refused.contains("rotate it instead"), "{refused}");
}

#[test]
fn a_check_role_whose_holder_row_is_missing_is_not_vacated() {
    let (mut doc, item) = role_doc(&["gone", "next"]);
    for id in ["gone", "next"] {
        let mut row = crate::registry::tests::chat(id, "dev-a");
        row.space_id = Some("space".into());
        doc.upsert_chat(&row).unwrap();
    }
    doc.adopt_standing_role(StandingRoleKind::Reviewer, &item, "gone", &[]).unwrap();
    // The holder's row goes missing (as before a peer's copy arrives). A
    // holder that cannot be read back as archived still holds the role:
    // only a confirmed archive frees the item for a second Reviewer.
    doc.delete_row_ops(&[(KIND_CHATS, "gone")]);
    assert!(doc.chat("gone").unwrap().is_none());
    let refused = doc.adopt_standing_role(StandingRoleKind::Reviewer, &item, "next", &[]).unwrap_err();
    assert!(refused.contains("rotate it instead"), "{refused}");
}
