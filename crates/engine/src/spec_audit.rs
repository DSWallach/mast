//! The spec auditor's context packet and verdict (plan v3 §7 `S6_SpecAudit`, §9.3).
//!
//! T6: [`SpecAuditPacket`] is what the auditor is given beyond the spec: the
//! spec's hash, the traceability matrix, the living-document manifest and the
//! test logs. [`plan_shards`] keeps each auditor within 40% of its window and
//! splits by requirement group when the whole packet does not fit.
//!
//! T7: [`resolve_audit`] turns the shards' reports, the merge-gate `pr-review`
//! verdict and the document ledger into one verdict. Anything short of all
//! clear is a gap, and the orchestrator loops gaps back to S3.

use mast_proto::LivingDocRow;
use mast_proto::artifacts::content_hash;

use std::sync::Arc;

use async_trait::async_trait;

use crate::living_docs::LivingDocStore;
use crate::review_dispatch::{
    AuditVerdict, ReviewDispatcher, ReviewerCandidate, SpecAuditError, SpecAuditRequest, parse_audit_verdict,
};
use crate::spec_orchestrator::AuditResult;
use crate::spec_orchestrator::blocking_doc_rows;

/// Share of the window one auditor's packet may use.
pub const AUDIT_WINDOW_PERCENT: u64 = 40;
/// Share of one shard's budget the test logs may take.
const LOG_BUDGET_PERCENT: u64 = 10;

/// Rough token count: four bytes to a token.
pub fn estimate_tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

/// One row of the `SpecTraceabilityMatrix` as the auditor sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MatrixRow {
    pub req_id: String,
    /// The subsystem; requirements of one subsystem shard together.
    pub subsystem: String,
    /// The acceptance command or check that covers the requirement.
    pub acceptance: String,
    /// Estimated tokens of this requirement's share of the integrated diff.
    pub diff_tokens: u64,
}

/// Everything the auditor reads besides the spec and `pr-review` text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpecAuditPacket {
    /// Expected `specSha256` of the spec text; a mismatch refuses the audit.
    pub spec_sha256: Option<String>,
    pub matrix: Vec<MatrixRow>,
    /// One line per living document: `doc id: status`.
    pub manifest: Vec<String>,
    pub test_logs: String,
    /// The auditor model's real context window in tokens. The engine has no
    /// per-model window table at dispatch, so the caller supplies it; 0 fails closed.
    pub window_tokens: u64,
}

/// One auditor's slice of the work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditShard {
    pub index: usize,
    pub total: usize,
    pub req_ids: Vec<String>,
    pub matrix: Vec<MatrixRow>,
    /// The test logs cut to this shard's share, keeping the tail.
    pub test_logs: String,
}

impl AuditShard {
    /// The key that tells audits of one commit apart: the commit, the shard
    /// position and a hash of the shard's requirements.
    pub fn sha_key(&self, sha: &str) -> String {
        // The requirements are part of the key even for a single auditor: a
        // changed requirement set at the same commit, or a re-pack, never
        // replays an auditor that audited other requirements.
        let mut reqs = self.req_ids.clone();
        reqs.sort();
        let hash = content_hash(reqs.join("\n").as_bytes());
        if self.total <= 1 {
            return format!("{sha}#r-{}", &hash[..12]);
        }
        format!("{sha}#s{}of{}-{}", self.index, self.total, &hash[..12])
    }
}

/// Why a packet cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketError {
    HashMismatch { expected: String, actual: String },
    /// The spec and fixed text alone exceed the budget; nothing can shard that.
    SpecTooLarge { tokens: u64, budget: u64 },
    /// One requirement alone (with the fixed text) exceeds the budget; it cannot be split further.
    RequirementTooLarge { req_id: String, tokens: u64, budget: u64 },
    /// No window was given, so the 40% budget cannot be computed.
    WindowUnknown,
}

impl std::fmt::Display for PacketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HashMismatch { expected, actual } => {
                write!(f, "the spec is not the pinned one (specSha256 {actual}, expected {expected})")
            }
            Self::SpecTooLarge { tokens, budget } => {
                write!(f, "the spec and fixed audit text take {tokens} tokens, over the {budget}-token budget")
            }
            Self::RequirementTooLarge { req_id, tokens, budget } => {
                write!(f, "{req_id} alone needs {tokens} tokens, over the {budget}-token budget; split the requirement")
            }
            Self::WindowUnknown => f.write_str("the auditor model's context window is not known; set window_tokens"),
        }
    }
}

/// Keep the last `max_tokens` worth of `text`, on a line boundary when it can.
fn tail(text: &str, max_tokens: u64) -> String {
    let max = (max_tokens * 4) as usize;
    if text.len() <= max {
        return text.to_owned();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let cut = &text[start..];
    let cut = cut.split_once('\n').map(|(_, rest)| rest).filter(|rest| !rest.is_empty()).unwrap_or(cut);
    format!("[test logs cut to the last {max_tokens} tokens]\n{cut}")
}

/// Split the audit into shards that each fit 40% of the window. `fixed_text` is
/// everything every shard carries whole: the spec, the `pr-review` evidence and
/// the manifest.
pub fn plan_shards(
    spec: &str,
    req_ids: &[String],
    packet: &SpecAuditPacket,
    fixed_text: &str,
) -> Result<Vec<AuditShard>, PacketError> {
    if let Some(expected) = &packet.spec_sha256 {
        let actual = content_hash(spec.as_bytes());
        if !expected.eq_ignore_ascii_case(&actual) {
            return Err(PacketError::HashMismatch { expected: expected.clone(), actual });
        }
    }
    let window = packet.window_tokens;
    if window == 0 {
        return Err(PacketError::WindowUnknown);
    }
    let budget = window * AUDIT_WINDOW_PERCENT / 100;
    let fixed = estimate_tokens(spec) + estimate_tokens(fixed_text);
    if fixed >= budget {
        return Err(PacketError::SpecTooLarge { tokens: fixed, budget });
    }
    let logs_cap = budget * LOG_BUDGET_PERCENT / 100;
    // Every requirement, sorted by subsystem then id and packed greedily, so a
    // shard can split a subsystem or hold two; one with no row still gets audited.
    let mut rows: Vec<MatrixRow> = req_ids
        .iter()
        .map(|id| {
            packet
                .matrix
                .iter()
                .find(|row| &row.req_id == id)
                .cloned()
                .unwrap_or_else(|| MatrixRow { req_id: id.clone(), ..Default::default() })
        })
        .collect();
    rows.sort_by(|a, b| (&a.subsystem, &a.req_id).cmp(&(&b.subsystem, &b.req_id)));
    let row_cost = |row: &MatrixRow| {
        row.diff_tokens + estimate_tokens(&row.req_id) + estimate_tokens(&row.acceptance) + estimate_tokens(&row.subsystem)
    };
    let mut groups: Vec<Vec<MatrixRow>> = vec![Vec::new()];
    let mut used = fixed + logs_cap.min(estimate_tokens(&packet.test_logs));
    for row in rows {
        let cost = row_cost(&row);
        let alone = fixed + logs_cap.min(estimate_tokens(&packet.test_logs)) + cost;
        if alone > budget {
            return Err(PacketError::RequirementTooLarge { req_id: row.req_id, tokens: alone, budget });
        }
        let current = groups.last_mut().expect("a group");
        if !current.is_empty() && used + cost > budget {
            groups.push(vec![row]);
            used = fixed + logs_cap.min(estimate_tokens(&packet.test_logs)) + cost;
        } else {
            current.push(row);
            used += cost;
        }
    }
    let total = groups.len();
    Ok(groups
        .into_iter()
        .enumerate()
        .map(|(index, matrix)| AuditShard {
            index,
            total,
            req_ids: matrix.iter().map(|r| r.req_id.clone()).collect(),
            matrix,
            test_logs: tail(&packet.test_logs, logs_cap),
        })
        .collect())
}

/// Whether the merge-gate `pr-review` evidence is CLEAR. Only lines prefixed
/// `pr-review:` or `VERDICT:` count; the last one wins and must say exactly
/// `CLEAR`. No such line, or any other word, is not clear.
pub fn pr_review_is_clear(evidence: &str) -> bool {
    evidence
        .lines()
        .map(str::trim)
        .rev()
        .find_map(|line| line.strip_prefix("pr-review:").or_else(|| line.strip_prefix("VERDICT:")))
        .is_some_and(|verdict| verdict.trim() == "CLEAR")
}

/// One verdict from every shard's report (`None` when it never reported), the
/// `pr-review` evidence and the document ledger. Clear only when every shard
/// is clear, `pr-review` is CLEAR and no document is owed or drifted.
pub fn resolve_audit(
    reports: &[Option<String>],
    pr_review_evidence: &str,
    doc_rows: &[LivingDocRow],
) -> AuditVerdict {
    let mut gaps = Vec::new();
    if reports.is_empty() {
        gaps.push("audit: no auditor reported".to_owned());
    }
    for (index, report) in reports.iter().enumerate() {
        let tag = if reports.len() > 1 { format!("shard {}/{}: ", index + 1, reports.len()) } else { String::new() };
        match report {
            None => gaps.push(format!("audit: {tag}the auditor never reported")),
            Some(report) => {
                let verdict = parse_audit_verdict(report);
                if !verdict.clear {
                    gaps.extend(verdict.gaps.into_iter().map(|gap| format!("{tag}{gap}")));
                }
            }
        }
    }
    if !pr_review_is_clear(pr_review_evidence) {
        gaps.push("pr-review: the merge-gate review is not CLEAR at the audited commit".to_owned());
    }
    for row in blocking_doc_rows(doc_rows) {
        gaps.push(format!("doc drift: {} is owed or drifted", row.doc_id));
    }
    AuditVerdict { clear: gaps.is_empty(), gaps }
}

/// S6 as the spec-loop driver sees it. `SpecWorld::audit` builds the request
/// (project, Manager chat, integrated sha, verbatim spec, diff range, matrix,
/// pr-review evidence, candidates) and forwards it here.
///
/// Each call is safe to repeat: dispatch is idempotent per commit and shard.
/// - `Ok(Verdict)`: every auditor reported; clear only per [`resolve_audit`].
///   A non-clear verdict's gaps are what the orchestrator loops back to S3.
/// - `Ok(Pending)`: auditors are running; call again later.
/// - `Ok(NoIndependentAuditor)`: no other-family model is signed in.
/// - `Err`: owed documents, a spec that is not the pinned one, an oversized
///   spec or a failed launch; the stage stops with the text.
#[async_trait]
pub trait SpecAuditPort: Send + Sync {
    async fn audit(&self, request: SpecAuditRequest) -> Result<AuditResult, String>;
    /// The models signed in on this device that could audit; none by default.
    async fn candidates(&self) -> Vec<ReviewerCandidate> {
        Vec::new()
    }
}

/// Where an auditor chat's `report_to_parent` text is read from.
#[async_trait]
pub trait AuditReportSource: Send + Sync {
    /// The auditor's report, or `None` while it has not reported.
    async fn report(&self, auditor_chat_id: &str) -> Result<Option<String>, String>;
}

/// The production port: dispatches through [`ReviewDispatcher`] and resolves
/// the verdict from the reports and the project's document ledger.
pub struct ReviewerSpecAuditPort {
    pub dispatcher: Arc<ReviewDispatcher>,
    pub reports: Arc<dyn AuditReportSource>,
    pub living_docs: Option<Arc<LivingDocStore>>,
}

#[async_trait]
impl SpecAuditPort for ReviewerSpecAuditPort {
    async fn audit(&self, request: SpecAuditRequest) -> Result<AuditResult, String> {
        let started = match self.dispatcher.dispatch_spec_audit_shards(&request).await {
            Ok(started) => started,
            Err(SpecAuditError::NoIndependentAuditor(reason)) => return Ok(AuditResult::NoIndependentAuditor(reason)),
            Err(other) => return Err(other.to_string()),
        };
        let mut reports = Vec::with_capacity(started.len());
        for dispatch in &started {
            reports.push(self.reports.report(&dispatch.chat_id).await?);
        }
        if reports.iter().any(Option::is_none) {
            let waiting = reports.iter().filter(|r| r.is_none()).count();
            return Ok(AuditResult::Pending(format!("{waiting} of {} auditor(s) have not reported", reports.len())));
        }
        let rows = self.living_docs.as_ref().map(|s| s.ledger(&request.project_item_id).rows).unwrap_or_default();
        Ok(AuditResult::Verdict(resolve_audit(&reports, &request.pr_review_evidence, &rows)))
    }

    async fn candidates(&self) -> Vec<ReviewerCandidate> {
        self.dispatcher.reviewer_candidates().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::DocDriftStatus;

    fn row(req: &str, sub: &str, diff: u64) -> MatrixRow {
        MatrixRow { req_id: req.into(), subsystem: sub.into(), acceptance: "cargo test".into(), diff_tokens: diff }
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_small_packet_is_one_shard_and_a_wrong_hash_is_refused() {
        let packet = SpecAuditPacket { window_tokens: 200_000, matrix: vec![row("REQ-1", "a", 100)], ..Default::default() };
        let shards = plan_shards("spec", &ids(&["REQ-1"]), &packet, "").unwrap();
        assert_eq!((shards.len(), shards[0].req_ids.clone()), (1, ids(&["REQ-1"])));
        assert!(shards[0].sha_key("abc").starts_with("abc#r-"), "{}", shards[0].sha_key("abc"));
        // A changed requirement set at the same commit is a new single audit.
        let mut changed = shards[0].clone();
        changed.req_ids = ids(&["REQ-1", "REQ-2"]);
        assert_ne!(changed.sha_key("abc"), shards[0].sha_key("abc"));
        let pinned = SpecAuditPacket { spec_sha256: Some(content_hash(b"spec")), ..packet.clone() };
        assert!(plan_shards("spec", &ids(&["REQ-1"]), &pinned, "").is_ok());
        let wrong = SpecAuditPacket { spec_sha256: Some("00".into()), ..packet };
        assert!(matches!(plan_shards("spec", &ids(&["REQ-1"]), &wrong, ""), Err(PacketError::HashMismatch { .. })));
    }

    #[test]
    fn an_oversized_diff_shards_by_subsystem_within_forty_percent() {
        // Window 1000 -> budget 400.
        let packet = SpecAuditPacket {
            window_tokens: 1000,
            matrix: vec![row("REQ-1", "a", 150), row("REQ-2", "a", 150), row("REQ-3", "b", 150), row("REQ-4", "b", 150)],
            ..Default::default()
        };
        let reqs = ids(&["REQ-1", "REQ-2", "REQ-3", "REQ-4"]);
        let shards = plan_shards("spec", &reqs, &packet, "").unwrap();
        assert_eq!(shards.len(), 2);
        assert_eq!(shards[0].req_ids, ids(&["REQ-1", "REQ-2"]));
        assert!(shards[1].sha_key("abc").starts_with("abc#s1of2-"));
        // Same total, different packing: the keys differ, so no old auditor replays.
        let repacked = AuditShard { req_ids: ids(&["REQ-2", "REQ-3"]), ..shards[1].clone() };
        assert_ne!(repacked.sha_key("abc"), shards[1].sha_key("abc"));
        let reordered = AuditShard { req_ids: ids(&["REQ-4", "REQ-3"]), ..shards[1].clone() };
        assert_eq!(reordered.sha_key("abc"), shards[1].sha_key("abc"), "order within a shard does not matter");
        // Every requirement is audited exactly once.
        let all: Vec<_> = shards.iter().flat_map(|s| s.req_ids.clone()).collect();
        assert_eq!(all, reqs);
        // A spec that alone fills the budget cannot be sharded.
        let huge = "x".repeat(2000);
        assert!(matches!(plan_shards(&huge, &reqs, &packet, ""), Err(PacketError::SpecTooLarge { .. })));
        // One requirement over the budget by itself is refused, and no window fails closed.
        let lone = SpecAuditPacket { window_tokens: 1000, matrix: vec![row("REQ-1", "a", 900)], ..Default::default() };
        assert!(matches!(plan_shards("spec", &ids(&["REQ-1"]), &lone, ""), Err(PacketError::RequirementTooLarge { .. })));
        let none = SpecAuditPacket { matrix: vec![row("REQ-1", "a", 1)], ..Default::default() };
        assert_eq!(plan_shards("spec", &ids(&["REQ-1"]), &none, ""), Err(PacketError::WindowUnknown));
    }

    #[test]
    fn test_logs_keep_their_tail() {
        let logs: String = (0..400).map(|i| format!("line {i}\n")).collect();
        let packet = SpecAuditPacket { window_tokens: 1000, test_logs: logs, ..Default::default() };
        let shards = plan_shards("spec", &ids(&["REQ-1"]), &packet, "").unwrap();
        assert!(shards[0].test_logs.contains("line 399") && !shards[0].test_logs.contains("line 0\n"));
    }

    #[test]
    fn pr_review_must_end_clear() {
        assert!(pr_review_is_clear("notes\npr-review: CLEAR"));
        assert!(!pr_review_is_clear("CLEAR"), "a bare CLEAR is ignored");
        assert!(!pr_review_is_clear("pr-review: FAILED\nCLEAR"), "a bare CLEAR never overrides a prefixed verdict");
        assert!(pr_review_is_clear("pr-review: CLEAR\nCLEAR"), "a bare CLEAR is ignored, not counted against");
        assert!(!pr_review_is_clear("pr-review: CLEAR\nnotes\npr-review: FAILED"));
        assert!(!pr_review_is_clear("pr-review: MOSTLY CLEAR"));
        assert!(!pr_review_is_clear("pr-review: CLEAR\nVERDICT: CHANGES REQUESTED"));
        assert!(!pr_review_is_clear("looks fine"));
        assert!(!pr_review_is_clear(""));
    }

    #[test]
    fn the_audit_is_clear_only_when_every_part_is() {
        let clear = Some("VERDICT: CLEAR".to_owned());
        let owed = LivingDocRow { doc_id: "repo:a.md".into(), drift_status: DocDriftStatus::OwedUpdate, ..Default::default() };
        assert!(resolve_audit(&[clear.clone(), clear.clone()], "pr-review: CLEAR", &[]).clear);
        let missing = resolve_audit(&[clear.clone(), None], "pr-review: CLEAR", &[]);
        assert!(!missing.clear && missing.gaps[0].contains("shard 2/2"), "{missing:?}");
        let gap = resolve_audit(&[Some("GAP REQ-2: no export\nVERDICT: GAPS".into())], "pr-review: CLEAR", &[]);
        assert_eq!(gap.gaps, ["REQ-2: no export"]);
        let review = resolve_audit(std::slice::from_ref(&clear), "pr-review: CHANGES REQUESTED", &[]);
        assert!(review.gaps[0].starts_with("pr-review:"));
        let drift = resolve_audit(&[clear], "pr-review: CLEAR", &[owed]);
        assert!(drift.gaps[0].starts_with("doc drift: repo:a.md"));
        assert!(!resolve_audit(&[], "pr-review: CLEAR", &[]).clear);
    }

    /// D-2: an audit starts only from an explicit Manager call. The one
    /// production caller of the dispatcher is [`ReviewerSpecAuditPort`], which
    /// only `SpecWorld::audit` reaches, and that only from a loop the Manager
    /// started. So no other engine source may call the dispatcher, and the
    /// port calls it exactly once.
    #[test]
    fn nothing_in_the_engine_starts_an_audit_by_itself() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut callers = Vec::new();
        let mut stack = vec![dir];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && !matches!(path.file_name().and_then(|n| n.to_str()), Some("review_dispatch.rs" | "spec_audit.rs"))
                    && std::fs::read_to_string(&path).unwrap().contains(".dispatch_spec_audit")
                {
                    callers.push(path.file_name().unwrap().to_string_lossy().into_owned());
                }
            }
        }
        assert!(callers.is_empty(), "automatic audit start in {callers:?}");
        // This file: only the port's `audit` calls it, once, outside the tests.
        let own = include_str!("spec_audit.rs");
        let production = &own[..own.find("#[cfg(test)]").unwrap()];
        assert_eq!(production.matches(".dispatch_spec_audit").count(), 1);
        let port = &production[production.find("impl SpecAuditPort for ReviewerSpecAuditPort").unwrap()..];
        assert!(port.contains(".dispatch_spec_audit_shards("), "the call is the port's");
    }
}
