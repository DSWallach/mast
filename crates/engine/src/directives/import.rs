//! The import scanner (instruction supersession IS-T4,
//! `docs/internal/is-t4-acceptance-matrix.md` D7 and P6).
//!
//! It turns the places rules already live into `proposed` directives so the
//! user can review them in one batch: Manager status Decisions and Standing
//! preferences, live Work Outline instructions, and Claude `feedback` and
//! `project` memory notes inside the allowlist. Nothing here approves,
//! retires or edits anything, and it reads no other files.
//!
//! The rows are written by the system actor, whose only permitted sources are
//! `import` and `instruction` (a user actor's directive is approved at
//! creation, which would put every imported row in force). A row's id derives
//! from `(source locator, content hash, epoch)`, so a retry, a second run, a
//! partial run and a peer's run of the same source all land on the same row.
//! The epoch rises only for a row that reads `rejected (unreviewed)` (the
//! seven-day expiry), never for one the user rejected. "Which holds?" pairs
//! are computed from the rows at read time and stored nowhere.

use std::collections::BTreeSet;

use mast_proto::directives::{
    ConflictPair, ConflictSide, DirectiveCopyKind, DirectiveKind, DirectiveScope, DirectiveSource,
    DirectiveStatus, DirectiveView, ImportDirectivesReply, ProposeDirectiveParams,
    EXPIRY_TIME_REASON, LEDGER_VERSION_2, RecordDirectiveCopyParams, UNREVIEWED_REASON, limits, roles, text_hash,
};
use mast_proto::{WorkItemInstructionView, WorkOutlineError, WorkOutlineMutateReply, WorkOutlineMutation, derive_id};

use super::conflicts::{Candidate, CandidateKind, find_conflicts};
use super::ledger::conflict_candidates;
use super::memory::{self, MemoryRoots};
use crate::WorkspaceHost;
use crate::work_outline::WorkOutlineService;

/// Epochs tried per source before the scanner gives up on it.
const MAX_EPOCHS: u32 = 8;
/// Memory notes read per scan.
const MAX_NOTES: usize = 200;
/// Pairs one reply carries.
const MAX_PAIRS: usize = 32;

/// One rule found in a place the scanner reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// Where it was found (a stable name, never the text).
    pub locator: String,
    pub kind: DirectiveKind,
    pub text: String,
    pub source: DirectiveSource,
    pub scope: DirectiveScope,
    /// A memory note the row links to as a copy.
    pub copy: Option<(DirectiveCopyKind, String)>,
}

pub(crate) fn clip(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limits::MAX_TEXT_CHARS {
        return text;
    }
    let mut clipped: String = text.chars().take(limits::MAX_TEXT_CHARS - 1).collect();
    clipped.push('…');
    clipped
}

/// `Decisions` and `Standing preferences` bullets of a Manager status.
/// Open questions and Recent user requests are facts, not rules.
pub fn parse_status(project_id: &str, status: &str) -> Vec<Source> {
    status_sources("managerStatus", project_id, status)
}

/// [`parse_status`] for a status of any role: `prefix` names the record in
/// each locator (`managerStatus`, `coordinatorStatus`), `item_id` its item.
pub(crate) fn status_sources(prefix: &str, project_id: &str, status: &str) -> Vec<Source> {
    let mut sources = Vec::new();
    let mut section: Option<(&'static str, DirectiveKind)> = None;
    for line in status.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            section = match heading.trim().to_ascii_lowercase().as_str() {
                "decisions" => Some(("decisions", DirectiveKind::Decision)),
                "standing preferences" => Some(("standingPreferences", DirectiveKind::Decision)),
                _ => None,
            };
            continue;
        }
        let Some((name, kind)) = section else { continue };
        let Some(bullet) = line.trim_start().strip_prefix("- ") else { continue };
        let text = clip(bullet);
        if text.is_empty() {
            continue;
        }
        sources.push(Source {
            locator: format!("{prefix}:{project_id}/{name}"),
            kind,
            text,
            source: DirectiveSource::Import { locator: format!("{prefix}:{project_id}/{name}") },
            scope: DirectiveScope::work_item(project_id),
            copy: None,
        });
    }
    sources
}

/// Live Work Outline instructions, imported as proposals (a rule stays stored
/// once, as the instruction: accepting the row is the user's call).
pub fn instruction_sources(instructions: &[WorkItemInstructionView]) -> Vec<Source> {
    instructions
        .iter()
        .filter(|i| i.archived_at.is_none())
        .filter_map(|i| {
            let text = clip(&i.text);
            (!text.is_empty()).then(|| Source {
                locator: format!("instruction:{}", i.id),
                kind: DirectiveKind::Decision,
                text,
                source: DirectiveSource::Instruction { instruction_id: i.id.clone() },
                scope: match &i.work_item_id {
                    Some(item) => DirectiveScope::work_item(item),
                    None => DirectiveScope::space_root(),
                },
                copy: None,
            })
        })
        .collect()
}

/// `feedback` and `project` notes in the allowed memory directories, each
/// linked to its file as a copy. Retired notes are skipped.
pub fn memory_sources(roots: &MemoryRoots, scope: &DirectiveScope) -> Vec<Source> {
    let mut sources = Vec::new();
    for root in roots.roots() {
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if sources.len() >= MAX_NOTES {
                return sources;
            }
            let locator = path.to_string_lossy().into_owned();
            let Ok(file) = roots.resolve(&locator) else { continue };
            let Ok(text) = std::fs::read_to_string(&file.file) else { continue };
            if memory::read_marker(&text).is_some() {
                continue;
            }
            let Some((kind, statement)) = note_statement(&text) else { continue };
            sources.push(Source {
                locator: format!("claudeMemory:{}", file.file.display()),
                kind,
                text: clip(&statement),
                source: DirectiveSource::Import { locator: format!("claudeMemory:{}", file.file.display()) },
                scope: scope.clone(),
                copy: Some((DirectiveCopyKind::ClaudeMemory, file.file.to_string_lossy().into_owned())),
            });
        }
    }
    sources
}

/// The directive a note states: its `description:` line, else its first body
/// line, for a `feedback` (a rule) or `project` (a decision) note.
fn note_statement(text: &str) -> Option<(DirectiveKind, String)> {
    let rest = text.strip_prefix("---\n")?;
    let (front, body) = rest.split_once("\n---")?;
    let kind = front.lines().find_map(|line| match line.trim() {
        "type: feedback" => Some(DirectiveKind::Decision),
        "type: project" => Some(DirectiveKind::Decision),
        _ => None,
    })?;
    let description = front
        .lines()
        .find_map(|line| line.strip_prefix("description:"))
        .map(|d| d.trim().trim_matches('"').to_owned())
        .filter(|d| !d.is_empty());
    let statement = description.or_else(|| {
        body.lines().map(str::trim).find(|l| !l.is_empty() && *l != "---").map(str::to_owned)
    })?;
    Some((kind, statement))
}

/// The operation id of a source at an epoch.
pub fn operation_id(source: &Source, epoch: u32) -> String {
    let key = format!("{}\n{}\n{epoch}", source.locator, text_hash(&source.text));
    format!("import:{}", &text_hash(&key)[..40])
}

/// What to write: sources whose row does not exist yet, each at the epoch to
/// use, and how many were already imported at their current content.
pub fn plan(sources: &[Source], views: &[DirectiveView]) -> (Vec<(usize, u32)>, u32) {
    let mut writes = Vec::new();
    let mut unchanged = 0;
    let mut seen = BTreeSet::new();
    for (index, source) in sources.iter().enumerate() {
        if !seen.insert((source.locator.clone(), text_hash(&source.text))) {
            continue;
        }
        let mut epoch = 0;
        loop {
            let id = derive_id(&operation_id(source, epoch), roles::DIRECTIVE);
            match views.iter().find(|v| v.id == id) {
                None => {
                    writes.push((index, epoch));
                    break;
                }
                // Expired unreviewed and never rejected by the user: import again.
                Some(view) if reads_unreviewed(view) && epoch + 1 < MAX_EPOCHS => epoch += 1,
                Some(_) => {
                    unchanged += 1;
                    break;
                }
            }
        }
    }
    (writes, unchanged)
}

fn reads_unreviewed(view: &DirectiveView) -> bool {
    if view.rejection.is_some() {
        return false;
    }
    if view.ledger_version >= LEDGER_VERSION_2 {
        // A v2 import is in force unapproved; when it lapses by time without
        // the user approving it, the next scan proposes it again. A retire
        // (an explicit expiry mark) or an item completion is final.
        return !view.approved
            && view.expiry.is_none()
            && matches!(&view.status, DirectiveStatus::Expired { reason } if reason == EXPIRY_TIME_REASON);
    }
    matches!(&view.status, DirectiveStatus::Rejected { reason } if reason.as_deref() == Some(UNREVIEWED_REASON))
}

/// What [`write`] did with a batch of sources.
#[derive(Debug, Default)]
pub(crate) struct Written {
    pub created: Vec<String>,
    /// Sources already imported at their current content.
    pub unchanged: u32,
    /// Rows the ledger refused.
    pub failed: u32,
}

/// Write the rows `plan` finds missing, through `mutate` (the caller's
/// system-actor write). Idempotent: a row's id derives from its source.
pub(crate) fn write(
    space_id: &str,
    device_id: &str,
    sources: &[Source],
    views: &[DirectiveView],
    mut mutate: impl FnMut(&WorkOutlineMutation) -> Result<WorkOutlineMutateReply, WorkOutlineError>,
) -> Written {
    let (writes, unchanged) = plan(sources, views);
    let mut written = Written { unchanged, ..Default::default() };
    for (index, epoch) in writes {
        let source = &sources[index];
        let operation_id = operation_id(source, epoch);
        let mutation = WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
            space_id: Some(space_id.to_owned()),
            scope: source.scope.clone(),
            kind: source.kind,
            topic: String::new(),
            text: source.text.clone(),
            source: Some(source.source.clone()),
            supersedes: Vec::new(),
            expires_when: None,
            rationale: Some(format!("Imported from {}", source.locator)),
            overrides: None,
            routing_reason: None,
            operation_id: operation_id.clone(),
        }));
        let directive_id = match mutate(&mutation) {
            Ok(done) => done.directive_id,
            Err(error) => {
                tracing::debug!(%error, locator = %source.locator, "import row not written");
                written.failed += 1;
                continue;
            }
        };
        let Some(directive_id) = directive_id else { continue };
        if let Some((kind, locator)) = &source.copy {
            let copy = WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
                directive_id: directive_id.clone(),
                kind: *kind,
                locator: locator.clone(),
                device_id: Some(device_id.to_owned()),
                hash: None,
                operation_id: format!("{operation_id}:copy"),
            }));
            if let Err(error) = mutate(&copy) {
                tracing::debug!(%error, "import copy link not written");
            }
        }
        written.created.push(directive_id);
    }
    written
}

/// Import `sources` into `space_id` as the system actor of this device.
pub fn run(
    service: &WorkOutlineService,
    workspace: &WorkspaceHost,
    space_id: &str,
    sources: &[Source],
    now_ms: i64,
) -> ImportDirectivesReply {
    let views = workspace.directive_views(space_id, now_ms);
    let actor = service.system_actor();
    let written = write(space_id, workspace.device_id(), sources, &views, |mutation| service.mutate_as(mutation, &actor));
    let mut reply = ImportDirectivesReply { unchanged: written.unchanged, created: written.created, ..Default::default() };
    let views = workspace.directive_views(space_id, now_ms);
    let instructions = service.snapshot(space_id).instructions;
    reply.conflict_pairs = conflict_pairs(&views, &instructions);
    reply
}

fn side(candidate: &Candidate, views: &[DirectiveView]) -> ConflictSide {
    let view = views.iter().find(|v| v.id == candidate.id);
    ConflictSide {
        directive_id: (candidate.kind == CandidateKind::Directive).then(|| candidate.id.clone()),
        label: candidate.label.clone().unwrap_or_default(),
        text: candidate.text.clone(),
        locator: match view.map(|v| &v.source) {
            Some(DirectiveSource::Import { locator }) => Some(locator.clone()),
            Some(DirectiveSource::Instruction { instruction_id }) => Some(format!("instruction:{instruction_id}")),
            _ if candidate.kind == CandidateKind::Instruction => Some(format!("instruction:{}", candidate.id)),
            _ => None,
        },
    }
}

/// "Which holds?" pairs: every proposed directive against the other
/// directives in force or proposed and the live instructions, by the §5.2
/// matcher. Computed from the rows; nothing is stored.
pub fn conflict_pairs(views: &[DirectiveView], instructions: &[WorkItemInstructionView]) -> Vec<ConflictPair> {
    let mut pairs = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for view in views.iter().filter(|v| v.status == DirectiveStatus::Proposed) {
        let mut exclude: BTreeSet<String> = BTreeSet::from([view.id.clone()]);
        // A row imported from an instruction is that instruction's own text: it
        // is not a rival of it.
        if let DirectiveSource::Instruction { instruction_id } = &view.source {
            exclude.insert(instruction_id.clone());
        }
        let candidates = conflict_candidates(views, instructions, &exclude);
        let own = Candidate {
            id: view.id.clone(),
            label: Some(view.label.clone()),
            kind: CandidateKind::Directive,
            text: view.text.clone(),
            topic: Some(view.topic.clone()).filter(|t| !t.is_empty()),
        };
        for conflict in find_conflicts(&view.text, &view.topic, &candidates) {
            let key = if view.id <= conflict.id {
                (view.id.clone(), conflict.id.clone())
            } else {
                (conflict.id.clone(), view.id.clone())
            };
            if !seen.insert(key) {
                continue;
            }
            let other = Candidate {
                id: conflict.id.clone(),
                label: conflict.label.clone(),
                kind: conflict.kind,
                text: conflict.text.clone(),
                topic: conflict.topic.clone(),
            };
            pairs.push(ConflictPair { left: side(&own, views), right: side(&other, views) });
            if pairs.len() >= MAX_PAIRS {
                return pairs;
            }
        }
    }
    pairs
}

/// Import Agents Files (T9): agents files to proposals the user approves.
pub mod agents_files;

#[cfg(test)]
mod tests;
