//! Per-row history for the living-docs ledger. Every write through
//! [`super::store::LivingDocStore::update`] is diffed here, so each caller
//! (land hook, drift check, directive retirement, register, exempt, dismiss)
//! leaves a line without having to remember to.

use std::collections::BTreeSet;

use mast_proto::project_document_inventory::{
    DocDeltaRef, LivingDocEvent, LivingDocEventKind, LivingDocLedgerStatus, LivingDocRow,
};

use super::store::ProjectLedger;

/// Most history lines kept per row; older lines are dropped first.
pub const MAX_HISTORY_PER_DOC: usize = 50;

/// Unix milliseconds now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

/// The commit a write was about: a new drift check, else a new land.
fn event_commit(before: &ProjectLedger, after: &ProjectLedger) -> Option<String> {
    if after.drift_checked_commit != before.drift_checked_commit {
        return after.drift_checked_commit.clone();
    }
    (after.landed_commits.last() != before.landed_commits.last())
        .then(|| after.landed_commits.last().cloned())
        .flatten()
}

fn delta_id(delta: &DocDeltaRef) -> &str {
    if delta.key.is_empty() { &delta.summary } else { &delta.key }
}

/// One line on why the row is owed or drifted; empty when it is neither.
pub fn reason(ledger: &ProjectLedger, row: &LivingDocRow) -> String {
    match LivingDocLedgerStatus::of(row) {
        LivingDocLedgerStatus::Drifted => {
            let found = ledger.findings.get(&row.doc_id).map_or(0, Vec::len);
            match (found, row.current_hash.is_empty()) {
                (0, true) => "the document is gone".to_owned(),
                (0, false) => "drift detected".to_owned(),
                (1, _) => "1 finding".to_owned(),
                (n, _) => format!("{n} findings"),
            }
        }
        LivingDocLedgerStatus::Owed => match (row.pending_deltas.len(), &row.owed_since_commit) {
            (0, Some(commit)) => format!("{} landed", short(commit)),
            (0, None) => "owed".to_owned(),
            (1, _) => "1 update".to_owned(),
            (n, _) => format!("{n} updates"),
        },
        _ => String::new(),
    }
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn status_text(status: LivingDocLedgerStatus) -> &'static str {
    match status {
        LivingDocLedgerStatus::Fresh => "Fresh",
        LivingDocLedgerStatus::Owed => "Owed",
        LivingDocLedgerStatus::Drifted => "Drifted",
        LivingDocLedgerStatus::PendingReview => "Pending review",
        LivingDocLedgerStatus::Unknown => "Unknown",
    }
}

/// Append to `after.history` what changed between the two ledgers, at `at`.
/// Rows that are gone take their history with them.
pub fn record(before: &ProjectLedger, after: &mut ProjectLedger, at: i64) {
    let commit = event_commit(before, after);
    let mut lines: Vec<(String, LivingDocEvent)> = Vec::new();
    let mut push = |doc: &str, kind, status, commit: Option<String>, text: String| {
        lines.push((doc.to_owned(), LivingDocEvent { at, kind, status, commit, text }));
    };
    for row in &after.rows {
        let doc = row.doc_id.as_str();
        let status = LivingDocLedgerStatus::of(row);
        let Some(old) = before.rows.iter().find(|r| r.doc_id == row.doc_id) else {
            let how = if row.registered { "Registered" } else { "Tracked" };
            push(doc, LivingDocEventKind::Added, Some(status), commit.clone(), format!("{how}; {}", status_text(status)));
            continue;
        };
        if row.registered != old.registered {
            let kind = if row.registered { LivingDocEventKind::Registered } else { LivingDocEventKind::Unregistered };
            push(doc, kind, None, None, String::new());
        }
        if row.owner_scope_item_id != old.owner_scope_item_id {
            push(doc, LivingDocEventKind::OwnerChanged, None, None, row.owner_scope_item_id.clone());
        }
        let old_ids: BTreeSet<&str> = old.pending_deltas.iter().map(delta_id).collect();
        let new_ids: BTreeSet<&str> = row.pending_deltas.iter().map(delta_id).collect();
        for delta in row.pending_deltas.iter().filter(|d| !old_ids.contains(delta_id(d))) {
            push(doc, LivingDocEventKind::DeltaAdded, None, None, delta.summary.clone());
        }
        for delta in old.pending_deltas.iter().filter(|d| !new_ids.contains(delta_id(d))) {
            push(doc, LivingDocEventKind::DeltaCleared, None, None, delta.summary.clone());
        }
        let old_status = LivingDocLedgerStatus::of(old);
        if status != old_status {
            let at_commit = match status {
                LivingDocLedgerStatus::Fresh => row.verified_at_commit.clone().or(commit.clone()),
                LivingDocLedgerStatus::Owed if row.pending_deltas.is_empty() => {
                    commit.clone().or(row.owed_since_commit.clone())
                }
                LivingDocLedgerStatus::Owed => None,
                _ => commit.clone(),
            };
            let why = reason(after, row);
            let text = if why.is_empty() { status_text(status).to_owned() } else { format!("{}: {why}", status_text(status)) };
            push(doc, LivingDocEventKind::StatusChanged, Some(status), at_commit, text);
        } else if row.verified_at_commit != old.verified_at_commit
            && let Some(verified) = &row.verified_at_commit
        {
            push(doc, LivingDocEventKind::Verified, None, Some(verified.clone()), String::new());
        }
        if row.watch_globs != old.watch_globs {
            push(doc, LivingDocEventKind::WatchGlobsChanged, None, None, row.watch_globs.join(", "));
        }
        if row.linked_req_ids != old.linked_req_ids {
            push(doc, LivingDocEventKind::LinksChanged, None, None, row.linked_req_ids.join(", "));
        }
    }
    for receipt in after.exempt_receipts.iter().filter(|r| !before.exempt_receipts.contains(r)) {
        push(&receipt.doc_id, LivingDocEventKind::Exempted, None, Some(receipt.commit.clone()), receipt.reason.clone());
    }
    let live: BTreeSet<String> = after.rows.iter().map(|r| r.doc_id.clone()).collect();
    after.history.retain(|doc, _| live.contains(doc));
    for (doc, line) in lines {
        if !live.contains(&doc) {
            continue;
        }
        let history = after.history.entry(doc).or_default();
        history.push(line);
        let over = history.len().saturating_sub(MAX_HISTORY_PER_DOC);
        history.drain(..over);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::project_document_inventory::DocDriftStatus;

    fn row(doc: &str) -> LivingDocRow {
        LivingDocRow { doc_id: doc.into(), ..Default::default() }
    }

    #[test]
    fn records_status_changes_with_the_commit_and_keeps_a_bounded_tail() {
        let mut before = ProjectLedger { rows: vec![row("repo:a.md")], ..Default::default() };
        let mut after = before.clone();
        after.rows[0].drift_status = DocDriftStatus::OwedUpdate;
        after.rows[0].owed_since_commit = Some("c1".into());
        after.landed_commits.push("c1".into());
        record(&before, &mut after, 10);
        let line = &after.history["repo:a.md"][0];
        assert_eq!(line.kind, LivingDocEventKind::StatusChanged);
        assert_eq!(line.status, Some(LivingDocLedgerStatus::Owed));
        assert_eq!(line.commit.as_deref(), Some("c1"));
        assert_eq!(line.text, "Owed: c1 landed");
        before = after.clone();
        for n in 0..(MAX_HISTORY_PER_DOC + 5) {
            let mut next = before.clone();
            next.rows[0].linked_req_ids = vec![format!("REQ-{n}")];
            record(&before, &mut next, 20 + n as i64);
            before = next;
        }
        let history = &before.history["repo:a.md"];
        assert_eq!(history.len(), MAX_HISTORY_PER_DOC);
        assert_eq!(history.last().unwrap().text, format!("REQ-{}", MAX_HISTORY_PER_DOC + 4));
    }

    #[test]
    fn an_owed_update_makes_a_fresh_row_owed_and_a_removed_row_drops_its_history() {
        let before = ProjectLedger { rows: vec![row("repo:a.md")], ..Default::default() };
        let mut after = before.clone();
        after.rows[0].pending_deltas.push(DocDeltaRef { key: "directive:d".into(), summary: "D-1 is replaced".into(), ..Default::default() });
        record(&before, &mut after, 1);
        let kinds: Vec<_> = after.history["repo:a.md"].iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [LivingDocEventKind::DeltaAdded, LivingDocEventKind::StatusChanged]);
        let mut gone = after.clone();
        gone.rows.clear();
        record(&after, &mut gone, 2);
        assert!(gone.history.is_empty());
    }
}
