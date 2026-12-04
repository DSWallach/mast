//! UI overhaul colour rule R4 (D-68, D-72), enforced over the UI sources.
//!
//! Role colours come from Manager-UI's model (`Theme::role_strip` over
//! `RoleColorKey`, with `manager_accent`, `coordinator_accent` and
//! `role_border`; the Lead is the Manager hue at 60%).
//!
//! - The indented role stripe (`outline_role_stripe`) is painted only on
//!   chat and work-item rows in the Overview rail. Outline rows never use the
//!   flush card edge (`role_accent_strip`), which is kept for role cards,
//!   briefings and the settings preview.
//! - Role colours appear only at the listed sites: those rows, and the role
//!   badges, popovers, cards and settings that name a role.
//! - D-72: the stripe is drawn at the row's indent (`role_stripe_x`), not at
//!   the rail edge.
//!
//! Each allowed site is listed with its exact count, so a new use fails here
//! and has to be justified against the rule.
use std::{collections::BTreeMap, fs, path::Path};

/// Files that may use a role colour, with their counts.
const ROLE_COLOUR_ALLOWED: &[(&str, usize, &str)] = &[
    ("components/mast_manager_parts.rs", 1, "Mast Manager badge"),
    ("overview/space_briefing.rs", 6, "Space Manager briefing card"),
    ("overview/top_sessions.rs", 1, "Mast Manager session card edge"),
    ("settings/appearance/role_colours.rs", 9, "Role colours settings and preview"),
    ("settings/space_manager.rs", 2, "Space Manager settings badge"),
    ("shell/set_role_ui.rs", 4, "Set Role dialog role chips"),
    ("shell/spaces/sidebar_scheduled_section.rs", 2, "pinned schedule edge"),
    ("snapshot.rs", 1, "role-stripes preview of the rail's stripes"),
    ("work_outline/details_project.rs", 1, "project role badge"),
    ("work_outline/details_project_tests.rs", 2, "tests of the project role badge"),
    ("work_outline/details_role_tree.rs", 1, "role tree in Details"),
    ("work_outline/details_space_manager.rs", 3, "Space Manager Details"),
    ("work_outline/details_tab.rs", 2, "role chat Details tab header strip"),
    (
        "work_outline/outline_view.rs",
        1,
        "Space Manager stripe on its Space row or own row",
    ),
    (
        "work_outline/outline_view/role_accent.rs",
        7,
        "role row stripe colour, label and plain-row stripe",
    ),
    ("work_outline/outline_view/role_accent_tests.rs", 7, "tests of the role rows"),
    ("work_outline/outline_view/space_manager_row.rs", 2, "single-Space Space Manager entry"),
];

/// Files that may paint the indented role stripe, with their counts.
const ROLE_STRIPE_ALLOWED: &[(&str, usize, &str)] = &[
    (
        "components/outline_parts/rows.rs",
        1,
        "the stripe component itself",
    ),
    (
        "work_outline/outline_view.rs",
        1,
        "chat and work-item rows in the Overview rail",
    ),
    ("snapshot.rs", 1, "role-stripes preview of the rail's stripes"),
];

/// Files that may paint the flush card edge, with their counts. The
/// Overview rail's rows are not among them: they take the indented stripe.
const CARD_EDGE_ALLOWED: &[(&str, usize, &str)] = &[
    ("components/outline_parts/rows.rs", 1, "the edge component itself"),
    ("overview/space_briefing.rs", 1, "Space Manager briefing card"),
    ("overview/top_sessions.rs", 1, "Mast Manager session card"),
    ("settings/appearance/role_colours.rs", 1, "Role colours preview"),
    ("shell/spaces/sidebar_scheduled_section.rs", 1, "pinned schedule card"),
    ("work_outline/details_space_manager.rs", 1, "Space Manager Details card"),
    (
        "work_outline/outline_view/space_manager_row.rs",
        1,
        "single-Space Space Manager entry card",
    ),
];

/// Source with `//` comments removed, so prose about a token never counts.
fn code_only(source: &str) -> String {
    source
        .lines()
        .map(|line| match line.find("//") {
            Some(at) => &line[..at],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn count_role_colour(source: &str) -> usize {
    [
        "role_strip(",
        "manager_accent(",
        "coordinator_accent(",
        "role_border(",
    ]
    .iter()
    .map(|token| source.matches(token).count())
    .sum::<usize>()
}

fn count_role_stripe(source: &str) -> usize {
    source.matches("outline_role_stripe(").count()
}

fn count_card_edge(source: &str) -> usize {
    source.matches("role_accent_strip(").count()
}

#[derive(Default)]
struct Counts {
    role: BTreeMap<String, usize>,
    stripe: BTreeMap<String, usize>,
    edge: BTreeMap<String, usize>,
}

fn visit(root: &Path, path: &Path, counts: &mut Counts) {
    for entry in fs::read_dir(path).expect("read UI sources") {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            visit(root, &path, counts);
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .expect("under src")
            .to_string_lossy()
            .replace('\\', "/");
        // The theme defines the tokens; the lints name them.
        if matches!(
            relative.as_str(),
            "theme.rs" | "colour_rules_lint.rs" | "component_lint.rs"
        ) {
            continue;
        }
        let source = code_only(&fs::read_to_string(&path).expect("read UI source"));
        for (map, count) in [
            (&mut counts.role, count_role_colour(&source)),
            (&mut counts.stripe, count_role_stripe(&source)),
            (&mut counts.edge, count_card_edge(&source)),
        ] {
            if count > 0 {
                map.insert(relative.clone(), count);
            }
        }
    }
}

fn allowed(list: &[(&str, usize, &str)]) -> BTreeMap<String, usize> {
    list.iter()
        .map(|(file, count, _)| ((*file).to_owned(), *count))
        .collect()
}

#[test]
fn role_stripe_and_role_colours_stay_on_their_rows() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut counts = Counts::default();
    visit(&root, &root, &mut counts);
    assert_eq!(
        counts.role,
        allowed(ROLE_COLOUR_ALLOWED),
        "D-68: role colours appear only at the listed rows, badges and cards"
    );
    assert_eq!(
        counts.stripe,
        allowed(ROLE_STRIPE_ALLOWED),
        "D-68: the role stripe is painted only on chat and work-item rows in the Overview rail"
    );
    assert_eq!(
        counts.edge,
        allowed(CARD_EDGE_ALLOWED),
        "D-72: Overview rail rows take the indented stripe, not the flush card edge"
    );
}

/// D-72: the one stripe call in the Overview rail takes the row's indent
/// (`Self::indent(row.depth)`), and the stripe x per depth is pinned for every
/// layout: just left of the row's content, never at the rail edge.
#[test]
fn role_stripe_is_drawn_at_the_row_indent() {
    use crate::components::outline_role_stripe_x;
    use crate::work_outline::outline_view::OutlineView;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let source = code_only(
        &fs::read_to_string(root.join("work_outline/outline_view.rs")).expect("read outline view"),
    );
    let calls: Vec<&str> = source.split("outline_role_stripe(").skip(1).collect();
    assert_eq!(calls.len(), 1, "one stripe call site");
    let args = &calls[0][..calls[0].find("theme,").unwrap_or(calls[0].len())];
    assert!(
        args.contains("Self::indent(row.depth)"),
        "D-72: the stripe is placed from the row's indent: {args}"
    );
    // Row-local x at depth 0, 1 and 2 (row indent 8 + 14 px per level).
    for layout in crate::ui_style::UiLayout::ALL.iter().copied() {
        let expected = match layout.label() {
            "Compact" => [3.0, 17.0, 31.0],
            _ => [4.0, 18.0, 32.0],
        };
        let actual =
            [0, 1, 2].map(|depth| outline_role_stripe_x(OutlineView::indent(depth), layout));
        assert_eq!(actual, expected, "{}", layout.label());
    }
}

#[test]
fn role_counters_match_calls_not_prose() {
    assert_eq!(
        count_role_colour("theme.role_strip(k) theme.manager_accent()"),
        2
    );
    assert_eq!(
        count_role_colour("theme.space_manager_accent() theme.coordinator_accent() theme.role_border(k)"),
        3
    );
    assert_eq!(
        count_role_colour(&code_only("// theme.role_strip(k)\nx")),
        0
    );
    let painted = "crate::components::outline_role_stripe(key, x, theme.role_strip(k), theme)";
    assert_eq!(
        (count_role_stripe(painted), count_role_colour(painted), count_card_edge(painted)),
        (1, 1, 0)
    );
    assert_eq!(count_card_edge("crate::components::role_accent_strip(c, theme)"), 1);
}
