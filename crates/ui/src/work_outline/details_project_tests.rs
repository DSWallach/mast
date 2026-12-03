// Coordination picker B: three role cards, each saying what it starts, with
// the selected one taking its role's colour as its edge.
use mast_proto::ProjectCoordination;
use mast_theme::RoleColorKey;

use super::{coordination_card_edge, coordination_cards};

#[test]
fn coordination_picker_shows_three_role_cards() {
    let cards = coordination_cards(ProjectCoordination::Off);
    let titles: Vec<_> = cards.iter().map(|card| card.title).collect();
    assert_eq!(titles, ["Off", "Manager", "Coordinator"]);
    let ids: Vec<_> = cards.iter().map(|card| card.id).collect();
    assert_eq!(
        ids,
        [
            "project-coordination-off",
            "project-coordination-manager",
            "project-coordination-coordinator"
        ],
        "the scenario and the existing UI tests click these selectors"
    );
    for card in &cards {
        assert!(
            !card.line.is_empty() && !card.line.contains('\n'),
            "{} says what it starts in one line",
            card.title
        );
        assert!(!card.icon.is_empty(), "{} has an icon", card.title);
    }
    assert_eq!(
        cards.iter().map(|card| card.role).collect::<Vec<_>>(),
        [
            None,
            Some(RoleColorKey::ProjectManager),
            Some(RoleColorKey::Coordinator)
        ]
    );
    // Each card saves its own mode; Manager keeps delegation on.
    assert_eq!(
        cards.iter().map(|card| card.mode).collect::<Vec<_>>(),
        [
            ProjectCoordination::Off,
            ProjectCoordination::Manager { delegate: true },
            ProjectCoordination::Coordinator,
        ]
    );
}

#[test]
fn coordination_picker_selects_exactly_the_current_mode() {
    for (current, expected) in [
        (ProjectCoordination::Off, 0),
        (ProjectCoordination::Manager { delegate: true }, 1),
        (ProjectCoordination::Manager { delegate: false }, 1),
        (ProjectCoordination::Coordinator, 2),
    ] {
        let selected: Vec<_> = coordination_cards(current)
            .iter()
            .map(|card| card.selected)
            .collect();
        let mut want = [false; 3];
        want[expected] = true;
        assert_eq!(selected, want, "{current:?}");
    }
}

#[test]
fn coordination_card_edges_use_the_role_colours_and_a_neutral_off() {
    let theme = crate::theme::Theme::default();
    assert_eq!(
        coordination_card_edge(&theme, Some(RoleColorKey::ProjectManager)),
        theme.role_strip(RoleColorKey::ProjectManager)
    );
    assert_eq!(
        coordination_card_edge(&theme, Some(RoleColorKey::Coordinator)),
        theme.role_strip(RoleColorKey::Coordinator)
    );
    assert_ne!(
        coordination_card_edge(&theme, Some(RoleColorKey::ProjectManager)),
        coordination_card_edge(&theme, Some(RoleColorKey::Coordinator))
    );
    assert_eq!(coordination_card_edge(&theme, None), theme.text_muted);
}
