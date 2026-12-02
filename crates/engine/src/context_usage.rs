//! Per-chat context-window usage percent — session-canvas parity (ticket
//! 002): tile sizing on the overview grid scales with how full a chat's
//! context window is (`session_canvas.html`'s `tileSize`, html:1040-1043).
//!
//! Two sources, tried in order:
//!
//! 1. **Live**: the chat's own [`mast_doc::SessionDoc`] `contextUsage` meta
//!    stamp. Mast's live run loop already tracks this for the composer's own
//!    context meter — `crates/harness/src/claude/normalize.rs`'s
//!    `Frame::Assistant` handling sums the harness's assistant-message
//!    `usage.{input_tokens,cache_read_input_tokens,cache_creation_input_tokens}`
//!    fields into an `AgentEvent::ContextUsage`, which `sessions.rs` writes
//!    into the doc via `SessionDoc::update_context_usage`
//!    (`crates/doc/src/schema.rs`). That write is part of the doc's persisted
//!    snapshot, not just in-memory run state, so a bare snapshot load +
//!    `LoroDoc::import` — the same lightweight peek
//!    `external_import.rs::repair_missing_timestamps` uses, deliberately
//!    bypassing `DocHost`'s warm-doc/LRU/room machinery — answers this for
//!    ANY chat that has run at least one turn through this engine, including
//!    across an engine restart (the snapshot survives it) and for a chat
//!    that isn't currently streaming.
//!
//! 2. **Transcript-tail fallback**: for a chat with no live doc stamp yet
//!    (an externally-imported/adopted session whose doc never went through
//!    the live run loop — by far the common case for a bulk-imported
//!    history — or a freshly-restarted engine that hasn't run a turn yet
//!    this process), tail-read the chat's on-disk Claude Code transcript
//!    (`~/.claude/projects/<project>/<session_id>.jsonl`) for the most
//!    recent NON-sidechain assistant message's `usage` block. Mirrors
//!    `session_canvas_server.py`'s own `context_pct_from_usage`
//!    (server.py:270-278) exactly, including its cache-by-`(path, mtime)`
//!    strategy (`_transcript_analysis_cache`) so an unchanged transcript is
//!    never re-read. Unlike `external_import.rs::parse_transcript`, this
//!    never parses the file front-to-back — it reads backward from EOF in
//!    growing chunks until it finds one qualifying line or gives up.
//!
//! Live usage uses the recorded context window. When no window is recorded,
//! including transcript-tail fallback, the divisor defaults to 200,000 tokens.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use loro::LoroDoc;
use mast_doc::SessionDoc;
use mast_proto::HarnessId;
use mast_sync::DocsStore;
use serde_json::Value;

use crate::EngineError;
use crate::external_import::ExternalSessionImporter;
use crate::managed_accounts::ManagedAccounts;
use crate::workspace_host::WorkspaceHost;

/// Default context window when the session does not report one.
pub const CONTEXT_WINDOW_TOKENS: u64 = 200_000;

pub fn pct_from_tokens(tokens: u64, window: Option<u64>) -> f32 {
    let window = window
        .filter(|window| *window > 0)
        .unwrap_or(CONTEXT_WINDOW_TOKENS);
    (tokens as f64 / window as f64).min(1.0) as f32
}

/// Backward tail-read starting window and hard cap — see
/// [`tail_last_assistant_usage_tokens`]. Doubling from 64KiB up to 8MiB
/// covers any transcript whose most recent assistant turn didn't have
/// several megabytes of tool output wedged after its own `usage` line, which
/// in practice is effectively always (a `usage` block accompanies EVERY
/// assistant message, one per turn).
const TAIL_INITIAL_WINDOW: u64 = 64 * 1024;
const TAIL_MAX_WINDOW: u64 = 8 * 1024 * 1024;

struct TailEntry {
    mtime: SystemTime,
    tokens: Option<u64>,
}

struct Inner {
    /// `session_id` -> resolved on-disk transcript path, cached after the
    /// first successful resolution (a session's transcript file never moves
    /// once created) — avoids re-globbing `~/.claude/projects` on every
    /// overview poll tick for a chat with no live doc stamp yet.
    session_paths: Mutex<HashMap<String, PathBuf>>,
    /// `(path)` -> the last-seen most-recent-assistant-usage token sum and
    /// the mtime it was read at — mirrors `session_canvas_server.py`'s
    /// `_transcript_analysis_cache`: an unchanged file is never re-read.
    tail_cache: Mutex<HashMap<PathBuf, TailEntry>>,
    /// Per-project accounts: a chat pinned to a managed home keeps its
    /// transcripts under that home, not `~/.claude` / `~/.codex`.
    managed: Mutex<Option<ManagedAccounts>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Cheap to clone (an `Arc` around the shared caches, plus the store handle
/// every chat doc already shares) — same shape as `PrTicketCache`/
/// `ExternalSessionImporter`.
#[derive(Clone)]
pub struct ContextUsageProvider {
    store: Arc<DocsStore>,
    inner: Arc<Inner>,
}

impl ContextUsageProvider {
    pub fn new(store: Arc<DocsStore>) -> Self {
        Self {
            store,
            inner: Arc::new(Inner {
                session_paths: Mutex::new(HashMap::new()),
                tail_cache: Mutex::new(HashMap::new()),
                managed: Mutex::new(None),
            }),
        }
    }

    /// Resolve transcripts for chats pinned to a managed account under that
    /// account's home. Called once at boot, after the accounts exist.
    pub fn set_managed_accounts(&self, managed: ManagedAccounts) {
        *lock(&self.inner.managed) = Some(managed);
    }

    /// The managed home `chat_id` is pinned to for `harness`, if any.
    fn pinned_home(&self, chat_id: &str, harness: HarnessId) -> Option<PathBuf> {
        lock(&self.inner.managed)
            .as_ref()?
            .pinned_home(chat_id, harness)
    }

    /// Best-effort context-window occupancy for `chat_id`, `0.0..=1.0`.
    /// `None` only when there's truly nothing to compute it from: no live
    /// doc stamp AND no resolvable on-disk transcript (e.g. a chat that has
    /// never run a single turn anywhere). Blocking (a doc snapshot load plus,
    /// on the fallback path, filesystem reads) — run off the async path
    /// (`tokio::task::spawn_blocking`), matching every other filesystem-
    /// touching method in this crate's RPC layer.
    pub fn context_pct_for_chat(
        &self,
        workspace: &WorkspaceHost,
        importer: &ExternalSessionImporter,
        chat_id: &str,
    ) -> Result<Option<f32>, EngineError> {
        if let Some(pct) = self.live_pct(chat_id)? {
            return Ok(Some(pct));
        }
        let path = self.transcript_path_for_chat(workspace, importer, chat_id)?;
        Ok(path.and_then(|path| self.tail_pct(&path)))
    }

    /// Resolve `chat_id`'s on-disk Claude Code transcript path, trying the
    /// external-import cursor first (`ExternalSessionImporter::transcript_path_for`
    /// — the only source for a chat that was bulk/one-off imported) then
    /// falling back to the chat's own recorded harness session id (see
    /// [`Self::resolve_from_harness_session`]) — the same two-source
    /// resolution [`Self::context_pct_for_chat`]'s fallback path already
    /// used inline. Factored out as its own public method so OTHER callers
    /// that need "where is this chat's transcript on disk" (e.g. subagent
    /// scanning's `SCAN_CHAT_SUBAGENTS` handler) don't have to re-derive the
    /// same two-source resolution and risk quietly covering fewer chats than
    /// context-usage lookups do — which is exactly what happened before this
    /// method existed: subagent scanning only ever tried the import-cursor
    /// source, so a chat Mast itself launched (the common case for one
    /// actively spawning subagents) never resolved a transcript at all.
    pub fn transcript_path_for_chat(
        &self,
        workspace: &WorkspaceHost,
        importer: &ExternalSessionImporter,
        chat_id: &str,
    ) -> Result<Option<PathBuf>, EngineError> {
        Ok(match importer.transcript_path_for(chat_id)? {
            Some(path) => Some(path),
            None => self.resolve_from_harness_session(workspace, chat_id),
        })
    }

    /// Live source: see the module doc comment's point 1.
    fn live_pct(&self, chat_id: &str) -> Result<Option<f32>, EngineError> {
        let Some(bytes) = self.store.load_snapshot(chat_id)? else {
            return Ok(None);
        };
        let loro = LoroDoc::new();
        if loro.import(&bytes).is_err() {
            return Ok(None); // corrupt/partial snapshot — not fatal here
        }
        let doc = SessionDoc::from_doc(loro);
        Ok(doc.context_usage().and_then(|usage| {
            usage
                .tokens
                .map(|tokens| pct_from_tokens(tokens, usage.window))
        }))
    }

    /// Fallback path's transcript resolution when the chat never went
    /// through the external-import flow (so `transcript_path_for` has no
    /// cursor to read) but DOES have a recorded harness session — e.g. a
    /// chat Mast itself launched or resumed, whose live doc stamp just
    /// hasn't landed yet this process. The empty-string "do not resume"
    /// tombstone (`WorkspaceHost::chat_harness_session`'s own contract)
    /// resolves to no session, same as having none at all.
    fn resolve_from_harness_session(
        &self,
        workspace: &WorkspaceHost,
        chat_id: &str,
    ) -> Option<PathBuf> {
        let chat = workspace.chat(chat_id).ok()??;
        let session_id = chat.harness_session_id?;
        if session_id.is_empty() {
            return None;
        }
        match chat.config.map(|config| config.harness) {
            Some(HarnessId::Codex) => self.resolve_codex_transcript_path(chat_id, &session_id),
            Some(HarnessId::ClaudeCode) => self.resolve_transcript_path(chat_id, &session_id),
            // Legacy rows may predate persisted chat config. Preserve the
            // historical Claude lookup, then try Codex's date tree rather
            // than making those sessions permanently unclassifiable.
            _ => self
                .resolve_transcript_path(chat_id, &session_id)
                .or_else(|| self.resolve_codex_transcript_path(chat_id, &session_id)),
        }
    }

    /// A chat pinned to a managed account reads only that account's home;
    /// everything else keeps the default `~/.claude/projects`.
    fn resolve_transcript_path(&self, chat_id: &str, session_id: &str) -> Option<PathBuf> {
        let root = match self.pinned_home(chat_id, HarnessId::ClaudeCode) {
            Some(home) => home.join("projects"),
            None => default_projects_root(),
        };
        self.resolve_transcript_path_under(&root, session_id)
    }

    /// Codex stores rollouts below a date tree such as
    /// `~/.codex/sessions/2026/10/01/rollout-...-<session-id>.jsonl`, unlike
    /// Claude's single project-directory level. Keep this separate from the
    /// Claude resolver so the latter's cheap, shallow lookup is unchanged.
    fn resolve_codex_transcript_path(&self, chat_id: &str, session_id: &str) -> Option<PathBuf> {
        let root = match self.pinned_home(chat_id, HarnessId::Codex) {
            Some(home) => home.join("sessions"),
            None => default_codex_sessions_root(),
        };
        self.resolve_codex_transcript_path_under(&root, session_id)
    }

    fn resolve_codex_transcript_path_under(
        &self,
        sessions_root: &Path,
        session_id: &str,
    ) -> Option<PathBuf> {
        if let Some(path) = lock(&self.inner.session_paths).get(session_id) {
            return Some(path.clone());
        }
        let suffix = format!("{session_id}.jsonl");
        let mut dirs = vec![(sessions_root.to_path_buf(), 0usize)];
        while let Some((dir, depth)) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() && depth < 3 {
                    dirs.push((path, depth + 1));
                } else if file_type.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(&suffix))
                {
                    lock(&self.inner.session_paths).insert(session_id.to_string(), path.clone());
                    return Some(path);
                }
            }
        }
        None
    }

    /// Split out from [`Self::resolve_transcript_path`] so the resolution
    /// logic is unit-testable against a synthetic project tree rather than
    /// depending on `$HOME`. Globally-unique filename convention: the
    /// session id IS the file stem regardless of which project directory it
    /// lives under — the same assumption `external_import.rs::scan`'s own
    /// "already imported" de-dupe relies on — so this stops at the first
    /// match rather than needing to reproduce Claude Code's own cwd → project
    /// directory name sanitization scheme.
    fn resolve_transcript_path_under(
        &self,
        projects_root: &Path,
        session_id: &str,
    ) -> Option<PathBuf> {
        if let Some(path) = lock(&self.inner.session_paths).get(session_id) {
            return Some(path.clone());
        }
        let entries = std::fs::read_dir(projects_root).ok()?;
        for project_dir in entries.flatten() {
            let candidate = project_dir.path().join(format!("{session_id}.jsonl"));
            if candidate.is_file() {
                lock(&self.inner.session_paths).insert(session_id.to_string(), candidate.clone());
                return Some(candidate);
            }
        }
        None
    }

    /// Transcript-tail fallback with the `(path, mtime)` cache — see the
    /// module doc comment's point 2.
    fn tail_pct(&self, path: &Path) -> Option<f32> {
        let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
        {
            let cache = lock(&self.inner.tail_cache);
            if let Some(entry) = cache.get(path)
                && entry.mtime == mtime
            {
                return entry.tokens.map(|tokens| pct_from_tokens(tokens, None));
            }
        }
        let tokens = tail_last_assistant_usage_tokens(path);
        lock(&self.inner.tail_cache).insert(path.to_path_buf(), TailEntry { mtime, tokens });
        tokens.map(|tokens| pct_from_tokens(tokens, None))
    }
}

fn default_projects_root() -> PathBuf {
    crate::repos::home_dir().join(".claude").join("projects")
}

fn default_codex_sessions_root() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::repos::home_dir().join(".codex"))
        .join("sessions")
}

/// The most recent NON-sidechain `assistant` message's summed
/// `input_tokens + cache_read_input_tokens + cache_creation_input_tokens`,
/// read from the TAIL of the transcript at `path` — never a full front-to-
/// back parse (`external_import.rs::parse_transcript`'s job, and overkill
/// for "what's the current occupancy right now"). Doubles its read window
/// from [`TAIL_INITIAL_WINDOW`] until it finds one qualifying line or can no
/// longer grow (hit [`TAIL_MAX_WINDOW`] or the start of the file). `None`
/// when the file is unreadable, empty, or truly carries no qualifying line
/// anywhere in the scanned range — a best-effort miss, matching every other
/// scan in this crate (liveness, subagent discovery, PR/ticket lookup).
fn tail_last_assistant_usage_tokens(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len == 0 {
        return None;
    }
    let mut window = TAIL_INITIAL_WINDOW.min(file_len);
    loop {
        let start = file_len.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; (file_len - start) as usize];
        file.read_exact(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.split('\n').collect();
        if start > 0 {
            // The first slice is a partial line fragment (the window started
            // mid-file) — drop it rather than risk mis-parsing a truncated
            // JSON object as "no usage here".
            lines.remove(0);
        }
        for line in lines.iter().rev() {
            if let Some(tokens) = parse_assistant_usage_line(line) {
                return Some(tokens);
            }
        }
        if start == 0 {
            return None; // scanned the whole file, found nothing
        }
        let next_window = window.saturating_mul(2).min(TAIL_MAX_WINDOW).min(file_len);
        if next_window <= window {
            return None; // capped out (or file itself is the cap) with no hit
        }
        window = next_window;
    }
}

/// One transcript line -> its assistant-usage token sum, iff it's a
/// non-sidechain `assistant` line whose `message.usage` carries at least one
/// of the three fields — mirrors the live wire parser's own gate
/// (`crates/harness/src/claude/normalize.rs`'s `Frame::Assistant` handling,
/// the `AgentEvent::ContextUsage` emission) exactly, so the fallback and live
/// paths can never silently disagree on what counts as "usage present".
/// `isSidechain` lines are a subagent's own thread (or, in
/// `external_import.rs`'s terms, out of scope for this session's own
/// context) — excluded the same way `external_import.rs::parse_transcript`
/// skips them for message content.
fn parse_assistant_usage_line(line: &str) -> Option<u64> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let usage = value.get("message")?.get("usage")?;
    const FIELDS: [&str; 3] = [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ];
    let mut found = false;
    let mut sum = 0u64;
    for key in FIELDS {
        if let Some(v) = usage.get(key).and_then(Value::as_u64) {
            sum = sum.saturating_add(v);
            found = true;
        }
    }
    found.then_some(sum)
}

/// Context swap (design plan P11): as a chat's context fills, first do the
/// lightest thing, then checkpoint and continue in a fresh session.
///
/// - At the soft-wrap fraction, old large tool results are cleared or replaced
///   by replay references, if the harness can do that in place.
/// - At the hard-swap fraction, the work is saved as a task checkpoint and the
///   chat is continued by a successor through the existing hand-off /
///   continuation path. The successor keeps the model: a swap changes the
///   session, never the model, so an experiment-pinned item is swapped like any
///   other and stays on its pin.
///
/// Running out of context is not the model's fault. This module never records
/// to the model-fit ledger, and a failure above the ceiling is attributed
/// [`crate::model_fit::Attribution::ContextOverload`], not
/// `ReasoningInadequacy` (see [`crate::model_fit::attribute`]).
pub mod swap {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use mast_proto::ModelTier;

    use crate::EngineError;
    use crate::context_slice::PacketTier;
    use crate::model_fit::ModelKey;

    /// Soft-wrap and hard-swap fractions of the context window.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct ContextThresholds {
        pub soft_wrap: f32,
        pub hard_swap: f32,
    }

    impl ContextThresholds {
        /// `None` unless `0 < soft_wrap < hard_swap <= 1`.
        pub fn new(soft_wrap: f32, hard_swap: f32) -> Option<Self> {
            (soft_wrap > 0.0 && soft_wrap < hard_swap && hard_swap <= 1.0).then_some(Self {
                soft_wrap,
                hard_swap,
            })
        }

        /// The tier's defaults: 0.40 / 0.55 for Tier 1, 0.55 / 0.70 for Tier 2, 0.65 / 0.78 for Tier 3.
        pub fn for_tier(tier: ModelTier) -> Self {
            let tier = match tier {
                ModelTier::Small => PacketTier::Tier1,
                ModelTier::Medium => PacketTier::Tier2,
                ModelTier::Large => PacketTier::Tier3,
            };
            Self {
                soft_wrap: tier.soft_wrap_fraction(),
                hard_swap: tier.hard_swap_fraction(),
            }
        }
    }

    /// Thresholds by tier, with per-model overrides. The overrides are meant to
    /// be filled from the Space's model-fit policy; until that policy carries
    /// them (and is synced) a caller sets them with [`Self::set_override`].
    #[derive(Debug, Clone, Default)]
    pub struct ContextSwapPolicy {
        overrides: HashMap<ModelKey, ContextThresholds>,
    }

    impl ContextSwapPolicy {
        pub fn set_override(&mut self, model: ModelKey, thresholds: ContextThresholds) {
            self.overrides.insert(model, thresholds);
        }

        pub fn thresholds(&self, model: &ModelKey, tier: ModelTier) -> ContextThresholds {
            self.overrides
                .get(model)
                .copied()
                .unwrap_or_else(|| ContextThresholds::for_tier(tier))
        }
    }

    /// One reading of a chat's context occupancy.
    #[derive(Debug, Clone)]
    pub struct ContextObservation {
        pub chat_id: String,
        pub model: ModelKey,
        pub tier: ModelTier,
        /// Tokens in the context over the model's real window, `0.0..=1.0`.
        pub fraction: f32,
        /// The item's model is fixed by an experiment.
        pub experiment_pinned: bool,
        /// The harness can clear tool results in place.
        pub supports_clearing: bool,
    }

    /// What one observation did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ContextAction {
        None,
        /// Tool results were cleared or replaced by replay references.
        SoftWrapped,
        /// Below the soft-wrap point for a harness that cannot clear in place:
        /// nothing to do until the hard swap.
        SoftWrapUnsupported,
        /// Checkpointed and continued in a fresh session.
        Swapped,
    }

    /// A saved checkpoint: the commit under `refs/mast/wip` and the checkout it
    /// is of.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SavedRef {
        pub commit: String,
        pub repository: String,
    }

    /// How the checkpoint step ended, carried to the successor's prompt.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Checkpoint {
        Saved(SavedRef),
        /// No worktree to save; the successor starts in the same folder.
        NothingToSave,
        /// Saving kept failing; the swap went ahead without it.
        Failed,
    }

    /// Checkpoint attempts (one per reading) before the swap goes ahead without.
    pub const MAX_CHECKPOINT_ATTEMPTS: u32 = 3;

    /// The side effects of a swap. The real implementation checkpoints through
    /// [`crate::task_checkpoint`] and continues through the hand-off path.
    ///
    /// The futures are `Send` so the hook can run them on a spawned task.
    pub trait ContextSwapEffects {
        fn clear_tool_results(
            &mut self,
            chat_id: &str,
        ) -> impl Future<Output = Result<(), EngineError>> + Send;
        /// Save the worktree; `None` when there is nothing to save.
        fn checkpoint(
            &mut self,
            chat_id: &str,
        ) -> impl Future<Output = Result<Option<SavedRef>, EngineError>> + Send;
        /// Start the successor and stop the source. It runs on `model`, the
        /// chat's own. A repeat must replay, not start a second successor.
        fn swap(
            &mut self,
            chat_id: &str,
            model: &ModelKey,
            checkpoint: &Checkpoint,
        ) -> impl Future<Output = Result<(), EngineError>> + Send;
    }

    /// No harness exposes in-place tool-result clearing to the engine yet, so
    /// the soft wrap is skipped for all of them and the hard swap does the work.
    pub fn harness_supports_clearing(_harness: mast_proto::HarnessId) -> bool {
        false
    }

    /// The real effects: save the chat's worktree as a task checkpoint, then
    /// continue the work through the same successor path credit fallback uses
    /// ([`crate::work_outline_launch::WorkItemLaunchService::create_credit_successor`]),
    /// which keeps the chat's model and options, moves its workers and wakes to
    /// the successor and keeps the old chat. Both steps are idempotent: the
    /// checkpoint ref holds one tree per HEAD and the successor's operation id
    /// is derived from the chat, so a repeat after a restart replays.
    pub struct LiveContextSwap {
        pub workspace: crate::WorkspaceHost,
        pub sessions: crate::sessions::SessionsEngine,
        pub launch: crate::work_outline_launch::WorkItemLaunchService,
        pub wakes: crate::orchestrator_wakes::OrchestratorWakes,
    }

    impl LiveContextSwap {
        pub fn new(
            workspace: crate::WorkspaceHost,
            sessions: crate::sessions::SessionsEngine,
            launch: crate::work_outline_launch::WorkItemLaunchService,
            wakes: crate::orchestrator_wakes::OrchestratorWakes,
        ) -> Self {
            Self { workspace, sessions, launch, wakes }
        }

        /// The worktree the agent bound last, else the execution root, and what
        /// to record about it. `None` when the chat has no work item or folder.
        fn checkpoint_target(
            &self,
            chat_id: &str,
        ) -> Option<(std::path::PathBuf, crate::task_checkpoint::CheckpointRequest)> {
            use mast_proto::ChatDiffTargetSource;
            let item_id = self
                .workspace
                .registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id)
                .filter(|row| !row.deleted)
                .and_then(|row| row.fields.get("workItemId").and_then(|v| v.as_str()).map(str::to_owned))?;
            // No stored targets at all is normal (the agent never bound one).
            let bound = self
                .workspace
                .chat_diff_targets(chat_id)
                .ok()
                .flatten()
                .and_then(|row| {
                    row.targets
                        .into_iter()
                        .filter(|t| {
                            t.source == ChatDiffTargetSource::Agent
                                && std::path::Path::new(&t.path).join(".git").exists()
                        })
                        .max_by_key(|t| t.bound_at)
                        .map(|t| t.path)
                });
            let worktree = bound
                .or_else(|| {
                    self.workspace
                        .checked_chat_execution_binding(chat_id)
                        .ok()
                        .flatten()
                        .map(|b| b.resolved.configuration.execution_root)
                })
                .or_else(|| self.workspace.chat(chat_id).ok().flatten().and_then(|c| c.cwd))?;
            let config = self.workspace.chat_config(chat_id)?;
            let model = self.sessions.last_request(chat_id).and_then(|r| r.model).or(config.model);
            let request = crate::task_checkpoint::CheckpointRequest {
                item_id,
                chat_id: chat_id.to_owned(),
                account_id: self.sessions.chat_account_pin(chat_id, config.harness),
                harness: serde_json::to_value(config.harness)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                model,
                reason: "context_swap".into(),
                note: format!("Chat {chat_id} reached its context swap point."),
            };
            Some((std::path::PathBuf::from(worktree), request))
        }
    }

    /// Operation id of a chat's context-swap successor.
    fn swap_operation(chat_id: &str) -> String {
        mast_proto::work_outline::derive_id(chat_id, "context-swap-successor")
    }

    fn swap_prompt(chat_id: &str, checkpoint: &Checkpoint) -> String {
        let mut text = format!(
            "{header}\n\nChat {chat_id} was working on this work item and its context window filled up, so you continue its work in a fresh session. \
{facts} Use the read_chat tool for that. Then call bind_chat_worktree for the worktree. \
Do not redo work that is already committed. Chat {chat_id} has been stopped; do not resume it. \
If it was stopped in the middle of a tool call, a stale .git/index.lock may be left in the checkout; remove it only when no git process is running.",
            header = mast_proto::HANDOFF_HISTORY_HEADER,
            facts = mast_proto::HANDOFF_READ_FOR_FACTS,
        );
        match checkpoint {
            Checkpoint::Saved(SavedRef { commit, repository }) => text.push_str(&format!(
                " The checkout at {repository} was saved, uncommitted and untracked files included, as commit {commit} under refs/mast/wip. \
Keep using that checkout as it is. Only if it is gone or damaged, restore the commit into a new worktree of the same repository \
(git worktree add -b <branch> <folder> {commit}, then git reset --soft {commit}^ inside it)."
            )),
            Checkpoint::NothingToSave => {}
            Checkpoint::Failed => text.push_str(
                " The checkout could not be saved as a checkpoint, so check its git status before you continue and do not assume uncommitted work was kept.",
            ),
        }
        text
    }

    impl ContextSwapEffects for LiveContextSwap {
        async fn clear_tool_results(&mut self, _chat_id: &str) -> Result<(), EngineError> {
            Ok(()) // see `harness_supports_clearing`: never asked for yet
        }

        async fn checkpoint(&mut self, chat_id: &str) -> Result<Option<SavedRef>, EngineError> {
            let Some((worktree, request)) = self.checkpoint_target(chat_id) else {
                return Ok(None); // nothing to save; the successor starts in the same folder
            };
            let saved = tokio::task::spawn_blocking(move || {
                // A repository rooted at the home folder is left alone.
                let home = std::env::var_os("HOME").and_then(|h| std::fs::canonicalize(h).ok());
                let root = std::fs::canonicalize(&worktree)?
                    .ancestors()
                    .find(|dir| dir.join(".git").exists())
                    .map(std::path::Path::to_path_buf);
                match root {
                    Some(root) if home.as_ref() != Some(&root) => {
                        let saved = crate::task_checkpoint::save(&root, &request)?;
                        Ok::<_, EngineError>(Some(SavedRef {
                            commit: saved.checkpoint.commit,
                            repository: root.display().to_string(),
                        }))
                    }
                    _ => Ok(None),
                }
            })
            .await
            .map_err(|e| EngineError::Other(format!("context swap checkpoint: {e}")))??;
            Ok(saved)
        }

        async fn swap(
            &mut self,
            chat_id: &str,
            _model: &ModelKey,
            checkpoint: &Checkpoint,
        ) -> Result<(), EngineError> {
            use mast_proto::work_outline::WorkOutlineErrorCode;
            // The model is the chat's own: `create_credit_successor` keeps the
            // config when the harness is unchanged.
            let harness = self
                .workspace
                .chat_config(chat_id)
                .ok_or_else(|| EngineError::Other(format!("context swap: chat {chat_id} has no configuration")))?
                .harness;
            let operation = swap_operation(chat_id);
            let successor = swap_successor(chat_id);
            match self
                .launch
                .create_credit_successor(chat_id, &operation, harness, swap_prompt(chat_id, checkpoint), &self.wakes)
                .await
            {
                Ok(_) => {}
                // The same operation with a different prompt (a retry that saw a
                // different checkpoint, or a restart): fine once the first
                // attempt got its turn in, exactly as credit fallback treats it.
                Err(error)
                    if error.code == WorkOutlineErrorCode::OperationConflict
                        && self.launch.credit_successor_turn_queued(&successor, &operation) => {}
                Err(error) => return Err(EngineError::Other(format!("context swap successor: {error}"))),
            }
            // Credit fallback skips a chat that already has a successor; record
            // this one so a later limit on the source never makes a third chat.
            let key = format!("{}credit-fallback-succ:{chat_id}:{successor}", crate::work_outline::LEDGER_KEY_PREFIX);
            if let Err(error) = self.workspace.ledger_mark(&key) {
                tracing::warn!(chat = %chat_id, %error, "context swap could not record its successor");
            }
            // Both agents must not work in one worktree: stop the source. A
            // failure here is retried by the next reading (the successor replays).
            self.sessions.interrupt(chat_id).await?;
            use crate::model_fit::{AttemptEnd, RunLink, RunLinkKind};
            self.wakes.capture_model_fit_attempt(chat_id, AttemptEnd::Interrupted(None),
                Some(RunLink { kind: RunLinkKind::ContextSwap, successor_chat_id: successor })).await;
            Ok(())
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Stage {
        SoftWrapped,
        /// The checkpoint is kept so a retry after a failed swap sends the same
        /// prompt, refs/mast/wip commit included.
        Checkpointed(Checkpoint),
        Swapped,
    }

    /// Remembers how far each chat got, so a reading that stays above a
    /// threshold acts once. A failed step is retried by the next reading.
    #[derive(Default)]
    pub struct ContextSwapGovernor {
        policy: ContextSwapPolicy,
        stages: Mutex<HashMap<String, Stage>>,
        checkpoint_failures: Mutex<HashMap<String, u32>>,
    }

    impl ContextSwapGovernor {
        pub fn new(policy: ContextSwapPolicy) -> Self {
            Self {
                policy,
                ..Self::default()
            }
        }

        /// Whether [`Self::observe`] would do anything for this reading. Cheap
        /// and synchronous, so the hook spawns nothing for a quiet chat.
        pub fn pending(&self, reading: &ContextObservation) -> bool {
            let limits = self.policy.thresholds(&reading.model, reading.tier);
            if reading.fraction < limits.soft_wrap {
                return false;
            }
            match super::lock(&self.stages).get(&reading.chat_id) {
                Some(Stage::Swapped) => false,
                stage if reading.fraction < limits.hard_swap => {
                    stage.is_none() && reading.supports_clearing
                }
                _ => true,
            }
        }

        pub async fn observe(
            &self,
            reading: &ContextObservation,
            effects: &mut impl ContextSwapEffects,
        ) -> Result<ContextAction, EngineError> {
            let limits = self.policy.thresholds(&reading.model, reading.tier);
            let stage = super::lock(&self.stages).get(&reading.chat_id).cloned();
            if stage == Some(Stage::Swapped) || reading.fraction < limits.soft_wrap {
                return Ok(ContextAction::None);
            }
            let record = |stage| {
                super::lock(&self.stages).insert(reading.chat_id.clone(), stage);
            };
            if reading.fraction < limits.hard_swap {
                if stage.is_some() {
                    return Ok(ContextAction::None);
                }
                if !reading.supports_clearing {
                    return Ok(ContextAction::SoftWrapUnsupported);
                }
                effects.clear_tool_results(&reading.chat_id).await?;
                record(Stage::SoftWrapped);
                return Ok(ContextAction::SoftWrapped);
            }
            let checkpoint = match stage {
                Some(Stage::Checkpointed(checkpoint)) => checkpoint,
                _ => match effects.checkpoint(&reading.chat_id).await {
                    Ok(Some(saved)) => Checkpoint::Saved(saved),
                    Ok(None) => Checkpoint::NothingToSave,
                    Err(error) => {
                        let failures = {
                            let mut map = super::lock(&self.checkpoint_failures);
                            let n = map.entry(reading.chat_id.clone()).or_default();
                            *n += 1;
                            *n
                        };
                        if failures < MAX_CHECKPOINT_ATTEMPTS {
                            return Err(error);
                        }
                        tracing::warn!(chat = %reading.chat_id, %error, "context swap goes ahead without a checkpoint");
                        Checkpoint::Failed
                    }
                },
            };
            record(Stage::Checkpointed(checkpoint.clone()));
            effects.swap(&reading.chat_id, &reading.model, &checkpoint).await?;
            record(Stage::Swapped);
            super::lock(&self.checkpoint_failures).remove(&reading.chat_id);
            Ok(ContextAction::Swapped)
        }
    }

    /// Called by the sessions engine on every context-usage update of a chat.
    pub trait ContextSwapHook: Send + Sync {
        fn on_usage(&self, chat_id: &str, tokens: Option<u64>, window: Option<u64>);
    }

    /// What decides that a chat is governed: its model and tier, `None` for a
    /// chat that is never swapped.
    #[derive(Debug, Clone)]
    pub struct Governed {
        pub model: ModelKey,
        pub tier: ModelTier,
        pub experiment_pinned: bool,
    }

    type Eligibility = Box<dyn Fn(&str) -> Option<Governed> + Send + Sync>;

    /// The governor behind a [`ContextSwapHook`]. One swap runs per chat at a
    /// time; a reading that arrives meanwhile is dropped (the next one decides
    /// again from the governor's own record).
    pub struct GovernedSwap<E, F> {
        governor: ContextSwapGovernor,
        eligible: Eligibility,
        make_effects: F,
        in_flight: Mutex<std::collections::HashSet<String>>,
        /// When a failure was last logged for a chat; one warning a minute.
        last_warned: Mutex<HashMap<String, std::time::Instant>>,
        _effects: std::marker::PhantomData<fn() -> E>,
    }

    const WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

    impl<E, F> GovernedSwap<E, F>
    where
        E: ContextSwapEffects,
        F: Fn() -> E,
    {
        pub fn new(governor: ContextSwapGovernor, eligible: Eligibility, make_effects: F) -> Self {
            Self {
                governor,
                eligible,
                make_effects,
                in_flight: Default::default(),
                last_warned: Default::default(),
                _effects: std::marker::PhantomData,
            }
        }

        /// The reading to act on, or `None` when this update does nothing: no
        /// known window, a chat that is not governed, or nothing the governor
        /// would do at this fraction. Synchronous, so a quiet update spawns no
        /// task.
        pub fn prepare(
            &self,
            chat_id: &str,
            tokens: Option<u64>,
            window: Option<u64>,
        ) -> Option<ContextObservation> {
            let (tokens, window) = (tokens?, window.filter(|w| *w > 0)?);
            let governed = (self.eligible)(chat_id)?;
            let reading = ContextObservation {
                chat_id: chat_id.to_owned(),
                supports_clearing: harness_supports_clearing_key(&governed.model.harness),
                model: governed.model,
                tier: governed.tier,
                fraction: (tokens as f64 / window as f64).min(1.0) as f32,
                experiment_pinned: governed.experiment_pinned,
            };
            self.governor.pending(&reading).then_some(reading)
        }

        /// Act on a prepared reading. One runs per chat at a time; a reading
        /// that arrives meanwhile is dropped, and the next one decides again
        /// from the governor's own record.
        pub async fn run(&self, reading: &ContextObservation) -> Result<ContextAction, EngineError> {
            if !super::lock(&self.in_flight).insert(reading.chat_id.clone()) {
                return Ok(ContextAction::None);
            }
            let result = self.governor.observe(reading, &mut (self.make_effects)()).await;
            super::lock(&self.in_flight).remove(&reading.chat_id);
            result
        }

        /// [`Self::prepare`] then [`Self::run`].
        pub async fn handle(
            &self,
            chat_id: &str,
            tokens: Option<u64>,
            window: Option<u64>,
        ) -> Result<ContextAction, EngineError> {
            match self.prepare(chat_id, tokens, window) {
                Some(reading) => self.run(&reading).await,
                None => Ok(ContextAction::None),
            }
        }

        /// Whether a failure for `chat_id` should be logged now.
        fn should_warn(&self, chat_id: &str) -> bool {
            let mut warned = super::lock(&self.last_warned);
            let now = std::time::Instant::now();
            match warned.get(chat_id) {
                Some(at) if now.duration_since(*at) < WARN_EVERY => false,
                _ => {
                    warned.insert(chat_id.to_owned(), now);
                    true
                }
            }
        }
    }

    fn harness_supports_clearing_key(_harness: &str) -> bool {
        false // see `harness_supports_clearing`
    }

    impl<E, F> ContextSwapHook for std::sync::Arc<GovernedSwap<E, F>>
    where
        E: ContextSwapEffects + Send + 'static,
        F: Fn() -> E + Send + Sync + 'static,
    {
        fn on_usage(&self, chat_id: &str, tokens: Option<u64>, window: Option<u64>) {
            let Some(reading) = self.prepare(chat_id, tokens, window) else {
                return;
            };
            let this = self.clone();
            tokio::spawn(async move {
                match this.run(&reading).await {
                    Ok(_) => {
                        super::lock(&this.last_warned).remove(&reading.chat_id);
                    }
                    Err(error) if this.should_warn(&reading.chat_id) => {
                        tracing::warn!(chat = %reading.chat_id, %error, "context swap did not finish; the next reading retries");
                    }
                    Err(_) => {}
                }
            });
        }
    }

    /// The successor chat this swap makes for `chat_id`.
    fn swap_successor(chat_id: &str) -> String {
        use mast_proto::work_outline::{derive_id, roles};
        derive_id(&swap_operation(chat_id), roles::CHAT)
    }

    /// Whether `chat_id` was already handed off or continued by credit fallback
    /// to a chat other than this swap's own successor. Its own successor does
    /// not count, so a swap that stopped short of stopping the source is
    /// finished by the next reading.
    fn continued_elsewhere(ws: &crate::WorkspaceHost, chat_id: &str) -> bool {
        let ours = swap_successor(chat_id);
        let prefix = format!("{}credit-fallback-succ:{chat_id}:", crate::work_outline::LEDGER_KEY_PREFIX);
        ws.handed_off_to(chat_id).is_some_and(|to| to != ours)
            || ws
                .ledger_find_prefix(&prefix)
                .ok()
                .flatten()
                .is_some_and(|key| !key.ends_with(&ours))
    }

    /// Whether a chat can be swapped at all: it has a parent (an orchestration
    /// worker), is not a standing role, and was not already continued
    /// elsewhere. An interactive chat has no parent, so it never swaps (C1).
    fn is_governed_worker(parent_chat_id: Option<&str>, standing_role: bool, continued: bool) -> bool {
        parent_chat_id.is_some() && !standing_role && !continued
    }

    /// The live hook. Only orchestration workers (chats with a parent) on a
    /// work item, in a Space that has a model-fit policy row, are governed.
    /// Standing-role chats (Manager, Lead) hand off through their own path, and
    /// a chat that was already handed off or continued by credit fallback is
    /// done; every other chat is untouched. The row is read by Space id and its
    /// `minTier` sets the tier; Spaces whose policy is not synced here yet are
    /// not governed.
    ///
    /// The returned hook holds a `SessionsEngine` clone, so the sessions engine
    /// must hold it only weakly (`set_context_swap` takes a reference and
    /// downgrades it) and the caller owns the `Arc`. A strong hold back is a
    /// cycle that keeps the engine graph alive after shutdown.
    pub fn live_hook(
        workspace: crate::WorkspaceHost,
        sessions: crate::sessions::SessionsEngine,
        launch: crate::work_outline_launch::WorkItemLaunchService,
        wakes: crate::orchestrator_wakes::OrchestratorWakes,
        policy: ContextSwapPolicy,
    ) -> std::sync::Arc<dyn ContextSwapHook> {
        let eligible_workspace = workspace.clone();
        let eligible: Eligibility = Box::new(move |chat_id| {
            let ws = &eligible_workspace;
            let chat = ws.chat(chat_id).ok().flatten().filter(|c| !c.archived)?;
            // Interactive chats stop here, before any hand-off lookups.
            if chat.parent_chat_id.is_none() {
                return None;
            }
            if !is_governed_worker(
                chat.parent_chat_id.as_deref(),
                ws.chat_in_standing_role(chat_id),
                continued_elsewhere(ws, chat_id),
            ) {
                return None;
            }
            ws.registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id)
                .filter(|row| !row.deleted)?;
            let row = ws
                .registry_row(mast_doc::KIND_MODEL_FIT_POLICIES, chat.space_id.as_deref()?)
                .filter(|row| !row.deleted)?;
            let tier = row
                .fields
                .get("minTier")
                .and_then(|v| serde_json::from_value::<ModelTier>(v.clone()).ok())
                .unwrap_or_default();
            let config = ws.chat_config(chat_id)?;
            let harness = serde_json::to_value(config.harness)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            Some(Governed {
                model: ModelKey::new(harness, config.model.unwrap_or_default()),
                tier,
                experiment_pinned: false,
            })
        });
        let make = move || LiveContextSwap::new(workspace.clone(), sessions.clone(), launch.clone(), wakes.clone());
        // `Arc<GovernedSwap>` is the hook (it needs its own `Arc` to spawn).
        std::sync::Arc::new(std::sync::Arc::new(GovernedSwap::new(
            ContextSwapGovernor::new(policy),
            eligible,
            make,
        )))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::model_fit::{
            Attribution, FailureKind, TaskResult, attribute, context_overloaded,
        };
        use std::sync::Arc;

        /// Scripted effects whose state is shared across clones, so a test that
        /// builds fresh effects per reading (as the live hook does) sees what a
        /// retry really keeps.
        #[derive(Default)]
        struct State {
            calls: Vec<String>,
            fail_swap: u32,
            fail_checkpoint: u32,
            saved: Option<SavedRef>,
        }

        #[derive(Clone, Default)]
        struct Fx(Arc<std::sync::Mutex<State>>);

        impl Fx {
            fn calls(&self) -> Vec<String> {
                self.0.lock().unwrap().calls.clone()
            }
            fn saved(commit: &str) -> Self {
                let fx = Self::default();
                fx.0.lock().unwrap().saved = Some(SavedRef {
                    commit: commit.into(),
                    repository: "/repo".into(),
                });
                fx
            }
        }

        impl ContextSwapEffects for Fx {
            async fn clear_tool_results(&mut self, chat: &str) -> Result<(), EngineError> {
                self.0.lock().unwrap().calls.push(format!("clear:{chat}"));
                Ok(())
            }
            async fn checkpoint(&mut self, chat: &str) -> Result<Option<SavedRef>, EngineError> {
                let mut state = self.0.lock().unwrap();
                state.calls.push(format!("checkpoint:{chat}"));
                if state.fail_checkpoint > 0 {
                    state.fail_checkpoint -= 1;
                    return Err(EngineError::Other("checkpoint failed".into()));
                }
                Ok(state.saved.clone())
            }
            async fn swap(
                &mut self,
                chat: &str,
                model: &ModelKey,
                checkpoint: &Checkpoint,
            ) -> Result<(), EngineError> {
                let mut state = self.0.lock().unwrap();
                if state.fail_swap > 0 {
                    state.fail_swap -= 1;
                    return Err(EngineError::Other("swap failed".into()));
                }
                let how = match checkpoint {
                    Checkpoint::Saved(saved) => saved.commit.clone(),
                    Checkpoint::NothingToSave => "none".into(),
                    Checkpoint::Failed => "failed".into(),
                };
                state.calls.push(format!("swap:{chat}:{}:{how}", model.model));
                Ok(())
            }
        }

        fn reading(fraction: f32) -> ContextObservation {
            ContextObservation {
                chat_id: "chat".into(),
                model: ModelKey::new("claude", "haiku"),
                tier: ModelTier::Small,
                fraction,
                experiment_pinned: false,
                supports_clearing: true,
            }
        }

        #[test]
        fn defaults_are_the_plan_values() {
            let t1 = ContextThresholds::for_tier(ModelTier::Small);
            assert_eq!((t1.soft_wrap, t1.hard_swap), (0.40, 0.55));
            let t2 = ContextThresholds::for_tier(ModelTier::Medium);
            assert_eq!((t2.soft_wrap, t2.hard_swap), (0.55, 0.70));
            let t3 = ContextThresholds::for_tier(ModelTier::Large);
            assert_eq!((t3.soft_wrap, t3.hard_swap), (0.65, 0.78));
        }

        #[tokio::test]
        async fn soft_wrap_clears_once_and_does_not_swap() {
            let governor = ContextSwapGovernor::default();
            let mut fx = Fx::default();
            assert_eq!(
                governor.observe(&reading(0.30), &mut fx).await.unwrap(),
                ContextAction::None
            );
            assert_eq!(
                governor.observe(&reading(0.45), &mut fx).await.unwrap(),
                ContextAction::SoftWrapped
            );
            assert_eq!(
                governor.observe(&reading(0.50), &mut fx).await.unwrap(),
                ContextAction::None
            );
            assert_eq!(fx.calls(), ["clear:chat"]);
        }

        #[tokio::test]
        async fn soft_wrap_without_harness_support_waits_for_the_hard_swap() {
            let governor = ContextSwapGovernor::default();
            let mut fx = Fx::default();
            let mut r = reading(0.50);
            r.supports_clearing = false;
            assert!(!governor.pending(&r), "nothing to do, so nothing to spawn");
            assert_eq!(
                governor.observe(&r, &mut fx).await.unwrap(),
                ContextAction::SoftWrapUnsupported
            );
            r.fraction = 0.60;
            assert!(governor.pending(&r));
            assert_eq!(governor.observe(&r, &mut fx).await.unwrap(), ContextAction::Swapped);
            assert_eq!(fx.calls(), ["checkpoint:chat", "swap:chat:haiku:none"]);
        }

        #[tokio::test]
        async fn hard_swap_checkpoints_then_swaps_exactly_once() {
            let governor = ContextSwapGovernor::default();
            let mut fx = Fx::saved("abc");
            governor.observe(&reading(0.45), &mut fx).await.unwrap();
            for fraction in [0.60, 0.61, 0.90] {
                governor.observe(&reading(fraction), &mut fx).await.unwrap();
            }
            assert_eq!(
                fx.calls(),
                ["clear:chat", "checkpoint:chat", "swap:chat:haiku:abc"]
            );
            assert!(!governor.pending(&reading(0.9)), "a swapped chat is done");
        }

        #[tokio::test]
        async fn a_failed_swap_retries_with_the_same_checkpoint_on_fresh_effects() {
            let governor = ContextSwapGovernor::default();
            let fx = Fx::saved("abc");
            fx.0.lock().unwrap().fail_swap = 1;
            // The live hook builds new effects for every reading.
            assert!(governor.observe(&reading(0.7), &mut fx.clone()).await.is_err());
            fx.0.lock().unwrap().saved = None; // a second save would now find nothing
            assert_eq!(
                governor.observe(&reading(0.7), &mut fx.clone()).await.unwrap(),
                ContextAction::Swapped
            );
            assert_eq!(
                fx.calls(),
                ["checkpoint:chat", "swap:chat:haiku:abc"],
                "no second checkpoint, and the ref reaches the successor"
            );
        }

        #[tokio::test]
        async fn a_checkpoint_that_keeps_failing_is_bounded_then_the_swap_goes_without_it() {
            let governor = ContextSwapGovernor::default();
            let fx = Fx::default();
            fx.0.lock().unwrap().fail_checkpoint = u32::MAX;
            for _ in 1..MAX_CHECKPOINT_ATTEMPTS {
                assert!(governor.observe(&reading(0.7), &mut fx.clone()).await.is_err());
            }
            assert_eq!(
                governor.observe(&reading(0.7), &mut fx.clone()).await.unwrap(),
                ContextAction::Swapped
            );
            let calls = fx.calls();
            assert_eq!(calls.len() as u32, MAX_CHECKPOINT_ATTEMPTS + 1);
            assert_eq!(calls.last().unwrap(), "swap:chat:haiku:failed");
            // Done: further readings change nothing.
            assert!(!governor.pending(&reading(0.9)));
        }

        #[test]
        fn the_prompt_says_what_was_saved() {
            let saved = Checkpoint::Saved(SavedRef {
                commit: "abc123".into(),
                repository: "/repo".into(),
            });
            assert!(swap_prompt("c", &saved).contains("refs/mast/wip"));
            assert!(swap_prompt("c", &saved).contains("abc123"));
            assert!(swap_prompt("c", &Checkpoint::Failed).contains("could not be saved"));
            assert!(!swap_prompt("c", &Checkpoint::NothingToSave).contains("refs/mast/wip"));
            assert!(swap_prompt("c", &saved).contains("has been stopped"));
            let text = swap_prompt("c", &saved);
            assert!(text.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
            assert!(text.contains(mast_proto::HANDOFF_READ_FOR_FACTS));
            assert!(text.contains("bind_chat_worktree"));
            assert!(text.contains("Do not redo work that is already committed"));
            assert!(swap_prompt("c", &saved).contains("index.lock"));
        }

        #[tokio::test]
        async fn a_per_model_override_moves_both_thresholds() {
            let mut policy = ContextSwapPolicy::default();
            policy.set_override(
                ModelKey::new("claude", "haiku"),
                ContextThresholds::new(0.20, 0.30).unwrap(),
            );
            let governor = ContextSwapGovernor::new(policy);
            let mut fx = Fx::default();
            // 0.35 is below the Tier 1 default hard swap but over the override.
            assert_eq!(
                governor.observe(&reading(0.35), &mut fx).await.unwrap(),
                ContextAction::Swapped
            );
            // Another model keeps the tier defaults.
            let mut other = reading(0.35);
            other.chat_id = "other".into();
            other.model = ModelKey::new("claude", "sonnet");
            assert_eq!(
                governor.observe(&other, &mut fx).await.unwrap(),
                ContextAction::None
            );
        }

        #[test]
        fn invalid_thresholds_are_refused() {
            assert!(ContextThresholds::new(0.6, 0.5).is_none());
            assert!(ContextThresholds::new(0.0, 0.5).is_none());
            assert!(ContextThresholds::new(0.5, 1.5).is_none());
        }

        #[tokio::test]
        async fn an_experiment_pinned_item_swaps_its_session_but_never_its_model() {
            let governor = ContextSwapGovernor::default();
            let mut fx = Fx::default();
            let mut r = reading(0.70);
            r.experiment_pinned = true;
            assert_eq!(governor.observe(&r, &mut fx).await.unwrap(), ContextAction::Swapped);
            assert_eq!(fx.calls().last().unwrap(), "swap:chat:haiku:none");
        }

        fn hook(fx: &Fx) -> GovernedSwap<Fx, impl Fn() -> Fx> {
            let eligible: Eligibility = Box::new(|chat| {
                (chat == "worker").then(|| Governed {
                    model: ModelKey::new("claude", "haiku"),
                    tier: ModelTier::Small,
                    experiment_pinned: false,
                })
            });
            let fx = fx.clone();
            GovernedSwap::new(ContextSwapGovernor::default(), eligible, move || fx.clone())
        }

        #[tokio::test]
        async fn a_tier_one_worker_past_sixty_percent_checkpoints_and_swaps_once() {
            let fx = Fx::saved("abc");
            let hook = hook(&fx);
            // 0.50 is soft wrap only, and nothing clears in place: no work.
            assert!(hook.prepare("worker", Some(100_000), Some(200_000)).is_none());
            for tokens in [121_000, 130_000, 190_000] {
                hook.handle("worker", Some(tokens), Some(200_000)).await.unwrap();
            }
            assert_eq!(fx.calls(), ["checkpoint:worker", "swap:worker:haiku:abc"]);
        }

        #[tokio::test]
        async fn an_ordinary_chat_or_an_unknown_window_does_nothing_and_prepares_nothing() {
            let fx = Fx::default();
            let hook = hook(&fx);
            assert!(hook.prepare("ordinary", Some(199_000), Some(200_000)).is_none());
            assert!(hook.prepare("worker", Some(199_000), None).is_none());
            assert!(hook.prepare("worker", Some(199_000), Some(0)).is_none());
            assert!(hook.prepare("worker", Some(1_000), Some(200_000)).is_none());
            assert_eq!(
                hook.handle("ordinary", Some(199_000), Some(200_000)).await.unwrap(),
                ContextAction::None
            );
            assert!(fx.calls().is_empty());
        }

        #[tokio::test]
        async fn an_interactive_chat_never_swaps_however_full_its_window() {
            // C1: an interactive chat has no parent, so the live eligibility
            // rule refuses it, and a hook built on that rule does nothing.
            assert!(!is_governed_worker(None, false, false));
            assert!(is_governed_worker(Some("parent"), false, false));
            assert!(!is_governed_worker(Some("parent"), true, false));
            assert!(!is_governed_worker(Some("parent"), false, true));
            let fx = Fx::saved("abc");
            let eligible: Eligibility = Box::new(|chat| {
                is_governed_worker((chat != "interactive").then_some("parent"), false, false).then(
                    || Governed {
                        model: ModelKey::new("claude", "haiku"),
                        tier: ModelTier::Small,
                        experiment_pinned: false,
                    },
                )
            });
            let shared = fx.clone();
            let hook = GovernedSwap::new(ContextSwapGovernor::default(), eligible, move || shared.clone());
            for tokens in [100_000, 130_000, 199_000, 200_000] {
                assert!(hook.prepare("interactive", Some(tokens), Some(200_000)).is_none());
                assert_eq!(
                    hook.handle("interactive", Some(tokens), Some(200_000)).await.unwrap(),
                    ContextAction::None
                );
            }
            assert!(fx.calls().is_empty());
        }

        #[tokio::test]
        async fn warnings_are_rate_limited_per_chat() {
            let fx = Fx::default();
            let hook = hook(&fx);
            assert!(hook.should_warn("worker"));
            assert!(!hook.should_warn("worker"));
            assert!(hook.should_warn("other"));
        }

        #[test]
        fn context_overload_is_not_reasoning_inadequacy() {
            // Peak 70% of the window on a Tier 1 model, past the 55% ceiling.
            let failed = TaskResult::Failed(FailureKind::GateCompileOrTestFail);
            assert!(context_overloaded(ModelTier::Small, Some(70), Some(100)));
            assert_eq!(
                attribute(failed, ModelTier::Small, Some(70), Some(100), 0),
                Attribution::ContextOverload
            );
            assert_eq!(
                attribute(failed, ModelTier::Small, Some(50), Some(100), 0),
                Attribution::ReasoningInadequacy
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn pct_from_tokens_uses_window_and_caps_at_one() {
        assert_eq!(pct_from_tokens(60_000, Some(1_000_000)), 0.06);
        assert_eq!(pct_from_tokens(0, None), 0.0);
        assert_eq!(pct_from_tokens(100_000, None), 0.5);
        assert_eq!(pct_from_tokens(200_000, None), 1.0);
        assert_eq!(
            pct_from_tokens(400_000, None),
            1.0,
            "must cap at 1.0, never exceed it"
        );
    }

    #[test]
    fn parse_assistant_usage_line_sums_all_three_fields() {
        let line = r#"{"type":"assistant","message":{"usage":{"input_tokens":200,"cache_read_input_tokens":40000,"cache_creation_input_tokens":1800,"output_tokens":100}}}"#;
        assert_eq!(parse_assistant_usage_line(line), Some(200 + 40000 + 1800));
    }

    #[test]
    fn parse_assistant_usage_line_accepts_a_single_present_field() {
        let line = r#"{"type":"assistant","message":{"usage":{"input_tokens":42}}}"#;
        assert_eq!(parse_assistant_usage_line(line), Some(42));
    }

    #[test]
    fn parse_assistant_usage_line_rejects_non_assistant_and_missing_usage() {
        assert_eq!(
            parse_assistant_usage_line(r#"{"type":"user","message":{"content":"hi"}}"#),
            None
        );
        assert_eq!(
            parse_assistant_usage_line(r#"{"type":"assistant","message":{"content":[]}}"#),
            None
        );
        assert_eq!(parse_assistant_usage_line("not json at all"), None);
        assert_eq!(parse_assistant_usage_line(""), None);
    }

    #[test]
    fn parse_assistant_usage_line_excludes_sidechain_subagent_lines() {
        let line =
            r#"{"type":"assistant","isSidechain":true,"message":{"usage":{"input_tokens":999}}}"#;
        assert_eq!(
            parse_assistant_usage_line(line),
            None,
            "a subagent's own thread must not count toward its parent's context"
        );
    }

    fn assistant_line(tokens: u64) -> String {
        format!(r#"{{"type":"assistant","message":{{"usage":{{"input_tokens":{tokens}}}}}}}"#)
    }

    #[test]
    fn tail_read_finds_the_most_recent_assistant_usage_in_a_small_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let contents = [
            r#"{"type":"user","message":{"content":"hi"}}"#.to_string(),
            assistant_line(100),
            r#"{"type":"user","message":{"content":"more"}}"#.to_string(),
            assistant_line(55000),
        ]
        .join("\n")
            + "\n";
        write(&path, &contents);

        assert_eq!(tail_last_assistant_usage_tokens(&path), Some(55000));
    }

    #[test]
    fn tail_read_returns_none_when_no_line_carries_usage_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        write(
            &path,
            &[
                r#"{"type":"user","message":{"content":"hi"}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"}]}}"#,
            ]
            .join("\n"),
        );
        assert_eq!(tail_last_assistant_usage_tokens(&path), None);
    }

    #[test]
    fn tail_read_returns_none_for_an_empty_or_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.jsonl");
        write(&empty, "");
        assert_eq!(tail_last_assistant_usage_tokens(&empty), None);

        let missing = dir.path().join("missing.jsonl");
        assert_eq!(tail_last_assistant_usage_tokens(&missing), None);
    }

    /// The window-doubling walk must cross the initial 64KiB boundary
    /// correctly: pad the file with enough non-matching lines that the
    /// *first* read window (well under 64KiB total) contains no usage line,
    /// forcing at least one doubling before the real (early-file) usage line
    /// is found.
    #[test]
    fn tail_read_grows_its_window_past_the_initial_chunk_when_needed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut contents = assistant_line(12345);
        contents.push('\n');
        // Pad well past TAIL_INITIAL_WINDOW (64KiB) with filler lines that
        // never match, so the first read window misses the real line above.
        let filler = r#"{"type":"user","message":{"content":"padding line to grow the file"}}"#;
        while contents.len() < (TAIL_INITIAL_WINDOW as usize) * 2 {
            contents.push_str(filler);
            contents.push('\n');
        }
        write(&path, &contents);

        assert_eq!(tail_last_assistant_usage_tokens(&path), Some(12345));
    }

    #[test]
    fn resolve_transcript_path_under_finds_a_session_by_id_regardless_of_project_dir_name() {
        let provider = ContextUsageProvider::new(Arc::new(
            DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
        ));
        let root = tempfile::tempdir().unwrap();
        let project_dir = root.path().join("-some-unrelated-project-name");
        let transcript = project_dir.join("session-abc.jsonl");
        write(&transcript, "{}\n");

        let found = provider.resolve_transcript_path_under(root.path(), "session-abc");
        assert_eq!(found.as_deref(), Some(transcript.as_path()));

        // Cached: a second lookup must not require the file to still exist
        // under the SAME root (proves it read from `session_paths`, not disk,
        // on the second call).
        let missing_root = tempfile::tempdir().unwrap();
        let found_again =
            provider.resolve_transcript_path_under(missing_root.path(), "session-abc");
        assert_eq!(found_again.as_deref(), Some(transcript.as_path()));
    }

    #[test]
    fn resolve_transcript_path_under_returns_none_for_an_unknown_session() {
        let provider = ContextUsageProvider::new(Arc::new(
            DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
        ));
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("-some-project")).unwrap();
        assert!(
            provider
                .resolve_transcript_path_under(root.path(), "no-such-session")
                .is_none()
        );
    }

    #[test]
    fn resolve_codex_transcript_path_under_walks_the_date_tree() {
        let provider = ContextUsageProvider::new(Arc::new(
            DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
        ));
        let root = tempfile::tempdir().unwrap();
        let transcript = root
            .path()
            .join("2026/10/01")
            .join("rollout-2026-10-01T09-58-03-session-abc.jsonl");
        write(&transcript, "{}\n");

        let found = provider.resolve_codex_transcript_path_under(root.path(), "session-abc");
        assert_eq!(found.as_deref(), Some(transcript.as_path()));
    }

    #[test]
    fn tail_pct_caches_by_mtime_and_reflects_a_real_content_change() {
        let provider = ContextUsageProvider::new(Arc::new(
            DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        write(&path, &assistant_line(1000));

        assert_eq!(provider.tail_pct(&path), Some(pct_from_tokens(1000, None)));
        assert_eq!(lock(&provider.inner.tail_cache).len(), 1);

        // Same mtime (file untouched): a cache-poisoning direct overwrite of
        // the cached tokens must still be served back — proves the mtime
        // check, not a fresh read, decided this.
        lock(&provider.inner.tail_cache)
            .get_mut(&path)
            .unwrap()
            .tokens = Some(999_999_999);
        assert_eq!(
            provider.tail_pct(&path),
            Some(1.0),
            "must serve the cached value, not re-read"
        );

        // Bump mtime forward and change content: must re-read and get the
        // new value, not the stale cached one.
        write(&path, &assistant_line(2000));
        let future = SystemTime::now() + std::time::Duration::from_secs(5);
        let file = File::open(&path).unwrap();
        file.set_modified(future).ok();
        assert_eq!(provider.tail_pct(&path), Some(pct_from_tokens(2000, None)));
    }

    #[test]
    fn live_pct_is_none_when_the_chat_has_no_snapshot_at_all() {
        let store = Arc::new(DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap());
        let provider = ContextUsageProvider::new(store);
        assert_eq!(provider.live_pct("no-such-chat").unwrap(), None);
    }

    #[test]
    fn live_pct_reads_the_doc_stamped_context_usage_from_a_bare_snapshot() {
        let store = Arc::new(DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap());
        let chat_id = "chat-1";
        let doc = SessionDoc::init(chat_id).unwrap();
        doc.update_context_usage(Some(60_000), Some(1_000_000))
            .unwrap();
        let bytes = doc.export_snapshot().unwrap();
        store
            .save_snapshot_with_cursor(chat_id, &bytes, 0, crate::chat2_host::CHAT2_DOC_EPOCH)
            .unwrap();

        let provider = ContextUsageProvider::new(store);
        assert_eq!(
            provider.live_pct(chat_id).unwrap(),
            Some(pct_from_tokens(60_000, Some(1_000_000)))
        );
    }

    #[test]
    fn live_pct_is_none_when_the_doc_has_no_context_usage_stamp() {
        let store = Arc::new(DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap());
        let chat_id = "chat-2";
        let doc = SessionDoc::init(chat_id).unwrap();
        let bytes = doc.export_snapshot().unwrap();
        store
            .save_snapshot_with_cursor(chat_id, &bytes, 0, crate::chat2_host::CHAT2_DOC_EPOCH)
            .unwrap();

        let provider = ContextUsageProvider::new(store);
        assert_eq!(provider.live_pct(chat_id).unwrap(), None);
    }

    fn managed_fixture() -> (tempfile::TempDir, ManagedAccounts, ContextUsageProvider) {
        use crate::managed_accounts::ManagedAccountsConfig;
        let data = tempfile::tempdir().unwrap();
        let managed = ManagedAccounts::new(ManagedAccountsConfig::new(
            data.path(),
            data.path().join("default-claude"),
            data.path().join("default-codex"),
        ));
        let provider = ContextUsageProvider::new(Arc::new(
            DocsStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
        ));
        provider.set_managed_accounts(managed.clone());
        (data, managed, provider)
    }

    #[test]
    fn claude_transcript_of_a_pinned_chat_resolves_under_the_managed_home() {
        let (_data, managed, provider) = managed_fixture();
        let account = managed.create(HarnessId::ClaudeCode, "Work").unwrap();
        managed
            .set_project_account("space-1", HarnessId::ClaudeCode, Some(&account.id))
            .unwrap();
        managed
            .resolve_for_chat("chat-1", Some("space-1"), HarnessId::ClaudeCode, false)
            .unwrap();
        let home = managed.home_of(HarnessId::ClaudeCode, &account.id);
        let transcript = home.join("projects/-proj/sess-1.jsonl");
        write(&transcript, "{}\n");

        let found = provider.resolve_transcript_path("chat-1", "sess-1");
        assert_eq!(found.as_deref(), Some(transcript.as_path()));
    }

    #[test]
    fn claude_transcript_of_a_default_chat_never_looks_in_a_managed_home() {
        let (_data, managed, provider) = managed_fixture();
        let account = managed.create(HarnessId::ClaudeCode, "Work").unwrap();
        let home = managed.home_of(HarnessId::ClaudeCode, &account.id);
        write(&home.join("projects/-proj/sess-2.jsonl"), "{}\n");
        // chat-2 has no pin (Default): the managed home's file is not its
        // transcript, so the lookup goes to ~/.claude/projects (absent here).
        assert_eq!(provider.pinned_home("chat-2", HarnessId::ClaudeCode), None);
    }

    #[test]
    fn codex_transcript_of_a_pinned_chat_resolves_under_the_managed_home() {
        let (_data, managed, provider) = managed_fixture();
        let account = managed.create(HarnessId::Codex, "Work").unwrap();
        managed
            .set_project_account("space-1", HarnessId::Codex, Some(&account.id))
            .unwrap();
        managed
            .resolve_for_chat("chat-3", Some("space-1"), HarnessId::Codex, false)
            .unwrap();
        let home = managed.home_of(HarnessId::Codex, &account.id);
        let rollout = home.join("sessions/2026/10/29/rollout-x-sess-3.jsonl");
        write(&rollout, "{}\n");

        let found = provider.resolve_codex_transcript_path("chat-3", "sess-3");
        assert_eq!(found.as_deref(), Some(rollout.as_path()));
    }
}
