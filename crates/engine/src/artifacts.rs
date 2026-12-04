//! Planning artifacts (phase 1: design A + B; contract
//! `docs/internal/plans/artifacts-contract.md`, agent conventions
//! `docs/planning-artifact-conventions.md`).
//!
//! - **Location.** [`ArtifactsService::canonical_root`]: the main checkout of
//!   the work item's resolved primary repository (never a worktree), else the
//!   Space folder's repository main checkout, else the Space folder. Files
//!   live in `<canonical>/.mast/artifacts/<folder>/`; `.mast/` is appended
//!   once to `git rev-parse --git-path info/exclude`.
//! - **Registry.** One `artifacts` row per artifact (metadata only); every
//!   revision's bytes go to `<profile store>/artifacts/<id>/<sha256>`.
//! - **Writers.** `artifact_publish` (agents), `ArtifactRegister` (user
//!   import), the marker fallback (assistant text), and the watcher
//!   (external edits) all go through [`ArtifactsService::record`] under one
//!   gate, so the watcher never mistakes Mast's own write for an edit.
//! - **Render checks.** [`RenderBroker`]: the headed UI holds
//!   `WatchArtifactRenderRequests` open; a request goes to the newest live
//!   subscriber and waits up to 30 s for `ArtifactRenderResult`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use chrono::Utc;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_proto::artifacts::{
    ARTIFACTS_DIR, ArtifactAddCommentParams, ArtifactAddCommentReply, ArtifactComment,
    ArtifactContentEncoding, ArtifactContentParams, ArtifactContentReply, ArtifactError,
    ArtifactErrorCode, ArtifactKind, ArtifactPinReply, ArtifactPromoteReply, ArtifactPublishReply,
    ArtifactRegisterParams, ArtifactRenderCheckResult, ArtifactRenderCompanion,
    ArtifactRenderRequest, ArtifactRenderResultParams, ArtifactRenderTheme, ArtifactRenderViewport,
    ArtifactResolveCommentParams, ArtifactResolveCommentReply, ArtifactRevision, ArtifactView,
    ArtifactViewport, ArtifactsSnapshot, CommentStatus, EDITED_WITHOUT_NOTE, IMPORTED_NOTE,
    MAST_DIR,
    MAX_COMMENT_CHARS, MAX_COMMENTS, MAX_QUOTE_CHARS, OptionsManifest, PROMOTE_DIR, PlanScope,
    SPACE_FOLDER, artifact_id, artifact_limits, artifact_links, chat_folder, clean_note,
    clean_title, content_hash, count_open_questions, count_unverified_claims,
    is_safe_relative_path, kind_supports_comments, mime_type_for, next_comment_id,
    normalize_comment_id, publish_operation_id, resolve_anchor, tagged_file_name, work_item_folder,
};
use mast_proto::work_outline_instructions::InstructionRevisionEntry;
use mast_proto::{
    AgentRoleProfile, ExecutionScope, Space, WorkOutlineActor, WorkOutlineActorKind,
};
use serde::Deserialize;
use serde_json::{Value, json};

use mast_proto::context_profile::ProfileRole;

use crate::context_profile::{self, CompiledSlice as CompiledProfileSlice};
use crate::context_slice::{
    self, ContextReadSliceArgs, ContextSlicePull, MemoryRule, PacketTier, PacketError,
    PacketInputs, SlicePullSink, SliceTarget,
};
use crate::workspace_host::WorkspaceHost;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn clean_answer(answer: &str) -> String {
    let answer = answer.trim();
    match answer
        .char_indices()
        .nth(mast_proto::artifacts::MAX_ANSWER_CHARS)
    {
        Some((cut, _)) => answer[..cut].to_owned(),
        None => answer.to_owned(),
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

type Outcome<T> = Result<T, ArtifactError>;

fn io_error(what: &str, path: &Path, error: impl std::fmt::Display) -> ArtifactError {
    ArtifactError::io(format!("{what} {}: {error}", path.display()))
}

/// How often the owning device polls stored files for external edits.
pub const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// Ledger key prefix of the marker fallback's "imported once" marks.
const MARKER_LEDGER_PREFIX: &str = "artifact-marker:";
/// How far ahead of this device's clock a Space status may say it was written.
const SPACE_STATUS_MAX_AHEAD_MS: i64 = 5 * 60 * 1000;

// ── git helpers (synchronous; callers run on blocking threads) ──────────────

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = mast_harness::git_command()
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The main checkout of the repository containing `path` (never a linked
/// worktree): `<common dir>/..` for a regular repository, the module's
/// `core.worktree` for a submodule. `None` outside git.
pub fn main_checkout(path: &Path) -> Option<PathBuf> {
    let common = git(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = canonical(Path::new(&common));
    if common.file_name().is_some_and(|name| name == ".git") {
        return common.parent().map(Path::to_path_buf);
    }
    let config = common.join("config");
    let worktree = git(
        path,
        &[
            "config",
            "--file",
            &config.to_string_lossy(),
            "--get",
            "core.worktree",
        ],
    )
    .filter(|w| !w.is_empty());
    if let Some(worktree) = worktree {
        return Some(canonical(&common.join(worktree)));
    }
    git(path, &["rev-parse", "--show-toplevel"]).map(|top| canonical(Path::new(&top)))
}

/// Whether an `info/exclude` line already lists `dir` (`.mast`).
fn exclude_lists(line: &str, dir: &str) -> bool {
    [
        dir.to_owned(),
        format!("{dir}/"),
        format!("/{dir}"),
        format!("/{dir}/"),
        format!("{dir}/*"),
        format!("/{dir}/*"),
    ]
    .iter()
    .any(|candidate| candidate == line)
}

/// Append `.mast/` to the checkout's `info/exclude` (resolved with `git
/// rev-parse --git-path`, so submodules get their module's file) unless it
/// is already listed (each entry separately). Never touches `.gitignore`. `Ok(false)` when nothing
/// was written (already listed, or not a git checkout).
pub fn ensure_excluded(checkout: &Path) -> Outcome<bool> {
    let Some(raw) = git(
        checkout,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    ) else {
        return Ok(false);
    };
    let mut exclude = PathBuf::from(raw);
    if exclude.is_relative() {
        exclude = checkout.join(exclude);
    }
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    let missing: Vec<&str> = [MAST_DIR]
        .into_iter()
        .filter(|dir| {
            !existing
                .lines()
                .map(str::trim)
                .any(|line| exclude_lists(line, dir))
        })
        .collect();
    if missing.is_empty() {
        return Ok(false);
    }
    if let Some(parent) = exclude.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_error("create", parent, e))?;
    }
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for dir in missing {
        text.push_str(&format!("{dir}/\n"));
    }
    std::fs::write(&exclude, text).map_err(|e| io_error("write", &exclude, e))?;
    Ok(true)
}

/// Write `bytes` to `path` atomically (temp file + rename), creating parents.
fn write_atomic(path: &Path, bytes: &[u8]) -> Outcome<()> {
    let parent = path
        .parent()
        .ok_or_else(|| ArtifactError::invalid(format!("{} has no parent", path.display())))?;
    std::fs::create_dir_all(parent).map_err(|e| io_error("create", parent, e))?;
    let tmp = parent.join(format!(
        ".{}.mast-tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact"),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp, bytes).map_err(|e| io_error("write", &tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io_error("rename into", path, e)
    })
}

/// Read a regular file of at most `MAX_FILE_BYTES`.
fn read_file(path: &Path) -> Outcome<Vec<u8>> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ArtifactError::not_found(format!("{} does not exist", path.display()))
        } else {
            io_error("stat", path, e)
        }
    })?;
    if !meta.is_file() {
        return Err(ArtifactError::invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > artifact_limits::MAX_FILE_BYTES {
        return Err(ArtifactError::new(
            ArtifactErrorCode::TooLarge,
            format!(
                "{} is {} bytes; artifacts are limited to {} bytes",
                path.display(),
                meta.len(),
                artifact_limits::MAX_FILE_BYTES
            ),
        ));
    }
    std::fs::read(path).map_err(|e| io_error("read", path, e))
}

fn file_name_of(path: &Path) -> Outcome<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ArtifactError::invalid(format!("{} has no file name", path.display())))
}

/// File stem without `.fragment.html` / `.preview.html` / extension.
fn default_title_for(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    let html = name.to_ascii_lowercase().ends_with(".html");
    html.then(|| mast_proto::visualize::default_title(name))
        .flatten()
        .or_else(|| {
            Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Artifact".to_owned())
}

/// The canonical checkout an artifact's stored file lives in (the ancestor
/// that holds `.mast/artifacts`).
fn canonical_of_stored(stored: &Path) -> Option<PathBuf> {
    stored
        .ancestors()
        .find(|a| a.ends_with(ARTIFACTS_DIR))
        .and_then(|a| a.parent())
        .and_then(|a| a.parent())
        .map(Path::to_path_buf)
}

/// Home-relative locations whose contents are never copied into the artifact
/// store (directories match everything below them).
const DENIED_HOME_PATHS: &[&str] = &[
    ".ssh",
    ".gnupg",
    "Library/Keychains",
    ".aws",
    ".config/gh",
    ".netrc",
    ".docker/config.json",
];

fn is_env_file_name(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.")
}

fn denied(path: &Path, why: &str) -> ArtifactError {
    ArtifactError::new(
        ArtifactErrorCode::Denied,
        format!("{} cannot be published: {why}", path.display()),
    )
}

/// Authorize a local file as an artifact SOURCE: any regular file on this
/// device's filesystem, except the deny-list (credential stores, `.env`
/// files, files over the size limit). Symlinks are resolved first and the
/// deny-list applies to the real path. Returns the real path.
fn check_source(path: &Path, home: Option<&Path>) -> Outcome<PathBuf> {
    let real = std::fs::canonicalize(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ArtifactError::not_found(format!("{} does not exist", path.display()))
        } else {
            io_error("resolve", path, e)
        }
    })?;
    let meta = std::fs::metadata(&real).map_err(|e| io_error("stat", &real, e))?;
    if !meta.is_file() {
        return Err(denied(&real, "it is not a regular file"));
    }
    let named_env = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_env_file_name)
    };
    if named_env(&real) || named_env(path) {
        return Err(denied(&real, "`.env` files may hold secrets"));
    }
    if let Some(home) = home {
        let homes = [home.to_path_buf(), canonical(home)];
        for rel in DENIED_HOME_PATHS {
            for home in &homes {
                let entry = home.join(rel);
                if real.starts_with(&entry) || real.starts_with(canonical(&entry)) {
                    return Err(denied(
                        &real,
                        &format!("~/{rel} holds credentials and is never published"),
                    ));
                }
            }
        }
    }
    if meta.len() > artifact_limits::MAX_FILE_BYTES {
        return Err(denied(
            &real,
            &format!(
                "it is {} bytes; artifacts are limited to {} bytes",
                meta.len(),
                artifact_limits::MAX_FILE_BYTES
            ),
        ));
    }
    Ok(real)
}

// ── publish requests ────────────────────────────────────────────────────────

/// One write of an artifact (publish, import, marker, watcher).
#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub space_id: String,
    pub work_item_id: Option<String>,
    pub chat_id: Option<String>,
    /// Absolute source file (already authorized by the caller).
    pub source: PathBuf,
    pub title: String,
    pub kind: Option<ArtifactKind>,
    pub role: Option<String>,
    pub note: String,
    pub pin_as_plan: bool,
    /// Idempotency: a revision recorded with this operation is returned
    /// instead of writing again.
    pub operation_id: Option<String>,
    /// The revision the writer based its content on. Checked inside the
    /// artifact gate, so a write that lost a race fails as `stale` instead of
    /// stacking on a revision it never saw. A replay of `operation_id` is
    /// returned before this check.
    pub expected_base: Option<u32>,
    pub by: WorkOutlineActor,
}

/// The authenticated agent behind an artifact tool call.
#[derive(Debug, Clone)]
pub struct AgentCaller {
    pub chat_id: String,
    pub run_id: String,
    pub space_id: String,
    pub device_id: String,
    /// The Chat's work item, if any (the scope; else the Chat).
    pub work_item_id: Option<String>,
}

/// What a Worker's scope-fenced `artifact_get_plan` is compiled with.
#[derive(Debug, Clone)]
pub struct WorkerPlanScope {
    pub tier: PacketTier,
    pub role_prompt: String,
    pub tool_schemas: String,
    pub instructions: Vec<InstructionRevisionEntry>,
    pub memory_rules: Vec<MemoryRule>,
    pub owned_paths: Vec<String>,
}

impl Default for WorkerPlanScope {
    fn default() -> Self {
        Self {
            tier: PacketTier::Tier2,
            role_prompt: String::new(),
            tool_schemas: String::new(),
            instructions: Vec::new(),
            memory_rules: Vec::new(),
            owned_paths: Vec::new(),
        }
    }
}

/// The plan as text with headings: Markdown as is, a structured plan (kind
/// `plan`, JSON) as Markdown sections. `None` for any other kind and for a
/// structured plan that does not parse.
fn sectioned_plan_text(kind: ArtifactKind, content: &str) -> Option<String> {
    match kind {
        ArtifactKind::Markdown => Some(content.to_owned()),
        ArtifactKind::Plan => mast_proto::plan::Plan::parse(content)
            .ok()
            .map(|plan| context_slice::plan_markdown(&plan)),
        _ => None,
    }
}

/// Largest `project-memory.md` read, in bytes.
const PROJECT_MEMORY_LIMIT: usize = 64 * 1024;

/// Headings listed when no plan section names the worker's task.
const OUTLINE_LIMIT: usize = 60;

impl AgentCaller {
    fn actor(&self) -> WorkOutlineActor {
        WorkOutlineActor {
            kind: WorkOutlineActorKind::Agent,
            device_id: self.device_id.clone(),
            chat_id: Some(self.chat_id.clone()),
            message_id: None,
        }
    }

    /// Whether `artifact` is in this caller's scope: its work item, or (with
    /// no item) the Chat's own artifacts.
    fn owns(&self, artifact: &ArtifactView) -> bool {
        if artifact.space_id != self.space_id {
            return false;
        }
        match (&self.work_item_id, &artifact.work_item_id) {
            (Some(mine), Some(theirs)) => mine == theirs,
            (_, None) => artifact.chat_id.as_deref() == Some(self.chat_id.as_str()),
            (None, Some(_)) => false,
        }
    }
}

/// Stage `artifact_publish`'s inline `content` as a file in a private
/// folder: `<title slug>.<extension of kind>`. The folder is removed when the
/// returned guard drops. Refuses `path` with `content`, kinds that need more
/// than one file (options) or binary data (image), and content over the
/// artifact size limit.
fn stage_inline_content(
    args: &PublishArgs,
    kind: Option<ArtifactKind>,
    content: &str,
) -> Outcome<(tempfile::TempDir, PathBuf)> {
    if !args.path.trim().is_empty() {
        return Err(ArtifactError::invalid("send either `path` or `content`, not both"));
    }
    if content.trim().is_empty() {
        return Err(ArtifactError::invalid("`content` is empty"));
    }
    if content.len() as u64 > artifact_limits::MAX_FILE_BYTES {
        return Err(ArtifactError::new(
            ArtifactErrorCode::TooLarge,
            format!(
                "`content` is {} bytes; artifacts are limited to {} bytes",
                content.len(),
                artifact_limits::MAX_FILE_BYTES
            ),
        ));
    }
    let extension = match kind.unwrap_or(ArtifactKind::Markdown) {
        ArtifactKind::Image | ArtifactKind::Options => {
            return Err(ArtifactError::invalid(
                "image and options artifacts need files: publish them with `path`",
            ));
        }
        ArtifactKind::HtmlFragment => "fragment.html",
        ArtifactKind::HtmlPage => "html",
        ArtifactKind::Mermaid => "mmd",
        ArtifactKind::DecisionSheet | ArtifactKind::Plan => "json",
        _ => "md",
    };
    let slug: String = args
        .title
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug.chars().take(60).collect();
    let stem = if slug.is_empty() { "artifact".to_owned() } else { slug };
    let dir = tempfile::tempdir().map_err(|e| ArtifactError::io(e.to_string()))?;
    let path = dir.path().join(format!("{stem}.{extension}"));
    std::fs::write(&path, content)
        .map_err(|e| ArtifactError::invalid(format!("could not stage the inline content: {e}")))?;
    Ok((dir, path))
}

/// Default, smallest and largest `maxTokens` of `artifact_read`.
const READ_DEFAULT_TOKENS: u32 = 6000;
const READ_MIN_TOKENS: u32 = 200;
const READ_MAX_TOKENS: u32 = 20_000;

/// Arguments of `artifact_read`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadArgs {
    #[serde(default, alias = "id", alias = "artifact")]
    artifact_id: String,
    #[serde(default)]
    revision: Option<u32>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    offset: Option<usize>,
}

/// The artifact id in an `artifact_read` argument: a bare id or prefix, or a
/// `mast-artifact:<id>` URL (a query or fragment is dropped).
fn artifact_read_id(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    let raw = mast_proto::artifacts::strip_artifact_scheme(raw).unwrap_or(raw);
    let id = raw.trim_start_matches('/').split(['?', '#']).next().unwrap_or("").trim();
    (!id.is_empty()).then_some(id)
}

/// The byte window `[start, end)` of `text` that starts at `offset` and holds
/// at most `budget` bytes, both on character boundaries. A window that does
/// not reach the end is cut after its last newline when that keeps at least
/// half of it.
fn read_window(text: &str, offset: usize, budget: usize) -> (usize, usize) {
    let mut start = offset.min(text.len());
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let mut end = start.saturating_add(budget.max(1)).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end < text.len()
        && let Some(newline) = text[start..end].rfind('\n')
        && newline + 1 >= (end - start) / 2
    {
        end = start + newline + 1;
    }
    if end == start && start < text.len() {
        // A single character wider than the budget: return it whole.
        end = start + text[start..].chars().next().map_or(0, char::len_utf8);
    }
    (start, end)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublishArgs {
    #[serde(default)]
    path: String,
    /// The whole document, instead of a file: any role (staged as a file named
    /// after the title), and the only way to publish the Manager status.
    #[serde(default)]
    content: Option<String>,
    title: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    pin_as_plan: bool,
    #[serde(default)]
    addressed_comments: Vec<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

fn render_path_kind(path: &Path, bytes: &[u8]) -> ArtifactKind {
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        && let Some(kind) = serde_json::from_slice::<Value>(bytes).ok()
            .and_then(|value| value.get("kind").and_then(Value::as_str).and_then(ArtifactKind::parse))
            .filter(|kind| matches!(kind, ArtifactKind::DecisionSheet | ArtifactKind::Plan | ArtifactKind::Options))
        {
            return kind;
        }
    ArtifactKind::from_path(&path.to_string_lossy())
}

fn extract_plan_questions(kind: ArtifactKind, source: &str) -> Vec<mast_proto::PlanQuestion> {
    if kind != ArtifactKind::Plan {
        return mast_proto::extract_questions(kind, source);
    }
    mast_proto::plan::Plan::parse(source).ok().and_then(|plan| plan.questions).unwrap_or_default()
        .into_iter().map(|question| mast_proto::PlanQuestion {
            id: question.id.to_ascii_uppercase(), text: question.text, blocking: question.blocking,
            status: mast_proto::PlanQuestionStatus::Open,
            blocks: (!question.blocks.is_empty()).then(|| question.blocks.join(", ")),
        }).collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenderCheckArgs {
    #[serde(default)]
    artifact_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    viewport: Option<ArtifactViewport>,
    #[serde(default)]
    viewports: Option<Vec<ArtifactRenderViewport>>,
    #[serde(default)]
    theme: Option<ArtifactRenderTheme>,
    #[serde(default)]
    themes: Option<Vec<ArtifactRenderTheme>>,
    #[serde(default)]
    kind: Option<String>,
}

impl RenderCheckArgs {
    /// `viewports` (when non-empty), else the single `viewport` (replacing
    /// the default list), else the narrow + wide defaults. Clamped.
    fn effective_viewports(&self) -> Vec<ArtifactRenderViewport> {
        let list = match (&self.viewports, self.viewport) {
            (Some(list), _) if !list.is_empty() => list.clone(),
            (_, Some(single)) => vec![ArtifactRenderViewport {
                width: single.width,
                height: single.height,
                label: None,
            }],
            _ => ArtifactRenderViewport::defaults(),
        };
        list.into_iter()
            .map(ArtifactRenderViewport::clamped)
            .collect()
    }

    /// `themes` (when non-empty), else the single `theme`, else the current
    /// theme only.
    fn effective_themes(&self) -> Vec<ArtifactRenderTheme> {
        match (&self.themes, self.theme) {
            (Some(list), _) if !list.is_empty() => list.clone(),
            (_, Some(single)) => vec![single],
            _ => vec![ArtifactRenderTheme::System],
        }
    }
}

fn parse_args<T: serde::de::DeserializeOwned>(arguments: &Value) -> Outcome<T> {
    let arguments = if arguments.is_null() {
        json!({})
    } else {
        arguments.clone()
    };
    serde_json::from_value(arguments)
        .map_err(|e| ArtifactError::invalid(format!("invalid arguments: {e}")))
}

// ── render broker ───────────────────────────────────────────────────────────

type RenderReply = Result<ArtifactRenderCheckResult, String>;

/// Engine → UI render-check routing. The headed UI holds
/// `WatchArtifactRenderRequests` open; requests go to the newest live
/// subscriber; replies arrive through `ArtifactRenderResult`.
pub struct RenderBroker {
    subscribers: Mutex<
        Vec<(
            u64,
            tokio::sync::mpsc::UnboundedSender<ArtifactRenderRequest>,
        )>,
    >,
    pending: Mutex<HashMap<String, std::sync::mpsc::Sender<RenderReply>>>,
    next: AtomicU64,
    rate: Mutex<HashMap<String, VecDeque<Instant>>>,
    timeout: Mutex<Duration>,
}

impl Default for RenderBroker {
    fn default() -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            rate: Mutex::new(HashMap::new()),
            timeout: Mutex::new(Duration::from_secs(artifact_limits::RENDER_TIMEOUT_SECS)),
        }
    }
}

struct SubscriberGuard {
    broker: Arc<RenderBroker>,
    id: u64,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        lock(&self.broker.subscribers).retain(|(id, _)| *id != self.id);
    }
}

impl RenderBroker {
    /// Override the reply timeout (tests).
    pub fn set_timeout(&self, timeout: Duration) {
        *lock(&self.timeout) = timeout;
    }

    /// Live render-capable subscribers.
    pub fn subscriber_count(&self) -> usize {
        let mut subscribers = lock(&self.subscribers);
        subscribers.retain(|(_, tx)| !tx.is_closed());
        subscribers.len()
    }

    /// `WatchArtifactRenderRequests`: register the caller until the stream
    /// is dropped.
    pub fn subscribe(self: &Arc<Self>) -> BoxStream<'static, Value> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.subscribers).push((id, tx));
        let guard = SubscriberGuard {
            broker: self.clone(),
            id,
        };
        futures::stream::unfold((rx, guard), |(mut rx, guard)| async move {
            let request = rx.recv().await?;
            let value = serde_json::to_value(&request).ok()?;
            Some((value, (rx, guard)))
        })
        .boxed()
    }

    /// `ArtifactRenderResult`: deliver one reply. `false` for an unknown or
    /// expired request.
    pub fn respond(&self, params: ArtifactRenderResultParams) -> bool {
        let Some(tx) = lock(&self.pending).remove(&params.request_id) else {
            return false;
        };
        let reply = match (params.result, params.error) {
            (_, Some(error)) => Err(error),
            (Some(result), None) => Ok(result),
            (None, None) => Err("the renderer returned nothing".into()),
        };
        tx.send(reply).is_ok()
    }

    /// Per-Run rate limit (`RENDER_CHECKS_PER_MINUTE`).
    pub fn check_rate(&self, run_id: &str) -> Outcome<()> {
        let mut rate = lock(&self.rate);
        let window = rate.entry(run_id.to_owned()).or_default();
        let now = Instant::now();
        while window
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            window.pop_front();
        }
        if window.len() >= artifact_limits::RENDER_CHECKS_PER_MINUTE {
            return Err(ArtifactError::new(
                ArtifactErrorCode::RateLimited,
                format!(
                    "at most {} render checks per minute per run; wait and try again",
                    artifact_limits::RENDER_CHECKS_PER_MINUTE
                ),
            ));
        }
        window.push_back(now);
        Ok(())
    }

    /// Send one request to the newest live UI and wait (blocking) for its
    /// answer.
    pub fn request(
        &self,
        mut request: ArtifactRenderRequest,
    ) -> Outcome<ArtifactRenderCheckResult> {
        let request_id = format!(
            "render-{}-{}",
            self.next.fetch_add(1, Ordering::Relaxed),
            uuid::Uuid::new_v4().simple()
        );
        request.request_id = request_id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&self.pending).insert(request_id.clone(), tx);
        let sent = {
            let mut subscribers = lock(&self.subscribers);
            subscribers.retain(|(_, tx)| !tx.is_closed());
            subscribers
                .iter()
                .rev()
                .any(|(_, tx)| tx.send(request.clone()).is_ok())
        };
        if !sent {
            lock(&self.pending).remove(&request_id);
            return Err(ArtifactError::new(
                ArtifactErrorCode::RenderUnavailable,
                "no Mast window is open on this device to render the artifact; say so instead \
                 of claiming it was checked",
            ));
        }
        let timeout = *lock(&self.timeout);
        match rx.recv_timeout(timeout) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) if error.starts_with("artifact/renderUnavailable:") => Err(
                ArtifactError::new(ArtifactErrorCode::RenderUnavailable, error),
            ),
            Ok(Err(error)) => Err(ArtifactError::new(
                ArtifactErrorCode::RenderFailed,
                format!("the renderer failed: {error}"),
            )),
            Err(_) => {
                lock(&self.pending).remove(&request_id);
                Err(ArtifactError::new(
                    ArtifactErrorCode::RenderTimeout,
                    format!("no render result within {}s", timeout.as_secs()),
                ))
            }
        }
    }
}

// ── service ─────────────────────────────────────────────────────────────────

/// Last seen `(mtime, size, hash)` of a stored file (watcher cache).
type SeenFile = (Option<SystemTime>, u64, String);

struct Inner {
    workspace: WorkspaceHost,
    /// `<profile store>/artifacts`.
    snapshots: PathBuf,
    /// Questions of each artifact's current revision, by artifact id and
    /// revision hash.
    questions: Mutex<HashMap<String, (String, Vec<mast_proto::PlanQuestion>)>>,
    /// Serializes every artifact write and the watcher; holds the watcher
    /// cache keyed by stored path.
    gate: Mutex<HashMap<String, SeenFile>>,
    /// Held from an agent publish's results-contract check through its
    /// record, so two concurrent publishes cannot both pass the check.
    agent_publish_serial: Mutex<()>,
    manager_publish_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    manager_commit_hook: Mutex<Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>>,
    /// Told of every review a chat publishes, after the artifact is stored.
    review_published_hook: Mutex<Option<ReviewPublishedHook>>,
    /// Told of every new artifact revision (`artifact id`, `revision hash`), after it is stored.
    revision_published_hook: Mutex<Option<RevisionPublishedHook>>,
    /// The watcher's file list (`(artifact id, stored path)` of this device's live
    /// artifacts) with the artifact-rows generation it was built at. The watcher polls
    /// every [`WATCH_INTERVAL`]; decoding every row (revision lists included) each time
    /// just to `stat` their files was the idle engine's top steady allocator.
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    watch_index: Mutex<Option<(u64, Vec<(String, String)>)>>,
    /// How many times `watch_index` was rebuilt (budget test).
    watch_index_builds: std::sync::atomic::AtomicU64,
    render: Arc<RenderBroker>,
    /// Test seam: make provenance stamp writes fail.
    fail_stamp_writes: std::sync::atomic::AtomicBool,
    /// The user's home directory (deny-list anchor); `$HOME` by default.
    home: Mutex<Option<PathBuf>>,
}

/// Called with the publishing chat and the stored review sidecar.
pub type ReviewPublishedHook = Arc<dyn Fn(&str, &mast_proto::ReviewSidecar) + Send + Sync>;

/// Called with the artifact id and the hash of the revision just stored.
pub type RevisionPublishedHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// The engine's planning artifact service (one per engine; cheap to clone).
#[derive(Clone)]
pub struct ArtifactsService {
    inner: Arc<Inner>,
}

fn deserialize_review_field<T: serde::de::DeserializeOwned>(
    field: &str,
    value: Value,
) -> Outcome<T> {
    serde_path_to_error::deserialize(value).map_err(|error| {
        let path = error.path().to_string();
        let mut location = if path == "." { field.to_owned() } else { format!("{field}.{path}") };
        let message = error.inner().to_string();
        if let Some(name) = message.strip_prefix("missing field `").and_then(|s| s.strip_suffix('`')) {
            location.push('.');
            location.push_str(name);
        }
        ArtifactError::invalid(format!("{location}: {message}"))
    })
}

fn deserialize_review_target(value: Value) -> Outcome<mast_proto::ReviewTarget> {
    // Internally tagged enum deserialization buffers fields and loses their paths.
    if let Some(object) = value.as_object() {
        let fields: &[&str] = match object.get("kind").and_then(Value::as_str) {
            Some("pr") => &["repo", "number", "headSha", "baseSha"],
            Some("branch") => &["repo", "checkoutPath", "checkout", "branch", "baseRef", "baseSha", "headSha"],
            _ => &[],
        };
        for &field in fields {
            if let Some(field_value) = object.get(field) {
                let path = format!("target.{field}");
                if field == "number" {
                    let _: u64 = deserialize_review_field(&path, field_value.clone())?;
                } else if !field_value.is_null() || field == "headSha" || matches!(field, "repo" | "baseSha") && object.get("kind").and_then(Value::as_str) == Some("pr") {
                    let _: String = deserialize_review_field(&path, field_value.clone())?;
                }
            }
        }
    }
    deserialize_review_field("target", value)
}

impl ArtifactsService {
    pub fn new(workspace: WorkspaceHost) -> Self {
        let snapshots = workspace.store_root().join("artifacts");
        Self {
            inner: Arc::new(Inner {
                workspace,
                snapshots,
                questions: Mutex::new(HashMap::new()),
                gate: Mutex::new(HashMap::new()),
                agent_publish_serial: Mutex::new(()),
                manager_publish_hook: Mutex::new(None),
                manager_commit_hook: Mutex::new(None),
                review_published_hook: Mutex::new(None),
                revision_published_hook: Mutex::new(None),
                watch_index: Mutex::new(None),
                watch_index_builds: std::sync::atomic::AtomicU64::new(0),
                render: Arc::new(RenderBroker::default()),
                fail_stamp_writes: std::sync::atomic::AtomicBool::new(false),
                home: Mutex::new(std::env::var_os("HOME").map(PathBuf::from)),
            }),
        }
    }

    /// Test seam invoked after preparing the status, before the guarded commit.
    #[doc(hidden)]
    pub fn set_manager_publish_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.inner.manager_publish_hook) = hook;
    }

    /// Test seam for the guarded status commit.
    #[doc(hidden)]
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    pub fn set_manager_commit_hook(&self, hook: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>) {
        *lock(&self.inner.manager_commit_hook) = hook;
    }

    /// Install the observer of new artifact revisions (the living-docs debt clear).
    pub fn set_revision_published_hook(&self, hook: Option<RevisionPublishedHook>) {
        *lock(&self.inner.revision_published_hook) = hook;
    }

    /// Install the observer of published reviews (the merge queue's verdict feed).
    pub fn set_review_published_hook(&self, hook: Option<ReviewPublishedHook>) {
        *lock(&self.inner.review_published_hook) = hook;
    }

    /// Test seam: while set, provenance stamp writes fail.
    #[doc(hidden)]
    pub fn fail_stamp_writes_for_test(&self, fail: bool) {
        self.inner
            .fail_stamp_writes
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Override the home directory the source deny-list is anchored to.
    pub fn set_home(&self, home: Option<PathBuf>) {
        *lock(&self.inner.home) = home;
    }

    /// Authorize `path` as an artifact source (see [`check_source`]).
    fn authorize_source(&self, path: &Path) -> Outcome<PathBuf> {
        let home = lock(&self.inner.home).clone();
        check_source(path, home.as_deref())
    }

    pub fn render(&self) -> &Arc<RenderBroker> {
        &self.inner.render
    }

    pub(crate) fn workspace(&self) -> &WorkspaceHost {
        &self.inner.workspace
    }

    pub(crate) fn device_id(&self) -> &str {
        self.workspace().device_id()
    }

    fn local_space(&self, space_id: &str) -> Outcome<Space> {
        let space = self
            .workspace()
            .space(space_id)
            .ok()
            .flatten()
            .ok_or_else(|| ArtifactError::not_found(format!("Space {space_id} not found")))?;
        if space.device_id != self.device_id() {
            return Err(ArtifactError::new(
                ArtifactErrorCode::WrongDevice,
                format!(
                    "Space {space_id} lives on device {}; call it there",
                    space.device_id
                ),
            ));
        }
        Ok(space)
    }

    fn local_artifact(&self, id: &str) -> Outcome<ArtifactView> {
        let artifact = self
            .workspace()
            .artifact(id)
            .ok_or_else(|| ArtifactError::not_found(format!("artifact {id} not found")))?;
        if artifact.device_id != self.device_id() {
            return Err(ArtifactError::new(
                ArtifactErrorCode::WrongDevice,
                format!(
                    "artifact {id} lives on device {}; call it there",
                    artifact.device_id
                ),
            ));
        }
        Ok(artifact)
    }

    fn snapshot_path(&self, artifact_id: &str, hash: &str) -> PathBuf {
        self.inner.snapshots.join(artifact_id).join(hash)
    }

    fn store_snapshot(&self, artifact_id: &str, hash: &str, bytes: &[u8]) -> Outcome<()> {
        let path = self.snapshot_path(artifact_id, hash);
        if path.is_file() {
            return Ok(());
        }
        write_atomic(&path, bytes)
    }

    fn companion_snapshot_path(&self, artifact_id: &str, hash: &str) -> PathBuf {
        self.inner
            .snapshots
            .join(artifact_id)
            .join(format!("companion-{hash}"))
    }

    fn companion_index_path(&self, artifact_id: &str, revision: u32) -> PathBuf {
        self.inner
            .snapshots
            .join(artifact_id)
            .join(format!("revision-{revision}.companions.json"))
    }

    fn store_companion_snapshot(&self, artifact_id: &str, hash: &str, bytes: &[u8]) -> Outcome<()> {
        let path = self.companion_snapshot_path(artifact_id, hash);
        if path.is_file() {
            return Ok(());
        }
        write_atomic(&path, bytes)
    }

    /// Relative path → content hash of one revision's option files; `None`
    /// for revisions recorded before they were snapshotted.
    fn read_companion_index(
        &self,
        artifact_id: &str,
        revision: u32,
    ) -> Option<std::collections::BTreeMap<String, String>> {
        let bytes = std::fs::read(self.companion_index_path(artifact_id, revision)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn write_companion_index(
        &self,
        artifact_id: &str,
        revision: u32,
        index: &std::collections::BTreeMap<String, String>,
    ) -> Outcome<()> {
        let bytes = serde_json::to_vec(index).map_err(|e| ArtifactError::io(e.to_string()))?;
        write_atomic(&self.companion_index_path(artifact_id, revision), &bytes)
    }

    // ── location ────────────────────────────────────────────────────────────

    /// The canonical checkout for a scope: the main checkout of the work
    /// item's resolved primary repository (the only binding when none is
    /// primary), else of the Space folder's repository, else the Space
    /// folder itself.
    pub fn canonical_root(&self, space: &Space, work_item_id: Option<&str>) -> PathBuf {
        let space_path = PathBuf::from(&space.path);
        let start = work_item_id
            .and_then(|item| {
                let resolved = self
                    .workspace()
                    .resolve_execution(&ExecutionScope::WorkItem {
                        work_item_id: item.to_owned(),
                    })
                    .ok()?;
                if resolved.invalid_reason.is_some() {
                    return None;
                }
                let configuration = &resolved.configuration;
                let binding =
                    configuration
                        .primary()
                        .or(match configuration.bindings.as_slice() {
                            [only] => Some(only),
                            _ => None,
                        })?;
                Some(PathBuf::from(&binding.repo_path))
            })
            .unwrap_or(space_path);
        main_checkout(&start).unwrap_or_else(|| canonical(&start))
    }

    /// The directory a new artifact of `folder` is written to: always under
    /// `.mast/artifacts/`; a legacy `.zeron/artifacts` sibling never hijacks it.
    fn artifact_dir(&self, _space_id: &str, canonical: &Path, folder: &str) -> PathBuf {
        canonical.join(ARTIFACTS_DIR).join(folder)
    }

    /// The folder (under `.mast/artifacts/`) of a scope: reuses the folder
    /// earlier artifacts of the same work item recorded, so renames never
    /// move files.
    fn folder_for(
        &self,
        space: &Space,
        work_item_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> Outcome<String> {
        if let Some(item) = work_item_id {
            if let Some(existing) = self
                .workspace()
                .artifacts_of_space(&space.id)
                .into_iter()
                .find(|a| a.work_item_id.as_deref() == Some(item) && !a.folder.is_empty())
            {
                return Ok(existing.folder);
            }
            let inputs = self.workspace().work_outline_inputs(&space.id);
            let snapshot = mast_doc::materialize_work_outline(&space.id, &inputs);
            let title = snapshot
                .item(item)
                .map(|i| i.title.clone())
                .ok_or_else(|| {
                    ArtifactError::not_found(format!("work item {item} not found in this Space"))
                })?;
            return Ok(work_item_folder(&title, item));
        }
        Ok(match chat_id {
            Some(chat) => chat_folder(chat),
            None => SPACE_FOLDER.to_owned(),
        })
    }

    // ── recording ───────────────────────────────────────────────────────────

    /// Publish or import one file: copy it into the scope's folder, snapshot
    /// a revision when the content changed, write the row, and pin it when
    /// asked. Idempotent per `operation_id`.
    pub fn record(&self, request: PublishRequest) -> Outcome<ArtifactPublishReply> {
        self.record_with_receipt(request).map(|(reply, _)| reply)
    }

    /// [`Self::record`], and the id of the revision this very invocation
    /// inserted, if it did: `None` for a replay of an operation already
    /// recorded and for an unchanged document, `Some` only from the serialized
    /// branch that pushes a Manager-stamped revision for its writer. The reply
    /// is the same either way.
    pub(crate) fn record_with_receipt(
        &self,
        request: PublishRequest,
    ) -> Outcome<(ArtifactPublishReply, Option<u32>)> {
        let space = self.local_space(&request.space_id)?;
        let title = clean_title(&request.title);
        if title.is_empty() {
            return Err(ArtifactError::invalid("title is empty"));
        }
        let role = request
            .role
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(|r| {
                r.chars()
                    .take(artifact_limits::MAX_ROLE_CHARS)
                    .collect::<String>()
            });
        if !request.source.is_absolute() {
            return Err(ArtifactError::invalid(format!(
                "{} is not an absolute path",
                request.source.display()
            )));
        }
        // A link to either half of a fragment/preview pair opens the
        // fragment: publish the fragment when it exists.
        let mut source = request.source.clone();
        let mut kind = request.kind;
        let source_text = source.to_string_lossy().into_owned();
        if let Some(mast_proto::visualize::HtmlArtifactKind::Preview) =
            mast_proto::visualize::html_artifact_kind(&source_text)
        {
            match mast_proto::visualize::fragment_sibling(&source_text) {
                Some(fragment) if Path::new(&fragment).is_file() => {
                    source = PathBuf::from(fragment);
                    kind = Some(ArtifactKind::HtmlFragment);
                }
                _ => {
                    kind = kind.or(Some(ArtifactKind::HtmlPage));
                }
            }
        }
        let kind = kind
            .filter(|k| *k != ArtifactKind::Unknown)
            .unwrap_or_else(|| ArtifactKind::from_path(&source.to_string_lossy()));
        let bytes = read_file(&source)?;
        if !kind.is_binary() && std::str::from_utf8(&bytes).is_err() {
            return Err(ArtifactError::invalid(format!(
                "{} is not UTF-8 text (kind {})",
                source.display(),
                kind.as_str()
            )));
        }
        if kind == ArtifactKind::DecisionSheet {
            mast_proto::decision_sheet::DecisionSheet::parse(std::str::from_utf8(&bytes).expect("validated UTF-8"))
                .map_err(|e| ArtifactError::invalid(format!("invalid decision sheet: {e}")))?;
        }
        if kind == ArtifactKind::Plan {
            let plan = mast_proto::plan::Plan::parse(std::str::from_utf8(&bytes).expect("validated UTF-8"))
                .map_err(|e| ArtifactError::invalid(format!("invalid plan: {e}")))?;
            if let Some(sheet_ref) = plan.sheet.as_ref() {
                let id = sheet_ref.r#ref.strip_prefix("mast-artifact:").unwrap_or("");
                if let Some(sheet_artifact) = self.workspace().artifact(id)
                    && sheet_artifact.space_id == space.id
                    && sheet_artifact.kind == ArtifactKind::DecisionSheet
                    && sheet_artifact.current_revision as u64 == sheet_ref.rev
                    && sheet_artifact.archived_at.is_none()
                    && match (&request.work_item_id, sheet_artifact.plan_scope()) {
                        (Some(item), Some(PlanScope::WorkItem(theirs))) => item == theirs,
                        (None, Some(PlanScope::Chat(chat))) => request.chat_id.as_deref() == Some(chat),
                        _ => false,
                    }
                    && let Ok(sheet_bytes) = self.current_bytes(&sheet_artifact)
                    && let Ok(sheet_text) = std::str::from_utf8(&sheet_bytes)
                    && let Ok(mut sheet) = mast_proto::decision_sheet::DecisionSheet::parse(sheet_text) {
                        sheet.apply_decisions(&sheet_artifact.decisions);
                        plan.validate_sheet(&sheet).map_err(ArtifactError::invalid)?;
                    }
            }
        }
        let manifest = if kind == ArtifactKind::Options {
            Some(OptionsManifest::parse(&String::from_utf8_lossy(&bytes))?)
        } else {
            None
        };
        let work_item_id = request.work_item_id.clone();
        let scope_chat = if work_item_id.is_some() {
            None
        } else {
            request.chat_id.as_deref()
        };
        let id = artifact_id(
            &space.id,
            work_item_id.as_deref(),
            scope_chat,
            &title,
            role.as_deref(),
        );
        let hash = content_hash(&bytes);

        let mut seen = lock(&self.inner.gate);
        let existing = self.workspace().artifact(&id);
        if let (Some(existing), Some(op)) = (&existing, &request.operation_id)
            && let Some(revision) = existing
                .revisions
                .iter()
                .find(|r| r.op.as_deref() == Some(op.as_str()))
        {
            return Ok((
                ArtifactPublishReply {
                    artifact_id: id.clone(),
                    revision: revision.id,
                    url: existing.url(),
                    stored_path: existing.stored_path.clone(),
                    changed: true,
                },
                None,
            ));
        }
        if let Some(existing) = &existing
            && existing.device_id != self.device_id()
        {
            return Err(ArtifactError::new(
                ArtifactErrorCode::WrongDevice,
                format!("artifact {id} lives on device {}", existing.device_id),
            ));
        }
        if let Some(base) = request.expected_base {
            let current = existing.as_ref().map_or(0, |view| view.current_revision);
            if current != base {
                return Err(ArtifactError::new(
                    ArtifactErrorCode::Stale,
                    format!("the artifact is now at revision {current}, not {base}"),
                ));
            }
        }
        let now = now_ms();
        let mut view = match existing.clone() {
            Some(view) => view,
            None => {
                let canonical = self.canonical_root(&space, work_item_id.as_deref());
                ensure_excluded(&canonical)?;
                let folder =
                    self.folder_for(&space, work_item_id.as_deref(), request.chat_id.as_deref())?;
                let dir = self.artifact_dir(&space.id, &canonical, &folder);
                let mut name = file_name_of(&source)?;
                let taken = self
                    .workspace()
                    .artifacts_of_space(&space.id)
                    .into_iter()
                    .any(|a| {
                        a.folder == folder
                            && Path::new(&a.stored_path)
                                .file_name()
                                .and_then(|n| n.to_str())
                                == Some(name.as_str())
                    });
                if taken {
                    name = tagged_file_name(&name, &id[..6]);
                }
                ArtifactView {
                    id: id.clone(),
                    space_id: space.id.clone(),
                    device_id: self.device_id().to_owned(),
                    work_item_id: work_item_id.clone(),
                    chat_id: request.chat_id.clone(),
                    title: title.clone(),
                    kind,
                    role: role.clone(),
                    folder,
                    stored_path: dir.join(name).to_string_lossy().into_owned(),
                    origin_path: Some(request.source.to_string_lossy().into_owned()),
                    created_at: now,
                    updated_at: now,
                    ..ArtifactView::default()
                }
            }
        };
        let stored = PathBuf::from(&view.stored_path);
        let dir = stored
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| ArtifactError::invalid("stored path has no folder"))?;

        let manager_write = request.by.kind == WorkOutlineActorKind::Agent
            && role.as_deref().is_some_and(mast_proto::is_manager_status_role);
        let manager_stamp = self.manager_stamp(&request, role.as_deref());
        if manager_write && manager_stamp.is_none() {
            return Err(ArtifactError::invalid("the Manager role changed before the status was recorded"));
        }
        // Manager status content is written under the registry ownership guard below.
        if !manager_write && source != stored {
            let current = std::fs::read(&stored).ok();
            if current.as_deref() != Some(bytes.as_slice()) {
                write_atomic(&stored, &bytes)?;
            }
        }
        // A fragment's standalone preview travels with it.
        if kind == ArtifactKind::HtmlFragment
            && let Some(preview) = mast_proto::visualize::preview_sibling(&source.to_string_lossy())
            && Path::new(&preview).is_file()
        {
            let stored_preview =
                mast_proto::visualize::preview_sibling(&view.stored_path).map(PathBuf::from);
            if let Some(stored_preview) = stored_preview {
                if Path::new(&preview) != stored_preview {
                    let preview_bytes = read_file(&self.authorize_source(Path::new(&preview))?)?;
                    write_atomic(&stored_preview, &preview_bytes)?;
                }
                view.preview_path = Some(stored_preview.to_string_lossy().into_owned());
            }
        }
        // An options manifest's fragments are copied next to it.
        let mut companion_hashes = std::collections::BTreeMap::<String, String>::new();
        let mut companion_bytes: Vec<(String, Vec<u8>)> = Vec::new();
        if let Some(manifest) = &manifest {
            let source_dir = source.parent().unwrap_or(Path::new("/"));
            let mut companions = Vec::new();
            for option in &manifest.options {
                if !is_safe_relative_path(&option.path) {
                    continue;
                }
                let from = source_dir.join(&option.path);
                let to = dir.join(&option.path);
                let companion = read_file(&self.authorize_source(&from)?)?;
                if from != to {
                    write_atomic(&to, &companion)?;
                }
                companion_hashes.insert(option.path.clone(), content_hash(&companion));
                companion_bytes.push((content_hash(&companion), companion));
                companions.push(option.path.clone());
            }
            view.companions = companions;
        }

        // An options revision is its manifest plus its fragments: a fragment
        // edit under an unchanged manifest is a new revision too. Revisions
        // recorded before fragments were snapshotted have no index; they are
        // backfilled, never treated as changed.
        let current_index = view
            .current()
            .and_then(|r| self.read_companion_index(&id, r.id));
        let companions_changed = manifest.is_some()
            && current_index
                .as_ref()
                .is_some_and(|index| *index != companion_hashes);
        // A current Manager can attest to bytes written by an untrusted editor
        // even when those bytes already match the stored file.
        let needs_manager_attestation = manager_stamp.is_some()
            && view.current().is_some_and(|revision| !crate::briefing::manager_provenance(&view, revision));
        let changed = view.current().map(|r| r.hash.as_str()) != Some(hash.as_str())
            || companions_changed || needs_manager_attestation;
        if manifest.is_some()
            && !changed
            && current_index.is_none()
            && let Some(current) = view.current()
        {
            for (companion_hash, companion) in &companion_bytes {
                self.store_companion_snapshot(&id, companion_hash, companion)?;
            }
            self.write_companion_index(&id, current.id, &companion_hashes)?;
        }
        let mut inserted = None;
        if changed {
            self.store_snapshot(&id, &hash, &bytes)?;
            let next = view
                .revisions
                .iter()
                .map(|r| r.id)
                .max()
                .unwrap_or(0)
                .max(view.current_revision)
                + 1;
            let stamped_for_writer = manager_stamp.as_ref().is_some_and(|stamp|
                Some(stamp.chat_id.as_str()) == request.by.chat_id.as_deref());
            view.revisions.insert(
                0,
                ArtifactRevision {
                    id: next,
                    hash: hash.clone(),
                    note: clean_note(&request.note),
                    at: now,
                    by: request.by.clone(),
                    size_bytes: bytes.len() as u64,
                    op: request.operation_id.clone(),
                    scheduled_task: self.run_stamp(&request.by),
                    manager_status: manager_stamp.clone(),
                },
            );
            if manifest.is_some() {
                for (companion_hash, companion) in &companion_bytes {
                    self.store_companion_snapshot(&id, companion_hash, companion)?;
                }
                self.write_companion_index(&id, next, &companion_hashes)?;
            }
            view.current_revision = next;
            inserted = stamped_for_writer.then_some(next);
        }
        view.kind = kind;
        view.title = title;
        view.archived_at = None;
        let before = existing.as_ref();
        let update_row = changed || before != Some(&view);
        if update_row { view.updated_at = now; }
        if manager_write {
            let stamp = manager_stamp.as_ref().expect("checked above");
            let item = request.work_item_id.as_deref().expect("manager stamp has item");
            let hook = lock(&self.inner.manager_publish_hook).clone();
            if let Some(hook) = hook { hook(); }
            let commit_hook = lock(&self.inner.manager_commit_hook).clone();
            view = self.workspace().commit_manager_status(item, &stamp.chat_id, &stamp.role_id, |doc| {
                if let Some(hook) = &commit_hook { hook("guarded"); }
                let previous = std::fs::read(&stored).ok();
                let wrote = source != stored && previous.as_deref() != Some(bytes.as_slice());
                if wrote { write_atomic(&stored, &bytes).map_err(|e| e.to_string())?; }
                let result = if commit_hook.as_ref().is_some_and(|hook| hook("before_row")) {
                    Err("injected Manager status registry failure".to_owned())
                } else if update_row { doc.put_artifact(&view).map_err(|e| e.to_string()) } else { Ok(view.clone()) };
                if result.is_err() && wrote {
                    let restored = match previous {
                        Some(bytes) => write_atomic(&stored, &bytes).map_err(|e| e.to_string()),
                        None => std::fs::remove_file(&stored).map_err(|e| e.to_string()),
                    };
                    if let Err(error) = restored { return Err(format!("status registry write failed and file rollback failed: {error}")); }
                }
                result
            }).map_err(ArtifactError::invalid)?;
        } else if update_row {
            view = self.workspace().put_artifact(&view).map_err(|e| ArtifactError::io(e.to_string()))?;
        }
        if request.pin_as_plan && !view.pinned_as_plan {
            self.workspace()
                .set_artifact_pin(&id, true)
                .map_err(|e| ArtifactError::io(e.to_string()))?;
        }
        // Mast's own write is not an external edit.
        let meta = std::fs::metadata(&stored).ok();
        seen.insert(
            view.stored_path.clone(),
            (
                meta.as_ref().and_then(|m| m.modified().ok()),
                meta.map_or(0, |m| m.len()),
                hash.clone(),
            ),
        );
        if changed {
            let hook = lock(&self.inner.revision_published_hook).clone();
            if let Some(hook) = hook {
                hook(&id, &hash);
            }
        }
        Ok((
            ArtifactPublishReply {
                url: view.url(),
                artifact_id: id,
                revision: view.current_revision,
                stored_path: view.stored_path,
                changed,
            },
            inserted,
        ))
    }

    // ── watcher ─────────────────────────────────────────────────────────────

    /// One watcher pass over this device's stored files: a content change
    /// Mast did not make becomes a revision noted "edited without a note".
    /// Returns how many revisions it recorded.
    pub fn scan_external_edits(&self) -> usize {
        let mut seen = lock(&self.inner.gate);
        let mut recorded = 0;
        for (id, stored_path) in self.watch_files() {
            let Ok(meta) = std::fs::metadata(&stored_path) else {
                continue;
            };
            let stamp = (meta.modified().ok(), meta.len());
            if let Some((mtime, size, _)) = seen.get(&stored_path)
                && (*mtime, *size) == stamp
            {
                continue;
            }
            // Only a file that moved pays for decoding its row.
            let Some(mut view) = self.workspace().artifact(&id) else {
                continue;
            };
            if view.device_id != self.device_id() || view.archived_at.is_some() {
                continue;
            }
            let Ok(bytes) = read_file(Path::new(&view.stored_path)) else {
                continue;
            };
            let hash = content_hash(&bytes);
            seen.insert(view.stored_path.clone(), (stamp.0, stamp.1, hash.clone()));
            if view.current().map(|r| r.hash.as_str()) == Some(hash.as_str()) {
                continue;
            }
            if self.store_snapshot(&view.id, &hash, &bytes).is_err() {
                continue;
            }
            let now = now_ms();
            let next = view
                .current_revision
                .max(view.revisions.iter().map(|r| r.id).max().unwrap_or(0))
                + 1;
            view.revisions.insert(
                0,
                ArtifactRevision {
                    id: next,
                    hash,
                    note: EDITED_WITHOUT_NOTE.to_owned(),
                    at: now,
                    by: WorkOutlineActor {
                        kind: WorkOutlineActorKind::System,
                        device_id: self.device_id().to_owned(),
                        chat_id: None,
                        message_id: None,
                    },
                    size_bytes: bytes.len() as u64,
                    op: None,
                    scheduled_task: None,
                    manager_status: None,
                },
            );
            view.current_revision = next;
            view.updated_at = now;
            match self.workspace().put_artifact(&view) {
                Ok(_) => recorded += 1,
                Err(error) => {
                    tracing::warn!(artifact = %view.id, %error, "artifact watcher write failed")
                }
            }
        }
        recorded
    }

    /// This device's live artifacts as `(id, stored path)`, rebuilt only when the
    /// artifact rows changed.
    fn watch_files(&self) -> Vec<(String, String)> {
        // Generation first: a change landing during the rebuild leaves the stored
        // generation stale, so the next poll rebuilds again.
        let generation = self.workspace().artifacts_generation();
        let mut index = lock(&self.inner.watch_index);
        if let Some((built_at, files)) = index.as_ref()
            && *built_at == generation
        {
            return files.clone();
        }
        let files: Vec<(String, String)> = self
            .workspace()
            .all_artifacts()
            .into_iter()
            .filter(|view| view.device_id == self.device_id() && view.archived_at.is_none())
            .map(|view| (view.id, view.stored_path))
            .collect();
        self.inner
            .watch_index_builds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *index = Some((generation, files.clone()));
        files
    }

    /// Times the watcher decoded all artifact rows (budget test).
    pub fn watch_index_builds(&self) -> u64 {
        self.inner
            .watch_index_builds
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Poll stored files every [`WATCH_INTERVAL`] for the process lifetime.
    pub fn spawn_watch_loop(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(WATCH_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let service = service.clone();
                let _ = tokio::task::spawn_blocking(move || service.scan_external_edits()).await;
            }
        });
    }

    // ── reads ───────────────────────────────────────────────────────────────

    /// `ArtifactContent` on the owning device.
    pub fn content(&self, params: &ArtifactContentParams) -> Outcome<ArtifactContentReply> {
        let artifact = self.local_artifact(&params.artifact_id)?;
        let stored = PathBuf::from(&artifact.stored_path);
        if let Some(companion) = params.companion.as_deref() {
            let dir = stored.parent().unwrap_or(Path::new("/"));
            let preview_name = artifact
                .preview_path
                .as_deref()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|n| n.to_str());
            let allowed = is_safe_relative_path(companion)
                && (artifact.companions.iter().any(|c| c == companion)
                    || preview_name == Some(companion));
            if !allowed {
                return Err(ArtifactError::not_found(format!(
                    "{companion:?} is not a companion of this artifact"
                )));
            }
            let path = dir.join(companion);
            let kind = ArtifactKind::from_path(companion);
            if let Some(number) = params.revision
                && artifact.revision(number).is_none()
            {
                return Err(ArtifactError::not_found(format!(
                    "revision {number} of artifact {} is not kept",
                    artifact.id
                )));
            }
            if let Some(number) = params.revision
                && number != artifact.current_revision
                && preview_name != Some(companion)
            {
                // A past revision's option file comes from its snapshot index.
                let hash = self
                    .read_companion_index(&artifact.id, number)
                    .and_then(|index| index.get(companion).cloned())
                    .ok_or_else(|| {
                        ArtifactError::not_found(format!(
                            "option file {companion:?} was not saved with revision {number} \
                             (it predates per-revision option files)"
                        ))
                    })?;
                let bytes = std::fs::read(self.companion_snapshot_path(&artifact.id, &hash))
                    .map_err(|_| {
                        ArtifactError::not_found(format!(
                            "the snapshot of {companion:?} at revision {number} is missing on this device"
                        ))
                    })?;
                return Ok(encode_reply(&artifact, kind, number, &path, bytes));
            }
            let bytes = read_file(&path)?;
            let revision = params.revision.unwrap_or(0);
            return Ok(encode_reply(&artifact, kind, revision, &path, bytes));
        }
        let (revision, mut bytes) = match params.revision {
            Some(number) => {
                let revision = artifact.revision(number).ok_or_else(|| {
                    ArtifactError::not_found(format!(
                        "revision {number} of artifact {} is not kept",
                        artifact.id
                    ))
                })?;
                let bytes = std::fs::read(self.snapshot_path(&artifact.id, &revision.hash))
                    .or_else(|_| {
                        std::fs::read(&stored).and_then(|bytes| {
                            if content_hash(&bytes) == revision.hash {
                                Ok(bytes)
                            } else {
                                Err(std::io::Error::other("snapshot missing"))
                            }
                        })
                    })
                    .map_err(|_| {
                        ArtifactError::not_found(format!(
                            "the snapshot of revision {number} is missing on this device"
                        ))
                    })?;
                (number, bytes)
            }
            None => match read_file(&stored) {
                Ok(bytes) => {
                    let hash = content_hash(&bytes);
                    let revision = match artifact.current() {
                        Some(current) if current.hash == hash => current.id,
                        _ => 0,
                    };
                    (revision, bytes)
                }
                Err(error) => {
                    let current = artifact.current().ok_or(error)?;
                    let bytes = std::fs::read(self.snapshot_path(&artifact.id, &current.hash))
                        .map_err(|e| io_error("read snapshot of", &stored, e))?;
                    (current.id, bytes)
                }
            },
        };
        if artifact.kind == ArtifactKind::Review
            && let Some(chat_id) = artifact.chat_id.as_deref()
            && let Ok(mut review) = serde_json::from_slice::<mast_proto::ReviewSidecar>(&bytes)
        {
            self.normalize_review_hashes(chat_id, &mut review);
            if let Ok(normalized) = serde_json::to_vec(&review) {
                bytes = normalized;
            }
        }
        Ok(encode_reply(
            &artifact,
            artifact.kind,
            revision,
            &stored,
            bytes,
        ))
    }

    /// The current text of an artifact (stored file, else the current
    /// snapshot).
    pub(crate) fn current_bytes(&self, artifact: &ArtifactView) -> Outcome<Vec<u8>> {
        read_file(Path::new(&artifact.stored_path)).or_else(|error| {
            let current = artifact.current().ok_or(error)?;
            std::fs::read(self.snapshot_path(&artifact.id, &current.hash))
                .map_err(|e| io_error("read snapshot of", Path::new(&artifact.stored_path), e))
        })
    }

    /// The last immutable review revision for this chat and SHA available
    /// when the verdict was saved. Later publishes cannot change its yield.
    pub(crate) fn review_at_verdict(
        &self,
        space_id: &str,
        chat_id: &str,
        reviewed_sha: &str,
        at: i64,
    ) -> Option<mast_proto::ReviewSidecar> {
        let artifacts = self.workspace().artifacts_of_space(space_id);
        let mut revisions: Vec<_> = artifacts.iter()
            .filter(|artifact| {
                artifact.kind == ArtifactKind::Review
                    && artifact.chat_id.as_deref() == Some(chat_id)
            })
            .flat_map(|artifact| artifact.revisions.iter()
                .filter(|revision| revision.at > 0 && revision.at <= at)
                .map(move |revision| (artifact, revision)))
            .collect();
        revisions.sort_by(|(left, l), (right, r)| (r.at, r.id, &right.id).cmp(&(l.at, l.id, &left.id)));
        revisions.into_iter().find_map(|(artifact, revision)| {
            if revision.hash.len() != 64 || !revision.hash.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let bytes = std::fs::read(self.snapshot_path(&artifact.id, &revision.hash)).ok()?;
            if content_hash(&bytes) != revision.hash {
                return None;
            }
            let review: mast_proto::ReviewSidecar = serde_json::from_slice(&bytes).ok()?;
            let head = match &review.target {
                Some(mast_proto::ReviewTarget::Branch { head_sha, .. }
                   | mast_proto::ReviewTarget::PullRequest { head_sha, .. }) => head_sha,
                None => &review.pr.head_sha,
            };
            head.eq_ignore_ascii_case(reviewed_sha).then_some(review)
        })
    }

    /// The stamp for a Manager status revision: only when an agent chat that is
    /// the current holder of the Manager role of the item publishes the status
    /// role. `None` for any other writer or role.
    fn manager_stamp(
        &self,
        request: &PublishRequest,
        role: Option<&str>,
    ) -> Option<mast_proto::ManagerStatusStamp> {
        if request.by.kind != WorkOutlineActorKind::Agent
            || !role.is_some_and(mast_proto::is_manager_status_role)
        {
            return None;
        }
        let chat_id = request.by.chat_id.as_deref()?;
        let item = request.work_item_id.as_deref()?;
        let held = self.workspace().standing_role(mast_proto::StandingRoleKind::Manager, item)?;
        (held.current_chat_id.as_deref() == Some(chat_id)).then(|| mast_proto::ManagerStatusStamp {
            role_id: held.id,
            chat_id: chat_id.to_owned(),
        })
    }

    /// The task key to stamp on a revision published by a Background scheduled
    /// run; `None` for any other writer.
    fn run_stamp(&self, by: &WorkOutlineActor) -> Option<String> {
        if by.kind != WorkOutlineActorKind::Agent {
            return None;
        }
        let info = self
            .workspace()
            .chat(by.chat_id.as_deref()?)
            .ok()
            .flatten()?
            .scheduled_task_info
            .filter(|info| info.output == mast_proto::ScheduledTaskOutput::Background)?;
        mast_proto::ScheduledRunResults::key_of_role(&mast_proto::ScheduledRunResults::role_for(
            &info.task_id,
        ))
    }

    /// Stamp the revisions that Background scheduled runs published before
    /// stamps existed, while their publishing chat still proves it, so the
    /// provenance outlives that chat. Only artifacts this device owns are
    /// rewritten. `chat` limits it to that chat's revisions. Never called from
    /// a read: reads leave the registry untouched. Returns how many artifacts
    /// were rewritten, or the first write that failed (later ones are not
    /// attempted, and a retry resumes where it stopped).
    pub(crate) fn backfill_run_stamps(&self, chat: Option<&str>) -> Outcome<usize> {
        let artifacts = self.workspace().all_artifacts();
        let pending: Vec<String> = artifacts
            .into_iter()
            .filter(|a| a.device_id == self.device_id() && a.archived_at.is_none())
            .filter(|a| {
                a.role
                    .as_deref()
                    .is_some_and(mast_proto::ScheduledRunResults::is_results_role)
            })
            .filter(|a| {
                a.revisions.iter().any(|r| {
                    r.scheduled_task.is_none()
                        && r.by.kind == WorkOutlineActorKind::Agent
                        && chat.is_none_or(|chat| r.by.chat_id.as_deref() == Some(chat))
                })
            })
            .map(|a| a.id)
            .collect();
        let mut written = 0;
        for id in pending {
            let _gate = lock(&self.inner.gate);
            let Some(mut view) = self.workspace().artifact(&id) else {
                continue;
            };
            let Some(key) = view
                .role
                .as_deref()
                .map(mast_proto::ScheduledRunResults::normalize_role)
                .and_then(|role| mast_proto::ScheduledRunResults::key_of_role(&role))
            else {
                continue;
            };
            let mut changed = false;
            for revision in view
                .revisions
                .iter_mut()
                .filter(|r| r.scheduled_task.is_none())
                .filter(|r| chat.is_none_or(|chat| r.by.chat_id.as_deref() == Some(chat)))
            {
                if self.run_stamp(&revision.by).as_deref() == Some(key.as_str()) {
                    revision.scheduled_task = Some(key.clone());
                    changed = true;
                }
            }
            if changed {
                if self.inner.fail_stamp_writes.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(ArtifactError::io("provenance stamp write failed (injected)"));
                }
                self.workspace()
                    .put_artifact(&view)
                    .map_err(|e| ArtifactError::io(e.to_string()))?;
                written += 1;
            }
        }
        Ok(written)
    }

    /// Stamp what `chat` published before the chat is deleted, since the stamp
    /// is what keeps a pre-stamp result readable afterwards.
    /// An error means a stamp could not be written, and the caller must not
    /// delete the chat.
    pub(crate) fn stamp_chat_publications(&self, chat_id: &str) -> Outcome<()> {
        self.backfill_run_stamps(Some(chat_id)).map(drop)
    }

    /// Run [`Self::backfill_run_stamps`] for every chat once the registry has
    /// joined its room: before that, chats and artifacts may not all be here
    /// yet. With no edge configured the registry is complete at once.
    pub fn spawn_backfill_run_stamps(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                if !service.workspace().registry_synced() {
                    continue;
                }
                let attempt = service.clone();
                match tokio::task::spawn_blocking(move || attempt.backfill_run_stamps(None)).await {
                    Ok(Ok(_)) => break,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "run stamp backfill failed; will retry");
                    }
                    Err(_) => break,
                }
            }
        });
    }

    /// The bytes of the newest revision exactly as recorded: its stored
    /// snapshot, else the live file when that still hashes to the revision.
    /// Never a newer file paired with an older revision's metadata.
    pub(crate) fn revision_bytes(&self, artifact: &ArtifactView) -> Outcome<Vec<u8>> {
        let current = artifact
            .current()
            .ok_or_else(|| ArtifactError::not_found("the artifact has no revisions"))?;
        if let Ok(bytes) = std::fs::read(self.snapshot_path(&artifact.id, &current.hash)) {
            return Ok(bytes);
        }
        let live = read_file(Path::new(&artifact.stored_path))?;
        if content_hash(&live) == current.hash {
            Ok(live)
        } else {
            Err(ArtifactError::not_found("the revision's content is not available"))
        }
    }

    fn normalize_review_hashes(&self, chat_id: &str, review: &mut mast_proto::ReviewSidecar) {
        let checkout = match &review.target {
            Some(mast_proto::ReviewTarget::Branch { checkout_path, .. }) => checkout_path.clone(),
            _ => None,
        }
        .or_else(|| {
            self.workspace()
                .chat_diff_targets(chat_id)
                .ok()
                .flatten()
                .and_then(|row| {
                    row.ref_targets
                        .into_iter()
                        .find(|target| {
                            target.pr_number == Some(review.pr.number)
                                && target
                                    .pr_url
                                    .as_deref()
                                    .and_then(crate::work_outline_pr_links::pull_request_from_url)
                                    .is_some_and(|pr| {
                                        review.pr.repo.eq_ignore_ascii_case(&format!(
                                            "{}/{}",
                                            pr.owner, pr.repo
                                        ))
                                    })
                        })
                        .map(|target| target.path)
                        .or(row.selected)
                })
        })
        .or_else(|| {
            self.workspace()
                .chat(chat_id)
                .ok()
                .flatten()
                .and_then(|chat| chat.cwd)
        });
        if let Some(checkout) = checkout {
            let head = review.pr.head_sha.clone();
            let mut normalized = review.clone();
            // Only restamp hashes: a stored review whose anchors would now be
            // moved or dropped is shown as stored.
            if crate::review_sidecar::validate_review(Path::new(&checkout), &mut normalized, &head)
                .is_ok_and(|warnings| warnings.is_empty())
            {
                *review = normalized;
            }
        }
    }

    /// The questions in the artifact's current revision, read from its
    /// stored snapshot (falling back to the file) and cached by revision
    /// hash. Empty for kinds without questions or unreadable content.
    pub(crate) fn plan_questions(&self, artifact: &ArtifactView) -> Vec<mast_proto::PlanQuestion> {
        let Some(current) = artifact.current() else {
            return Vec::new();
        };
        // Structured plan questions refer to sheet rows. Their state can
        // change without a plan revision, so do not use the plan-hash cache.
        if artifact.kind == ArtifactKind::Plan {
            let bytes = std::fs::read(self.snapshot_path(&artifact.id, &current.hash))
                .ok().or_else(|| self.current_bytes(artifact).ok()).unwrap_or_default();
            let source = String::from_utf8_lossy(&bytes);
            let mut questions = extract_plan_questions(artifact.kind, &source);
            if let Ok(plan) = mast_proto::plan::Plan::parse(&source)
                && let Some(reference) = plan.sheet.as_ref().and_then(|sheet| mast_proto::artifacts::strip_artifact_scheme(&sheet.r#ref))
                && let Some(sheet) = self.workspace().artifact(reference)
                && sheet.space_id == artifact.space_id && sheet.work_item_id == artifact.work_item_id
                && sheet.kind == ArtifactKind::DecisionSheet && sheet.archived_at.is_none()
                && let Ok(bytes) = self.current_bytes(&sheet)
                && let Ok(text) = std::str::from_utf8(&bytes)
                && let Ok(document) = mast_proto::decision_sheet::DecisionSheet::parse(text) {
                let rows = document.decision_rows();
                for (question, source) in questions.iter_mut().zip(plan.questions.unwrap_or_default()) {
                    if rows.iter().find(|row| row.id == source.row).is_some_and(|row| {
                        row.status.state != "open" || sheet.decisions.iter().any(|decision| decision.row_id == row.id && decision.revision == sheet.current_revision)
                    }) {
                        question.status = mast_proto::PlanQuestionStatus::Resolved;
                    }
                }
            }
            return questions;
        }
        if let Some((hash, questions)) = lock(&self.inner.questions).get(&artifact.id)
            && *hash == current.hash
        {
            return questions.clone();
        }
        let bytes = std::fs::read(self.snapshot_path(&artifact.id, &current.hash))
            .ok()
            .or_else(|| self.current_bytes(artifact).ok())
            .unwrap_or_default();
        let questions = extract_plan_questions(artifact.kind, &String::from_utf8_lossy(&bytes));
        lock(&self.inner.questions).insert(
            artifact.id.clone(),
            (current.hash.clone(), questions.clone()),
        );
        questions
    }

    pub(crate) fn plan_questions_at_revision(&self, artifact: &ArtifactView, revision: u32) -> Option<Vec<mast_proto::PlanQuestion>> {
        let revision = artifact.revisions.iter().find(|entry| entry.id == revision)?;
        let bytes = std::fs::read(self.snapshot_path(&artifact.id, &revision.hash)).ok()?;
        Some(extract_plan_questions(artifact.kind, &String::from_utf8_lossy(&bytes)))
    }

    pub(crate) fn plan_sheet_revision(&self, artifact: &ArtifactView) -> Option<u32> {
        if artifact.kind != ArtifactKind::Plan { return None; }
        let bytes = self.current_bytes(artifact).ok()?;
        let plan = mast_proto::plan::Plan::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
        let reference = plan.sheet?.r#ref;
        let id = mast_proto::artifacts::strip_artifact_scheme(&reference)?;
        let sheet = self.workspace().artifact(id)?;
        (sheet.space_id == artifact.space_id && sheet.work_item_id == artifact.work_item_id
            && sheet.kind == ArtifactKind::DecisionSheet && sheet.archived_at.is_none()).then_some(sheet.current_revision)
    }

    /// Start of the current uninterrupted open interval for a question.
    pub(crate) fn question_opened_at(&self, artifact: &ArtifactView, id: &str) -> (u32, i64) {
        let mut start = (artifact.current_revision, artifact.current().map_or(artifact.created_at, |revision| revision.at));
        let mut boundary = false;
        for revision in &artifact.revisions {
            let Some(questions) = self.plan_questions_at_revision(artifact, revision.id) else { return (1, artifact.created_at); };
            if !questions.iter().any(|question| question.id.eq_ignore_ascii_case(id)
                && question.status == mast_proto::PlanQuestionStatus::Open) { boundary = true; break; }
            start = (revision.id, revision.at);
        }
        if !boundary && artifact.revisions.last().is_none_or(|revision| revision.id > 1) {
            return (1, artifact.created_at);
        }
        start
    }

    pub(crate) fn current_plan_answers(&self, artifact: &ArtifactView) -> Vec<mast_proto::ArtifactQuestionAnswer> {
        let mut starts: std::collections::HashMap<String, u32> = artifact.answers.iter()
            .map(|answer| (answer.id.to_ascii_uppercase(), artifact.current_revision)).collect();
        let mut pending: std::collections::HashSet<String> = starts.keys().cloned().collect();
        let mut incomplete = artifact.revisions.is_empty();
        for revision in &artifact.revisions {
            if pending.is_empty() { break; }
            let Some(questions) = self.plan_questions_at_revision(artifact, revision.id) else { incomplete = true; break; };
            pending.retain(|id| {
                if questions.iter().any(|q| q.id.eq_ignore_ascii_case(id) && q.status == mast_proto::PlanQuestionStatus::Open) {
                    starts.insert(id.clone(), revision.id);
                    true
                } else { false }
            });
        }
        if incomplete || artifact.revisions.last().is_some_and(|revision| revision.id > 1) {
            for id in &pending { starts.insert(id.clone(), 1); }
        }
        artifact.answers.iter().filter(|answer| answer.revision >= starts[&answer.id.to_ascii_uppercase()]).cloned().collect()
    }

    /// `ArtifactDrift`: commits made after the artifact's latest revision on
    /// the checkouts the work item's chats work in (their cwd and bound diff
    /// targets). Checkouts on the repository's main / master branch are
    /// skipped: their history is everyone's, not this work's.
    pub fn drift(&self, artifact_id: &str) -> Outcome<mast_proto::ArtifactDriftReply> {
        let artifact = self.local_artifact(artifact_id)?;
        let since = artifact
            .revisions
            .first()
            .map_or(artifact.updated_at, |r| r.at);
        let mut reply = mast_proto::ArtifactDriftReply {
            artifact_id: artifact.id.clone(),
            since,
            ..Default::default()
        };
        let Some(item) = artifact.work_item_id.clone() else {
            return Ok(reply);
        };
        let outline = crate::work_outline::WorkOutlineService::new(self.workspace().clone());
        let mut paths: Vec<PathBuf> = Vec::new();
        for assignment in outline
            .snapshot(&artifact.space_id)
            .assignments
            .iter()
            .filter(|a| a.work_item_id.as_deref() == Some(item.as_str()))
        {
            if let Ok(Some(chat)) = self.workspace().chat(&assignment.chat_id)
                && let Some(cwd) = chat.cwd
            {
                paths.push(PathBuf::from(cwd));
            }
            if let Ok(Some(row)) = self.workspace().chat_diff_targets(&assignment.chat_id) {
                paths.extend(row.targets.iter().map(|t| PathBuf::from(&t.path)));
            }
        }
        let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let after = (since / 1000).to_string();
        for path in paths {
            let Some(top) = git(&path, &["rev-parse", "--show-toplevel"]).map(PathBuf::from) else {
                continue;
            };
            if !seen.insert(canonical(&top)) {
                continue;
            }
            let branch = git(&top, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
            if matches!(branch.as_str(), "" | "main" | "master" | "HEAD") {
                continue;
            }
            let count: u32 = git(
                &top,
                &["rev-list", "--count", &format!("--after={after}"), "HEAD"],
            )
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
            if count > reply.commits_since {
                reply.commits_since = count;
                reply.branch = Some(branch);
                reply.latest_commit_at = git(&top, &["log", "-1", "--format=%ct"])
                    .and_then(|t| t.parse::<i64>().ok())
                    .map(|t| t * 1000);
            }
        }
        Ok(reply)
    }

    /// `ArtifactAnswerQuestion`: record (or replace) the answer to question
    /// `question_id`. Only the `answers` field is written, from any device;
    /// the owning device's reconcile pass resolves the Required Action.
    pub fn answer_question(
        &self,
        params: &mast_proto::ArtifactAnswerQuestionParams,
        by: WorkOutlineActor,
    ) -> Outcome<mast_proto::ArtifactAnswerQuestionReply> {
        let artifact = self
            .workspace()
            .artifact(&params.artifact_id)
            .ok_or_else(|| {
                ArtifactError::not_found(format!("artifact {} not found", params.artifact_id))
            })?;
        let id = params.question_id.trim().to_ascii_uppercase();
        if !id.starts_with("Q-") || id.len() < 3 {
            return Err(ArtifactError::invalid("question id must look like Q-3"));
        }
        let answer = clean_answer(&params.answer);
        if answer.is_empty() {
            return Err(ArtifactError::invalid("answer must not be empty"));
        }
        self.record_answer(&artifact, &id, answer, by)?;
        Ok(mast_proto::ArtifactAnswerQuestionReply {
            artifact_id: artifact.id,
            question_id: id,
        })
    }

    /// Record a validated batch of plan answers in one registry operation.
    pub fn answer_questions(
        &self,
        params: &mast_proto::artifacts::ArtifactAnswerQuestionsParams,
        by: WorkOutlineActor,
    ) -> Outcome<mast_proto::artifacts::ArtifactAnswerQuestionsReply> {
        use mast_proto::artifacts::{ArtifactQuestionAnswer, PlanQuestionStatus, ArtifactAnswerQuestionsReply};
        use std::collections::HashSet;
        let _gate = lock(&self.inner.gate);
        let artifact = self.workspace().artifact(&params.artifact_id)
            .ok_or_else(|| ArtifactError::not_found("artifact not found"))?;
        if artifact.archived_at.is_some() || artifact.current_revision != params.revision {
            return Err(ArtifactError::invalid("plan revision changed; review the current plan"));
        }
        if params.answers.is_empty() { return Err(ArtifactError::invalid("answer batch is empty")); }
        let questions = self.plan_questions(&artifact);
        let mut ids = HashSet::new();
        let mut sent = Vec::new();
        let at = now_ms();
        for draft in &params.answers {
            let id = draft.question_id.trim().to_ascii_uppercase();
            if !ids.insert(id.clone()) || !questions.iter().any(|question| question.id == id && question.status == PlanQuestionStatus::Open) {
                return Err(ArtifactError::invalid(format!("question {id:?} is not open or is repeated")));
            }
            let answer = clean_answer(&draft.answer);
            if answer.is_empty() { return Err(ArtifactError::invalid("answer must not be empty")); }
            sent.push(ArtifactQuestionAnswer { id, answer, at, revision: params.revision, by: by.clone() });
        }
        let mut answers = artifact.answers.clone();
        answers.retain(|answer| !ids.contains(&answer.id.to_ascii_uppercase()));
        answers.extend(sent.iter().cloned());
        if answers.len() > mast_proto::artifacts::MAX_ANSWERS { return Err(ArtifactError::invalid("too many recorded answers")); }
        let saved = self.workspace().set_artifact_answers_exact(&artifact.id, &answers)
            .map_err(|error| ArtifactError::invalid(format!("could not save answers: {error}")))?;
        if !saved { return Err(ArtifactError::not_found("artifact no longer exists")); }
        Ok(ArtifactAnswerQuestionsReply { artifact_id: artifact.id, answers: sent })
    }

    /// Validate and commit a complete batch in one registry operation.
    pub fn submit_sheet_decisions(
        &self,
        params: &mast_proto::decision_sheet::SubmitSheetDecisionsParams,
    ) -> Outcome<mast_proto::decision_sheet::SubmitSheetDecisionsReply> {
        use mast_proto::decision_sheet::{DecisionSheet, SheetDecision, SubmitSheetDecisionsReply};
        use std::collections::HashSet;
        let _gate = lock(&self.inner.gate);
        let artifact = self
            .workspace()
            .artifact(&params.artifact_id)
            .ok_or_else(|| ArtifactError::not_found("artifact not found"))?;
        if artifact.kind != ArtifactKind::DecisionSheet || artifact.archived_at.is_some() {
            return Err(ArtifactError::invalid(
                "artifact is not an active decision sheet",
            ));
        }
        if artifact.current_revision != params.revision {
            return Err(ArtifactError::invalid(
                "sheet revision changed; review the current sheet",
            ));
        }
        if params.decisions.is_empty() {
            return Err(ArtifactError::invalid("decision batch is empty"));
        }
        let bytes = self.current_bytes(&artifact)?;
        let source = std::str::from_utf8(&bytes)
            .map_err(|_| ArtifactError::invalid("sheet is not UTF-8"))?;
        let sheet = DecisionSheet::parse(source).map_err(ArtifactError::invalid)?;
        let rows = sheet.decision_rows();
        let mut seen = HashSet::new();
        for decision in &params.decisions {
            let row = rows
                .iter()
                .find(|row| row.id == decision.row_id)
                .ok_or_else(|| {
                    ArtifactError::invalid(format!("unknown row {:?}", decision.row_id))
                })?;
            if row.status.state != "open"
                || artifact.decisions.iter().any(|saved| saved.row_id == decision.row_id && saved.revision == artifact.current_revision)
                || !seen.insert(&decision.row_id)
            {
                return Err(ArtifactError::invalid(format!(
                    "row {:?} is not open or is repeated",
                    decision.row_id
                )));
            }
            if decision.outcome == mast_proto::decision_sheet::DecisionOutcome::Option {
                if decision.override_recommendation || !row.options.iter().any(|option| Some(option.id.as_str()) == decision.option_id.as_deref() && Some(option.label.as_str()) == decision.label.as_deref()) {
                    return Err(ArtifactError::invalid("invalid option selection"));
                }
            } else if decision.option_id.is_some() || decision.label.is_some() {
                return Err(ArtifactError::invalid("option fields require an option outcome"));
            }
            if decision.outcome == mast_proto::decision_sheet::DecisionOutcome::Rejected && !row.optional {
                return Err(ArtifactError::invalid("row is not optional"));
            }
            if decision.override_recommendation && (decision.outcome != mast_proto::decision_sheet::DecisionOutcome::Decided || decision.note.as_deref().is_none_or(|s| s.trim().is_empty())) {
                return Err(ArtifactError::invalid("an override requires an answer"));
            }
            if decision
                .note
                .as_ref()
                .is_some_and(|note| note.chars().count() > 600)
            {
                return Err(ArtifactError::invalid(
                    "decision note exceeds 600 characters",
                ));
            }
        }
        let at = now_ms();
        let sent: Vec<SheetDecision> = params
            .decisions
            .iter()
            .map(|draft| SheetDecision {
                row_id: draft.row_id.clone(),
                outcome: draft.outcome,
                option_id: draft.option_id.clone(),
                label: draft.label.clone(),
                override_recommendation: draft.override_recommendation,
                note: draft
                    .note
                    .as_deref()
                    .map(str::trim)
                    .filter(|note| !note.is_empty())
                    .map(str::to_owned),
                at,
                revision: params.revision,
            })
            .collect();
        let mut decisions = artifact.decisions.clone();
        decisions.retain(|decision| !seen.contains(&decision.row_id));
        decisions.extend(sent.iter().cloned());
        let saved = self.workspace()
            .set_artifact_decisions(&artifact.id, &decisions)
            .map_err(|error| {
                ArtifactError::invalid(format!("could not save decisions: {error}"))
            })?;
        if !saved {
            return Err(ArtifactError::not_found("artifact no longer exists"));
        }
        Ok(SubmitSheetDecisionsReply {
            artifact_id: artifact.id,
            decisions: sent,
        })
    }

    /// `ArtifactAddComment`: store a comment on an HTML or Mermaid artifact
    /// (the `comments` field only; the document is never edited).
    pub fn add_comment(
        &self,
        params: &ArtifactAddCommentParams,
        by: WorkOutlineActor,
    ) -> Outcome<ArtifactAddCommentReply> {
        let artifact = self
            .workspace()
            .artifact(&params.artifact_id)
            .ok_or_else(|| {
                ArtifactError::not_found(format!("artifact {} not found", params.artifact_id))
            })?;
        if !kind_supports_comments(artifact.kind) {
            return Err(ArtifactError::invalid(
                "comments are for HTML and Mermaid artifacts",
            ));
        }
        let text = clip_chars(params.text.trim(), MAX_COMMENT_CHARS);
        if text.is_empty() {
            return Err(ArtifactError::invalid("comment text must not be empty"));
        }
        let anchor = params.anchor.cleaned();
        if anchor.is_empty() {
            return Err(ArtifactError::invalid(
                "comment anchor needs an id or quoted text",
            ));
        }
        let quote = match params
            .quote
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
        {
            q if q.is_empty() => anchor.exact.clone(),
            q => q,
        };
        let quote = clip_chars(&quote, MAX_QUOTE_CHARS);
        let mut comments = artifact.comments.clone();
        let comment = ArtifactComment {
            id: next_comment_id(&comments),
            anchor,
            quote,
            text,
            status: CommentStatus::Open,
            revision: artifact.current_revision,
            at: now_ms(),
            by,
            resolved_at: None,
            resolved_by: None,
            addressed_in: None,
        };
        comments.push(comment.clone());
        while comments.len() > MAX_COMMENTS {
            let at = comments.iter().position(|c| !c.is_open()).unwrap_or(0);
            comments.remove(at);
        }
        self.store_comments(&artifact.id, &comments)?;
        Ok(ArtifactAddCommentReply {
            artifact_id: artifact.id,
            comment,
        })
    }

    /// `ArtifactResolveComment`: a person resolves or reopens a comment.
    pub fn resolve_comment(
        &self,
        params: &ArtifactResolveCommentParams,
        _by: WorkOutlineActor,
    ) -> Outcome<ArtifactResolveCommentReply> {
        let artifact = self
            .workspace()
            .artifact(&params.artifact_id)
            .ok_or_else(|| {
                ArtifactError::not_found(format!("artifact {} not found", params.artifact_id))
            })?;
        let id = normalize_comment_id(&params.comment_id)
            .ok_or_else(|| ArtifactError::invalid("comment id must look like C-3"))?;
        let mut comments = artifact.comments.clone();
        let comment = comments
            .iter_mut()
            .find(|c| c.id == id)
            .ok_or_else(|| ArtifactError::not_found(format!("comment {id} not found")))?;
        if params.resolved {
            comment.status = CommentStatus::Resolved;
            comment.resolved_at = Some(now_ms());
            comment.resolved_by = Some("user".to_owned());
        } else {
            comment.status = CommentStatus::Open;
            comment.resolved_at = None;
            comment.resolved_by = None;
            comment.addressed_in = None;
        }
        self.store_comments(&artifact.id, &comments)?;
        Ok(ArtifactResolveCommentReply {
            artifact_id: artifact.id,
            comment_id: id,
            resolved: params.resolved,
        })
    }

    fn store_comments(&self, id: &str, comments: &[ArtifactComment]) -> Outcome<()> {
        self.workspace()
            .set_artifact_comments(id, comments)
            .map_err(|e| ArtifactError::io(e.to_string()))?
            .ok_or_else(|| ArtifactError::not_found(format!("artifact {id} not found")))?;
        Ok(())
    }

    /// Mark the open comments in `ids` resolved by the agent, addressed in
    /// `revision`. Unknown ids are ignored.
    fn mark_comments_addressed(
        &self,
        artifact_id: &str,
        ids: &[String],
        revision: u32,
    ) -> Outcome<()> {
        let Some(artifact) = self.workspace().artifact(artifact_id) else {
            return Ok(());
        };
        let wanted: Vec<String> = ids.iter().filter_map(|i| normalize_comment_id(i)).collect();
        let mut comments = artifact.comments.clone();
        let mut any = false;
        for c in comments
            .iter_mut()
            .filter(|c| c.is_open() && wanted.contains(&c.id))
        {
            c.status = CommentStatus::Resolved;
            c.resolved_at = Some(now_ms());
            c.resolved_by = Some("agent".to_owned());
            c.addressed_in = Some(revision);
            any = true;
        }
        if any {
            self.store_comments(artifact_id, &comments)?;
        }
        Ok(())
    }

    /// Open comments for `artifact_get_plan`, anchors checked against the
    /// current revision's source.
    fn plan_comments(&self, plan: &ArtifactView, source: Option<&str>) -> Vec<Value> {
        plan.comments
            .iter()
            .filter(|c| c.is_open())
            .map(|c| {
                let status = match source {
                    Some(src) if kind_supports_comments(plan.kind) => {
                        if resolve_anchor(plan.kind, src, &c.anchor).is_found() {
                            "found"
                        } else {
                            "outdated"
                        }
                    }
                    _ => "unknown",
                };
                json!({
                    "id": c.id,
                    "text": c.text,
                    "quote": c.quote,
                    "anchor": c.anchor,
                    "revision": c.revision,
                    "at": c.at,
                    "anchorStatus": status,
                })
            })
            .collect()
    }

    /// Store `answer` for `question_id` on the row (replacing an earlier one).
    pub(crate) fn record_answer(
        &self,
        artifact: &ArtifactView,
        question_id: &str,
        answer: String,
        by: WorkOutlineActor,
    ) -> Outcome<()> {
        let mut answers = artifact.answers.clone();
        answers.retain(|a| !a.id.eq_ignore_ascii_case(question_id));
        answers.push(mast_proto::ArtifactQuestionAnswer {
            id: question_id.to_owned(),
            answer,
            at: now_ms(),
            by,
            revision: artifact.current_revision,
        });
        let excess = answers
            .len()
            .saturating_sub(mast_proto::artifacts::MAX_ANSWERS);
        answers.drain(..excess);
        self.workspace()
            .set_artifact_answers(&artifact.id, &answers)
            .map_err(|e| ArtifactError::io(e.to_string()))?
            .ok_or_else(|| {
                ArtifactError::not_found(format!("artifact {} not found", artifact.id))
            })?;
        Ok(())
    }

    /// `ArtifactPickOption`: record, change or clear (no `optionId`) the
    /// pick on an `options` artifact. Only the `picked` field is written.
    /// A manifest `question` that is a `Q-n` id also records the pick as that plan question's
    /// answer (so its Required Action resolves) and a cleared pick removes
    /// it again; the caller (RPC) then resolves any `artopt:` request.
    pub fn pick_option(
        &self,
        params: &mast_proto::ArtifactPickOptionParams,
        by: WorkOutlineActor,
    ) -> Outcome<mast_proto::ArtifactPickOptionReply> {
        use mast_proto::artifacts::{ArtifactOptionPick, MAX_PICK_CHARS, MAX_PICK_ID_CHARS};
        let artifact = self
            .workspace()
            .artifact(&params.artifact_id)
            .ok_or_else(|| {
                ArtifactError::not_found(format!("artifact {} not found", params.artifact_id))
            })?;
        if artifact.kind != ArtifactKind::Options {
            return Err(ArtifactError::invalid(
                "only an options artifact can have a pick",
            ));
        }
        let cut = |text: &str, max: usize| -> String { text.trim().chars().take(max).collect() };
        let option_id = params
            .option_id
            .as_deref()
            .map(|id| cut(id, MAX_PICK_ID_CHARS))
            .filter(|id| !id.is_empty());
        let pick = option_id.map(|option_id| ArtifactOptionPick {
            label: cut(&params.label, MAX_PICK_CHARS),
            note: params
                .note
                .as_deref()
                .map(|n| cut(n, MAX_PICK_CHARS))
                .filter(|n| !n.is_empty()),
            option_id,
            at: now_ms(),
            by,
            revision: artifact.current_revision,
        });
        self.workspace()
            .set_artifact_pick(&artifact.id, pick.as_ref())
            .map_err(|e| ArtifactError::io(e.to_string()))?
            .ok_or_else(|| {
                ArtifactError::not_found(format!("artifact {} not found", artifact.id))
            })?;
        self.sync_pick_answer(&artifact, pick.as_ref());
        Ok(mast_proto::ArtifactPickOptionReply {
            artifact_id: artifact.id,
            picked: pick,
        })
    }

    /// Mirror the pick into the plan question the manifest names, if any.
    /// Best effort: the pick itself is already stored.
    fn sync_pick_answer(
        &self,
        artifact: &ArtifactView,
        pick: Option<&mast_proto::ArtifactOptionPick>,
    ) {
        let Some(question_id) = self
            .current_bytes(artifact)
            .ok()
            .and_then(|b| OptionsManifest::parse(&String::from_utf8_lossy(&b)).ok())
            .and_then(|m| m.linked_question_id())
        else {
            return;
        };
        let Some(item) = artifact.work_item_id.as_deref() else {
            return;
        };
        let Some(plan) = self
            .workspace()
            .artifacts_of_space(&artifact.space_id)
            .into_iter()
            .find(|a| {
                a.pinned_as_plan
                    && a.archived_at.is_none()
                    && a.work_item_id.as_deref() == Some(item)
            })
        else {
            return;
        };
        let result = match pick {
            Some(pick) => {
                let label = if pick.label.is_empty() {
                    String::new()
                } else {
                    format!(": {}", pick.label)
                };
                let text = clean_answer(&format!("Picked option {}{label}", pick.option_id));
                self.record_answer(&plan, &question_id, text, pick.by.clone())
            }
            None => {
                let mut answers = plan.answers.clone();
                answers.retain(|a| !a.id.eq_ignore_ascii_case(&question_id));
                self.workspace()
                    .set_artifact_answers(&plan.id, &answers)
                    .map(|_| ())
                    .map_err(|e| ArtifactError::io(e.to_string()))
            }
        };
        if let Err(error) = result {
            tracing::warn!(artifact = %artifact.id, "option pick: question answer not synced: {error:?}");
        }
    }

    /// `WatchArtifacts`: the Space's artifacts now, then one frame per
    /// change (coalesced; skipped when no artifact row changed).
    pub fn watch(&self, space_id: String) -> BoxStream<'static, Value> {
        struct State {
            workspace: WorkspaceHost,
            changes: tokio::sync::watch::Receiver<u64>,
            space_id: String,
            last: Option<Vec<ArtifactView>>,
            marker: Option<u64>,
            revision: u64,
        }
        let state = State {
            changes: self.workspace().watch_changes(),
            workspace: self.workspace().clone(),
            space_id,
            last: None,
            marker: None,
            revision: 0,
        };
        futures::stream::unfold(state, |mut state| async move {
            loop {
                if state.last.is_some() {
                    state.changes.changed().await.ok()?;
                    tokio::time::sleep(Duration::from_millis(75)).await;
                    state.changes.borrow_and_update();
                    if state.marker == Some(state.workspace.artifacts_generation()) {
                        continue;
                    }
                }
                let marker = state.workspace.artifacts_generation();
                let artifacts = state.workspace.artifacts_of_space(&state.space_id);
                state.marker = Some(marker);
                if state.last.as_ref() == Some(&artifacts) {
                    continue;
                }
                state.revision += 1;
                let snapshot = ArtifactsSnapshot {
                    space_id: state.space_id.clone(),
                    revision: state.revision,
                    artifacts: artifacts.clone(),
                };
                let value = serde_json::to_value(&snapshot).ok()?;
                state.last = Some(artifacts);
                return Some((value, state));
            }
        })
        .boxed()
    }

    // ── user-side RPCs ──────────────────────────────────────────────────────

    /// `ArtifactRegister`: import an existing local file (any regular file
    /// outside the source deny-list) as revision 1, keeping its origin.
    pub fn register(&self, params: &ArtifactRegisterParams) -> Outcome<ArtifactPublishReply> {
        let space = self.local_space(&params.space_id)?;
        let work_item_id = params
            .work_item_id
            .clone()
            .filter(|id| !id.trim().is_empty());
        if let Some(item) = &work_item_id
            && self.workspace().work_item_space(item).as_deref() != Some(space.id.as_str())
        {
            return Err(ArtifactError::not_found(format!(
                "work item {item} is not in this Space"
            )));
        }
        let chat_id = params.chat_id.clone().filter(|id| !id.trim().is_empty());
        if let Some(chat) = &chat_id {
            let in_space = self
                .workspace()
                .chat(chat)
                .ok()
                .flatten()
                .is_some_and(|c| c.space_id.as_deref() == Some(space.id.as_str()));
            if !in_space {
                return Err(ArtifactError::not_found(format!(
                    "chat {chat} is not in this Space"
                )));
            }
        }
        let raw = params.path.trim();
        if raw.is_empty() {
            return Err(ArtifactError::invalid("path is empty"));
        }
        let path = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            Path::new(&space.path).join(raw)
        };
        let path = self.authorize_source(&path)?;
        let title = params
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| default_title_for(&path));
        self.record(PublishRequest {
            space_id: space.id.clone(),
            work_item_id,
            chat_id,
            source: path,
            title,
            kind: params.kind,
            role: params.role.clone(),
            note: IMPORTED_NOTE.to_owned(),
            pin_as_plan: false,
            operation_id: None,
            expected_base: None,
            by: WorkOutlineActor {
                kind: WorkOutlineActorKind::User,
                device_id: self.device_id().to_owned(),
                chat_id: None,
                message_id: None,
            },
        })
    }

    /// `ArtifactPromote`: copy the current revision to
    /// `<canonical>/docs/plans/` (uncommitted, never overwriting a different
    /// file) and record the path.
    pub fn promote(&self, artifact_id: &str) -> Outcome<ArtifactPromoteReply> {
        let _gate = lock(&self.inner.gate);
        let mut artifact = self.local_artifact(artifact_id)?;
        let stored = PathBuf::from(&artifact.stored_path);
        let canonical = canonical_of_stored(&stored).ok_or_else(|| {
            ArtifactError::invalid("the artifact is not stored under a canonical checkout")
        })?;
        let bytes = match artifact.current() {
            Some(current) => std::fs::read(self.snapshot_path(&artifact.id, &current.hash))
                .or_else(|_| std::fs::read(&stored))
                .map_err(|e| io_error("read", &stored, e))?,
            None => read_file(&stored)?,
        };
        let name = file_name_of(&stored)?;
        let dir = canonical.join(PROMOTE_DIR);
        let mut target = dir.join(&name);
        let mut attempt = 1;
        loop {
            match std::fs::read(&target) {
                Ok(existing) if existing == bytes => break,
                Ok(_) => {
                    attempt += 1;
                    if attempt > 100 {
                        return Err(ArtifactError::io("too many promoted copies"));
                    }
                    target = dir.join(tagged_file_name(&name, &attempt.to_string()));
                }
                Err(_) => {
                    write_atomic(&target, &bytes)?;
                    break;
                }
            }
        }
        let promoted = target.to_string_lossy().into_owned();
        if artifact.promoted_path.as_deref() != Some(promoted.as_str()) {
            artifact.promoted_path = Some(promoted.clone());
            artifact.updated_at = now_ms();
            self.workspace()
                .put_artifact(&artifact)
                .map_err(|e| ArtifactError::io(e.to_string()))?;
        }
        Ok(ArtifactPromoteReply {
            artifact_id: artifact.id,
            promoted_path: promoted,
        })
    }

    /// `ArtifactWriteContent`: record the reader's edit of a Markdown or
    /// Mermaid artifact as a new revision of the same artifact.
    pub fn write_content(
        &self,
        params: &mast_proto::ArtifactWriteContentParams,
        by: WorkOutlineActor,
    ) -> Outcome<ArtifactPublishReply> {
        self.write_content_inner(params, by, None)
    }

    /// [`Self::write_content`] for a caller that must land exactly once on a
    /// known base: the base revision is checked inside the artifact gate (a
    /// lost race is `stale`), and a retry under the same `operation_id`
    /// returns the revision it already recorded instead of failing the base
    /// check.
    pub fn write_content_once(
        &self,
        params: &mast_proto::ArtifactWriteContentParams,
        by: WorkOutlineActor,
        operation_id: &str,
    ) -> Outcome<ArtifactPublishReply> {
        self.write_content_inner(params, by, Some(operation_id.to_owned()))
    }

    fn write_content_inner(
        &self,
        params: &mast_proto::ArtifactWriteContentParams,
        by: WorkOutlineActor,
        operation_id: Option<String>,
    ) -> Outcome<ArtifactPublishReply> {
        const MAX_WRITE_BYTES: usize = 1024 * 1024;
        let view = self.local_artifact(&params.artifact_id)?;
        if !matches!(view.kind, ArtifactKind::Markdown | ArtifactKind::Mermaid) {
            return Err(ArtifactError::invalid(
                "only Markdown and Mermaid artifacts can be edited in Mast",
            ));
        }
        if params.content.len() > MAX_WRITE_BYTES {
            return Err(ArtifactError::new(ArtifactErrorCode::TooLarge, "content is too large"));
        }
        if operation_id.is_none()
            && let Some(base) = params.base_revision
            && base != view.current_revision
        {
            return Err(ArtifactError::invalid(format!(
                "the artifact changed since you opened it (now revision {}); reopen it to edit the latest",
                view.current_revision
            )));
        }
        let name = file_name_of(Path::new(&view.stored_path))?;
        let dir = tempfile::tempdir().map_err(|e| ArtifactError::io(e.to_string()))?;
        let source = dir.path().join(name);
        std::fs::write(&source, params.content.as_bytes())
            .map_err(|e| io_error("write", &source, e))?;
        let note = params
            .note
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or("Edited in Mast")
            .to_owned();
        self.record(PublishRequest {
            space_id: view.space_id.clone(),
            work_item_id: view.work_item_id.clone(),
            chat_id: view.chat_id.clone(),
            source,
            title: view.title.clone(),
            kind: Some(view.kind),
            role: view.role.clone(),
            note,
            pin_as_plan: false,
            expected_base: operation_id.as_ref().and(params.base_revision),
            operation_id,
            by,
        })
    }

    /// `ArtifactPin`.
    pub fn pin(&self, artifact_id: &str, pinned: bool) -> Outcome<ArtifactPinReply> {
        let unpinned = self
            .workspace()
            .set_artifact_pin(artifact_id, pinned)
            .map_err(|e| ArtifactError::io(e.to_string()))?
            .ok_or_else(|| ArtifactError::not_found(format!("artifact {artifact_id} not found")))?;
        Ok(ArtifactPinReply {
            artifact_id: artifact_id.to_owned(),
            pinned,
            unpinned,
        })
    }

    // ── agent tools ─────────────────────────────────────────────────────────

    /// Resolve an agent-supplied path (absolute, or relative to the Chat's
    /// cwd) and authorize it as a source: any regular local file outside the
    /// deny-list.
    fn agent_path(&self, caller: &AgentCaller, raw: &str) -> Outcome<PathBuf> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(ArtifactError::invalid("path is empty"));
        }
        let space = self.local_space(&caller.space_id)?;
        let chat_cwd = self
            .workspace()
            .chat(&caller.chat_id)
            .ok()
            .flatten()
            .and_then(|c| c.cwd)
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| space.path.clone());
        let path = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            Path::new(&chat_cwd).join(raw)
        };
        self.authorize_source(&path)
    }

    /// Publish a validated pull request review as a chat-scoped artifact.
    pub fn agent_review_publish(&self, caller: &AgentCaller, arguments: &Value) -> Outcome<Value> {
        let space = self.local_space(&caller.space_id)?;
        let mut cwd = self
            .workspace()
            .chat(&caller.chat_id)
            .ok()
            .flatten()
            .and_then(|c| c.cwd)
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| space.path.clone());
        // Binding a diff checkout deliberately leaves chat.cwd unchanged.
        // Review validation must use the checkout selected by that binding.
        if let Some(row) = self
            .workspace()
            .chat_diff_targets(&caller.chat_id)
            .map_err(|e| ArtifactError::io(e.to_string()))?
        {
            if let Some(selected) = row.selected.as_deref()
                && row.targets.iter().any(|target| target.path == selected)
            {
                cwd = selected.to_owned();
            } else if let Some(selected) = row.selected_ref.as_deref()
                && let Some(target) = row.ref_targets.iter().find(|target| target.id == selected)
            {
                cwd = target.path.clone();
            }
        }
        let mut target: Option<mast_proto::ReviewTarget> = arguments
            .get("target")
            .cloned()
            .map(deserialize_review_target)
            .transpose()?;
        let mut value = arguments
            .get("review")
            .cloned()
            .ok_or_else(|| ArtifactError::invalid("review: expected an object; received missing field"))?;
        if value.get("target").is_some() {
            return Err(ArtifactError::invalid("review.target is not accepted; use the top-level target field"));
        }
        if target.is_none() && arguments.get("prUrl").and_then(Value::as_str).is_none() {
            return Err(ArtifactError::invalid("prUrl or target: expected a PR URL string or target object; received neither"));
        }
        let head = match &target {
            Some(mast_proto::ReviewTarget::Branch {
                repo,
                checkout_path,
                base_ref,
                base_sha,
                head_sha,
                ..
            }) => {
                if repo.as_deref().is_none_or(str::is_empty)
                    && checkout_path.as_deref().is_none_or(str::is_empty)
                {
                    return Err(ArtifactError::invalid(
                        "branch target requires repo or checkoutPath",
                    ));
                }
                if let Some(path) = checkout_path {
                    cwd = path.clone();
                } else if let Some(repo) = repo {
                    cwd = crate::pr_review_launch::checkout_for_repo(&space, repo)
                        .ok_or_else(|| {
                            ArtifactError::invalid("no checkout found for branch target repo")
                        })?
                        .to_string_lossy()
                        .into_owned();
                }
                let base = base_sha
                    .as_deref()
                    .or(base_ref.as_deref())
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .ok_or_else(|| {
                        ArtifactError::invalid("branch target requires baseRef or baseSha")
                    })?;
                let base = git(
                    Path::new(&cwd),
                    &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
                )
                .ok_or_else(|| {
                    ArtifactError::invalid("branch base does not resolve to a commit")
                })?;
                let object = value
                    .as_object_mut()
                    .ok_or_else(|| ArtifactError::invalid("review must be an object"))?;
                object.insert("pr".into(), json!({"repo": repo.as_deref().unwrap_or(&cwd), "number": 0, "baseSha": base, "headSha": head_sha}));
                head_sha.clone()
            }
            Some(mast_proto::ReviewTarget::PullRequest {
                repo,
                number,
                head_sha,
                base_sha,
            }) => {
                let object = value
                    .as_object_mut()
                    .ok_or_else(|| ArtifactError::invalid("review must be an object"))?;
                if !object.contains_key("pr") {
                    object.insert("pr".into(), json!({"repo": repo, "number": number, "baseSha": base_sha, "headSha": head_sha}));
                }
                head_sha.clone()
            }
            None => arguments
                .get("headSha")
                .and_then(Value::as_str)
                .ok_or_else(|| ArtifactError::invalid("headSha: expected a full commit SHA string when target is absent; received missing or non-string value"))?
                .to_owned(),
        };
        let mut review: mast_proto::ReviewSidecar = deserialize_review_field("review", value)?;
        if arguments
            .get("headSha")
            .and_then(Value::as_str)
            .is_some_and(|specified| !specified.eq_ignore_ascii_case(&head))
        {
            return Err(ArtifactError::invalid("headSha does not match target"));
        }
        if let Some(mast_proto::ReviewTarget::Branch { repo, .. }) = &mut target
            && repo.as_deref().is_none_or(str::is_empty)
        {
            let path = Path::new(&cwd);
            *repo = git(path, &["remote", "get-url", "origin"])
                .and_then(|url| crate::pr_review_launch::github_slug(&url))
                .or_else(|| {
                    git(
                        path,
                        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    )
                });
            if repo.is_none() {
                return Err(ArtifactError::invalid(
                    "could not identify target repository",
                ));
            }
        }
        if let Some(mast_proto::ReviewTarget::Branch { checkout_path, .. }) = &mut target
            && checkout_path.is_none()
        {
            *checkout_path = Some(cwd.clone());
        }
        if let Some(url) = arguments.get("prUrl").and_then(Value::as_str) {
            let pr = crate::work_outline_pr_links::pull_request_from_url(url).ok_or_else(|| {
                ArtifactError::invalid("prUrl must identify a GitHub pull request")
            })?;
            if !review
                .pr
                .repo
                .eq_ignore_ascii_case(&format!("{}/{}", pr.owner, pr.repo))
                || review.pr.number != pr.number
            {
                return Err(ArtifactError::invalid("review.pr does not match prUrl"));
            }
        } else if target.is_none() {
            return Err(ArtifactError::invalid("prUrl or target: expected a PR URL string or target object; received neither"));
        }
        if let Some(mast_proto::ReviewTarget::PullRequest {
            repo,
            number,
            head_sha,
            base_sha,
        }) = &target
            && (!review.pr.repo.eq_ignore_ascii_case(repo)
                || review.pr.number != *number
                || !review.pr.head_sha.eq_ignore_ascii_case(head_sha)
                || !review.pr.base_sha.eq_ignore_ascii_case(base_sha))
            {
                return Err(ArtifactError::invalid("review.pr does not match target"));
            }
        review.target = target;
        // Anchors outside the diff are moved or dropped rather than refusing
        // the review (C10); the reply names each one so it can be fixed.
        let warnings = crate::review_sidecar::validate_review(Path::new(&cwd), &mut review, &head)
            .map_err(ArtifactError::invalid)?;
        let dir = tempfile::tempdir().map_err(|e| ArtifactError::io(e.to_string()))?;
        let source = dir.path().join("pull-request.review.json");
        let bytes = serde_json::to_vec_pretty(&review)
            .map_err(|e| ArtifactError::invalid(e.to_string()))?;
        std::fs::write(&source, bytes).map_err(|e| io_error("write review", &source, e))?;
        let title = match &review.target {
            Some(target @ mast_proto::ReviewTarget::Branch { .. }) => {
                format!("Review {}", target.state_key())
            }
            _ => format!("Review {}#{}", review.pr.repo, review.pr.number),
        };
        // Titles are truncated for display; retain the whole branch identity
        // in a bounded role so long names cannot alias the same artifact.
        let role = match &review.target {
            Some(target @ mast_proto::ReviewTarget::Branch { .. }) => {
                Some(mast_proto::derive_id(&target.state_key(), "review-target"))
            }
            _ => None,
        };
        let reply = self.record(PublishRequest {
            space_id: caller.space_id.clone(),
            work_item_id: None,
            chat_id: Some(caller.chat_id.clone()),
            source,
            title,
            kind: Some(ArtifactKind::Review),
            role,
            note: String::new(),
            pin_as_plan: false,
            operation_id: None,
            expected_base: None,
            by: caller.actor(),
        })?;
        let hook = lock(&self.inner.review_published_hook).clone();
        if let Some(hook) = hook {
            hook(&caller.chat_id, &review);
        }
        let mut result = json!({"artifactId": reply.artifact_id, "revision": reply.revision,
            "url": reply.url, "storedPath": reply.stored_path, "changed": reply.changed});
        if !warnings.is_empty() {
            result["warnings"] = json!(warnings);
        }
        Ok(result)
    }

    /// Read the latest review published by this chat, optionally for one PR.
    pub fn agent_review_get(&self, caller: &AgentCaller, arguments: &Value) -> Outcome<Value> {
        let mut requested_target: Option<mast_proto::ReviewTarget> = arguments
            .get("target")
            .cloned()
            .map(deserialize_review_target)
            .transpose()?;
        if let Some(mast_proto::ReviewTarget::Branch { repo, checkout_path: Some(path), .. }) = &mut requested_target
            && repo.as_deref().is_none_or(str::is_empty)
        {
            let path = Path::new(path.as_str());
            *repo = git(path, &["remote", "get-url", "origin"])
                .and_then(|url| crate::pr_review_launch::github_slug(&url))
                .or_else(|| git(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"]));
        }
        let requested = arguments
            .get("prUrl")
            .and_then(Value::as_str)
            .map(|url| {
                crate::work_outline_pr_links::pull_request_from_url(url).ok_or_else(|| {
                    ArtifactError::invalid("prUrl must identify a GitHub pull request")
                })
            })
            .transpose()?;
        let mut artifacts: Vec<_> = self
            .workspace()
            .artifacts_of_space(&caller.space_id)
            .into_iter()
            .filter(|a| {
                a.kind == ArtifactKind::Review
                    && a.archived_at.is_none()
                    && a.chat_id.as_deref() == Some(caller.chat_id.as_str())
            })
            .collect();
        artifacts.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        for artifact in artifacts {
            let bytes = self.current_bytes(&artifact)?;
            let mut review: mast_proto::ReviewSidecar = serde_json::from_slice(&bytes)
                .map_err(|e| ArtifactError::invalid(format!("invalid stored review: {e}")))?;
            if let Some(target) = &requested_target {
                let key = review
                    .target
                    .as_ref()
                    .map(mast_proto::ReviewTarget::state_key)
                    .unwrap_or_else(|| {
                        format!("pr:{}#{}", review.pr.repo.to_lowercase(), review.pr.number)
                    });
                if target.state_key() != key {
                    continue;
                }
            }
            if let Some(pr) = &requested
                && (review.pr.number != pr.number
                    || !review
                        .pr
                        .repo
                        .eq_ignore_ascii_case(&format!("{}/{}", pr.owner, pr.repo)))
                {
                    continue;
                }
            self.normalize_review_hashes(&caller.chat_id, &mut review);
            let branch_head = match &review.target {
                Some(mast_proto::ReviewTarget::Branch {
                    checkout_path: Some(path),
                    branch: Some(branch),
                    ..
                }) => git(
                    Path::new(path),
                    &[
                        "rev-parse",
                        "--verify",
                        &format!("refs/heads/{branch}^{{commit}}"),
                    ],
                ),
                _ => None,
            };
            let current_head = branch_head.or_else(|| {
                self.workspace()
                    .chat_diff_targets(&caller.chat_id)
                    .ok()
                    .flatten()
                    .and_then(|row| {
                        row.ref_targets.into_iter().find(|target| {
                            target.pr_number == Some(review.pr.number)
                                && target
                                    .pr_url
                                    .as_deref()
                                    .and_then(crate::work_outline_pr_links::pull_request_from_url)
                                    .is_some_and(|pr| {
                                        review.pr.repo.eq_ignore_ascii_case(&format!(
                                            "{}/{}",
                                            pr.owner, pr.repo
                                        ))
                                    })
                        })
                    })
                    .and_then(|target| {
                        git(
                            Path::new(&target.path),
                            &["rev-parse", "--verify", &target.head_ref],
                        )
                    })
            });
            let stale = current_head
                .as_ref()
                .map(|head| !head.eq_ignore_ascii_case(&review.pr.head_sha));
            return Ok(json!({"artifactId": artifact.id, "title": artifact.title,
                "revision": artifact.current_revision, "review": review,
                "currentHeadSha": current_head, "stale": stale}));
        }
        Ok(json!({"artifactId": null}))
    }

    /// `artifact_publish`.
    pub fn agent_publish(&self, caller: &AgentCaller, arguments: &Value) -> Outcome<Value> {
        self.agent_publish_with_receipt(caller, arguments).map(|(reply, _)| reply)
    }

    /// `artifact_publish`, and for a Manager status publish the id of the
    /// revision this very call inserted, if it did (see
    /// [`Self::record_with_receipt`]). The reply is the public one, unchanged.
    pub fn agent_publish_with_receipt(
        &self,
        caller: &AgentCaller,
        arguments: &Value,
    ) -> Outcome<(Value, Option<u32>)> {
        let args: PublishArgs = parse_args(arguments)?;
        // An omitted key is derived from the call, the chat, the turn and the
        // file's current bytes: a same-turn retry replays, but republishing an
        // edited file (or the same call in a later turn) is a new revision.
        let derived;
        let key = match args.idempotency_key.as_deref().map(str::trim) {
            Some(key) if !key.is_empty() => key,
            _ => {
                use sha2::Digest as _;
                let digest = match &args.content {
                    Some(_) => String::new(),
                    None => self
                        .agent_path(caller, &args.path)
                        .ok()
                        .and_then(|path| std::fs::read(path).ok())
                        .map(|bytes| format!("{:x}", sha2::Sha256::digest(&bytes)))
                        .unwrap_or_default(),
                };
                derived = mast_proto::agent_tools::turn_idempotency_key(
                    mast_proto::agent_tools::tools::ARTIFACT_PUBLISH,
                    &caller.chat_id,
                    &caller.run_id,
                    arguments,
                    &[&digest],
                );
                derived.as_str()
            }
        };
        let key = mast_proto::agent_tools::validate_idempotency_key(Some(key))
            .map_err(ArtifactError::invalid)?;
        let kind = match args
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            Some(raw) => Some(ArtifactKind::parse(raw).ok_or_else(|| {
                ArtifactError::invalid(format!(
                    "kind must be markdown, html-fragment, html-page, mermaid, image, or \
                     options, decision-sheet, or plan, not {raw:?}"
                ))
            })?),
            None => None,
        };
        let operation_id = publish_operation_id(&caller.chat_id, key);
        if args.content.is_some()
            && args.role.as_deref().is_some_and(|role| {
                role.trim().eq_ignore_ascii_case(crate::coordinator_handoff::COORDINATOR_STATUS_ROLE)
            })
        {
            let _serial = lock(&self.inner.agent_publish_serial);
            return self.publish_coordinator_status(caller, &args, operation_id);
        }
        if args.role.as_deref().is_some_and(mast_proto::is_space_status_role) {
            let _serial = lock(&self.inner.agent_publish_serial);
            return self.publish_space_status(caller, &args, operation_id);
        }
        // The Manager status keeps its own path; inline content under its
        // title (whatever the role) goes there too, so a wrong role is named.
        let status_title = mast_proto::artifacts::normalize_title(&args.title)
            == mast_proto::artifacts::normalize_title(mast_proto::MANAGER_STATUS_TITLE);
        if args.role.as_deref().is_some_and(mast_proto::is_manager_status_role)
            || (args.content.is_some() && status_title)
        {
            let _serial = lock(&self.inner.agent_publish_serial);
            return self.publish_manager_status(caller, &args, operation_id);
        }
        if args.role.as_deref().is_some_and(|role| {
            role.trim().eq_ignore_ascii_case(crate::coordinator_handoff::COORDINATOR_STATUS_ROLE)
        }) {
            return Err(ArtifactError::invalid(
                "the coordinator-status role is published as inline `content` with the title \"Coordinator status\", not a file path".to_owned(),
            ));
        }
        // Inline content (a role that cannot write files) is staged as a file
        // named after the title in a private folder that lives for the call,
        // then published like any path, under the same size limit.
        let staged = match args.content.as_deref() {
            Some(content) => Some(stage_inline_content(&args, kind, content)?),
            None => None,
        };
        let source = match &staged {
            Some((_, path)) => path.clone(),
            None => self.agent_path(caller, &args.path)?,
        };
        let _serial = lock(&self.inner.agent_publish_serial);
        self.guard_results_publish(caller, &args, &operation_id)?;
        let reply = self.record(PublishRequest {
            space_id: caller.space_id.clone(),
            work_item_id: caller.work_item_id.clone(),
            chat_id: Some(caller.chat_id.clone()),
            source,
            title: args.title,
            kind,
            role: args.role,
            note: args.note.unwrap_or_default(),
            pin_as_plan: args.pin_as_plan,
            operation_id: Some(operation_id),
            expected_base: None,
            by: caller.actor(),
        })?;
        if !args.addressed_comments.is_empty() {
            self.mark_comments_addressed(
                &reply.artifact_id,
                &args.addressed_comments,
                reply.revision,
            )?;
        }
        let orphaned_row_ids = self.workspace().artifact(&reply.artifact_id).and_then(|artifact| {
            if artifact.kind != ArtifactKind::DecisionSheet { return None; }
            let bytes = self.current_bytes(&artifact).ok()?;
            let sheet = mast_proto::decision_sheet::DecisionSheet::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
            let (_, orphans) = mast_proto::decision_sheet::partition_decisions(&sheet, &artifact.decisions);
            Some(orphans.into_iter().map(|decision| decision.row_id.clone()).collect::<Vec<_>>())
        }).unwrap_or_default();
        let mut warnings = Vec::<String>::new();
        if kind == Some(ArtifactKind::Plan)
            && let Some(artifact) = self.workspace().artifact(&reply.artifact_id)
                && let Ok(bytes) = self.current_bytes(&artifact)
                && let Ok(source) = std::str::from_utf8(&bytes)
                && let Ok(plan) = mast_proto::plan::Plan::parse(source)
                && let Some(sheet_ref) = plan.sheet {
                let readable = sheet_ref.r#ref.strip_prefix("mast-artifact:").and_then(|id| self.workspace().artifact(id)).is_some_and(|sheet| {
                    sheet.space_id == caller.space_id && sheet.kind == ArtifactKind::DecisionSheet && sheet.archived_at.is_none() && sheet.current_revision as u64 == sheet_ref.rev
                    && match (&caller.work_item_id, sheet.plan_scope()) { (Some(item), Some(PlanScope::WorkItem(theirs))) => item == theirs, (None, Some(PlanScope::Chat(chat))) => chat == caller.chat_id, _ => false }
                    && self.current_bytes(&sheet).ok().and_then(|b| String::from_utf8(b).ok()).and_then(|s| mast_proto::decision_sheet::DecisionSheet::parse(&s).ok()).is_some()
                });
                if !readable { warnings.push("Linked decision sheet revision is not readable; row references were not validated".into()); }
        }
        Ok((json!({
            "warnings": warnings,
            "artifactId": reply.artifact_id,
            "revision": reply.revision,
            "url": reply.url,
            "storedPath": reply.stored_path,
            "changed": reply.changed,
            "orphanedRowIds": orphaned_row_ids,
            "note": "Link it in your message as [title](mast-artifact:<artifactId>). For visual \
                     kinds, run artifact_render_check before calling it done.",
        }), None))
    }

    /// The Manager status record, published from the chat as inline text: a
    /// manager cannot write files, so there is no path. Only the current chat
    /// of a project's Manager may publish, always under the fixed title and
    /// role, always on the project's own item.
    fn publish_manager_status(
        &self,
        caller: &AgentCaller,
        args: &PublishArgs,
        operation_id: String,
    ) -> Outcome<(Value, Option<u32>)> {
        let invalid = |message: &str| ArtifactError::invalid(message.to_owned());
        let Some(content) = args.content.as_deref() else {
            return Err(invalid(
                "the Manager status is published as inline `content`, not a file path",
            ));
        };
        if !args.path.trim().is_empty() {
            return Err(invalid("send either `path` or `content`, not both"));
        }
        let role_ok = args.role.as_deref().is_some_and(mast_proto::is_manager_status_role);
        let title_ok = mast_proto::artifacts::normalize_title(&args.title)
            == mast_proto::artifacts::normalize_title(mast_proto::MANAGER_STATUS_TITLE);
        if !(role_ok && title_ok) {
            return Err(invalid(
                "inline `content` is only for the Manager status: title \"Manager status\" with role \"manager-status\"",
            ));
        }
        if args.pin_as_plan {
            return Err(invalid("the Manager status is not the item's plan; publish it without pinAsPlan"));
        }
        let Some((space_id, project_item)) =
            crate::manager_status::managed_project(self.workspace(), &caller.chat_id)
        else {
            return Err(invalid("only a project's Manager publishes its Manager status"));
        };
        if space_id != caller.space_id {
            return Err(invalid("the project is in another Space"));
        }
        mast_proto::validate_manager_status(content).map_err(ArtifactError::invalid)?;
        // A private folder per call, removed on every path out.
        let dir = tempfile::tempdir().map_err(|e| ArtifactError::io(e.to_string()))?;
        let source = dir.path().join("manager-status.md");
        std::fs::write(&source, content)
            .map_err(|e| ArtifactError::invalid(format!("could not stage the status document: {e}")))?;
        let recorded = self.record_with_receipt(PublishRequest {
            space_id: caller.space_id.clone(),
            work_item_id: Some(project_item),
            chat_id: Some(caller.chat_id.clone()),
            source,
            title: mast_proto::MANAGER_STATUS_TITLE.to_owned(),
            kind: Some(ArtifactKind::Markdown),
            role: Some(mast_proto::MANAGER_STATUS_ROLE.to_owned()),
            note: args.note.clone().unwrap_or_default(),
            pin_as_plan: false,
            operation_id: Some(operation_id),
            expected_base: None,
            by: caller.actor(),
        });
        drop(dir);
        let (reply, inserted) = recorded?;
        Ok((json!({
            "artifactId": reply.artifact_id,
            "revision": reply.revision,
            "changed": reply.changed,
            "url": reply.url,
            "storedPath": reply.stored_path,
            "note": "Manager status recorded. An unchanged document records no new revision.",
        }), inserted))
    }

    /// The Space status, published by the Space's Space Manager as inline
    /// JSON (a [`mast_proto::SpaceStatus`]): fixed title and role, on the
    /// Space root (no work item). Only the chat holding the Space Manager role
    /// right now may publish it.
    fn publish_space_status(
        &self,
        caller: &AgentCaller,
        args: &PublishArgs,
        operation_id: String,
    ) -> Outcome<(Value, Option<u32>)> {
        let invalid = |message: &str| ArtifactError::invalid(message.to_owned());
        let Some(content) = args.content.as_deref() else {
            return Err(invalid("the Space status is published as inline `content`, not a file path"));
        };
        if !args.path.trim().is_empty() {
            return Err(invalid("send either `path` or `content`, not both"));
        }
        if mast_proto::artifacts::normalize_title(&args.title)
            != mast_proto::artifacts::normalize_title(mast_proto::SPACE_STATUS_TITLE)
        {
            return Err(invalid("the Space status has the title \"Space status\" with role \"space-status\""));
        }
        if args.pin_as_plan {
            return Err(invalid("the Space status is not a plan; publish it without pinAsPlan"));
        }
        if self.workspace().space_manager_space_of_chat(&caller.chat_id).as_deref() != Some(caller.space_id.as_str()) {
            return Err(invalid("only this Space's Space Manager publishes the Space status"));
        }
        let status = mast_proto::validate_space_status(content).map_err(ArtifactError::invalid)?;
        // The time is the agent's to write: one ahead of the clock would hold
        // off the stale-status nudge.
        if status.updated_at_ms > chrono::Utc::now().timestamp_millis() + SPACE_STATUS_MAX_AHEAD_MS {
            return Err(invalid("`updatedAtMs` is in the future: use the current time in epoch milliseconds"));
        }
        let dir = tempfile::tempdir().map_err(|e| ArtifactError::io(e.to_string()))?;
        let source = dir.path().join("space-status.md");
        std::fs::write(&source, content)
            .map_err(|e| ArtifactError::invalid(format!("could not stage the status document: {e}")))?;
        let recorded = self.record_with_receipt(PublishRequest {
            space_id: caller.space_id.clone(),
            work_item_id: None,
            chat_id: Some(caller.chat_id.clone()),
            source,
            title: mast_proto::SPACE_STATUS_TITLE.to_owned(),
            kind: Some(ArtifactKind::Markdown),
            role: Some(mast_proto::SPACE_STATUS_ROLE.to_owned()),
            note: args.note.clone().unwrap_or_default(),
            pin_as_plan: false,
            operation_id: Some(operation_id),
            expected_base: None,
            by: caller.actor(),
        });
        drop(dir);
        let (reply, inserted) = recorded?;
        Ok((json!({
            "artifactId": reply.artifact_id,
            "revision": reply.revision,
            "changed": reply.changed,
            "url": reply.url,
            "storedPath": reply.stored_path,
            "note": "Space status recorded. An unchanged document records no new revision.",
        }), inserted))
    }

    /// A coordinating chat's status, published from the chat as inline text
    /// (it need not have a project): fixed title and role, on the chat's own
    /// item. Only a coordinating chat may publish it (one with live workers or
    /// a standing role), and a successor trusts only the revisions written by
    /// the chat it replaces, because every chat on the item shares the artifact.
    fn publish_coordinator_status(
        &self,
        caller: &AgentCaller,
        args: &PublishArgs,
        operation_id: String,
    ) -> Outcome<(Value, Option<u32>)> {
        const TITLE: &str = crate::coordinator_handoff::STATUS_TITLE;
        let invalid = |message: &str| ArtifactError::invalid(message.to_owned());
        let content = args.content.as_deref().unwrap_or_default();
        if !args.path.trim().is_empty() {
            return Err(invalid("send either `path` or `content`, not both"));
        }
        if mast_proto::artifacts::normalize_title(&args.title) != mast_proto::artifacts::normalize_title(TITLE) {
            return Err(invalid("the Coordinator status has the title \"Coordinator status\""));
        }
        if args.pin_as_plan {
            return Err(invalid("the Coordinator status is not the item's plan; publish it without pinAsPlan"));
        }
        if args.kind.as_deref().is_some_and(|kind| !kind.trim().is_empty()) || !args.addressed_comments.is_empty() {
            return Err(invalid("the Coordinator status is plain text: send no `kind` or `addressedComments`"));
        }
        if !crate::coordinator_handoff::has_live_workers(self.workspace(), &caller.chat_id)
            && self.workspace().standing_role_of_chat(&caller.chat_id).is_none()
        {
            return Err(invalid("only a coordinating chat (live workers or a standing role) publishes a Coordinator status. That is fine when no workers remain: Mast hands such a chat off without one"));
        }
        if content.trim().is_empty() || content.len() > mast_proto::MANAGER_STATUS_MAX_BYTES {
            return Err(invalid("the Coordinator status must be a non-empty document of at most 64 KB"));
        }
        let Some(item) = caller.work_item_id.clone() else {
            return Err(invalid("a chat with no work item has nowhere to record a Coordinator status"));
        };
        let dir = tempfile::tempdir().map_err(|e| ArtifactError::io(e.to_string()))?;
        let source = dir.path().join("coordinator-status.md");
        std::fs::write(&source, content)
            .map_err(|e| ArtifactError::invalid(format!("could not stage the status document: {e}")))?;
        let recorded = self.record_with_receipt(PublishRequest {
            space_id: caller.space_id.clone(),
            work_item_id: Some(item),
            chat_id: Some(caller.chat_id.clone()),
            source,
            title: TITLE.to_owned(),
            kind: Some(ArtifactKind::Markdown),
            role: Some(crate::coordinator_handoff::COORDINATOR_STATUS_ROLE.to_owned()),
            note: args.note.clone().unwrap_or_default(),
            pin_as_plan: false,
            operation_id: Some(operation_id),
            expected_base: None,
            by: caller.actor(),
        });
        drop(dir);
        let (reply, _) = recorded?;
        Ok((json!({
            "artifactId": reply.artifact_id,
            "revision": reply.revision,
            "changed": reply.changed,
            "url": reply.url,
            "storedPath": reply.stored_path,
            "note": "Coordinator status recorded. An unchanged document records no new revision.",
        }), None))
    }

    /// A Background scheduled run owns one revision of its task's results
    /// artifact: the fixed title and role, never the item's plan, and only
    /// one publish per run (a retry with the same idempotency key replays).
    fn guard_results_publish(
        &self,
        caller: &AgentCaller,
        args: &PublishArgs,
        operation_id: &str,
    ) -> Outcome<()> {
        let background = self
            .workspace()
            .chat(&caller.chat_id)
            .ok()
            .flatten()
            .and_then(|chat| chat.scheduled_task_info)
            .filter(|info| info.output == mast_proto::ScheduledTaskOutput::Background);
        // The results role is how readers recognise a scheduled result, so only
        // a Background run may write it, whatever the chat's work item.
        if background.is_none()
            && mast_proto::ScheduledRunResults::is_results_role(
                args.role.as_deref().unwrap_or_default(),
            )
        {
            return Err(ArtifactError::invalid(
                "the scheduled-results role is reserved for Background scheduled runs",
            ));
        }
        let Some(item) = caller.work_item_id.as_deref() else {
            return Ok(());
        };
        let Some(info) = background else {
            return Ok(());
        };
        let expected = crate::scheduled_tasks::results::resolve(
            self.workspace(),
            &caller.space_id,
            item,
            &info.task_id,
            &info.task_name,
        );
        let role = args.role.as_deref().map(str::trim).unwrap_or_default();
        let titled = mast_proto::artifacts::normalize_title(&args.title)
            == mast_proto::artifacts::normalize_title(&expected.title);
        let roled = mast_proto::ScheduledRunResults::normalize_role(role) == expected.role;
        if mast_proto::ScheduledRunResults::is_results_role(role) && !roled {
            return Err(ArtifactError::invalid(
                "this role belongs to another task's results; use the role from your results contract",
            ));
        }
        if !titled && !roled {
            return Ok(());
        }
        if !(titled && roled) {
            return Err(ArtifactError::invalid(format!(
                "the results artifact is title \"{}\" with role \"{}\"; use both exactly",
                expected.title, expected.role
            )));
        }
        if args.pin_as_plan {
            return Err(ArtifactError::invalid(
                "a results artifact is not the item's plan; publish it without pinAsPlan",
            ));
        }
        if let Some(existing) = self.workspace().artifact(&expected.artifact_id)
            && let Some(prior) = existing.revisions.iter().find(|revision| {
                revision.by.chat_id.as_deref() == Some(caller.chat_id.as_str())
                    && revision.op.as_deref() != Some(operation_id)
            })
        {
            return Err(ArtifactError::invalid(format!(
                "this run already published its results as revision {}; a run publishes once",
                prior.id
            )));
        }
        Ok(())
    }

    /// The plan pinned for the caller's work item (else for the Chat).
    fn pinned_plan(&self, caller: &AgentCaller) -> Option<ArtifactView> {
        self.workspace()
            .artifacts_of_space(&caller.space_id)
            .into_iter()
            .filter(|a| a.pinned_as_plan && a.archived_at.is_none())
            .find(|a| match (&caller.work_item_id, a.plan_scope()) {
                (Some(item), Some(PlanScope::WorkItem(theirs))) => item == theirs,
                (None, Some(PlanScope::Chat(chat))) => chat == caller.chat_id,
                _ => false,
            })
    }

    /// The caller scoped to the item whose pinned plan it reads: its own item,
    /// else the first of `ancestors` (nearest first) with a pinned plan. The
    /// second value is that ancestor when the plan is inherited.
    pub fn plan_reader(&self, caller: &AgentCaller, ancestors: &[String]) -> (AgentCaller, Option<String>) {
        if self.pinned_plan(caller).is_some() {
            return (caller.clone(), None);
        }
        for ancestor in ancestors {
            let scoped = AgentCaller { work_item_id: Some(ancestor.clone()), ..caller.clone() };
            if self.pinned_plan(&scoped).is_some() {
                return (scoped, Some(ancestor.clone()));
            }
        }
        (caller.clone(), None)
    }

    /// The `REQ` ids of the plan pinned for a project item. `Err` names why
    /// there is nothing to check against: no pinned plan, no requirements
    /// matrix, a plan stored on another device, or one that does not parse.
    pub(crate) fn project_plan_req_ids(&self, space_id: &str, project: &str) -> Result<Vec<String>, String> {
        let plan = self
            .workspace()
            .artifacts_of_space(space_id)
            .into_iter()
            .find(|a| {
                a.pinned_as_plan
                    && a.archived_at.is_none()
                    && matches!(a.plan_scope(), Some(PlanScope::WorkItem(item)) if item == project)
            })
            .ok_or("the project has no pinned plan to link requirements to")?;
        if plan.device_id != self.device_id() {
            return Err(format!(
                "the project's pinned plan is stored on device {}; register from there",
                plan.device_id
            ));
        }
        let bytes = self.current_bytes(&plan).map_err(|e| format!("cannot read the pinned plan: {e:?}"))?;
        let text = String::from_utf8_lossy(&bytes);
        let plan = mast_proto::plan::Plan::parse(&text).map_err(|e| format!("the pinned plan does not parse: {e}"))?;
        plan.requirements
            .filter(|reqs| !reqs.is_empty())
            .map(|reqs| reqs.into_iter().map(|r| r.id).collect())
            .ok_or_else(|| "the pinned plan has no requirements matrix (REQ-1..N)".to_owned())
    }

    /// `artifact_get_plan`: the pinned plan of the Chat's work item (else of
    /// the Chat), or `null`.
    pub fn agent_get_plan(&self, caller: &AgentCaller) -> Outcome<Value> {
        let picked_options = self.picked_options(caller);
        let plan = self.pinned_plan(caller);
        // The RPC transport cannot carry a bare `null` result (`{ok: null}`
        // decodes as no reply), so "no plan" is an object with a null id.
        let Some(plan) = plan else {
            return Ok(json!({
                "artifactId": null,
                "note": "No plan is pinned for this work item yet. Publish one with \
                         artifact_publish {role: \"plan\", pinAsPlan: true}.",
                "pickedOptions": picked_options,
            }));
        };
        let bytes = if plan.device_id == self.device_id() {
            self.current_bytes(&plan).ok()
        } else {
            None
        };
        let content = bytes.map(|b| String::from_utf8_lossy(&b).into_owned());
        let (mut open_questions, unverified_claims) = content
            .as_deref()
            .map(|text| (count_open_questions(text), count_unverified_claims(text)))
            .unwrap_or((0, 0));
        let parsed_questions = if content.is_some() { self.plan_questions(&plan) } else { Vec::new() };
        let current_answers = if content.is_some() { self.current_plan_answers(&plan) } else { plan.answers.clone() };
        if plan.kind == ArtifactKind::Plan && content.is_some() {
            open_questions = mast_proto::artifacts::open_unanswered(&parsed_questions, &current_answers).len() as u32;
        }
        Ok(json!({
            "artifactId": plan.id,
            "title": plan.title,
            "kind": plan.kind,
            "revision": plan.current_revision,
            "storedPath": plan.stored_path,
            "url": plan.url(),
            "plan": if plan.kind == ArtifactKind::Plan { content.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()) } else { None },
            "content": content,
            "openQuestions": open_questions,
            "unverifiedClaims": unverified_claims,
            "answeredQuestions": plan.answers.iter().filter(|answer| {
                !parsed_questions.iter().any(|q| q.id.eq_ignore_ascii_case(&answer.id) && q.status == mast_proto::PlanQuestionStatus::Open)
                    || current_answers.iter().any(|a| a.id.eq_ignore_ascii_case(&answer.id) && a.revision == answer.revision)
            }).map(|a| json!({
                "id": a.id, "answer": a.answer, "at": a.at, "revision": a.revision,
            })).collect::<Vec<_>>(),
            "decisions": plan.decisions,
            "comments": self.plan_comments(&plan, content.as_deref()),
            "pickedOptions": picked_options,
        }))
    }

    /// `artifact_get_plan` for a caller whose live role is `role`. Only a
    /// Worker is scope-fenced: it gets the local [`WorkerContextPacket`]
    /// (contracts, matching memory rules and its own task section, in
    /// prompt-cache order) instead of the whole plan. Every other role gets
    /// [`Self::agent_get_plan`] unchanged.
    ///
    /// [`WorkerContextPacket`]: crate::context_slice::WorkerContextPacket
    pub fn agent_get_plan_for_role(
        &self,
        caller: &AgentCaller,
        role: Option<AgentRoleProfile>,
        scope: &WorkerPlanScope,
        record_profile: impl FnOnce(Vec<mast_proto::token_usage::UsageDiagnostic>),
    ) -> Outcome<Value> {
        self.agent_get_plan_from(caller, caller, role, scope, record_profile)
    }

    /// [`Self::agent_get_plan_for_role`] reading the plan pinned for
    /// `plan_caller`'s item (an ancestor of `caller`'s) while the Worker's
    /// task slice is still cut for `caller`'s own item.
    pub fn agent_get_plan_from(
        &self,
        caller: &AgentCaller,
        plan_caller: &AgentCaller,
        role: Option<AgentRoleProfile>,
        scope: &WorkerPlanScope,
        record_profile: impl FnOnce(Vec<mast_proto::token_usage::UsageDiagnostic>),
    ) -> Outcome<Value> {
        let mut reply = self.agent_get_plan(plan_caller)?;
        if role != Some(AgentRoleProfile::Worker) || reply["artifactId"].is_null() {
            return Ok(reply);
        }
        let kind = self.pinned_plan(plan_caller).map(|plan| plan.kind).unwrap_or_default();
        let content = reply["content"].as_str().map(str::to_owned);
        let Some(object) = reply.as_object_mut() else {
            return Ok(reply);
        };
        let Some(content) = content else {
            object.insert("scope".to_owned(), json!("full-plan"));
            object.insert(
                "note".to_owned(),
                json!("The plan's content is not readable on this device."),
            );
            return Ok(reply);
        };
        let Some(text) = sectioned_plan_text(kind, &content) else {
            // No sections to cut: say so and return the whole plan.
            object.insert("scope".to_owned(), json!("full-plan"));
            object.insert(
                "note".to_owned(),
                json!(format!(
                    "This plan is {} and has no sections, so the whole plan is returned.",
                    if kind == ArtifactKind::Plan { "not a valid structured plan" } else { "not Markdown or a structured plan" }
                )),
            );
            return Ok(reply);
        };
        object.remove("plan");
        object.remove("content");
        let title = caller
            .work_item_id
            .as_deref()
            .and_then(|item| self.work_item_title(&caller.space_id, item))
            .unwrap_or_default();
        let task_ref = context_slice::task_ref(&title);
        let extract = context_slice::extract_plan(&text, task_ref.as_deref(), &title);
        let task_slice = if extract.task_slice.is_empty() {
            let mut outline: Vec<&str> = extract.outline.iter().take(OUTLINE_LIMIT).map(String::as_str).collect();
            if extract.outline.len() > OUTLINE_LIMIT {
                outline.push("...");
            }
            format!(
                "No plan section names your task ({}). Plan outline (anchor: title):\n{}",
                task_ref.as_deref().unwrap_or("no task id in your work item title"),
                outline.join("\n")
            )
        } else {
            extract.task_slice.clone()
        };
        let (profile, profile_problems) = self.profile_compiler(caller, scope);
        let (built, profile_slice) = context_profile::build_packet_with_profile(&PacketInputs {
            tier: scope.tier,
            role_prompt: &scope.role_prompt,
            tool_schemas: &scope.tool_schemas,
            instructions: &scope.instructions,
            contracts: &extract.contracts,
            memory_rules: &scope.memory_rules,
            owned_paths: &scope.owned_paths,
            profile_slice: None,
            task_slice: &task_slice,
        }, profile);
        object.insert("scope".to_owned(), json!("worker-packet"));
        // Parse problems are reported even when no slice results, so a bad
        // tag or bad TOML is not silent.
        if !profile_problems.is_empty() {
            object.insert("profileDiagnostics".to_owned(), json!(profile_problems));
        }
        let (kept, discarded) = match &profile_slice {
            context_profile::ProfilePlacement::Used(slice) => (Some(slice), None),
            context_profile::ProfilePlacement::Discarded { slice, headroom_tokens } => (None, Some((slice, *headroom_tokens))),
            context_profile::ProfilePlacement::None => (None, None),
        };
        if let Some(slice) = kept.or(discarded.map(|(slice, _)| slice)) {
            object.insert("profileTokens".to_owned(), json!(if kept.is_some() { slice.tokens } else { 0 }));
            object.insert("profileDropped".to_owned(), json!(slice.dropped));
            let mut rows = context_profile::usage_diagnostics(slice);
            let sections: Vec<Value> = rows.iter()
                .map(|row| json!({"id": row.id, "label": row.label, "bytes": row.bytes, "stage": row.stage}))
                .collect();
            object.insert("profileSections".to_owned(), json!(sections));
            let delivered = kept.is_some() && built.is_ok();
            for row in &mut rows {
                if !delivered && row.bytes != 0 {
                    row.bytes = 0;
                    row.stage = "dropped:packet".to_owned();
                }
            }
            record_profile(rows);
        } else {
            record_profile(Vec::new());
        }
        if let Some((slice, headroom)) = discarded {
            let names: Vec<&str> = slice.uses.iter().filter(|u| u.kept).map(|u| u.title.as_str()).collect();
            object.insert("profileOverCap".to_owned(), json!(true));
            object.insert(
                "profileNote".to_owned(),
                json!(format!(
                    "The Space context profile slice ({} tokens, over the {headroom} the packet has left) was left out. Read it with context_read_slice agents:<heading>: {}",
                    slice.tokens,
                    names.join(", ")
                )),
            );
        }
        object.insert("taskAnchor".to_owned(), json!(extract.task_anchor));
        match built {
            Ok(packet) => {
                object.insert("packet".to_owned(), json!(packet.render()));
                object.insert("packetTokens".to_owned(), json!(packet.estimated_tokens));
                object.insert("tier".to_owned(), json!(packet.tier));
                object.insert("memoryRuleIds".to_owned(), json!(packet.memory_rule_ids));
                object.insert(
                    "prefixHash".to_owned(),
                    json!(packet.prefix_hash(3)),
                );
            }
            Err(PacketError::OverBudget(over)) => {
                object.insert("packet".to_owned(), Value::Null);
                object.insert("packetOverBudget".to_owned(), json!(over));
                object.insert("note".to_owned(), json!(over.to_string()));
                object.insert("outline".to_owned(), json!(extract.outline));
            }
            Err(error) => {
                return Err(ArtifactError::invalid(error.to_string()));
            }
        }
        Ok(reply)
    }

    /// `context_read_slice`: part of the pinned plan the caller reads (its own
    /// item's, or the ancestor plan the caller is scoped to by
    /// [`Self::plan_reader`]), cut at headings. Nothing else can be named.
    pub fn agent_context_read_slice(
        &self,
        caller: &AgentCaller,
        arguments: &Value,
        sink: &dyn SlicePullSink,
    ) -> Outcome<Value> {
        let args: ContextReadSliceArgs = parse_args(arguments)?;
        let anchor = match args.validate().map_err(ArtifactError::invalid)? {
            SliceTarget::Plan { anchor } => anchor,
            SliceTarget::Agents { heading } => return self.agents_slice(caller, &args, heading.as_deref(), sink),
        };
        let plan = self
            .pinned_plan(caller)
            .ok_or_else(|| ArtifactError::not_found("no plan is pinned for your work item or its project"))?;
        if plan.device_id != self.device_id() {
            return Err(ArtifactError::not_found("the plan is on another device"));
        }
        let bytes = self.current_bytes(&plan)?;
        let raw = String::from_utf8_lossy(&bytes);
        let sectioned = sectioned_plan_text(plan.kind, &raw);
        if sectioned.is_none() && anchor.is_some() {
            return Err(ArtifactError::invalid(
                "this plan has no sections, so only target plan can be read (it is cut at paragraph boundaries)",
            ));
        }
        let text = sectioned.as_deref().unwrap_or(&raw);
        let key = format!("plan:{}@{}", plan.id, plan.current_revision);
        let slice = context_slice::read_slice(text, &key, anchor.as_deref(), args.max_tokens)
            .map_err(|error| ArtifactError::invalid(error.to_string()))?;
        sink.record(&ContextSlicePull {
            chat_id: caller.chat_id.clone(),
            target: args.target.trim().to_owned(),
            reason: args.reason.trim().to_owned(),
            requested_tokens: args.max_tokens.unwrap_or(context_slice::DEFAULT_SLICE_TOKENS),
            returned_tokens: slice.estimated_tokens,
            truncated: slice.truncated,
            replay_id: slice.replay_id.clone(),
        });
        let mut reply = context_slice::slice_reply(&slice, args.target.trim());
        reply["artifactId"] = json!(plan.id);
        reply["revision"] = json!(plan.current_revision);
        if sectioned.is_none() {
            reply["note"] = json!("This plan has no sections (not Markdown or a valid structured plan); the text is the raw plan cut at paragraph boundaries.");
        }
        Ok(reply)
    }

    /// Where a chat's `.mast/AGENTS.md` and `context.toml` are looked up: the
    /// work item's execution root first, then the Space root.
    fn profile_roots(&self, caller: &AgentCaller) -> Vec<PathBuf> {
        let Ok(space) = self.local_space(&caller.space_id) else {
            return Vec::new();
        };
        let mut roots = vec![self.canonical_root(&space, caller.work_item_id.as_deref())];
        let space_root = PathBuf::from(&space.path);
        if !roots.contains(&space_root) {
            roots.push(space_root);
        }
        roots
    }

    /// The compiler of the Space context profile slice of a worker packet,
    /// given the headroom the other layers leave. It compiles to an empty slice
    /// without an `AGENTS.md`, so a Space that has not opted in is unchanged.
    fn profile_compiler(&self, caller: &AgentCaller, scope: &WorkerPlanScope) -> (impl Fn(Option<u32>) -> CompiledProfileSlice, Vec<mast_proto::context_profile::ProfileDiagnostic>) {
        let files = context_profile::load_files(&self.profile_roots(caller));
        let (sections, mut problems) = files.sections();
        let (profiles, profile_problems) = context_profile::parse_profiles(files.profiles.as_deref().unwrap_or(""));
        problems.extend(profile_problems);
        problems.extend(files.diagnostics.iter().cloned());
        let profile = profiles.for_role(ProfileRole::Worker);
        let (tier, owned_paths) = (scope.tier, scope.owned_paths.clone());
        let compile = move |headroom_tokens| {
            context_profile::compile(&context_profile::CompileInputs {
                sections: &sections,
                profile: &profile,
                role: ProfileRole::Worker,
                tier,
                owned_paths: &owned_paths,
                read_slice_available: true,
                headroom_tokens,
            })
        };
        (compile, problems)
    }

    /// `context_read_slice` with `agents` or `agents:<heading>`.
    fn agents_slice(
        &self,
        caller: &AgentCaller,
        args: &ContextReadSliceArgs,
        heading: Option<&str>,
        sink: &dyn SlicePullSink,
    ) -> Outcome<Value> {
        let files = context_profile::load_files(&self.profile_roots(caller));
        let (sections, _) = files.sections();
        let (title, slice) = context_profile::read_agents(&sections, heading, args.max_tokens).map_err(ArtifactError::not_found)?;
        sink.record(&ContextSlicePull {
            chat_id: caller.chat_id.clone(),
            target: args.target.trim().to_owned(),
            reason: args.reason.trim().to_owned(),
            requested_tokens: args.max_tokens.unwrap_or(context_slice::DEFAULT_SLICE_TOKENS),
            returned_tokens: slice.estimated_tokens,
            truncated: slice.truncated,
            replay_id: slice.replay_id.clone(),
        });
        let mut reply = context_slice::slice_reply(&slice, args.target.trim());
        reply["title"] = json!(title);
        Ok(reply)
    }

    /// The verified rules of the caller's project: `project-memory.md` in the
    /// project item's artifact folder (`.mast/artifacts/<project>/`), one
    /// `- <RULE-ID> [<scope_glob>]: <rule> (verified by <ref>)` per line.
    /// Empty when the caller is outside a project or the file does not exist.
    pub fn project_memory_rules(&self, caller: &AgentCaller) -> Vec<MemoryRule> {
        let Some(item) = caller.work_item_id.as_deref() else {
            return Vec::new();
        };
        let Ok(space) = self.local_space(&caller.space_id) else {
            return Vec::new();
        };
        let inputs = self.workspace().work_outline_inputs(&caller.space_id);
        let snapshot = mast_doc::materialize_work_outline(&caller.space_id, &inputs);
        let Some(project) = snapshot.project_root(item) else {
            return Vec::new();
        };
        let Ok(folder) = self.folder_for(&space, Some(&project.id), None) else {
            return Vec::new();
        };
        let path = self
            .artifact_dir(&space.id, &self.canonical_root(&space, Some(&project.id)), &folder)
            .join("project-memory.md");
        let Ok(bytes) = std::fs::read(&path) else {
            return Vec::new();
        };
        let bytes = &bytes[..bytes.len().min(PROJECT_MEMORY_LIMIT)];
        context_slice::parse_memory_rules(&String::from_utf8_lossy(bytes))
    }

    fn work_item_title(&self, space_id: &str, item: &str) -> Option<String> {
        let inputs = self.workspace().work_outline_inputs(space_id);
        mast_doc::materialize_work_outline(space_id, &inputs)
            .item(item)
            .map(|i| i.title.clone())
    }

    /// Read a decision sheet's sent decisions within the caller's scope.
    pub fn agent_get_decisions(&self, caller: &AgentCaller, arguments: &Value) -> Outcome<Value> {
        let id = arguments.get("artifactId").and_then(Value::as_str)
            .ok_or_else(|| ArtifactError::invalid("artifactId is required"))?;
        let artifact = self.workspace().artifact(id)
            .ok_or_else(|| ArtifactError::not_found("artifact not found: artifact_get_decisions takes a full decision sheet id; read any artifact by id, prefix or URL with artifact_read"))?;
        let in_scope = artifact.space_id == caller.space_id && match (&caller.work_item_id, artifact.plan_scope()) {
            (Some(item), Some(PlanScope::WorkItem(theirs))) => item == theirs,
            (None, Some(PlanScope::Chat(chat))) => chat == caller.chat_id,
            _ => false,
        };
        if !in_scope || artifact.kind != ArtifactKind::DecisionSheet || artifact.archived_at.is_some() {
            return Err(ArtifactError::not_found(
                "decision sheet not found: artifact_get_decisions reads the decision sheets of your own work item; read any other artifact by id with artifact_read",
            ));
        }
        let bytes = self.current_bytes(&artifact)?;
        let source = std::str::from_utf8(&bytes).map_err(|_| ArtifactError::invalid("sheet is not UTF-8"))?;
        let sheet = mast_proto::decision_sheet::DecisionSheet::parse(source).map_err(ArtifactError::invalid)?;
        let (_, orphans) = mast_proto::decision_sheet::partition_decisions(&sheet, &artifact.decisions);
        let orphan_ids: Vec<&str> = orphans.iter().map(|d| d.row_id.as_str()).collect();
        Ok(json!({"artifactId": artifact.id, "title": artifact.title, "revision": artifact.current_revision,
            "decisions": artifact.decisions.iter().map(|d| { let mut value = serde_json::to_value(d).unwrap(); value["answer"] = if d.override_recommendation { json!(d.note) } else { Value::Null }; value }).collect::<Vec<_>>(), "orphanedRowIds": orphan_ids}))
    }

    /// `artifact_read`: any artifact of the caller's Space (every Space when
    /// `any_space`, the personal assistant's reach) by full id, unique prefix
    /// or `mast-artifact:` URL, optionally one revision, sliced for long
    /// text. An artifact on another device, or a binary one, returns its
    /// metadata with `contentAvailable: false`.
    pub fn agent_read(&self, caller: &AgentCaller, arguments: &Value, any_space: bool) -> Outcome<Value> {
        let args: ReadArgs = parse_args(arguments)?;
        let id = artifact_read_id(&args.artifact_id)
            .ok_or_else(|| ArtifactError::invalid("artifactId is required: an artifact id, a unique prefix or a mast-artifact:<id> URL"))?;
        let artifact = match self.workspace().artifact(id) {
            Some(artifact) => artifact,
            None => self.artifact_by_prefix(&caller.space_id, id)?,
        };
        if !any_space && artifact.space_id != caller.space_id {
            return Err(ArtifactError::forbidden(format!(
                "artifact {} belongs to another Space; artifact_read reaches the artifacts of your chat's Space only",
                artifact.id
            )));
        }
        let revision = match args.revision {
            Some(number) => Some(artifact.revision(number).cloned().ok_or_else(|| {
                let kept: Vec<String> = artifact.revisions.iter().map(|r| r.id.to_string()).collect();
                ArtifactError::not_found(format!(
                    "artifact {} has no revision {number}; kept revisions: {}",
                    artifact.id,
                    if kept.is_empty() { "none".to_owned() } else { kept.join(", ") }
                ))
            })?),
            None => artifact.current().cloned(),
        };
        let revision_number = revision.as_ref().map_or(artifact.current_revision, |r| r.id);
        let mut reply = json!({
            "artifactId": artifact.id,
            "title": artifact.title,
            "kind": artifact.kind,
            "role": artifact.role,
            "workItemId": artifact.work_item_id,
            "chatId": artifact.chat_id,
            "revision": revision_number,
            "currentRevision": artifact.current_revision,
            "storedPath": artifact.stored_path,
            "url": artifact.url(),
            "deviceId": artifact.device_id,
            "archived": artifact.archived_at.is_some(),
            "pinnedAsPlan": artifact.pinned_as_plan,
            "contentAvailable": false,
            "content": Value::Null,
        });
        if let Some(revision) = &revision {
            reply["revisionNote"] = json!(revision.note);
            reply["revisionAt"] = json!(revision.at);
        }
        if artifact.device_id != self.device_id() {
            reply["note"] = json!(format!(
                "This artifact is stored on device {}; its content is not readable from this device. Open it in Mast, or ask a chat on that device.",
                artifact.device_id
            ));
            return Ok(reply);
        }
        if artifact.kind == ArtifactKind::Image {
            reply["note"] = json!("This artifact is an image; open storedPath to view it.");
            return Ok(reply);
        }
        let bytes = match &revision {
            Some(revision) if revision.id != artifact.current_revision => self.bytes_of_revision(&artifact, revision)?,
            _ => self.current_bytes(&artifact)?,
        };
        let Ok(text) = String::from_utf8(bytes) else {
            reply["note"] = json!("This artifact is not UTF-8 text; open storedPath instead.");
            return Ok(reply);
        };
        let max_tokens = args.max_tokens.unwrap_or(READ_DEFAULT_TOKENS).clamp(READ_MIN_TOKENS, READ_MAX_TOKENS);
        let (start, end) = read_window(&text, args.offset.unwrap_or(0), max_tokens as usize * 4);
        reply["contentAvailable"] = json!(true);
        reply["content"] = json!(&text[start..end]);
        reply["offset"] = json!(start);
        reply["totalBytes"] = json!(text.len());
        reply["nextOffset"] = if end < text.len() { json!(end) } else { Value::Null };
        if end < text.len() {
            reply["note"] = json!(format!(
                "Bytes {start}-{end} of {}. Call artifact_read again with offset {end} for the rest.",
                text.len()
            ));
        }
        Ok(reply)
    }

    /// The one artifact of `space_id` whose id starts with `prefix` (at
    /// least 6 characters).
    fn artifact_by_prefix(&self, space_id: &str, prefix: &str) -> Outcome<ArtifactView> {
        if prefix.chars().count() < 6 {
            return Err(ArtifactError::not_found(format!(
                "artifact {prefix} not found; an id prefix must be at least 6 characters"
            )));
        }
        let mut matches: Vec<ArtifactView> = self
            .workspace()
            .artifacts_of_space(space_id)
            .into_iter()
            .filter(|artifact| artifact.id.starts_with(prefix))
            .collect();
        match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => Err(ArtifactError::not_found(format!(
                "artifact {prefix} not found in your chat's Space; artifact_read reaches the artifacts of your chat's Space only"
            ))),
            _ => Err(ArtifactError::invalid(format!(
                "artifact prefix {prefix} is ambiguous: matches {}",
                matches.iter().map(|a| a.id.as_str()).collect::<Vec<_>>().join(", ")
            ))),
        }
    }

    /// The bytes of a kept, non-current revision: its snapshot, else the
    /// stored file when it still hashes to that revision.
    fn bytes_of_revision(&self, artifact: &ArtifactView, revision: &ArtifactRevision) -> Outcome<Vec<u8>> {
        if let Ok(bytes) = std::fs::read(self.snapshot_path(&artifact.id, &revision.hash)) {
            return Ok(bytes);
        }
        match read_file(Path::new(&artifact.stored_path)) {
            Ok(live) if content_hash(&live) == revision.hash => Ok(live),
            _ => Err(ArtifactError::not_found(format!(
                "the content of revision {} of artifact {} is no longer kept",
                revision.id, artifact.id
            ))),
        }
    }

    /// Options artifacts in the caller's scope with a pick:
    /// `[{artifactId, title, optionId, label, note?, at, revision}]`.
    fn picked_options(&self, caller: &AgentCaller) -> Vec<Value> {
        self.workspace()
            .artifacts_of_space(&caller.space_id)
            .into_iter()
            .filter(|a| a.archived_at.is_none() && a.kind == ArtifactKind::Options)
            .filter(|a| match (&caller.work_item_id, a.plan_scope()) {
                (Some(item), Some(PlanScope::WorkItem(theirs))) => item == theirs,
                (None, Some(PlanScope::Chat(chat))) => chat == caller.chat_id,
                _ => false,
            })
            .filter_map(|a| {
                let pick = a.picked.clone()?;
                Some(json!({
                    "artifactId": a.id,
                    "title": a.title,
                    "optionId": pick.option_id,
                    "label": pick.label,
                    "note": pick.note,
                    "at": pick.at,
                    "revision": pick.revision,
                }))
            })
            .collect()
    }

    /// `artifact_render_check`.
    pub fn agent_render_check(&self, caller: &AgentCaller, arguments: &Value) -> Outcome<Value> {
        let args: RenderCheckArgs = parse_args(arguments)?;
        let viewports = args.effective_viewports();
        let themes = args.effective_themes();
        let artifact_id = args.artifact_id.clone().filter(|id| !id.trim().is_empty());
        let path = args.path.clone().filter(|p| !p.trim().is_empty());
        let mut request = ArtifactRenderRequest {
            viewport: viewports[0].size(),
            theme: themes[0],
            viewports,
            themes,
            ..ArtifactRenderRequest::default()
        };
        match (artifact_id, path) {
            (Some(id), _) => {
                let artifact = self
                    .workspace()
                    .artifact(&id)
                    .ok_or_else(|| ArtifactError::not_found(format!("artifact {id} not found")))?;
                if !caller.owns(&artifact) {
                    return Err(ArtifactError::forbidden(
                        "this artifact belongs to another work item or chat",
                    ));
                }
                let artifact = self.local_artifact(&id)?;
                let bytes = self.current_bytes(&artifact)?;
                let dir = Path::new(&artifact.stored_path)
                    .parent()
                    .unwrap_or(Path::new("/"))
                    .to_path_buf();
                request.artifact_id = Some(artifact.id.clone());
                request.title = artifact.title.clone();
                request.kind = artifact.kind;
                request.path = artifact.stored_path.clone();
                request.companions = artifact
                    .companions
                    .iter()
                    .filter_map(|c| {
                        let bytes = read_file(&dir.join(c)).ok()?;
                        Some(ArtifactRenderCompanion {
                            path: c.clone(),
                            content: String::from_utf8_lossy(&bytes).into_owned(),
                        })
                    })
                    .collect();
                set_content(&mut request, bytes);
            }
            (None, Some(raw)) => {
                let path = self.agent_path(caller, &raw)?;
                let bytes = read_file(&path)?;
                let kind = args
                    .kind
                    .as_deref()
                    .and_then(ArtifactKind::parse)
                    .unwrap_or_else(|| render_path_kind(&path, &bytes));
                request.title = default_title_for(&path);
                request.kind = kind;
                request.path = path.to_string_lossy().into_owned();
                if kind == ArtifactKind::Options {
                    let manifest = OptionsManifest::parse(&String::from_utf8_lossy(&bytes))?;
                    let dir = path.parent().unwrap_or(Path::new("/"));
                    request.companions = manifest
                        .options
                        .iter()
                        .filter_map(|o| {
                            let bytes = read_file(&dir.join(&o.path)).ok()?;
                            Some(ArtifactRenderCompanion {
                                path: o.path.clone(),
                                content: String::from_utf8_lossy(&bytes).into_owned(),
                            })
                        })
                        .collect();
                }
                set_content(&mut request, bytes);
            }
            (None, None) => {
                return Err(ArtifactError::invalid("pass artifactId or path"));
            }
        }
        self.inner.render.check_rate(&caller.run_id)?;
        let viewport = request.viewport;
        match self.inner.render.request(request) {
            Ok(result) => {
                let screenshots = save_render_screenshots(&result, viewport)?;
                let warnings = result
                    .errors
                    .into_iter()
                    .map(|error| format!("Error: {error}"))
                    .chain(result.warnings)
                    .chain(result.layout_warnings.into_iter().map(|warning| {
                        format!(
                            "{} ({}, {}): {}",
                            warning.kind, warning.viewport, warning.theme, warning.selector
                        )
                    }));
                Ok(render_check_reply(false, screenshots, warnings))
            }
            Err(error) if error.code == ArtifactErrorCode::RenderUnavailable => {
                let message = error
                    .message
                    .strip_prefix("artifact/renderUnavailable:")
                    .unwrap_or(&error.message)
                    .trim()
                    .to_owned();
                Ok(render_check_reply(true, Vec::new(), [message]))
            }
            Err(error) => Err(error),
        }
    }

    // ── marker fallback ─────────────────────────────────────────────────────

    /// Register files an assistant message links with `mast-artifact:<path>`
    /// (and Codex `visualize` references) once per (chat, path). Best effort:
    /// failures are logged. Runs on a blocking thread when a runtime exists.
    pub fn note_assistant_text(&self, chat_id: &str, text: &str) {
        let has_marker = text.contains(mast_proto::artifacts::ARTIFACT_URL_SCHEME);
        let has_visualize = text.contains(mast_proto::visualize::ENVELOPE_PREFIX)
            || text.contains(mast_proto::visualize::LINE_PREFIX);
        if !has_marker && !has_visualize {
            return;
        }
        let service = self.clone();
        let chat_id = chat_id.to_owned();
        let text = text.to_owned();
        let work = move || {
            let imported = service.import_markers(&chat_id, &text);
            if imported > 0 {
                tracing::info!(chat = %chat_id, imported, "registered linked artifacts");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(work);
            }
            Err(_) => work(),
        }
    }

    /// The synchronous body of [`Self::note_assistant_text`]: returns how
    /// many files it registered.
    pub fn import_markers(&self, chat_id: &str, text: &str) -> usize {
        let Some(chat) = self.workspace().chat(chat_id).ok().flatten() else {
            return 0;
        };
        let Some(space_id) = chat.space_id.clone().filter(|s| !s.is_empty()) else {
            return 0;
        };
        let Ok(space) = self.local_space(&space_id) else {
            return 0;
        };
        let caller = AgentCaller {
            chat_id: chat_id.to_owned(),
            run_id: String::new(),
            space_id: space.id.clone(),
            device_id: self.device_id().to_owned(),
            work_item_id: self.workspace().chat_assigned_work_item(chat_id, &space.id),
        };
        let mut wanted: Vec<(String, String, Option<ArtifactKind>)> = artifact_links(text)
            .into_iter()
            .filter(|link| !link.is_id())
            .map(|link| (link.target, link.label, None))
            .collect();
        for reference in mast_proto::visualize::references(text) {
            wanted.push((
                reference.path,
                reference.title,
                Some(ArtifactKind::HtmlFragment),
            ));
        }
        let mut imported = 0;
        for (target, label, kind) in wanted {
            let Ok(path) = self.agent_path(&caller, &target) else {
                tracing::debug!(chat = %chat_id, %target, "artifact link outside the chat's folders");
                continue;
            };
            let key = format!(
                "{MARKER_LEDGER_PREFIX}{}",
                mast_proto::derive_id(
                    &format!("{chat_id}\u{0}{}", path.display()),
                    "artifact-marker"
                )
            );
            if self.workspace().ledger_holds(&key) || !path.is_file() {
                continue;
            }
            let title = if label.trim().is_empty() {
                default_title_for(&path)
            } else {
                label
            };
            let result = self.record(PublishRequest {
                space_id: space.id.clone(),
                work_item_id: caller.work_item_id.clone(),
                chat_id: Some(chat_id.to_owned()),
                source: path.clone(),
                title,
                kind,
                role: None,
                note: IMPORTED_NOTE.to_owned(),
                pin_as_plan: false,
                operation_id: None,
                expected_base: None,
                by: caller.actor(),
            });
            match result {
                Ok(_) => {
                    let _ = self.workspace().ledger_mark(&key);
                    imported += 1;
                }
                Err(error) => {
                    tracing::info!(chat = %chat_id, path = %path.display(), %error, "artifact link not registered")
                }
            }
        }
        imported
    }
}

const RENDER_CHECK_REPLY_MAX_BYTES: usize = 4 * 1024;
const RENDER_CHECK_OMITTED_RESERVE_BYTES: usize = 24;
const RENDER_DIR_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const RENDER_CHECK_MAX_WARNINGS: usize = 20;
const RENDER_CHECK_WARNING_MAX_CHARS: usize = 200;

fn render_check_reply(
    unavailable: bool,
    screenshots: Vec<Value>,
    warnings: impl IntoIterator<Item = String>,
) -> Value {
    let mut reply = json!({
        "renderUnavailable": unavailable,
        "screenshots": [],
        "warnings": [],
    });
    // Leave room for the `warningsOmitted` count added below.
    let mut bytes = reply.to_string().len() + RENDER_CHECK_OMITTED_RESERVE_BYTES;
    let warnings: Vec<String> = warnings.into_iter().collect();
    let warning_total = warnings.len();
    for (field, entries) in [
        ("screenshots", screenshots),
        (
            "warnings",
            warnings
                .iter()
                .take(RENDER_CHECK_MAX_WARNINGS)
                .map(|warning| json!(clip_chars(warning, RENDER_CHECK_WARNING_MAX_CHARS)))
                .collect(),
        ),
    ] {
        let array = reply[field]
            .as_array_mut()
            .expect("reply field is an array");
        for entry in entries {
            let entry_bytes = entry.to_string().len() + usize::from(!array.is_empty());
            if bytes + entry_bytes > RENDER_CHECK_REPLY_MAX_BYTES {
                break;
            }
            array.push(entry);
            bytes += entry_bytes;
        }
    }
    let kept = reply["warnings"].as_array().map_or(0, Vec::len);
    if warning_total > kept {
        reply["warningsOmitted"] = json!(warning_total - kept);
    }
    reply
}

/// Delete `mast-render-*` directories under `parent` older than `max_age`. Best effort: screenshots must outlive the call that made
/// them, so they are pruned on a later call instead.
fn prune_render_dirs(parent: &Path, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let is_render_dir = entry.file_name().to_string_lossy().starts_with("mast-render-");
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if is_render_dir && old && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn save_render_screenshots(
    result: &ArtifactRenderCheckResult,
    viewport: ArtifactViewport,
) -> Outcome<Vec<Value>> {
    let mut images = result
        .screenshots
        .iter()
        .take(artifact_limits::MAX_RENDER_IMAGES)
        .map(|shot| (shot.png_base64.as_str(), shot.width, shot.height));
    let first = images.next().or_else(|| {
        result
            .screenshot_png_base64
            .as_deref()
            .map(|png| (png, viewport.width, viewport.height))
    });
    let Some(first) = first else {
        return Ok(Vec::new());
    };
    prune_render_dirs(&std::env::temp_dir(), RENDER_DIR_MAX_AGE);
    let dir = tempfile::Builder::new()
        .prefix("mast-render-")
        .tempdir()
        .map_err(|error| ArtifactError::io(error.to_string()))?;
    let mut screenshots = Vec::new();
    for (index, (png, width, height)) in std::iter::once(first).chain(images).enumerate() {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png)
            .map_err(|error| {
                ArtifactError::new(ArtifactErrorCode::RenderFailed, error.to_string())
            })?;
        let path = dir.path().join(format!("{index}.png"));
        std::fs::write(&path, &bytes).map_err(|error| io_error("write", &path, error))?;
        let path = path
            .to_str()
            .ok_or_else(|| ArtifactError::io("screenshot path is not valid UTF-8"))?;
        screenshots
            .push(json!({ "path": path, "width": width, "height": height, "bytes": bytes.len() }));
    }
    // Keep the files available to the caller after this tool call returns.
    let _ = dir.keep();
    Ok(screenshots)
}

fn set_content(request: &mut ArtifactRenderRequest, bytes: Vec<u8>) {
    if request.kind.is_binary() {
        request.encoding = ArtifactContentEncoding::Base64;
        request.content = base64::engine::general_purpose::STANDARD.encode(bytes);
    } else {
        request.encoding = ArtifactContentEncoding::Utf8;
        request.content = String::from_utf8_lossy(&bytes).into_owned();
    }
}

fn encode_reply(
    artifact: &ArtifactView,
    kind: ArtifactKind,
    revision: u32,
    path: &Path,
    bytes: Vec<u8>,
) -> ArtifactContentReply {
    let hash = content_hash(&bytes);
    let size_bytes = bytes.len() as u64;
    let (encoding, content) = if kind.is_binary() {
        (
            ArtifactContentEncoding::Base64,
            base64::engine::general_purpose::STANDARD.encode(&bytes),
        )
    } else {
        (
            ArtifactContentEncoding::Utf8,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    };
    ArtifactContentReply {
        artifact_id: artifact.id.clone(),
        kind,
        revision,
        hash,
        mime_type: mime_type_for(&path.to_string_lossy()).to_owned(),
        encoding,
        content,
        size_bytes,
        wrapper_html: None,
    }
}

fn clip_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => text[..cut].trim_end().to_owned(),
        None => text.to_owned(),
    }
}

#[allow(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_check_reply_caps_serialized_bytes_and_warnings() {
        let screenshots = vec![json!({
            "path": "/tmp/render.png", "width": 800, "height": 800, "bytes": 200_000,
        })];
        let reply = render_check_reply(
            false,
            screenshots.clone(),
            std::iter::repeat_n("\u{0000}🦀\"".repeat(200), 30),
        );
        assert!(reply.to_string().len() <= 4 * 1024);
        assert_eq!(reply["screenshots"], json!(screenshots));
        assert_eq!(reply["renderUnavailable"], false);
        let warnings = reply["warnings"].as_array().unwrap();
        assert!(!warnings.is_empty() && warnings.len() < 20);
        assert_eq!(warnings[0].as_str().unwrap().chars().count(), 200);

        let reply = render_check_reply(true, Vec::new(), std::iter::repeat_n("short".into(), 30));
        assert_eq!(reply["warnings"].as_array().unwrap().len(), 20);
        assert_eq!(reply["warningsOmitted"], 10);
        assert_eq!(reply["renderUnavailable"], true);

        let reply = render_check_reply(false, Vec::new(), ["one".to_owned()]);
        assert!(reply.get("warningsOmitted").is_none());
    }

    #[test]
    fn render_check_reply_reports_warnings_dropped_for_size_within_budget() {
        let reply = render_check_reply(false, Vec::new(), std::iter::repeat_n("x".repeat(200), 20));
        let kept = reply["warnings"].as_array().unwrap().len();
        assert!(kept < 20);
        assert_eq!(reply["warningsOmitted"], 20 - kept);
        assert!(reply.to_string().len() <= 4 * 1024);
    }

    #[test]
    fn prune_render_dirs_removes_only_old_render_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["mast-render-a", "other-dir"] {
            std::fs::create_dir(tmp.path().join(name)).unwrap();
        }
        prune_render_dirs(tmp.path(), std::time::Duration::from_secs(3600));
        assert!(tmp.path().join("mast-render-a").exists());
        std::thread::sleep(std::time::Duration::from_millis(20));
        prune_render_dirs(tmp.path(), std::time::Duration::ZERO);
        assert!(!tmp.path().join("mast-render-a").exists());
        assert!(tmp.path().join("other-dir").exists());
    }

    fn git_init(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "root"],
        ] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(&args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    #[test]
    fn main_checkout_of_a_worktree_is_the_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical(tmp.path());
        let repo = root.join("repo");
        git_init(&repo);
        let wt = root.join("wt");
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["worktree", "add", "-q", "-b", "feature"])
                .arg(&wt)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(main_checkout(&wt).unwrap(), repo);
        assert_eq!(main_checkout(&repo).unwrap(), repo);
        assert_eq!(main_checkout(&root.join("nowhere")), None);
    }

    #[test]
    fn exclude_is_appended_once_and_never_touches_gitignore() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = canonical(tmp.path()).join("repo");
        git_init(&repo);
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        assert!(ensure_excluded(&repo).unwrap());
        assert!(!ensure_excluded(&repo).unwrap());
        let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches(".mast/").count(), 1, "{exclude}");
        assert_eq!(exclude.matches(".zeron/").count(), 0, "{exclude}");
        assert_eq!(
            std::fs::read_to_string(repo.join(".gitignore")).unwrap(),
            "target/\n"
        );
        // Ignored for real.
        std::fs::create_dir_all(repo.join(".mast/artifacts")).unwrap();
        std::fs::write(repo.join(".mast/artifacts/x.md"), "x").unwrap();
        let status = git(&repo, &["status", "--porcelain"]).unwrap();
        assert!(!status.contains(".mast"), "{status}");
    }

    #[test]
    fn exclude_only_adds_the_missing_entry() {
        // A pre-existing unrelated entry is kept and `.mast/` is still added.
        let tmp = tempfile::tempdir().unwrap();
        let repo = canonical(tmp.path()).join("repo");
        git_init(&repo);
        let path = repo.join(".git/info/exclude");
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        text.push_str("/.other/\n");
        std::fs::write(&path, text).unwrap();
        assert!(ensure_excluded(&repo).unwrap());
        let exclude = std::fs::read_to_string(&path).unwrap();
        assert_eq!(exclude.matches(".other").count(), 1, "{exclude}");
        assert_eq!(exclude.matches(".mast/").count(), 1, "{exclude}");
        assert!(!ensure_excluded(&repo).unwrap());
    }

    #[test]
    fn canonical_of_stored_knows_only_the_mast_root() {
        let stored = Path::new("/repo/.mast/artifacts/item-1/plan.md");
        assert_eq!(canonical_of_stored(stored), Some(PathBuf::from("/repo")));
        let legacy = Path::new("/repo/.zeron/artifacts/item-1/plan.md");
        assert_eq!(canonical_of_stored(legacy), None);
    }

    #[test]
    fn render_broker_routes_to_the_newest_subscriber_and_times_out() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let broker = Arc::new(RenderBroker::default());
            broker.set_timeout(Duration::from_millis(300));
            let unavailable = tokio::task::spawn_blocking({
                let broker = broker.clone();
                move || broker.request(ArtifactRenderRequest::default())
            })
            .await
            .unwrap();
            assert_eq!(
                unavailable.unwrap_err().code,
                ArtifactErrorCode::RenderUnavailable
            );
            let mut stream = broker.subscribe();
            assert_eq!(broker.subscriber_count(), 1);
            let waiter = tokio::task::spawn_blocking({
                let broker = broker.clone();
                move || {
                    broker.request(ArtifactRenderRequest {
                        title: "T".into(),
                        ..Default::default()
                    })
                }
            });
            let item = stream.next().await.unwrap();
            let request: ArtifactRenderRequest = serde_json::from_value(item).unwrap();
            assert_eq!(request.title, "T");
            assert!(broker.respond(ArtifactRenderResultParams {
                request_id: request.request_id.clone(),
                result: Some(ArtifactRenderCheckResult {
                    screenshot_png_base64: Some("iVBOR".into()),
                    errors: vec!["e".into()],
                    warnings: vec![],
                    ..Default::default()
                }),
                error: None,
            }));
            let result = waiter.await.unwrap().unwrap();
            assert_eq!(result.errors, vec!["e".to_owned()]);
            assert!(!broker.respond(ArtifactRenderResultParams {
                request_id: request.request_id,
                ..Default::default()
            }));
            // Unanswered → timeout.
            let timed_out = tokio::task::spawn_blocking({
                let broker = broker.clone();
                move || broker.request(ArtifactRenderRequest::default())
            });
            let _ = stream.next().await.unwrap();
            assert_eq!(
                timed_out.await.unwrap().unwrap_err().code,
                ArtifactErrorCode::RenderTimeout
            );
            drop(stream);
            assert_eq!(broker.subscriber_count(), 0);
        });
    }

    #[test]
    fn render_path_detects_structured_json_kind() {
        for (kind, expected) in [("decision-sheet", ArtifactKind::DecisionSheet), ("plan", ArtifactKind::Plan), ("options", ArtifactKind::Options)] {
            let content = format!(r#"{{"kind":"{kind}"}}"#);
            assert_eq!(render_path_kind(Path::new("example.json"), content.as_bytes()), expected);
        }
        assert_eq!(render_path_kind(Path::new("example.json"), b"{}"), ArtifactKind::Markdown);
    }

    #[test]
    fn render_checks_are_rate_limited_per_run() {
        let broker = RenderBroker::default();
        for _ in 0..artifact_limits::RENDER_CHECKS_PER_MINUTE {
            broker.check_rate("run-1").unwrap();
        }
        assert_eq!(
            broker.check_rate("run-1").unwrap_err().code,
            ArtifactErrorCode::RateLimited
        );
        broker.check_rate("run-2").unwrap();
    }
}
