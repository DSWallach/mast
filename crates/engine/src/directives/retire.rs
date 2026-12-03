//! Copy retirement (instruction supersession IS-T4;
//! `docs/internal/is-t4-acceptance-matrix.md` D1, D2, D5, D9).
//!
//! A directive's status has no writer, so retirement is a level-triggered
//! reconcile: for each copy this device owns, compare what the directive
//! should show now ([`retire_target`]) with what the copy's `retirement`
//! value says, and move it in either direction. Triggers are startup, any
//! registry change (a local write or a synced batch, which also covers a peer
//! connecting) and a slow tick (an `At` expiry has no event). A pass is
//! single-flight and handles at most [`MAX_COPIES_PER_PASS`] copies.
//!
//! Every write goes through the registry as the system actor of this device
//! (`retireDirectiveCopy` accepts nothing else, and only for a copy whose
//! `deviceId` is this device). The operation id derives from the copy, the
//! desired state and the previous retirement's op id, so a retry replays and
//! a later retire after a restore is a new write.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mast_proto::directives::{
    DirectiveCopy, DirectiveCopyKind, DirectiveView, RetireDirectiveCopyParams, RetireTarget,
    RetirementOutcome, TerminalState, limits, retire_target, text_hash,
};
use mast_proto::{ArtifactContentEncoding, ArtifactContentParams, Space, WorkItemInstructionView, WorkOutlineMutation};

use super::memory::{self, Done, Input, MemoryRoots, Wanted};
use crate::artifacts::ArtifactsService;
use crate::living_docs::{self, FILE_PREFIX, LivingDocStore};
use crate::WorkspaceHost;
use crate::work_outline::WorkOutlineService;

pub mod instructions;

/// Copies one pass acts on; the rest wait for the next trigger.
pub const MAX_COPIES_PER_PASS: usize = 64;
/// File in the data directory listing extra memory directories (the
/// engine setting of matrix D4): a JSON array of absolute paths.
pub const MEMORY_ROOTS_FILE: &str = "directive-memory-roots.json";
/// How often the loop runs without any registry change.
const TICK: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub acted: usize,
    pub retired: usize,
    pub restored: usize,
    pub diagnosed: usize,
    /// Copies left for the next pass because the pass hit its cap.
    pub deferred: usize,
    /// Row writes the registry refused (the directive moved on first).
    pub failed: usize,
}

/// What one Space's copies share during a pass, read once and only when a
/// copy of that kind needs it.
#[derive(Default)]
struct Caches {
    roots: Option<MemoryRoots>,
    instructions: Option<Vec<WorkItemInstructionView>>,
}

pub struct Reconciler {
    workspace: WorkspaceHost,
    service: WorkOutlineService,
    living_docs: Option<Arc<LivingDocStore>>,
    artifacts: Option<ArtifactsService>,
    data_dir: PathBuf,
    home: PathBuf,
    /// Where the next pass of each Space starts in its list of copies.
    cursors: std::sync::Mutex<std::collections::HashMap<String, usize>>,
}

impl Reconciler {
    /// Without `artifacts` an `artifact:` delta is never read, so it clears
    /// only by reversal or a dismissal.
    pub fn new(
        workspace: WorkspaceHost,
        living_docs: Option<Arc<LivingDocStore>>,
        artifacts: Option<ArtifactsService>,
        data_dir: PathBuf,
        home: PathBuf,
    ) -> Self {
        let service = WorkOutlineService::new(workspace.clone());
        Self { workspace, service, living_docs, artifacts, data_dir, home, cursors: Default::default() }
    }

    fn device_id(&self) -> &str {
        self.workspace.device_id()
    }

    /// One pass over every Space. Blocking (file and registry work): call it
    /// from `spawn_blocking`.
    pub fn run_pass(&self, now_ms: i64) -> PassReport {
        let mut report = PassReport::default();
        let Ok(spaces) = self.workspace.read_spaces() else { return report };
        for space in spaces {
            self.reconcile_space(&space, now_ms, &mut report);
        }
        report
    }

    fn reconcile_space(&self, space: &Space, now_ms: i64, report: &mut PassReport) {
        let views = self.workspace.directive_views(&space.id, now_ms);
        let targets: Vec<Option<RetireTarget>> = views.iter().map(|view| retire_target(&views, view, now_ms)).collect();
        let sorted: Vec<Vec<&DirectiveCopy>> = views
            .iter()
            .map(|view| {
                let mut copies: Vec<&DirectiveCopy> = view.copies.iter().collect();
                copies.sort_by(|a, b| (a.recorded_at, &a.id).cmp(&(b.recorded_at, &b.id)));
                copies
            })
            .collect();
        // Every copy of this device that needs work, in a stable order. The
        // pass takes a window of them that starts where the last pass of this
        // Space stopped, so copies that stay stuck cannot starve the rest.
        let mut work: Vec<(usize, usize)> = Vec::new();
        for (v, copies) in sorted.iter().enumerate() {
            for (i, copy) in copies.iter().enumerate() {
                if copy.device_id.as_deref() == Some(self.device_id()) && needs_work(copy, targets[v].as_ref()) {
                    work.push((v, i));
                }
            }
        }
        if work.is_empty() {
            return;
        }
        let start = self.cursor(&space.id) % work.len();
        let mut caches = Caches::default();
        // Each Space has its own budget: one with a backlog cannot use up another's.
        let mut handled = 0;
        for k in 0..work.len() {
            if handled >= MAX_COPIES_PER_PASS {
                report.deferred += work.len() - k;
                break;
            }
            let (v, i) = work[(start + k) % work.len()];
            report.acted += 1;
            handled += 1;
            let (view, copy, target) = (&views[v], sorted[v][i], targets[v].as_ref());
            if i >= limits::MAX_COPIES_PER_DIRECTIVE {
                if target.is_some() {
                    self.write(copy, RetirementOutcome::OverCap, Some("beyond the copy limit"), None, false, report);
                } else {
                    // Reversed: nothing was ever done to it, so the mark just goes.
                    self.write(copy, RetirementOutcome::Unknown, None, None, true, report);
                }
                continue;
            }
            self.act(space, &mut caches, view, copy, target, now_ms, report);
        }
        self.advance_cursor(&space.id, start + handled);
    }

    /// Bring one copy to the state `target` says, then look again if the
    /// registry refused the row: a retirement it refused means the directive
    /// moved on while the copy was being written, and with no row left to undo
    /// it by, the copy would keep a banner, a delta or a proposal it should not.
    #[allow(clippy::too_many_arguments)]
    fn act(
        &self,
        space: &Space,
        caches: &mut Caches,
        view: &DirectiveView,
        copy: &DirectiveCopy,
        target: Option<&RetireTarget>,
        now_ms: i64,
        report: &mut PassReport,
    ) {
        let failed = report.failed;
        self.dispatch(space, caches, view, copy, target, now_ms, report);
        if target.is_some() && report.failed > failed {
            let fresh = self.workspace.directive_views(&space.id, now_ms);
            if let Some(current) = fresh.iter().find(|v| v.id == view.id)
                && retire_target(&fresh, current, now_ms).is_none()
            {
                self.dispatch(space, caches, current, copy, None, now_ms, report);
            }
        }
    }

    fn cursor(&self, space_id: &str) -> usize {
        self.cursors.lock().unwrap_or_else(|e| e.into_inner()).get(space_id).copied().unwrap_or(0)
    }

    fn advance_cursor(&self, space_id: &str, next: usize) {
        self.cursors.lock().unwrap_or_else(|e| e.into_inner()).insert(space_id.to_owned(), next);
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &self,
        space: &Space,
        caches: &mut Caches,
        view: &DirectiveView,
        copy: &DirectiveCopy,
        target: Option<&RetireTarget>,
        now_ms: i64,
        report: &mut PassReport,
    ) {
        match copy.kind {
            DirectiveCopyKind::ClaudeMemory => {
                let roots = caches.roots.get_or_insert_with(|| self.roots_for(space));
                self.reconcile_memory(roots, space, view, copy, now_ms, report);
            }
            DirectiveCopyKind::Artifact | DirectiveCopyKind::RepoDoc => {
                self.reconcile_doc(space, view, copy, target, report);
            }
            DirectiveCopyKind::Instruction => {
                let known = caches
                    .instructions
                    .get_or_insert_with(|| self.service.snapshot(&space.id).instructions);
                self.reconcile_instruction(space, known, view, copy, target, now_ms, report);
            }
            DirectiveCopyKind::ChatPacket | DirectiveCopyKind::Unknown => {
                if target.is_some() {
                    self.write(
                        copy,
                        RetirementOutcome::UnsupportedKind,
                        Some("a chat packet is covered by the live-chat notice"),
                        None,
                        false,
                        report,
                    );
                } else {
                    self.write(copy, RetirementOutcome::Unknown, None, None, true, report);
                }
            }
        }
    }

    // ── memory ──────────────────────────────────────────────────────────

    /// The memory directories this device may write for `space`: the Space's
    /// folder and its `.worktrees/*`, plus the engine setting's directories.
    fn roots_for(&self, space: &Space) -> MemoryRoots {
        space_memory_roots(self.device_id(), space, &self.data_dir, &self.home)
    }

    fn reconcile_memory(
        &self,
        roots: &MemoryRoots,
        space: &Space,
        view: &DirectiveView,
        copy: &DirectiveCopy,
        now_ms: i64,
        report: &mut PassReport,
    ) {
        let input = Input { locator: &copy.locator, copy_hash: copy.hash.as_deref(), directive_text: &view.text };
        // The wanted state is decided inside the file's lock, from the ledger as
        // it is then, so a decision made before a rejection is never applied
        // after it. The target it saw is the one the row is written for.
        let seen: std::cell::RefCell<Option<RetireTarget>> = std::cell::RefCell::new(None);
        let evaluated = std::cell::Cell::new(false);
        let wanted = || {
            evaluated.set(true);
            *seen.borrow_mut() = None;
            let views = self.workspace.directive_views(&space.id, now_ms);
            let current = views.iter().find(|v| v.id == view.id)?;
            let target = retire_target(&views, current, now_ms)?;
            let wanted = wanted_for(&target, now_ms);
            *seen.borrow_mut() = Some(target);
            Some(wanted)
        };
        let result = memory::reconcile_with(roots, &input, &wanted);
        // A refusal before the lock (a missing file, a root not allowed) never
        // asked: ask now, so the outcome is recorded against the right state.
        if !evaluated.get() {
            let _ = wanted();
        }
        let target = seen.into_inner();
        match (result, target.as_ref()) {
            (Ok(Done::Retired | Done::Unchanged), Some(t)) => {
                self.write(copy, RetirementOutcome::Retired, None, Some(t), false, report);
            }
            (Ok(_), None) => self.write(copy, RetirementOutcome::Unknown, None, None, true, report),
            (Err(refusal), Some(t)) => {
                self.write(copy, refusal.outcome, Some(refusal.reason.as_str()), Some(t), false, report);
            }
            // Only a file that is gone has nothing left to restore. Any other
            // refusal may leave a marker on disk, so the claim stays with its
            // reason and the next pass tries again (for example once a root is
            // listed again).
            (Err(refusal), None) if refusal.outcome == RetirementOutcome::Missing => {
                self.write(copy, RetirementOutcome::Unknown, None, None, true, report);
            }
            (Err(refusal), None) => {
                self.write(copy, refusal.outcome, Some(refusal.reason.as_str()), None, false, report);
            }
            (Ok(_), Some(_)) => {}
        }
    }

    // ── documents (owed-update rows) ────────────────────────────────────

    fn reconcile_doc(
        &self,
        space: &Space,
        view: &DirectiveView,
        copy: &DirectiveCopy,
        target: Option<&RetireTarget>,
        report: &mut PassReport,
    ) {
        let Some(store) = &self.living_docs else { return };
        let Some(doc_id) = doc_id_for(copy, self.device_id()) else {
            if target.is_some() {
                self.write(copy, RetirementOutcome::Refused, Some("the locator is not a usable document"), target, false, report);
            }
            return;
        };
        let project = ledger_project(&self.workspace, space, view, copy);
        let key = delta_key(&view.id);
        let restored_key = restored_delta_key(&view.id);
        match target {
            Some(t) => {
                // Retiring again settles an earlier "back in force" note.
                let _ = store.clear_delta(&project, &doc_id, &restored_key);
                let text = self.read_doc(space, &doc_id);
                if let Some(text) = &text
                    && !holds_stale_wording(text, &view.text)
                {
                    // The document no longer says it: nothing is owed.
                    let _ = store.clear_delta(&project, &doc_id, &key);
                    self.write(copy, RetirementOutcome::Retired, None, Some(t), false, report);
                    return;
                }
                let summary = delta_summary(view, t);
                let line = text.as_deref().and_then(|text| stale_wording_line(text, &view.text));
                match store.owe_update_at(&project, &doc_id, &project, &key, &summary, line) {
                    Ok(_) => self.write(copy, RetirementOutcome::Owed, None, Some(t), false, report),
                    Err(error) => {
                        tracing::warn!(%error, "owed update not recorded");
                    }
                }
            }
            None => {
                let _ = store.clear_delta(&project, &doc_id, &key);
                // A document already updated to the new wording (the copy read
                // `retired`, so no delta was left to clear) now says something
                // the directive no longer does: owe the inverse edit.
                let updated = copy.retirement.as_ref().is_some_and(|r| r.outcome == RetirementOutcome::Retired);
                if updated
                    && let Some(text) = self.read_doc(space, &doc_id)
                    && !holds_stale_wording(&text, &view.text)
                {
                    let summary = format!("{} is back in force: restore '{}'", view.label, view.text);
                    if let Err(error) = store.owe_update(&project, &doc_id, &project, &restored_key, &summary) {
                        tracing::warn!(%error, "inverse update not recorded");
                    }
                }
                self.write(copy, RetirementOutcome::Unknown, None, None, true, report);
            }
        }
    }

    /// The text of a document the read policy allows: a `repo:` file under
    /// the Space's folder, or an `artifact:` through the artifact store.
    /// A `file:` document is never read.
    fn read_doc(&self, space: &Space, doc_id: &str) -> Option<String> {
        read_repo_doc(space, doc_id, self.device_id()).or_else(|| {
            let artifacts = self.artifacts.as_ref()?;
            read_artifact_doc(&self.workspace, artifacts, space, doc_id)
        })
    }

    // ── instructions (paired edit or remove proposals) ──────────────────

    #[allow(clippy::too_many_arguments)]
    fn reconcile_instruction(
        &self,
        space: &Space,
        known: &[WorkItemInstructionView],
        view: &DirectiveView,
        copy: &DirectiveCopy,
        target: Option<&RetireTarget>,
        now_ms: i64,
        report: &mut PassReport,
    ) {
        let Some(instruction_id) = instructions::instruction_id_of(copy) else {
            if target.is_some() {
                self.write(copy, RetirementOutcome::Refused, Some("the locator names no instruction"), target, false, report);
            }
            return;
        };
        let proposals = self.workspace.instruction_proposals_of(&instruction_id);
        let Some(target) = target else {
            // The supersession no longer applies: withdraw what is still pending.
            // An edit the user already approved is not reverted.
            for id in instructions::pending_of_chain(&proposals, &view.id, &instruction_id) {
                self.reject_proposal(&id, "The directive applies again");
            }
            self.write(copy, RetirementOutcome::Unknown, None, None, true, report);
            return;
        };
        let instruction = known.iter().find(|i| i.id == instruction_id && i.space_id == space.id);
        let facts = instructions::Facts { view, copy, target, instruction, proposals: &proposals, now_ms };
        let plan = instructions::plan(&facts);
        for id in &plan.reject {
            self.reject_proposal(id, "The proposal was replaced and left unreviewed");
        }
        match plan.next {
            instructions::Next::Settle { outcome, reason } => {
                self.write(copy, outcome, reason.as_deref(), Some(target), false, report);
            }
            instructions::Next::Await { proposal_id } => {
                let reason = instructions::awaiting_reason(&proposal_id);
                self.write(copy, RetirementOutcome::Owed, Some(&reason), Some(target), false, report);
            }
            instructions::Next::Propose(draft) => {
                let Some(instruction) = instruction else { return };
                match self.service.mutate_as(&draft.mutation(instruction), &self.service.system_actor()) {
                    Ok(_) => {
                        let reason = instructions::awaiting_reason(&draft.proposal_id());
                        self.write(copy, RetirementOutcome::Owed, Some(&reason), Some(target), false, report);
                    }
                    Err(error) => {
                        tracing::debug!(%error, copy = %copy.id, "instruction proposal not written");
                        let reason = format!("the proposal could not be written: {error}");
                        self.write(copy, RetirementOutcome::Refused, Some(&reason), Some(target), false, report);
                    }
                }
            }
        }
    }

    /// Withdraw a pending proposal as the system. A proposal that was already
    /// reviewed refuses, which is the answer wanted.
    fn reject_proposal(&self, proposal_id: &str, reason: &str) {
        let mutation = instructions::reject_mutation(proposal_id, reason);
        if let Err(error) = self.service.mutate_as(&mutation, &self.service.system_actor()) {
            tracing::debug!(%error, proposal = proposal_id, "instruction proposal not withdrawn");
        }
    }

    // ── writing the retirement ──────────────────────────────────────────

    fn write(
        &self,
        copy: &DirectiveCopy,
        outcome: RetirementOutcome,
        reason: Option<&str>,
        target: Option<&RetireTarget>,
        clear: bool,
        report: &mut PassReport,
    ) {
        let mutation = retire_mutation(copy, outcome, reason, target, clear);
        match self.service.mutate_as(&mutation, &self.service.system_actor()) {
            Ok(_) => {
                if clear {
                    report.restored += 1;
                } else if outcome == RetirementOutcome::Retired || outcome == RetirementOutcome::Owed {
                    report.retired += 1;
                } else {
                    report.diagnosed += 1;
                }
            }
            // The directive moved on since the pass read it; the caller looks again.
            Err(error) => {
                report.failed += 1;
                tracing::debug!(%error, copy = %copy.id, "copy retirement not written");
            }
        }
    }
}

/// The memory directories `device_id` may write for `space`: the Space's
/// folder and its `.worktrees/*` when the Space lives on this device, plus the
/// engine setting's directories. `home` is injected.
pub fn space_memory_roots(device_id: &str, space: &Space, data_dir: &Path, home: &Path) -> MemoryRoots {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if space.device_id == device_id {
        let root = PathBuf::from(&space.path);
        if let Ok(entries) = std::fs::read_dir(root.join(".worktrees")) {
            dirs.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
        }
        dirs.push(root);
    }
    let extra = read_extra_roots(data_dir);
    MemoryRoots::new(home, &dirs, &extra).unwrap_or_else(|error| {
        tracing::warn!(%error, "directive memory roots unavailable");
        MemoryRoots::default()
    })
}

/// Whether the copy's recorded state differs from what it should show.
pub fn needs_work(copy: &DirectiveCopy, target: Option<&RetireTarget>) -> bool {
    match (&copy.retirement, target) {
        (None, None) => false,
        // A restore leaves a tombstone (outcome `unknown`): nothing is recorded.
        (Some(current), None) if current.outcome == RetirementOutcome::Unknown => false,
        (Some(_), None) => true,
        (None, Some(_)) => true,
        (Some(current), Some(target)) => match current.outcome {
            RetirementOutcome::Dismissed => false,
            // Left alone beyond the limit: there is nothing to look at again.
            RetirementOutcome::OverCap => false,
            // An owed copy is read every pass: a document may have been
            // updated, and an instruction's proposal may have been reviewed.
            RetirementOutcome::Owed => true,
            RetirementOutcome::Retired => {
                current.terminal_id != target.terminal_id || current.terminal_state != target.terminal_state
            }
            // A diagnostic is retried; an unchanged result writes nothing.
            _ => true,
        },
    }
}

/// The `retireDirectiveCopy` mutation for a copy. The operation id depends
/// on the previous retirement's op id, so retire, restore, retire again are
/// three distinct writes, and a retry of one is a replay.
pub fn retire_mutation(
    copy: &DirectiveCopy,
    outcome: RetirementOutcome,
    reason: Option<&str>,
    target: Option<&RetireTarget>,
    clear: bool,
) -> WorkOutlineMutation {
    let previous = copy.retirement.as_ref().map_or("", |r| r.op_id.as_str());
    let terminal_id = target.and_then(|t| t.terminal_id.clone());
    let terminal_state = target.and_then(|t| t.terminal_state);
    let desired = format!(
        "{}|{}|{:?}|{}|{:?}|{}|{}",
        copy.id,
        if clear { "clear" } else { "write" },
        outcome,
        terminal_id.as_deref().unwrap_or(""),
        terminal_state,
        reason.unwrap_or(""),
        previous,
    );
    WorkOutlineMutation::RetireDirectiveCopy(Box::new(RetireDirectiveCopyParams {
        copy_id: copy.id.clone(),
        outcome,
        reason: reason.map(|r| r.chars().take(limits::MAX_REASON_CHARS).collect()),
        terminal_id,
        terminal_state,
        clear,
        operation_id: format!("retire:{}", &text_hash(&desired)[..40]),
    }))
}

/// What a memory copy should say for `target`.
pub fn wanted_for(target: &RetireTarget, now_ms: i64) -> Wanted {
    let date = chrono::DateTime::from_timestamp_millis(now_ms)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    match (&target.terminal_id, target.terminal_state) {
        (Some(id), state) => Wanted::superseded(
            id,
            &target.labels,
            state == Some(TerminalState::Expired),
            &target.text,
            &date,
        ),
        _ => Wanted::expired(&target.text, &date),
    }
}

/// Extra memory directories from the engine setting (absolute paths only;
/// the allowlist re-checks each one).
pub fn read_extra_roots(data_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(data_dir.join(MEMORY_ROOTS_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect()
}

// ── documents ───────────────────────────────────────────────────────────

/// The delta key of a retired directive.
pub fn delta_key(directive_id: &str) -> String {
    format!("directive:{directive_id}")
}

/// The delta key of the inverse edit a reversal owes a document that was
/// already updated to the replacement's wording.
pub fn restored_delta_key(directive_id: &str) -> String {
    format!("directive-restored:{directive_id}")
}

/// The living-docs `doc_id` a copy names, or `None` when its locator cannot
/// be one: `artifact:<id>`, `repo:<relative path>`, or an absolute file
/// outside the repository on this device (`file:<deviceId>:<path>`).
pub fn doc_id_for(copy: &DirectiveCopy, device_id: &str) -> Option<String> {
    let locator = copy.locator.trim();
    if locator.is_empty() {
        return None;
    }
    if let Some(id) = locator.strip_prefix(living_docs::ARTIFACT_PREFIX) {
        return (!id.is_empty()).then(|| locator.to_owned());
    }
    if let Some(path) = locator.strip_prefix(living_docs::REPO_PREFIX) {
        return safe_relative(path).then(|| locator.to_owned());
    }
    if locator.starts_with(FILE_PREFIX) {
        return living_docs::parse_file_doc_id(locator).map(|_| locator.to_owned());
    }
    match copy.kind {
        DirectiveCopyKind::Artifact => Some(format!("{}{locator}", living_docs::ARTIFACT_PREFIX)),
        DirectiveCopyKind::RepoDoc if Path::new(locator).is_absolute() => {
            Some(living_docs::file_doc_id(device_id, locator))
        }
        DirectiveCopyKind::RepoDoc => safe_relative(locator).then(|| format!("{}{locator}", living_docs::REPO_PREFIX)),
        _ => None,
    }
}

/// A repository-relative path with no absolute prefix and no `..`.
fn safe_relative(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && path.is_relative()
        && path.components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
}

/// The text of a `repo:` document under the Space's folder, or `None`.
/// `artifact:` and `file:` rows are never read here. The path is
/// normalised, may not leave the folder (a symlink included), and a file
/// over the memory-file size cap is not read.
pub fn read_repo_doc(space: &Space, doc_id: &str, device_id: &str) -> Option<String> {
    let relative = doc_id.strip_prefix(living_docs::REPO_PREFIX)?;
    if space.device_id != device_id || !safe_relative(relative) {
        return None;
    }
    let root = Path::new(&space.path).canonicalize().ok()?;
    let file = root.join(relative).canonicalize().ok()?;
    if !file.starts_with(&root) || std::fs::metadata(&file).ok()?.len() > memory::MAX_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(file).ok()
}

/// Whether a pass of `device_id` may read an artifact for `space`: it is in
/// the Space, lives on this device and its stored file is within the size cap.
pub fn artifact_readable(
    artifact_space_id: &str,
    artifact_device_id: &str,
    space_id: &str,
    device_id: &str,
    stored_len: Option<u64>,
) -> bool {
    artifact_space_id == space_id
        && artifact_device_id == device_id
        && stored_len.is_some_and(|len| len <= memory::MAX_FILE_BYTES)
}

/// The text of an artifact reply: only UTF-8 within the size cap.
pub fn artifact_text(encoding: ArtifactContentEncoding, size_bytes: u64, content: String) -> Option<String> {
    (encoding == ArtifactContentEncoding::Utf8 && size_bytes <= memory::MAX_FILE_BYTES).then_some(content)
}

/// The current text of an `artifact:` document of this Space that lives on
/// this device, read through the artifact store (the locator is only a key;
/// the stored file is the engine's own). Binary and oversized artifacts are
/// not read, and neither is another Space's or another device's. The size is
/// checked on the stored file first, so an oversized artifact is never read
/// into memory by a pass that comes round every few minutes.
pub fn read_artifact_doc(
    workspace: &WorkspaceHost,
    artifacts: &ArtifactsService,
    space: &Space,
    doc_id: &str,
) -> Option<String> {
    let id = doc_id.strip_prefix(living_docs::ARTIFACT_PREFIX)?;
    let view = workspace.artifact(id)?;
    // Another Space's or device's artifact is never even looked at on disk.
    if view.space_id != space.id || view.device_id != workspace.device_id() {
        return None;
    }
    let stored_len = std::fs::metadata(&view.stored_path).ok().map(|meta| meta.len());
    if !artifact_readable(&view.space_id, &view.device_id, &space.id, workspace.device_id(), stored_len) {
        return None;
    }
    let reply = artifacts
        .content(&ArtifactContentParams {
            artifact_id: id.to_owned(),
            revision: None,
            companion: None,
            target_device_id: None,
        })
        .ok()?;
    artifact_text(reply.encoding, reply.size_bytes, reply.content)
}

/// Whether `text` still holds the retired wording (whitespace collapsed).
pub fn holds_stale_wording(text: &str, stale: &str) -> bool {
    let collapse = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let stale = collapse(stale);
    !stale.is_empty() && collapse(text).contains(&stale)
}

/// The 1-based line where `stale` starts in `text`, matched as
/// [`holds_stale_wording`] matches it (runs of whitespace collapsed).
pub fn stale_wording_line(text: &str, stale: &str) -> Option<u32> {
    let stale = stale.split_whitespace().collect::<Vec<_>>().join(" ");
    if stale.is_empty() {
        return None;
    }
    let mut collapsed = String::new();
    // (offset in `collapsed` where a word starts, its 1-based line)
    let mut starts: Vec<(usize, usize)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        for word in line.split_whitespace() {
            if !collapsed.is_empty() {
                collapsed.push(' ');
            }
            starts.push((collapsed.len(), index + 1));
            collapsed.push_str(word);
        }
    }
    let at = collapsed.find(&stale)?;
    let word = starts.partition_point(|(start, _)| *start <= at).checked_sub(1)?;
    u32::try_from(starts[word].1).ok()
}

fn delta_summary(view: &DirectiveView, target: &RetireTarget) -> String {
    match &target.terminal_id {
        Some(_) => format!(
            "{} is replaced by {}: replace '{}' with '{}'",
            view.label,
            target.labels.join(", "),
            view.text,
            target.text
        ),
        None => format!("{} expired ({}): remove '{}'", view.label, target.text, view.text),
    }
}

/// The ledger a delta is written to: the directive's project, else the
/// project of the Chat that recorded the copy, else the Space.
fn ledger_project(workspace: &WorkspaceHost, space: &Space, view: &DirectiveView, copy: &DirectiveCopy) -> String {
    if let Some(project) = &view.project_item_id {
        return project.clone();
    }
    copy.recorded_by
        .as_ref()
        .and_then(|actor| actor.chat_id.as_deref())
        .and_then(|chat| workspace.chat_assigned_work_item(chat, &space.id))
        .and_then(|item| workspace.item_ancestry(&space.id, &item).1)
        .unwrap_or_else(|| space.id.clone())
}

// ── the loop ────────────────────────────────────────────────────────────

/// Run the reconcile at startup, on every registry change (debounced) and on
/// a slow tick, until `cancel` fires.
pub fn spawn(
    workspace: WorkspaceHost,
    living_docs: Option<Arc<LivingDocStore>>,
    artifacts: ArtifactsService,
    data_dir: PathBuf,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let reconciler = Arc::new(Reconciler::new(
            workspace.clone(),
            living_docs,
            Some(artifacts),
            data_dir,
            crate::repos::home_dir(),
        ));
        let mut changes = workspace.watch_changes();
        let mut tick = tokio::time::interval(TICK);
        loop {
            let reconciler = reconciler.clone();
            let now = chrono::Utc::now().timestamp_millis();
            match tokio::task::spawn_blocking(move || reconciler.run_pass(now)).await {
                Ok(report) if report.acted > 0 => tracing::debug!(?report, "directive copy reconcile"),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "directive copy reconcile panicked"),
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tick.tick() => {}
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    // Our own writes and a burst of synced frames settle first.
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let _ = changes.borrow_and_update();
                }
            }
        }
    })
}

#[cfg(test)]
mod pass_tests;
#[cfg(test)]
mod tests;
