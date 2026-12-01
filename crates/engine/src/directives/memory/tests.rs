use super::*;

const C2_NOTE: &str = "---\nname: desktop-build-capacity\ndescription: desktop slots\nmetadata:\n  type: project\n---\n\n4 slots (a–d) exist. One job per slot, cap 3 total.\n";
const C4_NOTE: &str = "---\nname: haiku\nmetadata:\n  type: feedback\n---\n\nCHEAPEST_CLAUDE_MODEL was still claude-haiku-4-5: flag that to the coordinator.\n";
const INDEX: &str = "- [Desktop build capacity](desktop-build-capacity.md) — 4 slots (a–d)\n- [Haiku](haiku-5-5-not-4-5.md) — flag the constant\n- [Other](other.md) — unrelated\n";

struct Fixture {
    _home: tempfile::TempDir,
    roots: MemoryRoots,
    memory: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("work").join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let memory = home.path().join(".claude").join("projects").join(project_key(&project)).join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(memory.join("desktop-build-capacity.md"), C2_NOTE).unwrap();
        std::fs::write(memory.join("haiku-5-5-not-4-5.md"), C4_NOTE).unwrap();
        std::fs::write(memory.join("other.md"), "---\nname: other\n---\n\nunrelated\n").unwrap();
        std::fs::write(memory.join("MEMORY.md"), INDEX).unwrap();
        let roots = MemoryRoots::new(home.path(), &[project], &[]).unwrap();
        let memory = memory.canonicalize().unwrap();
        Fixture { _home: home, roots, memory }
    }

    fn path(&self, name: &str) -> String {
        self.memory.join(name).to_string_lossy().into_owned()
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.memory.join(name)).unwrap()
    }
}

fn wanted() -> Wanted {
    Wanted::superseded("dir-3", &["D-3".to_owned()], false, "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f.", "2026-11-30")
}

fn input<'a>(locator: &'a str) -> Input<'a> {
    Input {
        locator,
        copy_hash: None,
        directive_text: "One job per slot a/b/c, cap 3 total. Desktop slots.",
    }
}

#[test]
fn project_key_matches_claude_directory_names() {
    assert_eq!(project_key(Path::new("/Users/david/Work/mast")), "-Users-david-Work-mast");
    assert_eq!(
        project_key(Path::new("/Users/david/Work/mast/.worktrees/v030-is-t4")),
        "-Users-david-Work-mast--worktrees-v030-is-t4"
    );
}

#[test]
fn marker_round_trips_to_the_original_bytes() {
    for original in [C2_NOTE, C4_NOTE, "no frontmatter here\n", "---\nname: x\n---\nbody\n"] {
        let marked = apply_marker(original, &wanted(), "- [X](x.md) — hook").unwrap();
        let marker = read_marker(&marked).expect("marker");
        assert_eq!(marker.by_id, "dir-3");
        assert_eq!(marker.retired_index_line, "- [X](x.md) — hook");
        assert_eq!(strip_marker(&marked, &marker).as_deref(), Some(original));
    }
}

#[test]
fn a_notes_own_status_line_is_not_taken_for_ours() {
    let original = "---\nname: x\nmetadata:\n  status: draft\n---\nbody\n";
    let marked = apply_marker(original, &wanted(), "").unwrap();
    let marker = read_marker(&marked).unwrap();
    assert_eq!(strip_marker(&marked, &marker).as_deref(), Some(original));
}

#[test]
fn retiring_rewrites_only_the_registered_files_and_the_exact_index_line() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    assert_eq!(reconcile(&fixture.roots, &input(&locator), Some(&wanted())), Ok(Done::Retired));

    let note = fixture.read("desktop-build-capacity.md");
    assert!(note.contains("  supersededById: \"dir-3\"\n"));
    assert!(note.contains("---\nSUPERSEDED 2026-11-30 by D-3: Desktop slots a–f"));
    assert!(note.contains("4 slots (a–d) exist."), "nothing is deleted");
    assert_eq!(
        fixture.read("MEMORY.md"),
        "- [Desktop build capacity](desktop-build-capacity.md) — SUPERSEDED by D-3\n- [Haiku](haiku-5-5-not-4-5.md) — flag the constant\n- [Other](other.md) — unrelated\n"
    );
    assert_eq!(fixture.read("haiku-5-5-not-4-5.md"), C4_NOTE);
    assert_eq!(fixture.read("other.md"), "---\nname: other\n---\n\nunrelated\n");

    // A repeat changes nothing.
    let before = fixture.read("desktop-build-capacity.md");
    assert_eq!(reconcile(&fixture.roots, &input(&locator), Some(&wanted())), Ok(Done::Unchanged));
    assert_eq!(fixture.read("desktop-build-capacity.md"), before);
}

#[test]
fn restoring_returns_the_note_and_the_index_line_exactly() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap();
    assert_eq!(reconcile(&fixture.roots, &input(&locator), None), Ok(Done::Cleared));
    assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE);
    assert_eq!(fixture.read("MEMORY.md"), INDEX);
    assert_eq!(reconcile(&fixture.roots, &input(&locator), None), Ok(Done::Unchanged));
}

#[test]
fn a_crash_after_the_file_write_is_finished_by_the_next_call() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    // Step one only: the file carries the marker, the index line is untouched.
    let marked = apply_marker(C2_NOTE, &wanted(), "- [Desktop build capacity](desktop-build-capacity.md) — 4 slots (a–d)").unwrap();
    std::fs::write(fixture.memory.join("desktop-build-capacity.md"), marked).unwrap();
    assert_eq!(fixture.read("MEMORY.md"), INDEX);
    assert_eq!(reconcile(&fixture.roots, &input(&locator), Some(&wanted())), Ok(Done::Unchanged));
    assert!(fixture.read("MEMORY.md").contains("— SUPERSEDED by D-3\n"));
}

#[test]
fn a_crash_after_the_index_restore_is_finished_by_the_next_restore() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap();
    // Restore step one only: the index line is back, the marker remains.
    std::fs::write(fixture.memory.join("MEMORY.md"), INDEX).unwrap();
    assert_eq!(reconcile(&fixture.roots, &input(&locator), None), Ok(Done::Cleared));
    assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE);
    assert_eq!(fixture.read("MEMORY.md"), INDEX);
}

#[test]
fn a_changed_replacement_rewrites_the_one_banner_in_place() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap();
    let expired = Wanted::superseded("dir-3", &["D-3".to_owned()], true, "Desktop slots a–f.", "2026-12-01");
    assert_eq!(reconcile(&fixture.roots, &input(&locator), Some(&expired)), Ok(Done::Retired));
    let note = fixture.read("desktop-build-capacity.md");
    assert_eq!(note.matches("SUPERSEDED 20").count(), 1);
    assert!(note.contains("by D-3 (expired): Desktop slots a–f."));
    assert!(fixture.read("MEMORY.md").contains("— SUPERSEDED by D-3 (expired)\n"));
    assert_eq!(reconcile(&fixture.roots, &input(&locator), None), Ok(Done::Cleared));
    assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE);
}

#[test]
fn an_edited_note_is_not_restored() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap();
    let mut note = fixture.read("desktop-build-capacity.md");
    note.push_str("A new line the note gained afterwards.\n");
    std::fs::write(fixture.memory.join("desktop-build-capacity.md"), &note).unwrap();
    let refusal = reconcile(&fixture.roots, &input(&locator), None).unwrap_err();
    assert_eq!(refusal.outcome, RetirementOutcome::EditedSinceRetire);
    assert_eq!(fixture.read("desktop-build-capacity.md"), note);
    assert!(
        fixture.read("MEMORY.md").contains("— SUPERSEDED by D-3\n"),
        "the index line is not restored for a note that cannot be: {}",
        fixture.read("MEMORY.md")
    );
}

#[test]
fn an_index_that_cannot_be_rewritten_is_refused_before_the_note_is_written() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    std::fs::write(fixture.memory.join("MEMORY.md"), INDEX.replace('\n', "\r\n")).unwrap();
    let refusal = reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap_err();
    assert_eq!(refusal.outcome, RetirementOutcome::Refused);
    assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE, "no banner without its index line");

    #[cfg(unix)]
    {
        std::fs::remove_file(fixture.memory.join("MEMORY.md")).unwrap();
        let elsewhere = fixture.memory.parent().unwrap().join("real-index.md");
        std::fs::write(&elsewhere, INDEX).unwrap();
        std::os::unix::fs::symlink(&elsewhere, fixture.memory.join("MEMORY.md")).unwrap();
        let refusal = reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap_err();
        assert_eq!(refusal.outcome, RetirementOutcome::Refused, "a symlinked index is not read through");
        assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE);
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), INDEX);
    }
}

#[test]
fn a_missing_index_retires_the_note_alone() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.memory.join("MEMORY.md")).unwrap();
    let locator = fixture.path("desktop-build-capacity.md");
    assert_eq!(reconcile(&fixture.roots, &input(&locator), Some(&wanted())), Ok(Done::Retired));
    assert_eq!(reconcile(&fixture.roots, &input(&locator), None), Ok(Done::Cleared));
    assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE);
}

#[test]
fn a_link_title_with_a_dash_is_not_cut_in_the_index_line() {
    let line = "- [Slots \u{2014} a to d](desktop-build-capacity.md) \u{2014} 4 slots";
    assert_eq!(
        retired_index_line(line, "SUPERSEDED by D-3"),
        "- [Slots \u{2014} a to d](desktop-build-capacity.md) \u{2014} SUPERSEDED by D-3"
    );
    assert_eq!(retired_index_line("- [X](x.md)", "EXPIRED"), "- [X](x.md) \u{2014} EXPIRED");
    assert_eq!(retired_index_line("a bare line \u{2014} hook", "EXPIRED"), "a bare line \u{2014} EXPIRED");
}

#[test]
fn the_wanted_state_is_decided_inside_the_lock() {
    let fixture = Fixture::new();
    let locator = fixture.path("desktop-build-capacity.md");
    let asked = std::cell::Cell::new(0);
    // The directive stopped being retired before the file lock was taken.
    let applies_again = || {
        asked.set(asked.get() + 1);
        None
    };
    assert_eq!(reconcile_with(&fixture.roots, &input(&locator), &applies_again), Ok(Done::Unchanged));
    assert!(asked.get() >= 1);
    assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE, "no banner for a rule that applies");
    assert_eq!(fixture.read("MEMORY.md"), INDEX);
}

#[test]
fn an_unrelated_file_is_refused_unless_its_recorded_hash_matches() {
    let fixture = Fixture::new();
    let locator = fixture.path("other.md");
    let refusal = reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap_err();
    assert_eq!(refusal.outcome, RetirementOutcome::Unrelated);
    assert_eq!(fixture.read("other.md"), "---\nname: other\n---\n\nunrelated\n");
    let hash = text_hash(&fixture.read("other.md"));
    let with_hash = Input { copy_hash: Some(&hash), ..input(&locator) };
    assert_eq!(reconcile(&fixture.roots, &with_hash, Some(&wanted())), Ok(Done::Retired));
}

#[test]
fn locators_outside_the_allowlist_are_refused_and_nothing_is_written() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    let elsewhere = outside.path().join("memory");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("note.md"), C2_NOTE).unwrap();
    std::fs::write(fixture.memory.parent().unwrap().join("escaped.md"), C2_NOTE).unwrap();
    let escape = format!("{}/../escaped.md", fixture.memory.display());
    let index = fixture.path("MEMORY.md");
    let directory = fixture.memory.to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(elsewhere.join("note.md"), fixture.memory.join("link.md")).unwrap();
    }
    let mut cases = vec![
        elsewhere.join("note.md").to_string_lossy().into_owned(),
        "relative/note.md".to_owned(),
        escape,
        index,
        directory,
    ];
    #[cfg(unix)]
    cases.push(fixture.path("link.md"));
    for locator in cases {
        let refusal = reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap_err();
        assert_eq!(refusal.outcome, RetirementOutcome::Refused, "{locator}");
    }
    assert_eq!(std::fs::read_to_string(elsewhere.join("note.md")).unwrap(), C2_NOTE);
    assert_eq!(fixture.read("desktop-build-capacity.md"), C2_NOTE);
    assert_eq!(fixture.read("MEMORY.md"), INDEX);
}

#[test]
fn another_projects_memory_directory_is_not_allowed() {
    let fixture = Fixture::new();
    let other = fixture.memory.parent().unwrap().parent().unwrap().join("-some-other-project").join("memory");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("note.md"), C2_NOTE).unwrap();
    let locator = other.join("note.md").to_string_lossy().into_owned();
    let refusal = reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap_err();
    assert_eq!(refusal.outcome, RetirementOutcome::Refused);
}

#[test]
fn a_missing_file_is_missing_and_is_not_created() {
    let fixture = Fixture::new();
    let locator = fixture.path("gone.md");
    let refusal = reconcile(&fixture.roots, &input(&locator), Some(&wanted())).unwrap_err();
    assert_eq!(refusal.outcome, RetirementOutcome::Missing);
    assert!(!fixture.memory.join("gone.md").exists());
}

#[test]
fn crlf_bom_and_odd_metadata_are_refused() {
    let fixture = Fixture::new();
    std::fs::write(fixture.memory.join("crlf.md"), "---\r\nname: x\r\n---\r\nbody\r\n").unwrap();
    std::fs::write(fixture.memory.join("odd.md"), "---\nmetadata: {a: b}\n---\n\nbody\n").unwrap();
    for name in ["crlf.md", "odd.md"] {
        let locator = fixture.path(name);
        let hash = text_hash(&fixture.read(name));
        let input = Input { copy_hash: Some(&hash), ..input(&locator) };
        let refusal = reconcile(&fixture.roots, &input, Some(&wanted())).unwrap_err();
        assert_eq!(refusal.outcome, RetirementOutcome::Refused, "{name}");
    }
}

#[test]
fn a_root_home_is_refused() {
    assert!(MemoryRoots::new(Path::new("/"), &[], &[]).is_err());
}

#[test]
fn setting_roots_are_held_to_the_same_checks_as_the_defaults() {
    let home = tempfile::tempdir().unwrap();
    let extra = home.path().join("elsewhere").join("memory");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(extra.join("rule.md"), "---\nname: rule\n---\n\nUse slots a, b and c.\n").unwrap();
    let misnamed = home.path().join("elsewhere").join("notes");
    std::fs::create_dir_all(&misnamed).unwrap();
    std::fs::write(misnamed.join("rule.md"), "---\nname: rule\n---\n\nUse slots a, b and c.\n").unwrap();
    let outside = home.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.md"), "text\n").unwrap();
    std::os::unix::fs::symlink(outside.join("secret.md"), extra.join("link.md")).unwrap();

    let roots = MemoryRoots::new(home.path(), &[], &[extra.clone(), misnamed.clone(), PathBuf::from("/")]).unwrap();
    assert!(!roots.roots().iter().any(|r| r == Path::new("/")), "the filesystem root is never a root");
    assert!(roots.resolve(&extra.join("rule.md").to_string_lossy()).is_ok());
    assert!(
        roots.resolve(&misnamed.join("rule.md").to_string_lossy()).is_err(),
        "a directory not named memory is refused even when listed"
    );
    assert!(roots.resolve(&extra.join("link.md").to_string_lossy()).is_err(), "a symlink is refused");
    assert!(roots.resolve(&outside.join("secret.md").to_string_lossy()).is_err());
    assert!(roots.resolve(&extra.join("MEMORY.md").to_string_lossy()).is_err());
}

#[test]
fn setting_roots_must_be_absolute_existing_directories() {
    let home = tempfile::tempdir().unwrap();
    let extra = home.path().join("custom-memory");
    std::fs::create_dir_all(&extra).unwrap();
    let roots = MemoryRoots::new(home.path(), &[], &[extra.clone(), PathBuf::from("relative"), home.path().join("missing")]).unwrap();
    assert_eq!(roots.roots(), &[extra.canonicalize().unwrap()]);
}
