//! UI overhaul colour rule R4 (D-68, D-72), enforced over the UI sources.
//!
//! - The role stripe (`outline_role_stripe`) is painted only on chat and
//!   work-item rows in the Overview rail, and role colours
//!   (`Theme::role_stripe`, `manager_accent`, `manager_wash`, `lead_accent`,
//!   `space_manager_accent`, `coordinator_accent`) appear nowhere else but
//!   those rows.
//! - D-72: the stripe is drawn at the row's indent (`role_stripe_x`), not at
//!   the rail edge.
//!
//! Each allowed site is listed with its exact count, so a new use fails here
//! and has to be justified against the rule.
use std::{collections::BTreeMap, fs, path::Path};

/// Files that may use a role colour, with their counts.
const ROLE_COLOUR_ALLOWED: &[(&str, usize, &str)] = &[
    (
        "work_outline/outline_view.rs",
        2,
        "role stripe colour and the Manager row wash",
    ),
    (
        "work_outline/outline_view/quiet_tree.rs",
        1,
        "role chat row label",
    ),
];

/// Files that may paint the role stripe, with their counts.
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
        "manager_accent(",
        "manager_wash(",
        "lead_accent(",
        "space_manager_accent(",
        "coordinator_accent(",
        ".role_stripe(",
    ]
    .iter()
    .map(|token| source.matches(token).count())
    .sum()
}

fn count_role_stripe(source: &str) -> usize {
    source.matches("outline_role_stripe(").count()
}

#[derive(Default)]
struct Counts {
    role: BTreeMap<String, usize>,
    stripe: BTreeMap<String, usize>,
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
        "D-68: role colours appear only on chat and work-item rows in the Overview rail"
    );
    assert_eq!(
        counts.stripe,
        allowed(ROLE_STRIPE_ALLOWED),
        "D-68: the role stripe is painted only on chat and work-item rows in the Overview rail"
    );
}

/// D-72: every stripe call in the Overview rail takes its x from the row's
/// indent (`role_stripe_x(row.depth)`), never a fixed offset at the rail edge.
#[test]
fn role_stripe_is_drawn_at_the_row_indent() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let source = code_only(
        &fs::read_to_string(root.join("work_outline/outline_view.rs")).expect("read outline view"),
    );
    let calls: Vec<&str> = source.split("outline_role_stripe(").skip(1).collect();
    assert_eq!(calls.len(), 1, "one stripe call site");
    for call in calls {
        let args = &call[..call.find("theme.role_stripe").unwrap_or(call.len())];
        assert!(
            args.contains("role_stripe_x(row.depth)"),
            "D-72: the stripe x is the row's indent: {args}"
        );
    }
    let guides = code_only(
        &fs::read_to_string(root.join("work_outline/tree_guides.rs")).expect("read tree guides"),
    );
    assert!(
        guides.contains("indent(depth) - ROLE_STRIPE_WIDTH"),
        "D-72: role_stripe_x is derived from the row indent"
    );
}

#[test]
fn role_counters_match_calls_not_prose() {
    assert_eq!(
        count_role_colour("theme.manager_wash() theme.manager_accent()"),
        2
    );
    assert_eq!(
        count_role_colour("theme.lead_accent() theme.space_manager_accent() theme.role_stripe(r)"),
        3
    );
    assert_eq!(
        count_role_colour(&code_only("// theme.manager_accent()\nx")),
        0
    );
    let painted = "crate::components::outline_role_stripe(key, theme.role_stripe(role))";
    assert_eq!(
        (count_role_stripe(painted), count_role_colour(painted)),
        (1, 1)
    );
}
