//! Outline C: which rows draw a rail and a label, and in which colour.

use super::*;
use crate::theme::Appearance;
use crate::work_outline::model::{
    ChatRow, ItemRow, LAUNCH_ROLE_ROWS, OutlineChat, OutlineRow, OutlineRowKind, RoleRow,
};
use mast_proto::LaunchRole;
use mast_theme::RoleColorKey;

fn themes() -> [Theme; 2] {
    [
        Theme::for_appearance(Appearance::Light),
        Theme::for_appearance(Appearance::Dark),
    ]
}

fn row(kind: OutlineRowKind) -> OutlineRow {
    OutlineRow {
        key: "row".into(),
        depth: 1,
        parent: None,
        has_children: false,
        collapsed: false,
        child_count: 0,
        kind,
    }
}

fn role_row(kind: RoleRowKind) -> RoleRow {
    RoleRow {
        kind,
        space_id: "s1".into(),
        item_id: "item".into(),
        item_title: "Item".into(),
        chat_id: Some("role-chat".into()),
        model: None,
        status: None,
        title: Some("Holder".into()),
        handing_off: false,
    }
}

fn chat(id: &str, in_item: bool) -> ChatRow {
    ChatRow {
        chat: OutlineChat {
            id: id.into(),
            space_id: Some("s1".into()),
            parent_chat_id: None,
            title: id.into(),
            status: mast_proto::ChatIndicator::Idle,
            archived: false,
            stale: false,
            branch: None,
            harness: None,
            pr_number: None,
            visible: true,
            activity: 0,
            launch_role: marker(id),
            tool_failures: None,
        },
        work_item: in_item.then(|| ("s1".to_owned(), "item".to_owned())),
        dangling: false,
    }
}

/// The launch role each test Chat carries.
fn marker(id: &str) -> Option<LaunchRole> {
    match id {
        "reviewer" => Some(LaunchRole::Reviewer),
        "verifier" => Some(LaunchRole::Verifier),
        "assistant" => Some(LaunchRole::Assistant),
        "former-coordinator" => Some(LaunchRole::Coordinator),
        "former-manager" | "successor" => Some(LaunchRole::Manager),
        "former-lead" => Some(LaunchRole::Lead),
        _ => None,
    }
}

/// A role row draws its role's rail and a label in the same colour, and no
/// fill: the paint has no field for one.
fn assert_rail_and_label(theme: &Theme, outline_row: &OutlineRow, expected: RowRole) {
    let role = outline_row.row_role();
    assert_eq!(role, Some(expected));
    let strip = theme.role_strip(expected.color_key());
    assert!(strip.a > 0.0, "{expected:?} has a visible rail");
    let paint = row_paint(theme, role, false);
    assert_eq!(paint.rail, Some(strip), "{expected:?} rail");
    assert_eq!(
        paint.label,
        Some((expected, theme.identity_foreground(strip))),
        "{expected:?} label"
    );
}

#[test]
fn outline_role_rows_draw_rail_and_label_coordinator() {
    for theme in themes() {
        for kind in [RoleRowKind::ProjectCoordinator, RoleRowKind::ItemCoordinator] {
            let outline_row = row(OutlineRowKind::Role(role_row(kind)));
            assert_rail_and_label(&theme, &outline_row, RowRole::Coordinator);
        }
    }
}

#[test]
fn outline_role_rows_draw_rail_and_label_manager() {
    for theme in themes() {
        let outline_row = row(OutlineRowKind::Role(role_row(RoleRowKind::ProjectManager)));
        assert_rail_and_label(&theme, &outline_row, RowRole::Manager);
        assert_eq!(RowRole::Manager.name(), "Manager");
    }
}

#[test]
fn outline_role_rows_draw_rail_and_label_lead() {
    for theme in themes() {
        let outline_row = row(OutlineRowKind::Role(role_row(RoleRowKind::Lead)));
        assert_rail_and_label(&theme, &outline_row, RowRole::Lead);
    }
}

/// An item row that folds in `role`, held by the Chat `holder`.
fn combined_row(role: RoleRow, holder: &str) -> OutlineRow {
    row(OutlineRowKind::Item(ItemRow {
        space_id: "s1".into(),
        item_id: "item".into(),
        title: "Item".into(),
        waiting_until: None,
        status: Default::default(),
        effective_status: Default::default(),
        unresolved_actions: 0,
        chat_count: 1,
        has_references: false,
        execution_exceptions: 0,
        template_changed: None,
        follows_template: false,
        rollup: Default::default(),
        pending_proposals: 0,
        archived: false,
        kept_for_descendants: false,
        compact_chat: None,
        combined_role: Some(Box::new(role)),
        combined_chat: Some(Box::new(chat(holder, true))),
        combined_kid_keys: Vec::new(),
        is_project: false,
    }))
}

#[test]
fn outline_role_rows_draw_rail_and_label_on_a_combined_row() {
    // An item row that folds its Manager in keeps the Manager's rail.
    for theme in themes() {
        let outline_row = combined_row(role_row(RoleRowKind::ProjectManager), "role-chat");
        assert_rail_and_label(&theme, &outline_row, RowRole::Manager);
    }
}

#[test]
fn a_project_header_is_striped_only_for_a_live_combined_role() {
    let mut live = combined_row(role_row(RoleRowKind::ProjectManager), "role-chat");
    let mut vacant_role = role_row(RoleRowKind::ProjectManager);
    vacant_role.chat_id = None;
    vacant_role.title = None;
    let mut vacant = combined_row(vacant_role, "role-chat");
    for outline_row in [&mut live, &mut vacant] {
        if let OutlineRowKind::Item(item) = &mut outline_row.kind {
            item.is_project = true;
        }
    }
    assert!(live.stripe_eligible(), "a live Manager folded into its project");
    assert!(!vacant.stripe_eligible(), "a vacant Manager slot on a project header");
    let mut plain_project = vacant;
    if let OutlineRowKind::Item(item) = &mut plain_project.kind {
        item.combined_role = None;
    }
    assert!(!plain_project.stripe_eligible(), "a project header with no role");
}

/// A row drawn plain: no role, so no rail, label or border, even with the
/// Worker colour on; pinned, it wears only the pinned rail.
fn assert_drawn_plain(theme: &Theme, outline_row: &OutlineRow, what: &str) {
    assert_eq!(outline_row.row_role(), None, "{what}");
    let on = theme.clone().with_worker_colour(true);
    let paint = row_paint(&on, outline_row.row_role(), false);
    assert_eq!((paint.rail, paint.label, paint.border), (None, None, None), "{what}");
    let pinned = row_paint(&on, outline_row.row_role(), true);
    assert_eq!(pinned.rail, Some(on.role_strip(RoleColorKey::Pinned)), "{what} pinned");
    assert_eq!(pinned.label, None, "{what} pinned");
}

/// The Chat row of a hand-off source or a replaced holder: launched in a
/// standing role it no longer holds.
fn former_holder(id: &str) -> OutlineRow {
    row(OutlineRowKind::Chat(chat(id, true)))
}

#[test]
fn standing_launch_role_without_a_standing_role_is_drawn_plain() {
    // Coordinator, Manager and Lead come only from the standing role; a
    // Chat that was launched as one but holds none is drawn plain.
    for theme in themes() {
        for id in ["former-coordinator", "former-manager", "former-lead"] {
            assert_drawn_plain(&theme, &former_holder(id), id);
            assert_drawn_plain(&theme, &row(OutlineRowKind::Chat(chat(id, false))), id);
        }
    }
}

#[test]
fn unarchived_hand_off_source_shows_no_manager_rail() {
    // (a) The hand-off source stays unarchived beside its successor.
    for theme in themes() {
        assert_drawn_plain(&theme, &former_holder("former-manager"), "hand-off source");
    }
}

#[test]
fn holder_replaced_by_set_role_loses_its_rail_and_the_new_holder_gains_it() {
    // (b) Set Role gives the Lead to another Chat: the standing role row now
    // names the new holder, and the old holder's own row is plain.
    for theme in themes() {
        let mut lead = role_row(RoleRowKind::Lead);
        lead.chat_id = Some("new-holder".into());
        assert_rail_and_label(&theme, &row(OutlineRowKind::Role(lead.clone())), RowRole::Lead);
        assert_rail_and_label(&theme, &combined_row(lead, "new-holder"), RowRole::Lead);
        assert_drawn_plain(&theme, &former_holder("former-lead"), "replaced Lead");
    }
}

#[test]
fn combined_row_shows_manager_on_successor_after_hand_off() {
    // (c) After a hand-off the successor (launched as Manager) holds the role
    // and the combined item row draws the Manager rail and label for it; the
    // archived predecessor's row draws no Manager rail.
    for theme in themes() {
        let mut held = role_row(RoleRowKind::ProjectManager);
        held.chat_id = Some("successor".into());
        let combined = combined_row(held, "successor");
        assert_rail_and_label(&theme, &combined, RowRole::Manager);
        let holder = combined
            .item()
            .and_then(|item| item.combined_chat.as_deref())
            .map(|chat| chat.chat.id.as_str());
        assert_eq!(holder, Some("successor"));

        let mut predecessor = chat("former-manager", true);
        predecessor.chat.archived = true;
        assert_drawn_plain(&theme, &row(OutlineRowKind::Chat(predecessor)), "archived predecessor");
    }
}

#[test]
fn reviewer_and_verifier_launch_roles_draw_rails_without_a_standing_role() {
    // (d) Reviewer and Verifier have no standing role; the launch role alone
    // draws their rail and label.
    for theme in themes() {
        for (id, role) in [("reviewer", RowRole::Reviewer), ("verifier", RowRole::Verifier)] {
            let outline_row = row(OutlineRowKind::Chat(chat(id, true)));
            assert!(outline_row.role().is_none() && outline_row.item().is_none());
            assert_rail_and_label(&theme, &outline_row, role);
        }
    }
}

#[test]
fn reviewer_and_verifier_rows_draw_rail_and_label_reviewer() {
    for theme in themes() {
        let outline_row = row(OutlineRowKind::Chat(chat("reviewer", true)));
        assert_rail_and_label(&theme, &outline_row, RowRole::Reviewer);
    }
}

#[test]
fn reviewer_and_verifier_rows_draw_rail_and_label_verifier() {
    for theme in themes() {
        let outline_row = row(OutlineRowKind::Chat(chat("verifier", true)));
        assert_rail_and_label(&theme, &outline_row, RowRole::Verifier);
    }
}

#[test]
fn worker_rows_plain_unless_worker_colour_enabled() {
    for theme in themes() {
        let worker = row(OutlineRowKind::Chat(chat("plain", true)));
        assert_eq!(worker.row_role(), Some(RowRole::Worker));
        let plain = RowPaint {
            rail: None,
            label: None,
            border: None,
        };
        assert_eq!(row_paint(&theme, Some(RowRole::Worker), false), plain);

        let on = theme.clone().with_worker_colour(true);
        assert_rail_and_label(&on, &worker, RowRole::Worker);

        // A projectless Chat and the Assistant have no role at all.
        let loose = row(OutlineRowKind::Chat(chat("plain", false)));
        assert_eq!(loose.row_role(), None);
        let assistant = row(OutlineRowKind::Chat(chat("assistant", true)));
        assert_eq!(assistant.row_role(), None);
        assert_eq!(row_paint(&on, None, false), plain);
    }
}

#[test]
fn pinned_row_keeps_accent_with_role_rail() {
    for theme in themes() {
        let pinned = theme.pinned_role_border();
        assert_eq!(pinned, Some(theme.pinned_accent()));
        for role in RowRole::ALL.into_iter().filter(|role| *role != RowRole::Worker) {
            let paint = row_paint(&theme, Some(role), true);
            assert_eq!(paint.rail, Some(theme.role_strip(role.color_key())), "{role:?}");
            assert!(paint.label.is_some(), "{role:?}");
            assert_eq!(paint.border, pinned, "a pinned {role:?} keeps the pinned accent");
        }
        // A pinned Chat with no visible role wears the pinned rail.
        let pin = theme.role_strip(RoleColorKey::Pinned);
        for role in [None, Some(RowRole::Worker)] {
            let paint = row_paint(&theme, role, true);
            assert_eq!(paint.rail, Some(pin));
            assert_eq!(paint.label, None);
        }
        // With the Worker colour on, a pinned Worker shows both.
        let on = theme.clone().with_worker_colour(true);
        let paint = row_paint(&on, Some(RowRole::Worker), true);
        assert_eq!(paint.rail, Some(on.role_strip(RoleColorKey::Worker)));
        assert_eq!(paint.border, on.pinned_role_border());
    }
}

#[test]
fn every_row_role_has_a_launch_role_and_its_own_colour_key() {
    for role in RowRole::ALL {
        assert!(
            LAUNCH_ROLE_ROWS.iter().any(|(_, row)| *row == role),
            "{role:?} is reachable from a role marker"
        );
    }
    let keys: std::collections::HashSet<_> = RowRole::ALL.iter().map(|role| role.color_key()).collect();
    assert_eq!(keys.len(), RowRole::ALL.len());
    assert_eq!(RowRole::of_launch_role(LaunchRole::Assistant), None);
    assert_eq!(RowRole::of_launch_role(LaunchRole::Unknown), None);
}
