//! The post-turn `docRequirements` gate: `cargo doc --no-deps` when a public
//! API changed, and a check that `file:` and `mast-artifact:` links resolve.
//!
//! Nothing here runs a process. The caller passes a [`DocToolRunner`] and the
//! file and artifact lookups, so a test needs neither cargo nor a repository,
//! and a runner that did not run can never read as a pass.

use std::collections::BTreeSet;
use std::path::Path;

/// What `cargo doc --no-deps` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocRun {
    Passed,
    Failed(String),
    /// Cancelled, timed out or unavailable. Never a pass.
    NotRun(String),
}

/// Runs `cargo doc --no-deps`.
pub trait DocToolRunner {
    fn cargo_doc_no_deps(&self) -> DocRun;
}

/// What the gate concluded about `cargo doc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CargoDocStatus {
    /// No public API changed.
    NotRequired,
    Passed,
    Failed(String),
    NotRun(String),
}

/// What an artifact id resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactState {
    Live,
    Archived,
    Missing,
}

/// One file of a turn's change, before and after.
#[derive(Debug, Clone, Default)]
pub struct FileChange {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateFinding {
    BrokenFileLink { doc: String, target: String, why: String },
    BrokenArtifactLink { doc: String, id: String, why: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateReport {
    pub cargo_doc: CargoDocStatus,
    pub findings: Vec<GateFinding>,
}

impl GateReport {
    /// Whether the gate lets the turn through. A `cargo doc` that did not run
    /// does not.
    pub fn clear(&self) -> bool {
        self.findings.is_empty()
            && matches!(self.cargo_doc, CargoDocStatus::NotRequired | CargoDocStatus::Passed)
    }
}

/// The public items of Rust source: trimmed lines that open a `pub` item or
/// re-export. `pub(crate)`, `pub(super)` and everything from the first
/// `#[cfg(test)]` line to the end are left out.
pub fn public_items(source: &str) -> BTreeSet<String> {
    let mut items = BTreeSet::new();
    for line in source.lines() {
        let line = line.trim();
        if line.starts_with("#[cfg(test)]") {
            break;
        }
        if line.starts_with("pub ") && !line.starts_with("pub(") {
            items.insert(line.to_owned());
        }
    }
    items
}

/// Whether a change touches a public API of a library source file.
pub fn changes_public_api(change: &FileChange) -> bool {
    let path = change.path.as_str();
    let in_src = path.starts_with("crates/") && path.contains("/src/") && path.ends_with(".rs");
    let test_file = path.contains("/tests/")
        || path.ends_with("tests.rs")
        || path.ends_with("_tests.rs");
    if !in_src || test_file {
        return false;
    }
    let before = change.before.as_deref().map(public_items).unwrap_or_default();
    let after = change.after.as_deref().map(public_items).unwrap_or_default();
    before != after
}

/// The `file:` and `mast-artifact:` link targets in Markdown text, in order.
/// A target ends at whitespace, a quote, a backtick, a bracket or a trailing
/// `.`, `,`, `;`.
pub fn link_targets(text: &str) -> Vec<LinkTarget> {
    let mut out = Vec::new();
    for token in text.split(|c: char| c.is_whitespace() || "()<>[]\"'`".contains(c)) {
        let token = token.trim_end_matches(['.', ',', ';']);
        if let Some(rest) = token.strip_prefix("mast-artifact:") {
            if !rest.is_empty() {
                out.push(LinkTarget::Artifact(rest.to_owned()));
            }
        } else if let Some(rest) = token.strip_prefix("file:") {
            let (path, line) = match rest.rsplit_once(':') {
                Some((path, line)) if line.chars().all(|c| c.is_ascii_digit()) && !line.is_empty() => {
                    (path, line.parse().ok())
                }
                _ => (rest, None),
            };
            if !path.is_empty() {
                out.push(LinkTarget::File { path: path.to_owned(), line });
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    File { path: String, line: Option<usize> },
    Artifact(String),
}

/// Run the gate. `docs` is each changed or required document's path and text;
/// `root` resolves `file:` links (a link may not leave it); `artifact_state`
/// answers for `mast-artifact:` ids.
pub fn run_doc_gate(
    root: &Path,
    changes: &[FileChange],
    docs: &[(String, String)],
    artifact_state: &dyn Fn(&str) -> ArtifactState,
    runner: &dyn DocToolRunner,
) -> GateReport {
    let cargo_doc = if changes.iter().any(changes_public_api) {
        match runner.cargo_doc_no_deps() {
            DocRun::Passed => CargoDocStatus::Passed,
            DocRun::Failed(why) => CargoDocStatus::Failed(why),
            DocRun::NotRun(why) => CargoDocStatus::NotRun(why),
        }
    } else {
        CargoDocStatus::NotRequired
    };
    let mut findings = Vec::new();
    for (doc, text) in docs {
        for target in link_targets(text) {
            match target {
                LinkTarget::Artifact(id) => match artifact_state(&id) {
                    ArtifactState::Live => {}
                    ArtifactState::Archived => findings.push(GateFinding::BrokenArtifactLink {
                        doc: doc.clone(),
                        id,
                        why: "the artifact is archived".to_owned(),
                    }),
                    ArtifactState::Missing => findings.push(GateFinding::BrokenArtifactLink {
                        doc: doc.clone(),
                        id,
                        why: "no such artifact".to_owned(),
                    }),
                },
                LinkTarget::File { path, line } => {
                    if let Some(why) = file_problem(root, &path, line) {
                        findings.push(GateFinding::BrokenFileLink {
                            doc: doc.clone(),
                            target: path,
                            why,
                        });
                    }
                }
            }
        }
    }
    GateReport { cargo_doc, findings }
}

fn file_problem(root: &Path, path: &str, line: Option<usize>) -> Option<String> {
    let relative = Path::new(path);
    if relative.is_absolute() || relative.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Some("the path leaves the repository".to_owned());
    }
    let full = root.join(relative);
    let mut walked = root.to_path_buf();
    let count = relative.components().count();
    for (index, part) in relative.components().enumerate() {
        walked.push(part);
        let Ok(meta) = std::fs::symlink_metadata(&walked) else {
            return Some("no such file".to_owned());
        };
        let last = index + 1 == count;
        if meta.file_type().is_symlink() || (last && !meta.is_file()) || (!last && !meta.is_dir()) {
            return Some("not a regular file in the repository".to_owned());
        }
    }
    let line = line?;
    let lines = std::fs::read_to_string(&full).map(|text| text.lines().count()).unwrap_or(0);
    (line == 0 || line > lines).then(|| format!("line {line} is past the end ({lines} lines)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Runner(DocRun, Cell<u32>);
    impl DocToolRunner for Runner {
        fn cargo_doc_no_deps(&self) -> DocRun {
            self.1.set(self.1.get() + 1);
            self.0.clone()
        }
    }

    fn change(path: &str, before: &str, after: &str) -> FileChange {
        FileChange { path: path.into(), before: Some(before.into()), after: Some(after.into()) }
    }

    fn gate(changes: &[FileChange], runner: &Runner) -> GateReport {
        run_doc_gate(Path::new("/nonexistent"), changes, &[], &|_| ArtifactState::Live, runner)
    }

    #[test]
    fn only_a_public_api_change_needs_cargo_doc() {
        let src = "crates/engine/src/a.rs";
        let runner = Runner(DocRun::Passed, Cell::new(0));
        assert!(changes_public_api(&change(src, "pub fn a() {}", "pub fn b() {}")));
        assert!(changes_public_api(&change(src, "pub use x::A;", "pub use x::B;")));
        for quiet in [
            change(src, "pub(crate) fn a() {}", "pub(crate) fn b() {}"),
            change(src, "pub fn a() {}\n#[cfg(test)]\nmod t { pub fn x() {} }", "pub fn a() {}\n#[cfg(test)]\nmod t { pub fn y() {} }"),
            change(src, "/// old\npub fn a() {}", "/// new words\npub fn a() {}"),
            change("crates/engine/tests/a.rs", "pub fn a() {}", "pub fn b() {}"),
            change("docs/a.md", "pub fn a", "pub fn b"),
        ] {
            assert!(!changes_public_api(&quiet), "{}", quiet.path);
        }
        assert_eq!(gate(&[change(src, "fn a() {}", "fn b() {}")], &runner).cargo_doc, CargoDocStatus::NotRequired);
        assert_eq!(runner.1.get(), 0);
        let report = gate(&[change(src, "pub fn a() {}", "pub fn b() {}")], &runner);
        assert_eq!((report.cargo_doc.clone(), runner.1.get(), report.clear()), (CargoDocStatus::Passed, 1, true));
    }

    #[test]
    fn a_runner_that_did_not_run_is_never_a_pass() {
        let runner = Runner(DocRun::NotRun("timed out".into()), Cell::new(0));
        let report = gate(&[change("crates/a/src/lib.rs", "", "pub fn a() {}")], &runner);
        assert_eq!(report.cargo_doc, CargoDocStatus::NotRun("timed out".into()));
        assert!(!report.clear());
        let failed = Runner(DocRun::Failed("error".into()), Cell::new(0));
        assert!(!gate(&[change("crates/a/src/lib.rs", "", "pub fn a() {}")], &failed).clear());
    }

    #[test]
    fn the_same_tree_gives_the_same_report() {
        let runner = Runner(DocRun::Passed, Cell::new(0));
        let changes = [change("crates/a/src/lib.rs", "", "pub fn a() {}")];
        assert_eq!(gate(&changes, &runner), gate(&changes, &runner));
    }

    #[test]
    fn links_are_found_with_line_suffixes_and_punctuation() {
        assert_eq!(
            link_targets("see file:docs/a.md:12, and (mast-artifact:abc123). `file:x/y.rs` plain file:z"),
            vec![
                LinkTarget::File { path: "docs/a.md".into(), line: Some(12) },
                LinkTarget::Artifact("abc123".into()),
                LinkTarget::File { path: "x/y.rs".into(), line: None },
                LinkTarget::File { path: "z".into(), line: None },
            ]
        );
    }

    #[test]
    fn a_link_through_a_symlinked_directory_is_broken() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(dir.path().join("outside")).unwrap();
        std::fs::write(dir.path().join("outside/secret.md"), "x\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), root.join("docs/escape")).unwrap();
        let runner = Runner(DocRun::Passed, Cell::new(0));
        let docs = [("docs/b.md".to_owned(), "file:docs/escape/secret.md:1".to_owned())];
        let report = run_doc_gate(&root, &[], &docs, &|_| ArtifactState::Live, &runner);
        assert_eq!(report.findings.len(), 1);
    }

    #[test]
    fn broken_links_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/a.md"), "one\ntwo\n").unwrap();
        let runner = Runner(DocRun::Passed, Cell::new(0));
        let text = "file:docs/a.md file:docs/a.md:2 file:docs/a.md:3 file:docs/gone.md file:../x \
                    mast-artifact:live mast-artifact:old mast-artifact:none";
        let state = |id: &str| match id {
            "live" => ArtifactState::Live,
            "old" => ArtifactState::Archived,
            _ => ArtifactState::Missing,
        };
        let report = run_doc_gate(dir.path(), &[], &[("docs/b.md".into(), text.into())], &state, &runner);
        let broken: Vec<String> = report
            .findings
            .iter()
            .map(|finding| match finding {
                GateFinding::BrokenFileLink { target, .. } => format!("file {target}"),
                GateFinding::BrokenArtifactLink { id, .. } => format!("artifact {id}"),
            })
            .collect();
        assert_eq!(
            broken,
            ["file docs/a.md", "file docs/gone.md", "file ../x", "artifact old", "artifact none"]
        );
        assert!(!report.clear());
    }
}
