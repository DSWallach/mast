//! Which item-details sections are open, remembered per (item kind, section id).
//!
//! The registry below is the list of sections each kind shows, with the
//! default each had before the redesign (a block that was visible and not
//! collapsible opens by default; a collapsible one keeps its default). The
//! user's choice is stored per device in `overview-details-sections.json` as
//! `open:<kind>:<id>` / `closed:<kind>:<id>` entries, so a later change of a
//! default never flips a choice the user made.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::overview_positions::{self, DETAILS_SECTIONS_FILE};

/// The most entries the file keeps. Past it, entries no registry lists go
/// first, then the lexicographically last ones.
const MAX_ENTRIES: usize = 512;

/// The kind of item a details panel shows. A section a user collapses stays
/// collapsed on every item of the same kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DetailKind {
    SpaceRoot,
    Project,
    Item,
}

impl DetailKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SpaceRoot => "space-root",
            Self::Project => "project",
            Self::Item => "item",
        }
    }

    pub(crate) fn of(is_space_root: bool, is_project: bool) -> Self {
        if is_space_root {
            Self::SpaceRoot
        } else if is_project {
            Self::Project
        } else {
            Self::Item
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SectionGroup {
    Work,
    Models,
    Context,
    Project,
    SpaceAttention,
    SpaceInstructions,
    SpaceAutomation,
    SpaceModels,
    SpaceIntegrations,
    /// The Space's standing roles (the Space Manager); always last.
    SpaceRoles,
}

/// One section of a kind's page: its stable id, its group and its default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SectionSpec {
    pub(crate) id: &'static str,
    pub(crate) group: SectionGroup,
    pub(crate) default_open: bool,
}

const fn spec(id: &'static str, group: SectionGroup, default_open: bool) -> SectionSpec {
    SectionSpec { id, group, default_open }
}

use SectionGroup::{
    Context, Models, Project, SpaceAttention, SpaceAutomation, SpaceInstructions, SpaceIntegrations, SpaceModels,
    SpaceRoles, Work,
};

/// Sections of a plain item.
///
/// R12 (page 03): Chats and Items, the Work that changes hourly, and the
/// Launch roles table open; Queue and Waiting, Context and Project read
/// closed, with their summary chips as the summary. Required actions opens
/// itself while a request is open (`forced_open`).
const ITEM_SECTIONS: &[SectionSpec] = &[
    spec("required-actions", Work, false),
    spec("chats", Work, true),
    spec("items", Work, true),
    spec("queue", Work, false),
    spec("waiting", Work, false),
    spec("models", Models, true),
    spec("description", Context, false),
    spec("instructions", Context, false),
    spec("proposals", Context, false),
    spec("effective", Context, false),
    spec("artifacts", Context, false),
    spec("documentation", Context, false),
    spec("references", Context, false),
    spec("integrations", Context, false),
    spec("project", Project, false),
    spec("execution", Project, false),
    spec("container-template", Project, false),
];

/// Sections of a project: a plain item's, plus the project-only ones.
const PROJECT_SECTIONS: &[SectionSpec] = &[
    spec("required-actions", Work, false),
    spec("chats", Work, true),
    spec("items", Work, true),
    spec("queue", Work, false),
    spec("swarm", Work, false),
    spec("living-docs", Work, false),
    spec("waiting", Work, false),
    spec("models", Models, true),
    spec("description", Context, false),
    spec("instructions", Context, false),
    spec("directives", Context, false),
    spec("proposals", Context, false),
    spec("effective", Context, false),
    spec("artifacts", Context, false),
    spec("documentation", Context, false),
    spec("references", Context, false),
    spec("integrations", Context, false),
    spec("project", Project, false),
    spec("manager", Project, false),
    spec("execution", Project, false),
    spec("container-template", Project, false),
    spec("resync", Project, false),
];

/// Sections of the Space root, in render order. All start closed: a section
/// that needs the user is held open by `forced_open`, not by its default.
const SPACE_ROOT_SECTIONS: &[SectionSpec] = &[
    spec("required-actions", SpaceAttention, false),
    spec("friction", SpaceAttention, false),
    spec("proposals", SpaceAttention, false),
    spec("instructions", SpaceInstructions, false),
    spec("context-profiles", SpaceInstructions, false),
    spec("directives", SpaceInstructions, false),
    spec("execution", SpaceInstructions, false),
    spec("templates", SpaceInstructions, false),
    spec("worker-automation", SpaceAutomation, false),
    spec("worker-context-window", SpaceAutomation, false),
    spec("worker-call-nudge", SpaceAutomation, false),
    spec("approval-rules", SpaceAutomation, false),
    spec("models", SpaceModels, false),
    spec("review-launch", SpaceModels, false),
    spec("pr-prompts", SpaceModels, false),
    spec("linear", SpaceIntegrations, false),
    spec("pr-sync", SpaceIntegrations, false),
    spec("space-manager", SpaceRoles, false),
];

/// Every section a kind shows.
pub(crate) fn registry(kind: DetailKind) -> &'static [SectionSpec] {
    match kind {
        DetailKind::SpaceRoot => SPACE_ROOT_SECTIONS,
        DetailKind::Project => PROJECT_SECTIONS,
        DetailKind::Item => ITEM_SECTIONS,
    }
}

/// The default of `id` for `kind`; a section the registry does not list is closed.
pub(crate) fn default_open(kind: DetailKind, id: &str) -> bool {
    registry(kind).iter().find(|spec| spec.id == id).is_some_and(|spec| spec.default_open)
}

/// The default for the current layout. A page without a side column
/// (Compact) reads the Launch roles table closed, as page 03 draws it.
pub(crate) fn layout_default_open(kind: DetailKind, id: &str, side_column: bool) -> bool {
    default_open(kind, id) && (side_column || id != "models")
}

fn in_any_registry(id: &str) -> bool {
    [DetailKind::SpaceRoot, DetailKind::Project, DetailKind::Item]
        .into_iter()
        .any(|kind| registry(kind).iter().any(|spec| spec.id == id))
}

fn entry(open: bool, kind: DetailKind, id: &str) -> String {
    format!("{}:{}:{id}", if open { "open" } else { "closed" }, kind.as_str())
}

/// Record a choice: the opposite entry is removed, so a section has one.
pub(crate) fn apply_choice(set: &mut BTreeSet<String>, kind: DetailKind, id: &str, open: bool) {
    set.remove(&entry(!open, kind, id));
    set.insert(entry(open, kind, id));
}

/// The stored choice. If both entries exist (two writers), `open` wins, so a
/// conflicting entry never hides a section.
pub(crate) fn read_choice(set: &BTreeSet<String>, kind: DetailKind, id: &str) -> Option<bool> {
    if set.contains(&entry(true, kind, id)) {
        Some(true)
    } else if set.contains(&entry(false, kind, id)) {
        Some(false)
    } else {
        None
    }
}

/// The id of an `open:<kind>:<id>` / `closed:<kind>:<id>` entry.
fn entry_id(entry: &str) -> Option<&str> {
    let mut parts = entry.splitn(3, ':');
    matches!(parts.next(), Some("open" | "closed")).then_some(())?;
    parts.next()?;
    parts.next()
}

/// Keep the file bounded: entries no registry lists go first, then the
/// lexicographically last.
pub(crate) fn cap_entries(set: &mut BTreeSet<String>) {
    while set.len() > MAX_ENTRIES {
        let unknown = set.iter().rev().find(|e| entry_id(e).is_none_or(|id| !in_any_registry(id))).cloned();
        match unknown.or_else(|| set.iter().next_back().cloned()) {
            Some(last) => {
                set.remove(&last);
            }
            None => break,
        }
    }
}

/// The entries of `kind` whose id starts with `prefix`, except `keep`'s.
fn stale_entries(set: &BTreeSet<String>, kind: DetailKind, prefix: &str, keep: &str) -> Vec<String> {
    let mut stale = Vec::new();
    for open in [true, false] {
        let start = entry(open, kind, prefix);
        let kept = entry(open, kind, keep);
        stale.extend(set.range(start.clone()..).take_while(|e| e.starts_with(&start)).filter(|e| **e != kept).cloned());
    }
    stale
}

/// Read-modify-write the file: the change is applied to what is on disk now,
/// so another window's entries for other sections survive.
fn update_file(dir: &Path, change: impl FnOnce(&mut BTreeSet<String>)) {
    let mut set = overview_positions::load_string_set(dir, DETAILS_SECTIONS_FILE);
    change(&mut set);
    cap_entries(&mut set);
    if let Err(error) = overview_positions::save_string_set_unique(dir, DETAILS_SECTIONS_FILE, &set) {
        tracing::warn!(%error, file = DETAILS_SECTIONS_FILE, "saving the details section state failed");
    }
}

/// The open state of every section, loaded from the file once the engine data
/// dir exists. A toggle made before that is held and flushed when it does.
#[derive(Default)]
pub(crate) struct SectionStore {
    entries: BTreeSet<String>,
    loaded: bool,
    /// Choices made before the file could be read, flushed on load.
    pending: BTreeMap<(DetailKind, String), bool>,
    /// Sections opened for this session only. A load replaces `entries`, so
    /// they are applied again after it; a user toggle of the section ends one.
    revealed: BTreeSet<(DetailKind, String)>,
}

impl SectionStore {
    /// Read the file once `data_dir` is known, then flush any early toggles.
    pub(crate) fn ensure_loaded(&mut self, data_dir: Option<&Path>) {
        if self.loaded {
            return;
        }
        let Some(dir) = data_dir else { return };
        self.loaded = true;
        let pending = std::mem::take(&mut self.pending);
        let mut entries = overview_positions::load_string_set(dir, DETAILS_SECTIONS_FILE);
        for ((kind, id), open) in &pending {
            apply_choice(&mut entries, *kind, id, *open);
        }
        for (kind, id) in &self.revealed {
            apply_choice(&mut entries, *kind, id, true);
        }
        self.entries = entries;
        if !pending.is_empty() {
            update_file(dir, |set| {
                for ((kind, id), open) in &pending {
                    apply_choice(set, *kind, id, *open);
                }
            });
        }
    }

    /// The user's stored choice, if any.
    pub(crate) fn choice(&self, kind: DetailKind, id: &str) -> Option<bool> {
        read_choice(&self.entries, kind, id)
    }

    /// Whether the section is open: forced open, else the user's choice, else its default.
    pub(crate) fn is_open(&self, kind: DetailKind, id: &str, forced_open: bool) -> bool {
        forced_open || self.choice(kind, id).unwrap_or_else(|| default_open(kind, id))
    }

    /// [`Self::is_open`] with the layout's default ([`layout_default_open`]).
    pub(crate) fn is_open_in_layout(&self, kind: DetailKind, id: &str, forced_open: bool, side_column: bool) -> bool {
        forced_open || self.choice(kind, id).unwrap_or_else(|| layout_default_open(kind, id, side_column))
    }

    /// Open a section for this session only, for example to show a result.
    /// It is not written to the file.
    pub(crate) fn reveal(&mut self, kind: DetailKind, id: &str) {
        apply_choice(&mut self.entries, kind, id, true);
        self.revealed.insert((kind, id.to_owned()));
    }

    /// Record a user toggle and persist it.
    pub(crate) fn set(&mut self, kind: DetailKind, id: &str, open: bool, data_dir: Option<&Path>) {
        self.revealed.remove(&(kind, id.to_owned()));
        apply_choice(&mut self.entries, kind, id, open);
        match (self.loaded, data_dir) {
            (true, Some(dir)) => update_file(dir, |set| apply_choice(set, kind, id, open)),
            _ => {
                self.pending.insert((kind, id.to_owned()), open);
            }
        }
    }

    /// Forget every choice whose id starts with `prefix`, except `keep`, and
    /// rewrite the file only when one was there. The Details tab drops a
    /// section's past attention episodes this way.
    pub(crate) fn prune_prefix(&mut self, kind: DetailKind, prefix: &str, keep: &str, data_dir: Option<&Path>) {
        let stale_id = |id: &str| id.starts_with(prefix) && id != keep;
        self.pending.retain(|(k, id), _| *k != kind || !stale_id(id));
        self.revealed.retain(|(k, id)| *k != kind || !stale_id(id));
        let stale = stale_entries(&self.entries, kind, prefix, keep);
        if stale.is_empty() {
            return;
        }
        for gone in &stale {
            self.entries.remove(gone);
        }
        if let (true, Some(dir)) = (self.loaded, data_dir) {
            update_file(dir, |set| {
                for gone in stale_entries(set, kind, prefix, keep) {
                    set.remove(&gone);
                }
            });
        }
    }

    /// Expand all or Collapse all: an explicit entry for every section of the kind.
    pub(crate) fn set_all(&mut self, kind: DetailKind, open: bool, data_dir: Option<&Path>) {
        for spec in registry(kind) {
            self.revealed.remove(&(kind, spec.id.to_owned()));
            apply_choice(&mut self.entries, kind, spec.id, open);
        }
        match (self.loaded, data_dir) {
            (true, Some(dir)) => update_file(dir, |set| {
                for spec in registry(kind) {
                    apply_choice(set, kind, spec.id, open);
                }
            }),
            _ => {
                for spec in registry(kind) {
                    self.pending.insert((kind, spec.id.to_owned()), open);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [DetailKind; 3] = [DetailKind::SpaceRoot, DetailKind::Project, DetailKind::Item];

    fn loaded(dir: &Path) -> SectionStore {
        let mut store = SectionStore::default();
        store.ensure_loaded(Some(dir));
        store
    }

    #[test]
    fn section_registry_lists_each_block_once_per_kind() {
        for kind in KINDS {
            let ids: Vec<&str> = registry(kind).iter().map(|spec| spec.id).collect();
            let unique: BTreeSet<&str> = ids.iter().copied().collect();
            assert_eq!(ids.len(), unique.len(), "{kind:?} lists an id twice");
        }
        assert_eq!(registry(DetailKind::SpaceRoot).len(), 18);
        assert_eq!(registry(DetailKind::Project).len(), 22);
        assert!(registry(DetailKind::Project).iter().any(|s| s.id == "living-docs"), "the ledger is on the project page");
        assert!(!registry(DetailKind::Item).iter().any(|s| s.id == "living-docs"));
        assert_eq!(registry(DetailKind::Item).len(), 17);
        assert!(registry(DetailKind::Project).iter().any(|s| s.id == "manager"));
        assert!(!registry(DetailKind::Item).iter().any(|s| matches!(s.id, "manager" | "swarm" | "resync" | "directives")));
        let project: Vec<&str> = registry(DetailKind::Project).iter().map(|s| s.id).collect();
        let at = project.iter().position(|id| *id == "instructions").unwrap();
        assert_eq!(project[at + 1], "directives", "directly after instructions");
        let root = registry(DetailKind::SpaceRoot).iter().find(|s| s.id == "directives").unwrap();
        assert_eq!(root.group, SectionGroup::SpaceInstructions);
        let context = registry(DetailKind::Project).iter().find(|s| s.id == "directives").unwrap();
        assert_eq!(context.group, SectionGroup::Context);
    }

    #[test]
    fn section_defaults_match_first_visit_rules() {
        let open: Vec<&str> = registry(DetailKind::Project).iter().filter(|s| s.default_open).map(|s| s.id).collect();
        assert_eq!(open, ["chats", "items", "models"], "a project opens the Work it changes hourly and its roles (R12)");
        assert!(registry(DetailKind::SpaceRoot).iter().all(|s| !s.default_open), "the Space root starts closed");
        assert!(!default_open(DetailKind::Item, "directives"), "a plain item has no such section");
        assert!(!default_open(DetailKind::Item, "instructions"));
        assert!(default_open(DetailKind::Item, "chats"), "a plain item keeps its defaults");
        assert!(!default_open(DetailKind::Item, "artifacts"), "Context reads closed with its summary");
        assert!(layout_default_open(DetailKind::Item, "models", true));
        assert!(!layout_default_open(DetailKind::Item, "models", false), "Compact reads the roles table closed");
        assert!(layout_default_open(DetailKind::Item, "chats", false));
        assert!(!default_open(DetailKind::Item, "no-such-section"));
    }

    #[test]
    fn the_space_root_registry_is_in_group_order() {
        use SectionGroup::{SpaceAttention, SpaceAutomation, SpaceInstructions, SpaceIntegrations, SpaceModels, SpaceRoles};
        let order: Vec<SectionGroup> = registry(DetailKind::SpaceRoot).iter().map(|s| s.group).collect();
        let mut seen: Vec<SectionGroup> = Vec::new();
        for group in &order {
            if seen.last() != Some(group) {
                assert!(!seen.contains(group), "{group:?} is split in two");
                seen.push(*group);
            }
        }
        assert_eq!(seen, [SpaceAttention, SpaceInstructions, SpaceAutomation, SpaceModels, SpaceIntegrations, SpaceRoles]);
    }

    #[test]
    fn a_stored_choice_beats_the_new_default() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(DETAILS_SECTIONS_FILE), r#"["open:space-root:instructions","closed:project:chats"]"#).unwrap();
        let store = loaded(dir.path());
        assert!(store.is_open(DetailKind::SpaceRoot, "instructions", false));
        assert!(!store.is_open(DetailKind::Project, "chats", false));
        assert!(!store.is_open(DetailKind::SpaceRoot, "models", false), "no entry takes the new default");
    }

    #[test]
    fn space_root_and_project_choices_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = loaded(dir.path());
        store.set(DetailKind::SpaceRoot, "instructions", true, Some(dir.path()));
        assert!(store.is_open(DetailKind::SpaceRoot, "instructions", false));
        assert!(!store.is_open(DetailKind::Project, "instructions", false));
        let on_disk = overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE);
        assert_eq!(read_choice(&on_disk, DetailKind::Project, "instructions"), None);
    }

    #[test]
    fn a_new_registry_id_takes_its_default_and_unknown_ids_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(DETAILS_SECTIONS_FILE), r#"["open:project:future-section"]"#).unwrap();
        let mut store = loaded(dir.path());
        assert!(!default_open(DetailKind::Project, "future-section"));
        assert!(store.is_open(DetailKind::Project, "chats", false), "an id with no entry takes default_open");
        store.set(DetailKind::Project, "queue", false, Some(dir.path()));
        let kept = overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE);
        assert!(kept.contains("open:project:future-section"));
    }

    #[test]
    fn collapse_all_clears_revealed_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = loaded(dir.path());
        store.reveal(DetailKind::SpaceRoot, "proposals");
        assert!(store.is_open(DetailKind::SpaceRoot, "proposals", false));
        store.set_all(DetailKind::SpaceRoot, false, Some(dir.path()));
        assert!(!store.is_open(DetailKind::SpaceRoot, "proposals", false));
        let on_disk = overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE);
        assert_eq!(read_choice(&on_disk, DetailKind::SpaceRoot, "proposals"), Some(false), "an explicit closed entry");
        store.reveal(DetailKind::SpaceRoot, "proposals");
        assert!(store.is_open(DetailKind::SpaceRoot, "proposals", false), "a later reveal opens it again");
    }

    #[test]
    fn a_forced_open_for_a_request_never_writes_the_preference() {
        let dir = tempfile::tempdir().unwrap();
        let store = loaded(dir.path());
        assert!(store.is_open(DetailKind::Project, "required-actions", true));
        assert_eq!(store.choice(DetailKind::Project, "required-actions"), None);
        assert!(!store.is_open(DetailKind::Project, "required-actions", false), "back to closed when unforced");
        assert!(overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE).is_empty());
    }

    #[test]
    fn a_toggle_persists_per_kind_and_applies_to_every_item_of_that_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = loaded(dir.path());
        assert!(store.is_open(DetailKind::Project, "chats", false));
        store.set(DetailKind::Project, "chats", false, Some(dir.path()));
        assert!(!store.is_open(DetailKind::Project, "chats", false));
        assert!(store.is_open(DetailKind::Item, "chats", false), "another kind is unaffected");
    }

    #[test]
    fn open_state_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        loaded(dir.path()).set(DetailKind::Item, "description", true, Some(dir.path()));
        let fresh = loaded(dir.path());
        assert_eq!(fresh.choice(DetailKind::Item, "description"), Some(true));
        assert!(fresh.is_open(DetailKind::Item, "description", false));
    }

    #[test]
    fn a_forced_open_for_a_draft_never_writes_the_preference() {
        let dir = tempfile::tempdir().unwrap();
        let store = loaded(dir.path());
        assert!(store.is_open(DetailKind::Item, "description", true));
        assert_eq!(store.choice(DetailKind::Item, "description"), None);
        assert!(overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE).is_empty());
    }

    #[test]
    fn a_toggle_removes_the_opposite_entry_and_open_wins_a_conflict() {
        let mut set = BTreeSet::new();
        apply_choice(&mut set, DetailKind::Item, "queue", false);
        apply_choice(&mut set, DetailKind::Item, "queue", true);
        assert_eq!(set.len(), 1);
        assert_eq!(read_choice(&set, DetailKind::Item, "queue"), Some(true));
        set.insert(entry(false, DetailKind::Item, "queue"));
        assert_eq!(read_choice(&set, DetailKind::Item, "queue"), Some(true), "open wins a conflict");
    }

    #[test]
    fn unknown_and_retired_ids_and_prefixes_are_ignored_and_kept_until_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(DETAILS_SECTIONS_FILE);
        std::fs::write(&file, r#"["open:item:retired-section","future:item:x","open:project:chats"]"#).unwrap();
        let mut store = loaded(dir.path());
        assert!(!default_open(DetailKind::Item, "retired-section"));
        assert_eq!(store.choice(DetailKind::Project, "chats"), Some(true));
        store.set(DetailKind::Item, "queue", false, Some(dir.path()));
        let kept = overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE);
        assert!(kept.contains("open:item:retired-section") && kept.contains("future:item:x"));

        let mut big: BTreeSet<String> = (0..600).map(|n| format!("open:item:gone-{n:04}")).collect();
        apply_choice(&mut big, DetailKind::Item, "chats", true);
        cap_entries(&mut big);
        assert_eq!(big.len(), MAX_ENTRIES);
        assert!(big.contains("open:item:chats"), "a registry entry outlives unknown ones");
    }

    #[test]
    fn a_missing_or_corrupt_file_reads_as_defaults_and_a_failed_save_keeps_session_state() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(DETAILS_SECTIONS_FILE), b"[nope").unwrap();
        let mut store = loaded(dir.path());
        assert!(store.is_open(DetailKind::Item, "chats", false));
        // A data dir that cannot be written: a file stands where the dir should be.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        store.set(DetailKind::Item, "chats", false, Some(&blocker));
        assert!(!store.is_open(DetailKind::Item, "chats", false), "the session still honours it");
    }

    #[test]
    fn a_toggle_before_the_data_dir_exists_wins_over_the_file_and_is_flushed_when_it_appears() {
        let dir = tempfile::tempdir().unwrap();
        loaded(dir.path()).set(DetailKind::Item, "queue", true, Some(dir.path()));
        let mut store = SectionStore::default();
        store.ensure_loaded(None);
        store.set(DetailKind::Item, "queue", false, None);
        assert!(!store.is_open(DetailKind::Item, "queue", false));
        store.ensure_loaded(Some(dir.path()));
        assert!(!store.is_open(DetailKind::Item, "queue", false), "the early toggle wins");
        let on_disk = overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE);
        assert_eq!(read_choice(&on_disk, DetailKind::Item, "queue"), Some(false), "and was flushed");
    }

    #[test]
    fn a_reveal_made_before_the_load_survives_it() {
        let dir = tempfile::tempdir().unwrap();
        loaded(dir.path()).set(DetailKind::Item, "queue", false, Some(dir.path()));
        let mut store = SectionStore::default();
        store.ensure_loaded(None);
        store.reveal(DetailKind::Item, "queue");
        assert!(store.is_open(DetailKind::Item, "queue", false));
        store.ensure_loaded(Some(dir.path()));
        assert!(store.is_open(DetailKind::Item, "queue", false), "the load did not drop the reveal");
        let on_disk = overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE);
        assert_eq!(read_choice(&on_disk, DetailKind::Item, "queue"), Some(false), "and the reveal was never written");

        // A user toggle ends a reveal.
        store.set(DetailKind::Item, "queue", false, Some(dir.path()));
        assert!(!store.is_open(DetailKind::Item, "queue", false));
    }

    #[test]
    fn two_stores_toggling_different_sections_both_persist() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = loaded(dir.path());
        let mut b = loaded(dir.path());
        a.set(DetailKind::Item, "chats", false, Some(dir.path()));
        b.set(DetailKind::Item, "items", false, Some(dir.path()));
        let on_disk = overview_positions::load_string_set(dir.path(), DETAILS_SECTIONS_FILE);
        assert_eq!(read_choice(&on_disk, DetailKind::Item, "chats"), Some(false));
        assert_eq!(read_choice(&on_disk, DetailKind::Item, "items"), Some(false));
    }

    #[test]
    fn expand_all_and_collapse_all_set_every_section_of_the_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = loaded(dir.path());
        store.set_all(DetailKind::Project, false, Some(dir.path()));
        for spec in registry(DetailKind::Project) {
            assert_eq!(store.choice(DetailKind::Project, spec.id), Some(false), "{}", spec.id);
        }
        store.set_all(DetailKind::Project, true, Some(dir.path()));
        let fresh = loaded(dir.path());
        for spec in registry(DetailKind::Project) {
            assert!(fresh.is_open(DetailKind::Project, spec.id, false), "{}", spec.id);
        }
        assert_eq!(fresh.choice(DetailKind::Item, "chats"), None, "another kind is untouched");
    }

    #[test]
    fn prune_prefix_drops_stale_entries_under_the_prefix_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = loaded(dir.path());
        for id in ["tab/a/x/attention/1", "tab/a/x/attention/2", "tab/a/x", "tab/b/x/attention/1"] {
            store.set(DetailKind::Item, id, false, Some(dir.path()));
        }
        store.prune_prefix(DetailKind::Item, "tab/a/x/attention/", "tab/a/x/attention/2", Some(dir.path()));
        let fresh = loaded(dir.path());
        for s in [&store, &fresh] {
            assert_eq!(s.choice(DetailKind::Item, "tab/a/x/attention/1"), None, "a past episode is gone");
            assert_eq!(s.choice(DetailKind::Item, "tab/a/x/attention/2"), Some(false), "the kept one stays");
            assert_eq!(s.choice(DetailKind::Item, "tab/a/x"), Some(false), "the calm key is not under the prefix");
            assert_eq!(s.choice(DetailKind::Item, "tab/b/x/attention/1"), Some(false), "another item is untouched");
        }
    }
}
