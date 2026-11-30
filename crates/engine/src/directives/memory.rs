//! Claude memory file retirement (instruction supersession IS-T4,
//! `docs/internal/is-t4-acceptance-matrix.md` D3, D4 and §5).
//!
//! The owning host rewrites a memory file that holds a retired directive's
//! wording: a textual marker in the frontmatter, one banner line first in the
//! body, and the file's `MEMORY.md` index line. Nothing is deleted, and the
//! marker stores what a restore needs (the original index line and the hash
//! of the pre-retire file), so retire and restore are one reversible
//! operation. Every write is temp file plus rename, under a per-path lock,
//! and only inside the engine-computed allowlist; a locator from a registry
//! row is a request, never an authority.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use mast_proto::directives::{RetirementOutcome, text_hash};

use super::conflicts::{JACCARD_THRESHOLD, jaccard, tokens};

/// Files above this size are refused.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
const INDEX_FILE: &str = "MEMORY.md";
const BANNER_PREFIXES: [&str; 2] = ["SUPERSEDED ", "EXPIRED "];

/// Why a copy was left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub outcome: RetirementOutcome,
    pub reason: String,
}

impl Refusal {
    fn new(outcome: RetirementOutcome, reason: impl Into<String>) -> Self {
        Self { outcome, reason: reason.into() }
    }

    fn refused(reason: impl Into<String>) -> Self {
        Self::new(RetirementOutcome::Refused, reason)
    }
}

/// What a reconcile did to one copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    /// The file carries the marker and its index line is rewritten.
    Retired,
    /// The marker and banner are gone and the index line is restored.
    Cleared,
    /// Nothing needed changing.
    Unchanged,
}

/// How Claude Code names a project's directory under `~/.claude/projects`:
/// every character outside `A–Z a–z 0–9 -` becomes `-`
/// (`/Users/david/Work/mast` is `-Users-david-Work-mast`; the `.` of
/// `/.worktrees` becomes `-` too, giving `--worktrees`).
pub fn project_key(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect()
}

/// The memory directories this engine may write: the default
/// `<home>/.claude/projects/<key>/memory` of project folders bound to the
/// Space, plus directories from one engine setting. Computed here, never
/// read from a row, a tool argument or a peer.
#[derive(Debug, Clone, Default)]
pub struct MemoryRoots {
    roots: Vec<PathBuf>,
}

impl MemoryRoots {
    /// `home` is injected (never read from `$HOME` here); a root home is
    /// refused, and under a test the home must not be the real one.
    pub fn new(home: &Path, project_dirs: &[PathBuf], extra: &[PathBuf]) -> Result<Self, String> {
        mast_proto::env::assert_test_home_isolated(home);
        if home.parent().is_none() {
            return Err("refusing to use the filesystem root as a home directory".to_owned());
        }
        let projects = home.join(".claude").join("projects");
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut add = |dir: PathBuf| {
            if let Ok(canonical) = dir.canonicalize()
                && canonical.parent().is_some()
                && !roots.contains(&canonical)
            {
                roots.push(canonical);
            }
        };
        for dir in project_dirs {
            // Claude Code names the directory from the path it was started in,
            // which may or may not be the canonical one.
            add(projects.join(project_key(dir)).join("memory"));
            if let Ok(canonical) = dir.canonicalize() {
                add(projects.join(project_key(&canonical)).join("memory"));
            }
        }
        for dir in extra {
            if dir.is_absolute() {
                add(dir.clone());
            }
        }
        Ok(Self { roots })
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The directory a locator names, if it is allowed (the import scanner
    /// reads only these).
    pub fn contains_dir(&self, dir: &Path) -> bool {
        dir.canonicalize().is_ok_and(|dir| self.roots.contains(&dir))
    }

    /// Resolve a copy locator to an allowed regular memory file.
    pub fn resolve(&self, locator: &str) -> Result<MemoryFile, Refusal> {
        let path = Path::new(locator.trim());
        if !path.is_absolute() {
            return Err(Refusal::refused("the locator is not an absolute path"));
        }
        let meta = std::fs::symlink_metadata(path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Refusal::new(RetirementOutcome::Missing, "the file does not exist"),
            _ => Refusal::refused(format!("the file cannot be read: {error}")),
        })?;
        if meta.file_type().is_symlink() {
            return Err(Refusal::refused("the locator is a symbolic link"));
        }
        if !meta.is_file() {
            return Err(Refusal::refused("the locator is not a regular file"));
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(Refusal::refused("the file is too large"));
        }
        let file = path
            .canonicalize()
            .map_err(|error| Refusal::refused(format!("the file cannot be resolved: {error}")))?;
        let dir = file
            .parent()
            .ok_or_else(|| Refusal::refused("the file has no directory"))?
            .to_path_buf();
        if dir.file_name().and_then(|n| n.to_str()) != Some("memory") {
            return Err(Refusal::refused("the file is not in a memory directory"));
        }
        if !self.roots.contains(&dir) {
            return Err(Refusal::refused("the file is outside the allowed memory directories"));
        }
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Refusal::refused("the file name is not UTF-8"))?
            .to_owned();
        if !name.ends_with(".md") || name == INDEX_FILE {
            return Err(Refusal::refused("only a note (*.md, not MEMORY.md) can be retired"));
        }
        Ok(MemoryFile { file, dir, name })
    }
}

/// A resolved, allowed memory file.
#[derive(Debug, Clone)]
pub struct MemoryFile {
    pub file: PathBuf,
    pub dir: PathBuf,
    pub name: String,
}

// ── marker ──────────────────────────────────────────────────────────────

/// What to write (or, with `None`, restore) for one copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// The terminal replacement's id; empty for an expiry.
    pub by_id: String,
    /// `inForce`, `expired`, or `none` for an expiry.
    pub terminal_state: String,
    /// `D-9` or `D-9, D-12`.
    pub labels: String,
    /// The index-line phrase: `SUPERSEDED by D-9 (expired)` or `EXPIRED`.
    pub phrase: String,
    /// The first body line.
    pub banner: String,
}

impl Wanted {
    pub fn superseded(by_id: &str, labels: &[String], expired: bool, text: &str, date: &str) -> Self {
        let labels = labels.join(", ");
        let suffix = if expired { " (expired)" } else { "" };
        Self {
            by_id: by_id.to_owned(),
            terminal_state: if expired { "expired" } else { "inForce" }.to_owned(),
            phrase: format!("SUPERSEDED by {labels}{suffix}"),
            banner: format!("SUPERSEDED {date} by {labels}{suffix}: {}", one_line(text)),
            labels,
        }
    }

    pub fn expired(reason: &str, date: &str) -> Self {
        Self {
            by_id: String::new(),
            terminal_state: "none".to_owned(),
            labels: String::new(),
            phrase: "EXPIRED".to_owned(),
            banner: format!("EXPIRED {date}: {}", one_line(reason)),
        }
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The marker as read back from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub by_id: String,
    pub terminal_state: String,
    pub labels: String,
    pub retired_index_line: String,
    pub retired_from: String,
    pub banner_sha: String,
    pub metadata_added: bool,
    pub frontmatter_added: bool,
}

const KEYS: [&str; 10] = [
    "status",
    "supersededById",
    "terminalState",
    "supersededBy",
    "retiredIndexLine",
    "retiredFrom",
    "bannerSha",
    "metadataAdded",
    "frontmatterAdded",
    // reserved so an older marker line is never mistaken for original content
    "retiredBy",
];

fn quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.starts_with('"') {
        serde_json::from_str::<String>(value).unwrap_or_default()
    } else {
        value.to_owned()
    }
}

impl Marker {
    fn lines(&self) -> String {
        let mut out = String::new();
        let mut put = |key: &str, value: String| out.push_str(&format!("  {key}: {value}\n"));
        put("status", "superseded".to_owned());
        put("supersededById", quote(&self.by_id));
        put("terminalState", self.terminal_state.clone());
        put("supersededBy", quote(&self.labels));
        put("retiredIndexLine", quote(&self.retired_index_line));
        put("retiredFrom", self.retired_from.clone());
        put("bannerSha", self.banner_sha.clone());
        if self.metadata_added {
            put("metadataAdded", "true".to_owned());
        }
        if self.frontmatter_added {
            put("frontmatterAdded", "true".to_owned());
        }
        out
    }
}

/// `(frontmatter body with its final newline, everything after the closing
/// fence line)`, or `None` when the text has no frontmatter.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---\n")?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches('\n') == "---" {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn is_marker_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("  ") else { return false };
    KEYS.iter().any(|key| {
        rest.strip_prefix(key).and_then(|r| r.strip_prefix(':')).is_some_and(|value| {
            // A note's own `status:` is not ours; ours says `superseded`.
            *key != "status" || value.trim() == "superseded"
        })
    })
}

/// The marker of a retired file, or `None`.
pub fn read_marker(text: &str) -> Option<Marker> {
    let (front, _) = split_frontmatter(text)?;
    let mut marker = Marker {
        by_id: String::new(),
        terminal_state: String::new(),
        labels: String::new(),
        retired_index_line: String::new(),
        retired_from: String::new(),
        banner_sha: String::new(),
        metadata_added: false,
        frontmatter_added: false,
    };
    let mut seen = false;
    for line in front.lines() {
        let Some(rest) = line.strip_prefix("  ") else { continue };
        let Some((key, value)) = rest.split_once(':') else { continue };
        match key {
            "status" if value.trim() == "superseded" => {}
            "supersededById" => {
                marker.by_id = unquote(value);
                seen = true;
            }
            "terminalState" => marker.terminal_state = unquote(value),
            "supersededBy" => marker.labels = unquote(value),
            "retiredIndexLine" => marker.retired_index_line = unquote(value),
            "retiredFrom" => marker.retired_from = unquote(value),
            "bannerSha" => marker.banner_sha = unquote(value),
            "metadataAdded" => marker.metadata_added = value.trim() == "true",
            "frontmatterAdded" => marker.frontmatter_added = value.trim() == "true",
            _ => {}
        }
    }
    (seen && !marker.retired_from.is_empty()).then_some(marker)
}

/// `original` with the marker and banner added. `index_line` is the
/// original `MEMORY.md` line (empty when the note had none).
pub fn apply_marker(original: &str, wanted: &Wanted, index_line: &str) -> Result<String, Refusal> {
    let mut marker = Marker {
        by_id: wanted.by_id.clone(),
        terminal_state: wanted.terminal_state.clone(),
        labels: wanted.labels.clone(),
        retired_index_line: index_line.to_owned(),
        retired_from: text_hash(original),
        banner_sha: text_hash(&wanted.banner),
        metadata_added: false,
        frontmatter_added: false,
    };
    Ok(match split_frontmatter(original) {
        Some((front, rest)) => {
            if front.lines().any(|line| line.starts_with("metadata:") && line != "metadata:") {
                return Err(Refusal::refused("the note's metadata is not a block mapping"));
            }
            let has_metadata = front.lines().any(|line| line == "metadata:");
            marker.metadata_added = !has_metadata;
            let mut out = String::from("---\n");
            if has_metadata {
                for line in front.split_inclusive('\n') {
                    out.push_str(line);
                    if line.trim_end_matches('\n') == "metadata:" {
                        out.push_str(&marker.lines());
                    }
                }
            } else {
                out.push_str(front);
                out.push_str("metadata:\n");
                out.push_str(&marker.lines());
            }
            out.push_str("---\n");
            out.push_str(&wanted.banner);
            out.push('\n');
            out.push_str(rest);
            out
        }
        None => {
            marker.frontmatter_added = true;
            format!("---\nmetadata:\n{}---\n{}\n{original}", marker.lines(), wanted.banner)
        }
    })
}

/// `text` with exactly the marker and banner removed, or `None` when
/// either was edited or the result is not the file as it was before
/// retirement (its hash differs from `retiredFrom`).
pub fn strip_marker(text: &str, marker: &Marker) -> Option<String> {
    let (front, rest) = split_frontmatter(text)?;
    let banner_line = rest.split_inclusive('\n').next()?;
    let banner = banner_line.strip_suffix('\n')?;
    if !BANNER_PREFIXES.iter().any(|p| banner.starts_with(p)) || text_hash(banner) != marker.banner_sha {
        return None;
    }
    let rest = &rest[banner_line.len()..];
    let mut kept = String::new();
    for line in front.split_inclusive('\n') {
        if !is_marker_line(line.trim_end_matches('\n')) {
            kept.push_str(line);
        }
    }
    let restored = if marker.frontmatter_added {
        if kept != "metadata:\n" {
            return None;
        }
        rest.to_owned()
    } else {
        if marker.metadata_added {
            let stripped = kept.strip_suffix("metadata:\n")?.to_owned();
            kept = stripped;
        }
        format!("---\n{kept}---\n{rest}")
    };
    (text_hash(&restored) == marker.retired_from).then_some(restored)
}

// ── MEMORY.md index ─────────────────────────────────────────────────────

/// The index line that links `file_name`, with its line number.
pub fn index_line_for<'a>(index: &'a str, file_name: &str) -> Option<(usize, &'a str)> {
    let needle = format!("]({file_name})");
    index.lines().enumerate().find(|(_, line)| line.contains(&needle))
}

/// An index line up to and including its link (`- [Title](file.md)`), so a
/// title that contains ` — ` is not cut. A line with no link is cut at its
/// first ` — ` instead.
fn link_prefix(line: &str) -> &str {
    if let Some(open) = line.find("](")
        && let Some(close) = line[open..].find(')')
    {
        return &line[..open + close + 1];
    }
    line.split_once(" — ").map_or(line, |(prefix, _)| prefix)
}

/// The retired form of an index line: the same link, the hook replaced.
pub fn retired_index_line(original: &str, phrase: &str) -> String {
    format!("{} — {phrase}", link_prefix(original))
}

fn replace_line(index: &str, line_no: usize, new_line: &str) -> String {
    let mut out = String::with_capacity(index.len() + new_line.len());
    for (i, line) in index.split_inclusive('\n').enumerate() {
        if i == line_no {
            out.push_str(new_line);
            if line.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

// ── files ───────────────────────────────────────────────────────────────

fn lock_for(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    locks.entry(path.to_path_buf()).or_default().clone()
}

fn read_text(path: &Path) -> Result<String, Refusal> {
    let bytes = std::fs::read(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Refusal::new(RetirementOutcome::Missing, "the file does not exist"),
        _ => Refusal::refused(format!("the file cannot be read: {error}")),
    })?;
    let text = String::from_utf8(bytes).map_err(|_| Refusal::refused("the file is not UTF-8"))?;
    if text.starts_with('\u{feff}') || text.contains('\r') {
        return Err(Refusal::refused("the file has a byte order mark or CRLF line ends"));
    }
    Ok(text)
}

fn clean_temps(dir: &Path, name: &str) {
    let prefix = format!(".{name}.mast-");
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if file.starts_with(&prefix) && file.ends_with(".tmp") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Replace `path` with `text` if it still holds `expected_hash`: a temp
/// file created with `O_EXCL|O_NOFOLLOW` in the same directory, the mode
/// preserved, the parent and the content checked again just before the
/// rename. Anything else is `changedDuringWrite`.
fn write_atomic(path: &Path, dir: &Path, expected_hash: &str, text: &str) -> Result<(), Refusal> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    clean_temps(dir, &name);
    let temp = dir.join(format!(".{name}.mast-{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    let io = |error: std::io::Error| Refusal::refused(format!("the file cannot be written: {error}"));
    let mut file = options.open(&temp).map_err(io)?;
    let result = (|| -> Result<(), Refusal> {
        file.write_all(text.as_bytes()).map_err(io)?;
        file.sync_all().map_err(io)?;
        if let Ok(meta) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&temp, meta.permissions());
        }
        let parent_ok = path.parent().and_then(|p| p.canonicalize().ok()).as_deref() == Some(dir);
        let current_ok = std::fs::read_to_string(path).is_ok_and(|current| text_hash(&current) == expected_hash);
        if !parent_ok || !current_ok {
            return Err(Refusal::new(
                RetirementOutcome::ChangedDuringWrite,
                "the file changed while it was being rewritten",
            ));
        }
        std::fs::rename(&temp, path).map_err(io)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// `MEMORY.md` as a reconcile may touch it: absent is `None`, and a symlink,
/// a directory, a file over the size cap, a BOM, CRLF or non-UTF-8 content
/// is refused, as it is for a note.
fn read_index(dir: &Path) -> Result<Option<String>, Refusal> {
    let path = dir.join(INDEX_FILE);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Refusal::refused(format!("MEMORY.md cannot be read: {error}"))),
        Ok(meta) if meta.file_type().is_symlink() => return Err(Refusal::refused("MEMORY.md is a symbolic link")),
        Ok(meta) if !meta.is_file() => return Err(Refusal::refused("MEMORY.md is not a regular file")),
        Ok(meta) if meta.len() > MAX_FILE_BYTES => return Err(Refusal::refused("MEMORY.md is too large")),
        Ok(_) => {}
    }
    read_text(&path).map(Some).map_err(|refusal| {
        if refusal.outcome == RetirementOutcome::Missing { Refusal::refused("MEMORY.md vanished") } else { refusal }
    })
}

/// Make the index line of `file_name` read `new_line` (a no-op when it
/// already does or when there is no `MEMORY.md` or no such line).
fn set_index_line(dir: &Path, file_name: &str, new_line: &str) -> Result<(), Refusal> {
    let index_path = dir.join(INDEX_FILE);
    let Some(index) = read_index(dir)? else { return Ok(()) };
    let Some((line_no, line)) = index_line_for(&index, file_name) else { return Ok(()) };
    if line == new_line {
        return Ok(());
    }
    let next = replace_line(&index, line_no, new_line);
    write_atomic(&index_path, dir, &text_hash(&index), &next)
}

/// The directive and the copy, as a reconcile needs them.
pub struct Input<'a> {
    pub locator: &'a str,
    /// The file hash an agent recorded, if any.
    pub copy_hash: Option<&'a str>,
    /// The retiring directive's own wording (relatedness check).
    pub directive_text: &'a str,
}

/// Bring one memory file to the wanted state: `Some` retires it (or updates
/// the one banner), `None` restores it. Retire order is file (which stores
/// the original index line), then index; restore order is index, then file.
/// A crash between the steps is finished by the next call.
pub fn reconcile(roots: &MemoryRoots, input: &Input<'_>, wanted: Option<&Wanted>) -> Result<Done, Refusal> {
    reconcile_with(roots, input, &|| wanted.cloned())
}

/// [`reconcile`] with the wanted state decided inside the locks: `wanted` is
/// called after the file's lock is taken and again if a write has to be
/// repeated, so a decision made before a rejection is never applied after it.
pub fn reconcile_with(
    roots: &MemoryRoots,
    input: &Input<'_>,
    wanted: &dyn Fn() -> Option<Wanted>,
) -> Result<Done, Refusal> {
    let target = roots.resolve(input.locator)?;
    let dir_lock = lock_for(&target.dir);
    let _dir = dir_lock.lock().unwrap_or_else(|e| e.into_inner());
    let file_lock = lock_for(&target.file);
    let _file = file_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut attempts = 0;
    loop {
        attempts += 1;
        match reconcile_locked(&target, input, wanted().as_ref()) {
            Err(refusal) if refusal.outcome == RetirementOutcome::ChangedDuringWrite && attempts < 2 => continue,
            other => return other,
        }
    }
}

fn reconcile_locked(target: &MemoryFile, input: &Input<'_>, wanted: Option<&Wanted>) -> Result<Done, Refusal> {
    let text = read_text(&target.file)?;
    let hash = text_hash(&text);
    let marker = read_marker(&text);
    match (wanted, marker) {
        (None, None) => Ok(Done::Unchanged),
        (None, Some(marker)) => {
            // Know the note can be restored before anything is touched.
            let restored = strip_marker(&text, &marker).ok_or_else(|| {
                Refusal::new(
                    RetirementOutcome::EditedSinceRetire,
                    "the note changed after it was retired, so it was left as it is",
                )
            })?;
            // Index first, so the original line is still in the marker.
            if !marker.retired_index_line.is_empty()
                && let Ok(Some(index)) = read_index(&target.dir)
                && let Some((_, line)) = index_line_for(&index, &target.name)
                && line != marker.retired_index_line
                && line.starts_with(link_prefix(&marker.retired_index_line))
                && (line.contains(" — SUPERSEDED") || line.contains(" — EXPIRED"))
            {
                set_index_line(&target.dir, &target.name, &marker.retired_index_line)?;
            }
            write_atomic(&target.file, &target.dir, &hash, &restored)?;
            Ok(Done::Cleared)
        }
        (Some(wanted), None) => {
            let body = split_frontmatter(&text).map_or(text.as_str(), |(_, rest)| rest);
            let related = input.copy_hash == Some(hash.as_str())
                || jaccard(&tokens(body), &tokens(input.directive_text)) >= JACCARD_THRESHOLD;
            if !related {
                return Err(Refusal::new(
                    RetirementOutcome::Unrelated,
                    "the file does not hold the retired wording",
                ));
            }
            // The index is checked before the note is written, so a step-two
            // refusal cannot leave a bannered note with a live index line.
            let original_line = read_index(&target.dir)?
                .and_then(|index| index_line_for(&index, &target.name).map(|(_, line)| line.to_owned()))
                .unwrap_or_default();
            let next = apply_marker(&text, wanted, &original_line)?;
            write_atomic(&target.file, &target.dir, &hash, &next)?;
            finish_index(target, &original_line, wanted)?;
            Ok(Done::Retired)
        }
        (Some(wanted), Some(marker)) => {
            let current = marker.by_id == wanted.by_id && marker.terminal_state == wanted.terminal_state;
            if !current {
                // The terminal changed: rewrite the one banner in place.
                let original = strip_marker(&text, &marker).ok_or_else(|| {
                    Refusal::new(
                        RetirementOutcome::EditedSinceRetire,
                        "the note changed after it was retired, so its banner was left as it is",
                    )
                })?;
                let next = apply_marker(&original, wanted, &marker.retired_index_line)?;
                write_atomic(&target.file, &target.dir, &hash, &next)?;
            }
            finish_index(target, &marker.retired_index_line, wanted)?;
            Ok(if current { Done::Unchanged } else { Done::Retired })
        }
    }
}

/// Retire step two: the index line, derived from the stored original.
fn finish_index(target: &MemoryFile, original_line: &str, wanted: &Wanted) -> Result<(), Refusal> {
    if original_line.is_empty() {
        return Ok(());
    }
    set_index_line(&target.dir, &target.name, &retired_index_line(original_line, &wanted.phrase))
}

#[cfg(test)]
mod tests;
