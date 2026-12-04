//! Validate a review against the locally available pull request diff.
use std::path::Path;

use mast_proto::{REVIEW_REANCHOR_LINES as REANCHOR_LINES, ReviewAnchor, ReviewSide, ReviewSidecar};

#[derive(Debug)]
struct Hunk {
    old_start: u32,
    old_end: u32,
    new_start: u32,
    new_end: u32,
    hash: String,
}

fn git(repository: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = mast_harness::git_command()
        .current_dir(repository)
        .args(args)
        .output()
        .map_err(|error| format!("could not run git {args:?} in {}: {error}", repository.display()))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} in {} failed: {}",
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn commit(repository: &Path, sha: &str) -> Result<String, String> {
    if !(sha.len() == 40 || sha.len() == 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid full commit SHA: {sha}"));
    }
    let value = git(
        repository,
        &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
    )?;
    Ok(String::from_utf8_lossy(&value).trim().to_owned())
}

fn range(value: &str) -> Option<(u32, u32)> {
    let (start, count) = match value.split_once(',') {
        Some((start, count)) => (start.parse::<u32>().ok()?, count.parse::<u32>().ok()?),
        None => (value.parse::<u32>().ok()?, 1),
    };
    Some((
        start,
        if count == 0 {
            start.saturating_sub(1)
        } else {
            start.checked_add(count - 1)?
        },
    ))
}

fn parse_hunks(path: &str, patch: &str) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    let mut current: Option<(Hunk, String)> = None;
    for line in patch.split_inclusive('\n') {
        if let Some(header) = line.strip_prefix("@@ -") {
            if let Some((mut hunk, lines)) = current.take() {
                hunk.hash = hunk_identity(path, &lines);
                hunks.push(hunk);
            }
            let mut fields = header.split_whitespace();
            let parsed = fields.next().and_then(range).zip(
                fields
                    .next()
                    .and_then(|s| s.strip_prefix('+'))
                    .and_then(range),
            );
            if let Some(((old_start, old_end), (new_start, new_end))) = parsed {
                current = Some((
                    Hunk {
                        old_start,
                        old_end,
                        new_start,
                        new_end,
                        hash: String::new(),
                    },
                    String::new(),
                ));
            }
        } else if let Some((_, lines)) = current.as_mut()
            && line.starts_with([' ', '+', '-', '\\'])
        {
            lines.push_str(line);
        }
    }
    if let Some((mut hunk, lines)) = current {
        hunk.hash = hunk_identity(path, &lines);
        hunks.push(hunk);
    }
    hunks
}

fn hunk_identity(path: &str, patch: &str) -> String {
    mast_proto::review_hunk_identity(
        path,
        patch.lines().filter_map(|line| {
            let tag = *line.as_bytes().first()?;
            matches!(tag, b'+' | b'-').then(|| (tag, &line[1..]))
        }),
    )
}

fn matching_hunk(hunks: &[Hunk], side: ReviewSide, start: u32, end: u32) -> Option<&Hunk> {
    if start == 0 || end < start {
        return None;
    }
    hunks.iter().find(|hunk| {
        let (first, last) = side_range(hunk, side);
        first <= start && end <= last
    })
}

fn side_range(hunk: &Hunk, side: ReviewSide) -> (u32, u32) {
    match side {
        ReviewSide::Left => (hunk.old_start, hunk.old_end),
        ReviewSide::Right => (hunk.new_start, hunk.new_end),
    }
}

fn side_name(side: ReviewSide) -> &'static str {
    match side {
        ReviewSide::Left => "left",
        ReviewSide::Right => "right",
    }
}

/// The hunk nearest to `start..=end` on `side`, with its distance in lines
/// (0 when they overlap). Hunks with no lines on that side are skipped: a
/// deleted file's `+0,0` (or an added file's `-0,0`) range starts at line 0.
fn nearest_hunk(hunks: &[Hunk], side: ReviewSide, start: u32, end: u32) -> Option<(&Hunk, u32)> {
    hunks
        .iter()
        .filter_map(|hunk| {
            let (first, last) = side_range(hunk, side);
            if first == 0 || last < first {
                return None;
            }
            // Lines before the hunk, or after it; 0 when they overlap.
            let distance = first.saturating_sub(end).max(start.saturating_sub(last));
            Some((hunk, distance))
        })
        .min_by_key(|(_, distance)| *distance)
}

type DiffEntries = [(String, Vec<Hunk>)];

fn valid_hunks_text(entries: &DiffEntries) -> String {
    let mut text = String::from("Valid hunks per file:");
    for (file, hunks) in entries {
        text.push_str(&format!("\n{file}:"));
        for hunk in hunks {
            text.push_str(&format!(
                " left {}-{}, right {}-{};",
                hunk.old_start, hunk.old_end, hunk.new_start, hunk.new_end
            ));
        }
        if hunks.is_empty() {
            text.push_str(" (no text hunks)");
        }
    }
    text
}

/// What happened to one highlight or suggested-comment anchor.
enum Placement {
    /// Inside a hunk already; only its hash was stamped.
    Kept,
    /// Moved onto the nearest hunk; the text says from where to where.
    Moved(String),
    /// Too far from any hunk of its file and side; the text says why.
    Dropped(String),
}

/// Place an anchor on a hunk of its file and side: keep it when a hunk
/// contains it, clamp or move it onto the nearest hunk when it overlaps one
/// or lies within [`REANCHOR_LINES`] of one, and otherwise drop it.
fn place_anchor(entries: &DiffEntries, anchor: &mut ReviewAnchor) -> Placement {
    let (side_value, side) = (anchor.side, side_name(anchor.side));
    let file = anchor.file.clone();
    let original = format!(
        "{}:{}-{} ({side})",
        anchor.file, anchor.start_line, anchor.end_line
    );
    let Some((_, hunks)) = entries.iter().find(|(name, _)| name == &anchor.file) else {
        return Placement::Dropped(format!(
            "dropped anchor {original}: the file is not in the diff. {}",
            valid_hunks_text(entries)
        ));
    };
    let valid = || {
        let ranges: Vec<String> = hunks
            .iter()
            .map(|hunk| side_range(hunk, side_value))
            .filter(|(first, last)| *first > 0 && first <= last)
            .map(|(first, last)| format!("{first}-{last}"))
            .collect();
        let ranges = if ranges.is_empty() {
            "none".to_owned()
        } else {
            ranges.join(", ")
        };
        format!("Valid {side} hunks in {file}: {ranges}")
    };
    // A reversed or zero-based range is read as the lines it names.
    let start = anchor.start_line.min(anchor.end_line).max(1);
    let end = anchor.start_line.max(anchor.end_line).max(start);
    let Some((hunk, distance)) = nearest_hunk(hunks, anchor.side, start, end) else {
        return Placement::Dropped(format!(
            "dropped anchor {original}: the file has no {side}-side lines in the diff. {}",
            valid()
        ));
    };
    if distance > REANCHOR_LINES {
        return Placement::Dropped(format!(
            "dropped anchor {original}: it is {distance} lines from the nearest hunk. {}",
            valid()
        ));
    }
    let (first, last) = side_range(hunk, anchor.side);
    let (new_start, new_end) = if distance == 0 {
        (start.max(first), end.min(last))
    } else if end < first {
        (first, first)
    } else {
        (last, last)
    };
    let moved = (new_start, new_end) != (anchor.start_line, anchor.end_line);
    anchor.start_line = new_start;
    anchor.end_line = new_end;
    anchor.hunk_hash = Some(hunk.hash.clone());
    if moved {
        Placement::Moved(format!(
            "re-anchored {original} to {new_start}-{new_end}: it was outside the diff hunks. {}",
            valid()
        ))
    } else {
        Placement::Kept
    }
}

/// Place every anchor of `items`, dropping the ones [`place_anchor`] drops,
/// and add a warning for each one moved or dropped.
fn place_anchors<T>(
    entries: &DiffEntries,
    items: &mut Vec<T>,
    field: &str,
    anchor: impl Fn(&mut T) -> &mut ReviewAnchor,
    warnings: &mut Vec<String>,
) {
    let mut index = 0;
    items.retain_mut(|item| {
        let position = index;
        index += 1;
        match place_anchor(entries, anchor(item)) {
            Placement::Kept => true,
            Placement::Moved(text) => {
                warnings.push(format!("review.{field}[{position}]: {text}"));
                true
            }
            Placement::Dropped(text) => {
                warnings.push(format!(
                    "review.{field}[{position}]: {text}. It was left out of the published review; republish with a corrected anchor to restore it."
                ));
                false
            }
        }
    });
}

/// Verify the review's commit identity and step ranges, and stamp hashes
/// derived from the diff, never trusting hashes supplied by the publishing
/// agent.
///
/// Structural problems refuse the review: the schema, the commits, a step
/// hunk outside the diff, and duplicate suggestion ids. A step may list no
/// hunks (binary and mode-only files have none). Highlight and suggested-comment anchors never refuse it: one outside
/// the diff is moved onto the nearest hunk of its file and side when it
/// overlaps one or lies within [`REANCHOR_LINES`] lines of one, and dropped
/// otherwise. The returned warnings name every moved or dropped anchor with
/// the valid hunks of its file. Steps never depend on highlights: a step
/// whose highlights were all dropped is published without them.
pub fn validate_review(
    repository: &Path,
    review: &mut ReviewSidecar,
    expected_head: &str,
) -> Result<Vec<String>, String> {
    if review.schema != "mast.review/v1" {
        return Err("schema must be mast.review/v1".into());
    }
    let expected = commit(repository, expected_head)?;
    let head = commit(repository, &review.pr.head_sha)?;
    if head != expected {
        return Err(format!(
            "review head {} does not match requested head {expected}",
            review.pr.head_sha
        ));
    }
    let base = commit(repository, &review.pr.base_sha)?;
    let diff = format!("{base}...{head}");
    let files = git(
        repository,
        &[
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--name-only",
            "-z",
            &diff,
            "--",
        ],
    )?;
    let mut entries = Vec::new();
    for file in files
        .split(|byte| *byte == 0)
        .filter(|file| !file.is_empty())
    {
        let file = std::str::from_utf8(file)
            .map_err(|_| "diff contains a non-UTF-8 path")?
            .to_owned();
        let pathspec = format!(":(literal){file}");
        let patch = git(
            repository,
            &[
                "diff",
                "--no-ext-diff",
                "--no-color",
                "--no-renames",
                "--unified=3",
                &diff,
                "--",
                &pathspec,
            ],
        )?;
        let hunks = parse_hunks(&file, &String::from_utf8_lossy(&patch));
        entries.push((file, hunks));
    }
    // A step may list no hunks: binary and mode-only files have no text hunks.
    for step in &mut review.steps {
        for hunk in &mut step.hunks {
            let found = entries
                .iter()
                .find(|(file, _)| file == &step.file)
                .and_then(|(_, hunks)| {
                    matching_hunk(hunks, ReviewSide::Right, hunk.new_start, hunk.new_end)
                });
            let found = found.ok_or_else(|| {
                format!(
                    "Invalid step hunk {}:{}-{}. {}",
                    step.file,
                    hunk.new_start,
                    hunk.new_end,
                    valid_hunks_text(&entries)
                )
            })?;
            hunk.hunk_hash = Some(found.hash.clone());
        }
    }
    let mut warnings = Vec::new();
    place_anchors(
        &entries,
        &mut review.highlights,
        "highlights",
        |highlight| &mut highlight.anchor,
        &mut warnings,
    );
    place_anchors(
        &entries,
        &mut review.suggested_comments,
        "suggestedComments",
        |comment| &mut comment.anchor,
        &mut warnings,
    );
    let mut suggestion_ids = std::collections::HashSet::new();
    for comment in &mut review.suggested_comments {
        let stable = comment.stable_id();
        let id = comment.id.get_or_insert(stable);
        if id.trim().is_empty() || !suggestion_ids.insert(id.clone()) {
            return Err("Suggested comment ids must be nonempty and unique".into());
        }
    }
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::{ReviewAnchor, ReviewHighlight, ReviewHighlightKind, ReviewPullRequest};

    fn fixture() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q"]).unwrap();
        git(path, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(path, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(path.join("file.txt"), "one\ntwo\nthree\n").unwrap();
        git(path, &["add", "file.txt"]).unwrap();
        git(path, &["commit", "-qm", "base"]).unwrap();
        let base = String::from_utf8(git(path, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        std::fs::write(path.join("file.txt"), "one\nchanged\nthree\n").unwrap();
        git(path, &["commit", "-qam", "head"]).unwrap();
        let head = String::from_utf8(git(path, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        (dir, base, head)
    }

    fn review(base: &str, head: &str) -> ReviewSidecar {
        ReviewSidecar {
            schema: "mast.review/v1".into(),
            pr: ReviewPullRequest {
                repo: "owner/repo".into(),
                number: 1,
                head_sha: head.into(),
                base_sha: base.into(),
            },
            target: None,
            summary: "Change a line".into(),
            verdict_hint: None,
            steps: vec![],
            highlights: vec![ReviewHighlight {
                kind: ReviewHighlightKind::Risk,
                severity: "low".into(),
                text: "Check".into(),
                anchor: ReviewAnchor {
                    file: "file.txt".into(),
                    side: ReviewSide::Right,
                    start_line: 2,
                    end_line: 2,
                    hunk_hash: None,
                },
            }],
            questions: vec![],
            suggested_comments: vec![],
        }
    }

    fn step(file: &str, start: u32, end: u32) -> mast_proto::ReviewStep {
        mast_proto::ReviewStep {
            id: "s1".into(),
            title: "Change a line".into(),
            file: file.into(),
            hunks: vec![mast_proto::ReviewHunk {
                new_start: start,
                new_end: end,
                hunk_hash: None,
            }],
            what: "Changes line two".into(),
            why: "Test".into(),
            risk: mast_proto::ReviewRisk::Low,
            risk_note: "Small".into(),
            tags: vec![],
            group: None,
        }
    }

    fn at(value: &mut ReviewSidecar, start: u32, end: u32) {
        value.highlights[0].anchor.start_line = start;
        value.highlights[0].anchor.end_line = end;
    }

    #[test]
    fn review_anchor_validation() {
        let (dir, base, head) = fixture();
        let mut good = review(&base, &head);
        assert!(validate_review(dir.path(), &mut good, &head).unwrap().is_empty());
        assert_eq!(
            good.highlights[0].anchor.hunk_hash.as_ref().unwrap().len(),
            64
        );
        assert_eq!(
            good.highlights[0].anchor.hunk_hash.as_deref(),
            Some(
                mast_proto::review_hunk_identity("file.txt", [(b'-', "two"), (b'+', "changed")])
                    .as_str()
            )
        );
        let mut wrong = review(&base, &base);
        assert!(
            validate_review(dir.path(), &mut wrong, &head)
                .unwrap_err()
                .contains("does not match")
        );
    }

    #[test]
    fn anchors_near_a_hunk_are_moved_onto_it_with_a_warning() {
        let (dir, base, head) = fixture();
        // The only hunk is right 1-3. Overlapping ranges are clamped, ranges
        // within REANCHOR_LINES are moved to the nearest edge, and a reversed
        // range is read as the lines it names.
        for ((start, end), (moved_start, moved_end)) in
            [((2, 6), (2, 3)), ((5, 5), (3, 3)), ((6, 4), (3, 3)), ((0, 0), (1, 1))]
        {
            let mut value = review(&base, &head);
            at(&mut value, start, end);
            let warnings = validate_review(dir.path(), &mut value, &head).unwrap();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].starts_with(&format!(
                    "review.highlights[0]: re-anchored file.txt:{start}-{end} (right) to {moved_start}-{moved_end}"
                )),
                "{warnings:?}"
            );
            assert!(warnings[0].contains("Valid right hunks in file.txt: 1-3"), "{warnings:?}");
            let anchor = &value.highlights[0].anchor;
            assert_eq!((anchor.start_line, anchor.end_line), (moved_start, moved_end));
            assert_eq!(anchor.hunk_hash.as_deref().map(str::len), Some(64));
        }
    }

    #[test]
    fn anchors_far_from_any_hunk_are_dropped_with_a_warning() {
        let (dir, base, head) = fixture();
        let mut value = review(&base, &head);
        let kept = value.highlights[0].clone();
        value.highlights.insert(0, kept.clone());
        at(&mut value, 100, 100);
        let mut elsewhere = kept.clone();
        elsewhere.anchor.file = "missing".into();
        value.highlights.push(elsewhere);
        let warnings = validate_review(dir.path(), &mut value, &head).unwrap();
        assert_eq!(value.highlights.len(), 1);
        assert_eq!(value.highlights[0].anchor.start_line, 2);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("review.highlights[0]: dropped anchor file.txt:100-100 (right): it is 97 lines from the nearest hunk."), "{warnings:?}");
        assert!(warnings[0].contains("Valid right hunks in file.txt: 1-3"), "{warnings:?}");
        assert!(warnings[0].contains("republish with a corrected anchor"), "{warnings:?}");
        assert!(warnings[1].starts_with("review.highlights[2]: dropped anchor missing:2-2 (right): the file is not in the diff."), "{warnings:?}");
        assert!(warnings[1].contains("Valid hunks per file:\nfile.txt: left 1-3, right 1-3;"), "{warnings:?}");
    }

    #[test]
    fn a_step_whose_highlights_are_all_dropped_stays_without_them() {
        let (dir, base, head) = fixture();
        let mut value = review(&base, &head);
        value.steps.push(step("file.txt", 1, 3));
        at(&mut value, 50, 60);
        let warnings = validate_review(dir.path(), &mut value, &head).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(value.highlights.is_empty());
        assert_eq!(value.steps.len(), 1);
        assert_eq!(value.steps[0].hunks[0].hunk_hash.as_deref().map(str::len), Some(64));
    }

    #[test]
    fn anchors_on_the_missing_side_of_a_deleted_or_added_file_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q"]).unwrap();
        git(path, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(path, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(path.join("gone.txt"), "one\ntwo\nthree\n").unwrap();
        git(path, &["add", "gone.txt"]).unwrap();
        git(path, &["commit", "-qm", "base"]).unwrap();
        let rev = |path: &Path| String::from_utf8(git(path, &["rev-parse", "HEAD"]).unwrap()).unwrap().trim().to_owned();
        let base = rev(path);
        git(path, &["rm", "-q", "gone.txt"]).unwrap();
        std::fs::write(path.join("new.txt"), "a\nb\n").unwrap();
        git(path, &["add", "new.txt"]).unwrap();
        git(path, &["commit", "-qm", "head"]).unwrap();
        let head = rev(path);
        let mut value = review(&base, &head);
        let template = value.highlights[0].clone();
        value.highlights.clear();
        for (file, side, line) in [
            ("gone.txt", ReviewSide::Right, 1),
            ("gone.txt", ReviewSide::Left, 2),
            ("new.txt", ReviewSide::Left, 1),
            ("new.txt", ReviewSide::Right, 1),
        ] {
            let mut highlight = template.clone();
            highlight.anchor = ReviewAnchor { file: file.into(), side, start_line: line, end_line: line, hunk_hash: None };
            value.highlights.push(highlight);
        }
        let warnings = validate_review(path, &mut value, &head).unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("review.highlights[0]: dropped anchor gone.txt:1-1 (right)"), "{}", warnings[0]);
        assert!(warnings[0].contains("Valid right hunks in gone.txt: none"), "{}", warnings[0]);
        assert!(warnings[1].starts_with("review.highlights[2]: dropped anchor new.txt:1-1 (left)"), "{}", warnings[1]);
        assert!(warnings[1].contains("Valid left hunks in new.txt: none"), "{}", warnings[1]);
        let kept: Vec<_> = value.highlights.iter().map(|h| (h.anchor.file.as_str(), h.anchor.side)).collect();
        assert_eq!(kept, [("gone.txt", ReviewSide::Left), ("new.txt", ReviewSide::Right)]);
    }

    #[test]
    fn structural_errors_still_refuse_the_review() {
        let (dir, base, head) = fixture();
        let mut outside = review(&base, &head);
        outside.steps.push(step("file.txt", 40, 41));
        let error = validate_review(dir.path(), &mut outside, &head).unwrap_err();
        assert!(error.contains("Invalid step hunk file.txt:40-41") && error.contains("right 1-3"), "{error}");
        // A step without hunks (a binary or mode-only file) is accepted.
        let mut empty = review(&base, &head);
        empty.steps.push(step("file.txt", 1, 3));
        empty.steps[0].hunks.clear();
        assert!(validate_review(dir.path(), &mut empty, &head).unwrap().is_empty());
        let mut missing = review(&base, &head);
        missing.steps.push(step("missing", 1, 1));
        assert!(validate_review(dir.path(), &mut missing, &head).unwrap_err().contains("Valid hunks per file"));
        let mut schema = review(&base, &head);
        schema.schema = "mast.review/v2".into();
        assert!(validate_review(dir.path(), &mut schema, &head).unwrap_err().contains("mast.review/v1"));
    }

    #[test]
    fn suggestions_validate_and_keep_stable_ids() {
        let (dir, base, head) = fixture();
        let mut value = review(&base, &head);
        value
            .suggested_comments
            .push(mast_proto::ReviewSuggestedComment {
                id: None,
                anchor: value.highlights[0].anchor.clone(),
                body: "Check this".into(),
                severity: "low".into(),
                suggestion: None,
            });
        let mut republished = value.clone();
        validate_review(dir.path(), &mut value, &head).unwrap();
        validate_review(dir.path(), &mut republished, &head).unwrap();
        assert_eq!(
            value.suggested_comments[0].id,
            republished.suggested_comments[0].id
        );
        let mut invalid = value.clone();
        invalid.suggested_comments[0].anchor.start_line = 100;
        invalid.suggested_comments[0].anchor.end_line = 100;
        let warnings = validate_review(dir.path(), &mut invalid, &head).unwrap();
        assert!(invalid.suggested_comments.is_empty());
        assert!(
            warnings[0].starts_with("review.suggestedComments[0]: dropped anchor file.txt:100-100 (right)"),
            "{warnings:?}"
        );
        value
            .suggested_comments
            .push(value.suggested_comments[0].clone());
        assert!(
            validate_review(dir.path(), &mut value, &head)
                .unwrap_err()
                .contains("unique")
        );
    }
}
