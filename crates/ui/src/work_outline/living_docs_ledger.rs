//! The living-docs ledger of a project (R23 phase B): pure view model.
//!
//! Everything here is built from the `GetLivingDocs` reply and the outline
//! snapshot, so the section and its tests share one source of truth. Nothing
//! is invented: a fact the reply does not carry (an artifact's title, who
//! registered a row) is left out, not guessed.
use mast_proto::directives::DismissOwedUpdateParams;
use mast_proto::{
    DocDeltaRef, ExemptLivingDocCommitParams, GetLivingDocsReply, LivingDocClass, LivingDocDetail,
    LivingDocEvent, LivingDocEventKind, LivingDocExemption, LivingDocFinding,
    LivingDocLedgerStatus, LivingDocRow, RegisterLivingDocParams, WorkOutlineSnapshot,
};

const REPO_PREFIX: &str = "repo:";
const ARTIFACT_PREFIX: &str = "artifact:";
const DIRECTIVE_KEY_PREFIX: &str = "directive:";

/// The ledger's filter chips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LedgerFilter {
    #[default]
    All,
    Owed,
    Drifted,
    Pending,
}

impl LedgerFilter {
    pub(crate) const ALL: [Self; 4] = [Self::All, Self::Owed, Self::Drifted, Self::Pending];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Owed => "Owed",
            Self::Drifted => "Drifted",
            Self::Pending => "Pending",
        }
    }

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Owed => "owed",
            Self::Drifted => "drifted",
            Self::Pending => "pending",
        }
    }

    pub(crate) fn matches(self, status: LivingDocLedgerStatus) -> bool {
        match self {
            Self::All => true,
            Self::Owed => status == LivingDocLedgerStatus::Owed,
            Self::Drifted => status == LivingDocLedgerStatus::Drifted,
            Self::Pending => status == LivingDocLedgerStatus::PendingReview,
        }
    }
}

pub(crate) fn status_label(status: LivingDocLedgerStatus) -> &'static str {
    match status {
        LivingDocLedgerStatus::Fresh => "Fresh",
        LivingDocLedgerStatus::Owed => "Owed",
        LivingDocLedgerStatus::Drifted => "Drifted",
        LivingDocLedgerStatus::PendingReview => "Pending review",
        LivingDocLedgerStatus::Unknown => "Unknown",
    }
}

pub(crate) fn class_label(class: LivingDocClass) -> &'static str {
    match class {
        LivingDocClass::Spec => "spec",
        LivingDocClass::Arch => "arch",
        LivingDocClass::Subsystem => "subsystem",
        LivingDocClass::Item => "item",
        LivingDocClass::Changelog => "changelog",
    }
}

/// The first seven characters of a commit id.
pub(crate) fn short_commit(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// `D-35` for `directive:D-35`; any other key as it is.
pub(crate) fn delta_label(key: &str) -> &str {
    key.strip_prefix(DIRECTIVE_KEY_PREFIX).unwrap_or(key)
}

/// "40m", "2h", "3d": how long ago `at_ms` was. Empty for a time in the future.
pub(crate) fn age(at_ms: i64, now_ms: i64) -> String {
    let secs = (now_ms - at_ms) / 1000;
    match secs {
        s if s < 0 => String::new(),
        s if s < 60 => "now".into(),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// "Dec 3 13:40" in local time, for a history line.
pub(crate) fn event_time(at_ms: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(at_ms).single() {
        Some(at) => at.format("%b %-d %H:%M").to_string(),
        None => String::new(),
    }
}

/// One table row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LedgerRow {
    pub doc_id: String,
    /// The path for a repo doc, `artifact <id>` for an artifact (the reply
    /// carries no artifact title).
    pub name: String,
    pub artifact: bool,
    pub class: &'static str,
    pub owner_item_id: String,
    pub owner: String,
    /// Linked REQ ids, each with whether the pinned plan still has it.
    pub reqs: Vec<(String, bool)>,
    pub status: LivingDocLedgerStatus,
    /// The Guided label after the status: " · 1 update", " · 2 findings".
    pub status_note: String,
    /// "a683ce9 · 1h", "D-35 · 2h", "verified 9f1e2c0"; empty when unknown.
    pub since: String,
    pub watch: usize,
    pub registered: bool,
}

/// The path or artifact a doc id names.
pub(crate) fn doc_name(doc_id: &str) -> (String, bool) {
    if let Some(id) = doc_id.strip_prefix(ARTIFACT_PREFIX) {
        (format!("artifact {id}"), true)
    } else {
        (
            doc_id
                .strip_prefix(REPO_PREFIX)
                .unwrap_or(doc_id)
                .to_owned(),
            false,
        )
    }
}

/// What put the row in its status, for the Since column.
pub(crate) fn since_text(
    row: &LivingDocRow,
    detail: Option<&LivingDocDetail>,
    now_ms: i64,
) -> String {
    let status = LivingDocLedgerStatus::of(row);
    let since = detail.and_then(|detail| detail.since.as_ref());
    if status == LivingDocLedgerStatus::Fresh {
        let commit = row
            .verified_at_commit
            .as_deref()
            .or_else(|| since.and_then(|since| since.commit.as_deref()));
        return commit
            .map(|commit| format!("verified {}", short_commit(commit)))
            .unwrap_or_default();
    }
    let Some(since) = since else {
        return row
            .owed_since_commit
            .as_deref()
            .map(short_commit)
            .unwrap_or_default()
            .to_owned();
    };
    let what = since
        .delta_key
        .as_deref()
        .map(delta_label)
        .or_else(|| since.commit.as_deref().map(short_commit))
        .unwrap_or_default();
    let when = since.at.map(|at| age(at, now_ms)).unwrap_or_default();
    match (what.is_empty(), when.is_empty()) {
        (false, false) => format!("{what} \u{b7} {when}"),
        (false, true) => what.to_owned(),
        (true, false) => when,
        (true, true) => String::new(),
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// The rows of the reply, in its order. `details` and `staleReqIds` are
/// matched by doc id, so a reply that left them out still renders its rows.
pub(crate) fn ledger_rows(
    reply: &GetLivingDocsReply,
    snapshot: Option<&WorkOutlineSnapshot>,
    now_ms: i64,
) -> Vec<LedgerRow> {
    reply
        .rows
        .iter()
        .map(|row| {
            let detail = find_detail(reply, &row.doc_id);
            let status =
                detail.map_or_else(|| LivingDocLedgerStatus::of(row), |detail| detail.status);
            let stale = reply.stale_req_ids.get(&row.doc_id);
            let (name, artifact) = doc_name(&row.doc_id);
            let findings = detail.map_or(0, |detail| detail.findings.len());
            let status_note = match status {
                LivingDocLedgerStatus::Owed if !row.pending_deltas.is_empty() => {
                    format!(
                        " \u{b7} {}",
                        plural(row.pending_deltas.len(), "update", "updates")
                    )
                }
                LivingDocLedgerStatus::Drifted if findings > 0 => {
                    format!(" \u{b7} {}", plural(findings, "finding", "findings"))
                }
                _ => String::new(),
            };
            LedgerRow {
                doc_id: row.doc_id.clone(),
                name,
                artifact,
                class: class_label(row.class),
                owner_item_id: row.owner_scope_item_id.clone(),
                owner: owner_title(snapshot, &row.owner_scope_item_id),
                reqs: row
                    .linked_req_ids
                    .iter()
                    .map(|req| (req.clone(), !stale.is_some_and(|stale| stale.contains(req))))
                    .collect(),
                status,
                status_note,
                since: since_text(row, detail, now_ms),
                watch: row.watch_globs.len(),
                registered: row.registered,
            }
        })
        .collect()
}

fn owner_title(snapshot: Option<&WorkOutlineSnapshot>, item_id: &str) -> String {
    if item_id.is_empty() {
        return String::new();
    }
    snapshot
        .and_then(|snapshot| snapshot.item(item_id))
        .map(|item| item.title.clone())
        .unwrap_or_else(|| item_id.to_owned())
}

pub(crate) fn find_row<'a>(
    reply: &'a GetLivingDocsReply,
    doc_id: &str,
) -> Option<&'a LivingDocRow> {
    reply.rows.iter().find(|row| row.doc_id == doc_id)
}

pub(crate) fn find_detail<'a>(
    reply: &'a GetLivingDocsReply,
    doc_id: &str,
) -> Option<&'a LivingDocDetail> {
    reply.details.iter().find(|detail| detail.doc_id == doc_id)
}

/// The count on each filter chip, in [`LedgerFilter::ALL`] order.
pub(crate) fn filter_counts(rows: &[LedgerRow]) -> [usize; 4] {
    LedgerFilter::ALL.map(|filter| rows.iter().filter(|row| filter.matches(row.status)).count())
}

/// The row the detail pane shows: the chosen one while it is still listed
/// under the filter, else the first row that needs attention, else the first.
pub(crate) fn selected_row<'a>(
    rows: &'a [LedgerRow],
    filter: LedgerFilter,
    chosen: Option<&str>,
) -> Option<&'a LedgerRow> {
    let mut shown = rows.iter().filter(|row| filter.matches(row.status));
    if let Some(chosen) = chosen.and_then(|chosen| rows.iter().find(|row| row.doc_id == chosen))
        && filter.matches(chosen.status)
    {
        return Some(chosen);
    }
    let first = shown.clone().next();
    shown
        .find(|row| row.status != LivingDocLedgerStatus::Fresh)
        .or(first)
}

/// One owed update in the detail pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwedLine {
    /// "D-35", or the work item's title for an owed update a land added.
    pub label: String,
    pub summary: String,
    /// "Found at line 42 · clears itself once the wording is gone".
    pub note: String,
    /// Dismiss needs a key; an owed update a land added has none.
    pub key: Option<String>,
}

pub(crate) fn owed_lines(
    row: &LivingDocRow,
    snapshot: Option<&WorkOutlineSnapshot>,
) -> Vec<OwedLine> {
    row.pending_deltas
        .iter()
        .map(|delta| OwedLine {
            label: if delta.key.is_empty() {
                owner_title(snapshot, &delta.work_item_id)
            } else {
                delta_label(&delta.key).to_owned()
            },
            summary: delta.summary.clone(),
            note: owed_note(delta),
            key: (!delta.key.is_empty()).then(|| delta.key.clone()),
        })
        .collect()
}

fn owed_note(delta: &DocDeltaRef) -> String {
    match delta.line {
        Some(line) => format!("Found at line {line} \u{b7} clears itself once the wording is gone"),
        None => String::new(),
    }
}

/// "L118" and the line of a drift finding.
pub(crate) fn finding_text(finding: &LivingDocFinding) -> (String, String) {
    let what = match finding.kind.as_str() {
        "missingFile" => format!("Link {} names a file that is gone.", finding.symbol),
        "linePastEof" => format!("Link {} points past the end of its file.", finding.symbol),
        "unknownTool" => format!("{} is not a known tool.", finding.symbol),
        "unknownCliSubcommand" => format!("{} is not a known command.", finding.symbol),
        _ => format!("{} no longer matches the code.", finding.symbol),
    };
    (format!("L{}", finding.line), what)
}

pub(crate) fn exemption_text(exemption: &LivingDocExemption) -> String {
    format!(
        "{} \u{2014} {}",
        short_commit(&exemption.commit),
        exemption.reason
    )
}

fn event_label(event: &LivingDocEvent) -> String {
    let commit = event.commit.as_deref().map(short_commit);
    match event.kind {
        LivingDocEventKind::Added => match event.status {
            Some(status) => format!("Added as {}", status_label(status).to_lowercase()),
            None => "Added".into(),
        },
        LivingDocEventKind::Registered => "Registered".into(),
        LivingDocEventKind::Unregistered => "Unregistered".into(),
        LivingDocEventKind::StatusChanged => match event.status {
            Some(status) => format!("Now {}", status_label(status).to_lowercase()),
            None => "Status changed".into(),
        },
        LivingDocEventKind::Verified => match commit {
            Some(commit) => format!("Verified fresh at {commit}"),
            None => "Verified fresh".into(),
        },
        LivingDocEventKind::DeltaAdded => "Owed".into(),
        LivingDocEventKind::DeltaCleared => "Owed update cleared".into(),
        LivingDocEventKind::Exempted => match commit {
            Some(commit) => format!("Exempted {commit}"),
            None => "Exempted".into(),
        },
        LivingDocEventKind::WatchGlobsChanged => "Watch paths changed".into(),
        LivingDocEventKind::LinksChanged => "Linked requirements changed".into(),
        LivingDocEventKind::OwnerChanged => "Owner changed".into(),
        LivingDocEventKind::Other => String::new(),
    }
}

/// The time and text of one history line, newest first.
pub(crate) fn history_lines(detail: &LivingDocDetail) -> Vec<(String, String)> {
    detail
        .history
        .iter()
        .rev()
        .map(|event| {
            let label = event_label(event);
            let text = match (label.is_empty(), event.text.is_empty()) {
                (_, true) => label,
                (true, false) => event.text.clone(),
                (false, false) => format!("{label}: {}", event.text),
            };
            (event_time(event.at), text)
        })
        .collect()
}

/// Why an exemption cannot be sent yet, mirroring the engine's checks (a
/// 7 to 64 digit hex id and a reason).
pub(crate) fn exempt_error(commit: &str, reason: &str) -> Option<&'static str> {
    let commit = commit.trim();
    if commit.is_empty() {
        return Some("Enter a commit sha.");
    }
    if !(7..=64).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some("A commit sha is 7 to 64 hex digits.");
    }
    if reason.trim().is_empty() {
        return Some("Say why this commit needs no update.");
    }
    None
}

/// The first prompt of "Update in a chat": what to change and where.
pub(crate) fn update_prompt(
    row: &LedgerRow,
    owed: &[OwedLine],
    findings: &[LivingDocFinding],
) -> String {
    let mut prompt = format!(
        "Update the living doc {} so it matches the project again.",
        row.name
    );
    for line in owed {
        prompt.push_str(&format!("\n- {}: {}", line.label, line.summary));
    }
    for finding in findings {
        let (at, what) = finding_text(finding);
        prompt.push_str(&format!("\n- {at}: {what}"));
    }
    prompt
}

/// The workspace link "Go" and "Open file" open: `path:line` for a repo doc;
/// `None` for an artifact.
pub(crate) fn file_target(doc_id: &str, line: Option<u32>) -> Option<String> {
    let path = doc_id.strip_prefix(REPO_PREFIX)?;
    Some(match line {
        Some(line) => format!("{path}:{line}"),
        None => path.to_owned(),
    })
}

/// The artifact id of an `artifact:` doc.
pub(crate) fn artifact_id(doc_id: &str) -> Option<&str> {
    doc_id.strip_prefix(ARTIFACT_PREFIX)
}

pub(crate) fn dismiss_params(
    space_id: &str,
    project_id: &str,
    doc_id: &str,
    key: &str,
) -> DismissOwedUpdateParams {
    DismissOwedUpdateParams {
        space_id: space_id.into(),
        project_item_id: project_id.into(),
        doc_id: doc_id.into(),
        key: key.into(),
    }
}

pub(crate) fn exempt_params(
    space_id: &str,
    project_id: &str,
    doc_id: &str,
    commit: &str,
    reason: &str,
) -> ExemptLivingDocCommitParams {
    ExemptLivingDocCommitParams {
        space_id: space_id.into(),
        project_id: project_id.into(),
        doc_id: doc_id.into(),
        commit: commit.trim().into(),
        reason: reason.trim().into(),
    }
}

/// What a register call changes. Each variant leaves everything else alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RegisterChange {
    /// Register a new doc with an owner and optional watch paths and links.
    Register {
        doc_id: String,
        owner: String,
        watch_globs: Vec<String>,
        reqs: Vec<String>,
    },
    /// Add watch globs, each its own entry: one typed line may hold several.
    AddWatchGlobs {
        doc_id: String,
        globs: Vec<String>,
    },
    /// Replace the links with `reqs` (the current ones plus the new one).
    SetReqs {
        doc_id: String,
        reqs: Vec<String>,
    },
    Unregister {
        doc_id: String,
    },
}

/// Split a comma or whitespace separated list ("REQ-3, REQ-4").
pub(crate) fn split_list(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn register_params(
    space_id: &str,
    project_id: &str,
    change: RegisterChange,
    operation_id: String,
) -> RegisterLivingDocParams {
    let mut params = RegisterLivingDocParams {
        space_id: space_id.into(),
        project_id: project_id.into(),
        op: "register".into(),
        operation_id,
        ..RegisterLivingDocParams::default()
    };
    match change {
        RegisterChange::Register {
            doc_id,
            owner,
            watch_globs,
            reqs,
        } => {
            params.doc_id = doc_id;
            params.owner_scope_item_id = owner;
            params.watch_globs = watch_globs;
            params.linked_req_ids = (!reqs.is_empty()).then_some(reqs);
        }
        RegisterChange::AddWatchGlobs { doc_id, globs } => {
            params.doc_id = doc_id;
            params.watch_globs = globs;
        }
        RegisterChange::SetReqs { doc_id, reqs } => {
            params.doc_id = doc_id;
            params.linked_req_ids = Some(reqs);
        }
        RegisterChange::Unregister { doc_id } => {
            params.op = "unregister".into();
            params.doc_id = doc_id;
        }
    }
    params
}

/// The line under Check drift now after a check.
pub(crate) fn drift_check_text(commit: &str, changed: usize) -> String {
    match changed {
        0 => format!("Checked {}: no changes.", short_commit(commit)),
        n => format!(
            "Checked {}: {}.",
            short_commit(commit),
            plural(n, "doc changed", "docs changed")
        ),
    }
}

/// A ledger with one row of each status, for the preview and the tests.
/// `owner` is the project, `lead` an item inside it; `now_ms` dates the
/// history so its ages read the same on every run.
#[cfg(any(test, feature = "snapshot"))]
pub(crate) fn sample_reply(owner: &str, lead: &str, now_ms: i64) -> GetLivingDocsReply {
    use mast_proto::{DocDriftStatus, LivingDocSince};
    let hour = 3_600_000;
    let row = |doc: &str, class, owner: &str, reqs: &[&str], globs: usize, status| LivingDocRow {
        doc_id: doc.into(),
        class,
        owner_scope_item_id: owner.into(),
        watch_globs: (0..globs)
            .map(|i| format!("crates/ui/src/part{i}/**"))
            .collect(),
        linked_req_ids: reqs.iter().map(|req| (*req).to_owned()).collect(),
        current_hash: "7c1d9e0b".into(),
        verified_at_commit: Some("9f1e2c0aa41b7d2e6f3c8a5b0d9e1f2a3b4c5d6e".into()),
        drift_status: status,
        registered: true,
        ..LivingDocRow::default()
    };
    let event = |at: i64, kind, status, commit: Option<&str>, text: &str| LivingDocEvent {
        at,
        kind,
        status,
        commit: commit.map(str::to_owned),
        text: text.into(),
    };
    let mut keyboard = row(
        "repo:docs/guide/keyboard.md",
        LivingDocClass::Arch,
        lead,
        &["REQ-3", "REQ-7"],
        3,
        DocDriftStatus::DriftDetected,
    );
    keyboard.verified_at_commit = None;
    let mut plan = row(
        "repo:docs/plans/v031.md",
        LivingDocClass::Arch,
        owner,
        &[],
        0,
        DocDriftStatus::OwedUpdate,
    );
    plan.pending_deltas = vec![DocDeltaRef {
        work_item_id: owner.into(),
        summary: "D-31 is replaced by D-35: replace \"at most two heavy jobs on the desktop\" with \"no builds on the laptop\".".into(),
        key: "directive:D-35".into(),
        line: Some(42),
    }];
    let mut artifact = row(
        "artifact:a7c31e",
        LivingDocClass::Spec,
        owner,
        &["REQ-1", "REQ-2", "REQ-3"],
        6,
        DocDriftStatus::OwedUpdate,
    );
    artifact.owed_since_commit = Some("3fe12a0c".into());
    let mcp = row(
        "repo:docs/mcp.md",
        LivingDocClass::Arch,
        owner,
        &[],
        2,
        DocDriftStatus::PendingReview,
    );
    let fresh = row(
        "repo:docs/guide/work-outline.md",
        LivingDocClass::Arch,
        lead,
        &["REQ-5"],
        4,
        DocDriftStatus::Fresh,
    );
    let changelog = row(
        "repo:CHANGELOG.md",
        LivingDocClass::Changelog,
        owner,
        &[],
        0,
        DocDriftStatus::Fresh,
    );
    let since = |commit: Option<&str>, key: Option<&str>, ago: i64| LivingDocSince {
        commit: commit.map(str::to_owned),
        delta_key: key.map(str::to_owned),
        at: Some(now_ms - ago),
    };
    let detail = |row: &LivingDocRow, reason: &str, since| LivingDocDetail {
        doc_id: row.doc_id.clone(),
        status: LivingDocLedgerStatus::of(row),
        reason: reason.into(),
        since,
        ..LivingDocDetail::default()
    };
    let mut keyboard_detail = detail(
        &keyboard,
        "2 references no longer match the code",
        Some(since(Some("a683ce9f"), None, hour)),
    );
    keyboard_detail.findings = vec![
        LivingDocFinding {
            kind: "missingFile".into(),
            symbol: "../internal/dense-rows.md".into(),
            line: 118,
        },
        LivingDocFinding {
            kind: "unknownTool".into(),
            symbol: "dense_rows".into(),
            line: 131,
        },
    ];
    keyboard_detail.exemptions = vec![LivingDocExemption {
        commit: "1b2c3d4e5f".into(),
        reason: "Comment-only change".into(),
    }];
    let mut plan_detail = detail(
        &plan,
        "A retired directive is still quoted",
        Some(since(None, Some("directive:D-35"), 2 * hour)),
    );
    plan_detail.history = vec![
        event(
            now_ms - 120 * hour,
            LivingDocEventKind::Registered,
            None,
            None,
            "",
        ),
        event(
            now_ms - 50 * hour,
            LivingDocEventKind::Verified,
            None,
            Some("9f1e2c0aa41b"),
            "",
        ),
        event(
            now_ms - 2 * hour,
            LivingDocEventKind::DeltaAdded,
            None,
            None,
            "D-31 replaced by D-35",
        ),
    ];
    let artifact_detail = detail(
        &artifact,
        "A landed commit touched its watch paths",
        Some(since(Some("3fe12a0c"), None, hour * 2 / 3)),
    );
    let mcp_detail = detail(&mcp, "", None);
    let fresh_detail = detail(
        &fresh,
        "",
        Some(since(Some("9f1e2c0aa41b"), None, 50 * hour)),
    );
    let changelog_detail = detail(&changelog, "", None);
    GetLivingDocsReply {
        rows: vec![keyboard, plan, artifact, mcp, fresh, changelog],
        details: vec![
            keyboard_detail,
            plan_detail,
            artifact_detail,
            mcp_detail,
            fresh_detail,
            changelog_detail,
        ],
        stale_req_ids: [(
            "repo:docs/guide/keyboard.md".to_owned(),
            vec!["REQ-7".to_owned()],
        )]
        .into(),
        drift_checked_commit: Some("a683ce9f".into()),
    }
}

#[cfg(test)]
#[path = "living_docs_ledger_tests.rs"]
mod tests;
