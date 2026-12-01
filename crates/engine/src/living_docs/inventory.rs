//! Which repository documents the living-docs ledger may track.
//!
//! The list is an allowlist, not a row source: rows still come from
//! [`super::rules::seed_rows`], and [`seeded_rules`] filters the rules through
//! the inventory before that call. `.mast/artifacts` is listed for callers
//! that read artifacts, but it yields no `repo:` rows.

use std::path::{Component, Path};

use super::SeedRule;

/// Documents at the repository root that are inventoried.
pub const ROOT_DOCS: [&str; 4] = ["ARCHITECTURE.md", "CONTEXT.md", "README.md", "CHANGELOG.md"];

/// Prefix of the artifact tree. Listed, never turned into `repo:` rows.
pub const ARTIFACT_TREE: &str = ".mast/artifacts";

/// Whether a repository-relative path may be a tracked repo document:
/// a root document or `docs/**/*.md`. A path with `..`, an absolute path, a
/// `.zeron` component or a backslash is never allowed.
pub fn is_inventoried_repo_doc(path: &str) -> bool {
    let relative = Path::new(path);
    if path.is_empty() || path.contains('\\') || relative.is_absolute() {
        return false;
    }
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name == ".zeron" {
                    return false;
                }
                parts.push(name.into_owned());
            }
            _ => return false,
        }
    }
    match parts.as_slice() {
        [single] => ROOT_DOCS.contains(&single.as_str()),
        [first, .., last] => first == "docs" && last.ends_with(".md"),
        [] => false,
    }
}

/// The documents under `root` that are inventoried, sorted: root documents
/// that exist, every `docs/**/*.md`, and the files of `.mast/artifacts`. A
/// symlink is never followed or listed, so nothing outside `root` appears.
pub fn repo_doc_inventory(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for name in ROOT_DOCS {
        if is_plain_file(&root.join(name)) {
            found.push(name.to_owned());
        }
    }
    walk(root, "docs", &mut found, |path| is_inventoried_repo_doc(path));
    walk(root, ARTIFACT_TREE, &mut found, |_| true);
    found.sort();
    found.dedup();
    found
}

fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

fn walk(root: &Path, relative: &str, found: &mut Vec<String>, keep: impl Fn(&str) -> bool + Copy) {
    let Ok(entries) = std::fs::read_dir(root.join(relative)) else {
        return;
    };
    let mut names: Vec<_> = entries.flatten().collect();
    names.sort_by_key(|entry| entry.file_name());
    for entry in names {
        let Ok(kind) = entry.file_type() else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".zeron" || kind.is_symlink() {
            continue;
        }
        let child = format!("{relative}/{name}");
        if kind.is_dir() {
            walk(root, &child, found, keep);
        } else if kind.is_file() && keep(&child) {
            found.push(child);
        }
    }
}

/// The seed rules whose document is inventoried. Pass the result to
/// [`super::seed_rows`] so one row source feeds the ledger.
pub fn seeded_rules(rules: &[SeedRule], inventory: &[String]) -> Vec<SeedRule> {
    rules
        .iter()
        .filter(|rule| {
            is_inventoried_repo_doc(rule.doc_path)
                && inventory.iter().any(|path| path == rule.doc_path)
        })
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::living_docs::default_seed_rules;

    fn touch(root: &Path, path: &str) {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, "x").unwrap();
    }

    #[test]
    fn only_root_docs_and_docs_markdown_are_repo_docs() {
        for ok in ["README.md", "ARCHITECTURE.md", "docs/mcp.md", "docs/guide/a/b.md"] {
            assert!(is_inventoried_repo_doc(ok), "{ok}");
        }
        for bad in [
            "",
            "NOTES.md",
            "docs/image.png",
            ".zeron/docs/a.md",
            "docs/.zeron/a.md",
            "docs/../secret.md",
            "../README.md",
            "/etc/README.md",
            "docs\\a.md",
            "src/README.md",
        ] {
            assert!(!is_inventoried_repo_doc(bad), "{bad}");
        }
    }

    #[test]
    fn the_inventory_lists_docs_and_artifacts_and_skips_zeron_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        for path in [
            "README.md",
            "docs/mcp.md",
            "docs/guide/a.md",
            "docs/pic.png",
            ".zeron/docs/old.md",
            "docs/.zeron/old.md",
            ".mast/artifacts/p/plan.md",
            "other/NOTES.md",
        ] {
            touch(&root, path);
        }
        std::fs::create_dir_all(dir.path().join("outside")).unwrap();
        std::fs::write(dir.path().join("outside/leak.md"), "x").unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), root.join("docs/escape")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside/leak.md"), root.join("docs/leak.md")).unwrap();

        let listed = repo_doc_inventory(&root);
        assert_eq!(
            listed,
            [".mast/artifacts/p/plan.md", "README.md", "docs/guide/a.md", "docs/mcp.md"].map(str::to_owned)
        );
    }

    #[test]
    fn only_inventoried_rules_seed_rows() {
        let inventory = vec!["docs/mcp.md".to_owned(), ".mast/artifacts/p/plan.md".to_owned()];
        let rules = seeded_rules(default_seed_rules(), &inventory);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].doc_path, "docs/mcp.md");
        assert!(seeded_rules(default_seed_rules(), &[]).is_empty());
    }
}
