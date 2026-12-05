//! Project Tracker swarm view in Work Item Details (W5-T4).
//!
//! One collapsed "Swarm" section on a project item: active Leads, Living
//! Docs freshness, quota, and the REQ verification matrix.
//! Everything is built by pure functions from data the panel already holds
//! or reads on expand, so a project nobody opens costs nothing, and the
//! Overview list (`overview/list_rendering.rs`) is not involved at all
//! (Conflict C5): no work is added there when `orchestration_state` is none.
//!
//! Sources: Leads come from the snapshot's standing roles, Living Docs from
//! `GetLivingDocs` (asked of the project's owner device), quota from
//! `GetQuotaHeadroom`, and the matrix from the pinned plan's `requirements`.
//! Lead digests and token burn have no source yet; the section says so.
use gpui::{AnyElement, Context};
use mast_engine::quota_probes::QuotaHeadroom;
use mast_proto::{
    DocDriftStatus, LeadDigest, LeadDigestStatus, LivingDocRow, StandingRoleKind,
    StandingRoleState, WorkOutlineSnapshot,
};

use super::model::OutlineChat;
use super::WorkItemDetails;
use crate::status_style::Status;
use crate::theme::Theme;
use mast_proto::ChatIndicator;

#[path = "details_swarm_view.rs"]
mod view;

/// One active Lead: the item it leads, its chat, its state and its last digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeadRow {
    pub item_title: String,
    pub chat_id: Option<String>,
    /// The Lead chat's title; empty when the chat is not in the chat list.
    pub chat_title: String,
    pub state: &'static str,
    pub status: Status,
    pub summary: String,
    pub blockers: usize,
    /// Chats under the Lead's item, other than the Lead's own, that are working.
    pub workers_working: usize,
    /// Chats under the Lead's item that are waiting for an answer.
    pub workers_waiting: usize,
    /// Last activity of the Lead's chat, unix millis; 0 when unknown.
    pub activity: i64,
}

/// Leads scoped to `project_id` or any item below it. A role with no chat is
/// a placeholder, not active. `chats` supplies titles, live status and
/// activity; a chat missing from it counts as idle.
pub(crate) fn lead_rows(
    snapshot: &WorkOutlineSnapshot,
    project_id: &str,
    digests: &[LeadDigest],
    chats: &[OutlineChat],
) -> Vec<LeadRow> {
    snapshot
        .standing_roles
        .iter()
        .filter(|role| role.role == StandingRoleKind::Lead)
        .filter(|role| role.current_chat_id.is_some())
        .filter(|role| is_within(snapshot, &role.scope_item_id, project_id))
        .map(|role| {
            let digest = digests
                .iter()
                .find(|d| d.lead_item_id == role.scope_item_id);
            let lead_chat = role
                .current_chat_id
                .as_deref()
                .and_then(|id| chats.iter().find(|chat| chat.id == id));
            let (workers_working, workers_waiting) = subtree_chats(snapshot, &role.scope_item_id)
                .into_iter()
                .filter(|id| Some(id.as_str()) != role.current_chat_id.as_deref())
                .filter_map(|id| chats.iter().find(|chat| chat.id == id && !chat.archived))
                .fold((0, 0), |(working, waiting), chat| match chat.status {
                    ChatIndicator::Working => (working + 1, waiting),
                    ChatIndicator::AwaitingInput => (working, waiting + 1),
                    _ => (working, waiting),
                });
            let state = role_state_label(role.state, digest);
            let status = lead_status(role.state, digest, lead_chat);
            LeadRow {
                item_title: snapshot
                    .item(&role.scope_item_id)
                    .map(|item| item.title.clone())
                    .unwrap_or_else(|| role.scope_item_id.clone()),
                chat_id: role.current_chat_id.clone(),
                chat_title: lead_chat.map(|chat| chat.title.clone()).unwrap_or_default(),
                state,
                status,
                summary: digest.map(|d| d.summary.clone()).unwrap_or_default(),
                blockers: digest.map_or(0, |d| d.blockers.len()),
                workers_working,
                workers_waiting,
                activity: lead_chat.map_or(0, |chat| chat.activity),
            }
        })
        .collect()
}

/// Chat ids on `item_id` and every item below it. Bounded like `is_within`.
fn subtree_chats(snapshot: &WorkOutlineSnapshot, item_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(item_id.to_owned(), 0)];
    while let Some((id, depth)) = stack.pop() {
        let Some(item) = snapshot.item(&id) else {
            continue;
        };
        out.extend(item.chat_ids.iter().cloned());
        if depth < 64 {
            stack.extend(
                item.child_ids
                    .iter()
                    .map(|child| (child.clone(), depth + 1)),
            );
        }
    }
    out
}

/// The Lead row's status dot, from the same (state, digest status) pair the
/// state word comes from. A Lead handing off follows its chat.
fn lead_status(
    state: StandingRoleState,
    digest: Option<&LeadDigest>,
    lead_chat: Option<&OutlineChat>,
) -> Status {
    match (state, digest.map(|d| d.status)) {
        (StandingRoleState::HandingOff, _) => {
            lead_chat.map_or(Status::Idle, |chat| chat.status.into())
        }
        (_, Some(LeadDigestStatus::Blocked)) => Status::Waiting,
        (_, Some(LeadDigestStatus::Done)) => Status::Done,
        (_, Some(LeadDigestStatus::Unknown)) => Status::Idle,
        _ => lead_chat.map_or(Status::Idle, |chat| chat.status.into()),
    }
}

/// A role's state as the Swarm section and the role tree word it.
pub(crate) fn role_state_label(state: StandingRoleState, digest: Option<&LeadDigest>) -> &'static str {
    match (state, digest.map(|d| d.status)) {
        (StandingRoleState::HandingOff, _) => "handing off",
        (_, Some(LeadDigestStatus::Blocked)) => "blocked",
        (_, Some(LeadDigestStatus::Done)) => "done",
        (_, Some(LeadDigestStatus::Unknown)) => "unknown",
        _ => "in progress",
    }
}

/// One row of the role tree: a role, the item it is scoped to, its state and
/// last digest. `depth` counts the role-bearing levels above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleTreeRow {
    pub depth: usize,
    pub kind: StandingRoleKind,
    pub item_title: String,
    pub chat_id: Option<String>,
    pub state: &'static str,
    pub summary: String,
    pub blockers: usize,
}

/// The roles around `item_id`, project role first: the roles of its ancestors
/// (top-down), then the roles scoped to the item or anything below it. Each
/// level that holds a role indents its roles' children one step; an item with
/// no role adds no level, so the tree reads project role > item roles >
/// sub-roles. A role with no chat yet still shows (as a placeholder).
pub(crate) fn role_tree_rows(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    digests: &[LeadDigest],
) -> Vec<RoleTreeRow> {
    let mut ancestors = Vec::new();
    let mut current = snapshot.item(item_id).and_then(|item| item.parent_work_item_id.clone());
    for _ in 0..64 {
        let Some(id) = current else { break };
        current = snapshot.item(&id).and_then(|item| item.parent_work_item_id.clone());
        ancestors.push(id);
    }
    ancestors.reverse();
    let mut rows = Vec::new();
    let mut depth = 0;
    for id in &ancestors {
        if push_roles_of(snapshot, id, depth, digests, &mut rows) {
            depth += 1;
        }
    }
    walk_roles(snapshot, item_id, depth, digests, &mut rows, 0);
    rows
}

fn walk_roles(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    depth: usize,
    digests: &[LeadDigest],
    rows: &mut Vec<RoleTreeRow>,
    guard: usize,
) {
    if guard > 64 {
        return;
    }
    let next = depth + usize::from(push_roles_of(snapshot, item_id, depth, digests, rows));
    if let Some(item) = snapshot.item(item_id) {
        for child in &item.child_ids {
            walk_roles(snapshot, child, next, digests, rows, guard + 1);
        }
    }
}

/// Append the roles scoped to `item_id`; whether it holds a role that adds a
/// level. A Reviewer or Verifier is a leaf under the item's nearest role: one
/// level below the item's own Manager, Lead or Coordinator, or level with them
/// (under the role above) when the item has none. It never adds a level.
fn push_roles_of(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    depth: usize,
    digests: &[LeadDigest],
    rows: &mut Vec<RoleTreeRow>,
) -> bool {
    let mut roles: Vec<_> = snapshot.standing_roles.iter().filter(|role| role.scope_item_id == item_id).collect();
    roles.sort_by_key(|role| match role.role {
        StandingRoleKind::Manager => 0,
        StandingRoleKind::Assistant => 1,
        StandingRoleKind::Lead => 2,
        StandingRoleKind::Coordinator => 3,
        StandingRoleKind::SpaceManager => 4,
        StandingRoleKind::Reviewer => 5,
        StandingRoleKind::Verifier => 6,
    });
    let levelled = roles.iter().any(|role| !role.role.is_check_role());
    for role in &roles {
        let depth = depth + usize::from(levelled && role.role.is_check_role());
        // A digest is a Lead's report; Managers and Assistants have none.
        let digest = (role.role == StandingRoleKind::Lead)
            .then(|| digests.iter().find(|d| d.lead_item_id == role.scope_item_id))
            .flatten();
        rows.push(RoleTreeRow {
            depth,
            kind: role.role,
            item_title: snapshot.item(item_id).map(|item| item.title.clone()).unwrap_or_else(|| item_id.to_owned()),
            chat_id: role.current_chat_id.clone(),
            state: role_state_label(role.state, digest),
            summary: digest.map(|d| d.summary.clone()).unwrap_or_default(),
            blockers: digest.map_or(0, |d| d.blockers.len()),
        });
    }
    levelled
}

/// Whether `item_id` is `ancestor_id` or one of its descendants. Bounded so a
/// corrupt parent cycle cannot loop.
fn is_within(snapshot: &WorkOutlineSnapshot, item_id: &str, ancestor_id: &str) -> bool {
    let mut current = Some(item_id.to_owned());
    for _ in 0..64 {
        let Some(id) = current else { return false };
        if id == ancestor_id {
            return true;
        }
        current = snapshot
            .item(&id)
            .and_then(|item| item.parent_work_item_id.clone());
    }
    false
}

/// Counts of Living Docs by freshness, plus the rows that need attention.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DocFreshness {
    pub fresh: usize,
    pub owed: usize,
    pub drift: usize,
    pub review: usize,
    /// Doc id and status of each non-fresh doc, drift first.
    pub attention: Vec<(String, DocDriftStatus)>,
}

/// The short chip word for a doc status, as the matrix and the docs list show it.
pub(crate) fn doc_status_word(status: DocDriftStatus) -> &'static str {
    match status {
        DocDriftStatus::Fresh => "fresh",
        DocDriftStatus::OwedUpdate => "owed",
        DocDriftStatus::DriftDetected => "drifted",
        DocDriftStatus::PendingReview => "pending review",
    }
}

pub(crate) fn doc_freshness(rows: &[LivingDocRow]) -> DocFreshness {
    let mut out = DocFreshness::default();
    for row in rows {
        match row.drift_status {
            DocDriftStatus::Fresh => out.fresh += 1,
            DocDriftStatus::OwedUpdate => out.owed += 1,
            DocDriftStatus::DriftDetected => out.drift += 1,
            DocDriftStatus::PendingReview => out.review += 1,
        }
        if row.drift_status != DocDriftStatus::Fresh {
            out.attention.push((row.doc_id.clone(), row.drift_status));
        }
    }
    let rank = |status: &DocDriftStatus| match status {
        DocDriftStatus::DriftDetected => 0,
        DocDriftStatus::OwedUpdate => 1,
        _ => 2,
    };
    out.attention.sort_by_key(|(_, status)| rank(status));
    out
}

/// A doc id without its `repo:` style prefix, for display.
pub(crate) fn doc_display(doc_id: &str) -> &str {
    match doc_id.split_once(':') {
        Some(("repo", rest)) => rest,
        _ => doc_id,
    }
}

/// One quota window of one provider.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaWindowRow {
    pub label: String,
    /// 0.0..=1.0.
    pub used: f32,
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// One provider's quota: every window it reports, fullest first.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaRow {
    pub provider: String,
    /// Label and use of the fullest window, or "Estimated" from the local estimate.
    pub window: String,
    /// 0.0..=1.0 of the fullest window.
    pub used: f32,
    pub windows: Vec<QuotaWindowRow>,
    pub needs_sign_in: bool,
    pub pending: bool,
}

pub(crate) fn quota_rows(headroom: &QuotaHeadroom) -> Vec<QuotaRow> {
    headroom
        .providers
        .iter()
        .map(|provider| {
            let mut windows: Vec<QuotaWindowRow> = provider
                .windows
                .iter()
                .map(|w| QuotaWindowRow {
                    label: w.label.clone(),
                    used: w
                        .used_fraction
                        .max(w.credit_budget_fraction.unwrap_or(0.0))
                        .clamp(0.0, 1.0),
                    resets_at: w.resets_at,
                })
                .collect();
            windows.sort_by(|a, b| b.used.total_cmp(&a.used));
            let (window, used) = match (windows.first(), provider.estimated) {
                (Some(w), _) => (w.label.clone(), w.used),
                (None, Some(estimate)) => ("Estimated".to_owned(), estimate.clamp(0.0, 1.0)),
                (None, None) => (String::new(), 0.0),
            };
            QuotaRow {
                provider: provider.harness.clone(),
                window,
                used,
                windows,
                needs_sign_in: provider.needs_sign_in,
                pending: provider.pending,
            }
        })
        .collect()
}

/// The provider's display name and its one-letter badge.
pub(crate) fn provider_name(harness: &str) -> (&str, &'static str) {
    match harness {
        "claude-code" | "claude" => ("Claude", "C"),
        "codex" => ("Codex", "X"),
        "antigravity" | "agy" => ("Antigravity", "A"),
        other => (other, "?"),
    }
}

/// How long a window lasts, read from its label ("5h", "Week", "daily", "7d").
/// `None` for a label that names no length; such a window gets no projection.
pub(crate) fn window_length(label: &str) -> Option<chrono::Duration> {
    let label = label.trim().to_ascii_lowercase();
    if label.contains("week") {
        return Some(chrono::Duration::days(7));
    }
    if label.contains("day") || label == "daily" {
        return Some(chrono::Duration::days(1));
    }
    if label.contains("month") {
        return Some(chrono::Duration::days(30));
    }
    let digits: String = label.chars().take_while(char::is_ascii_digit).collect();
    let count: i64 = digits.parse().ok()?;
    match label[digits.len()..].trim_start().chars().next()? {
        'h' => Some(chrono::Duration::hours(count)),
        'd' => Some(chrono::Duration::days(count)),
        _ => None,
    }
}

fn span_label(span: chrono::Duration) -> String {
    let minutes = span.num_minutes().max(1);
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} m"),
        (h, 0) if h < 48 => format!("{h} h"),
        (h, m) if h < 48 => format!("{h} h {m} m"),
        (h, _) => format!("{} d", h / 24),
    }
}

/// The projection line for one window: at the use rate so far, whether it
/// fills before it resets. `None` when the window's length or reset is
/// unknown, or too little of it has passed to say.
pub(crate) fn window_projection(
    provider: &str,
    window: &QuotaWindowRow,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let length = window_length(&window.label)?;
    let remaining = window.resets_at? - now;
    let elapsed = length - remaining;
    if remaining <= chrono::Duration::zero()
        || elapsed.num_seconds() * 20 < length.num_seconds()
        || window.used <= 0.0
    {
        return None;
    }
    let (name, _) = provider_name(provider);
    let rate = f64::from(window.used) / elapsed.num_seconds() as f64;
    let to_full = chrono::Duration::seconds(((1.0 - f64::from(window.used)) / rate) as i64);
    Some(if to_full < remaining {
        format!(
            "At this rate {name}'s {} window fills in {}, {} before it resets.",
            window.label,
            span_label(to_full),
            span_label(remaining - to_full)
        )
    } else {
        let at_reset = (f64::from(window.used) / elapsed.num_seconds() as f64
            * length.num_seconds() as f64)
            .min(1.0);
        format!(
            "At this rate {name}'s {} window ends near {:.0}% when it resets in {}.",
            window.label,
            at_reset * 100.0,
            span_label(remaining)
        )
    })
}

/// The reset of a window, as "17:40" today, a weekday within the week, or a
/// span such as "2 h" when it is under a day away.
pub(crate) fn reset_label(
    at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let left = at - now;
    if left <= chrono::Duration::zero() {
        "now".into()
    } else if left < chrono::Duration::days(1) {
        span_label(left)
    } else {
        at.with_timezone(&chrono::Local).format("%a").to_string()
    }
}

/// A plan ticket's readiness, as the plan records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TicketState {
    Buildable,
    BlockedByTickets,
    /// Waiting on these plan questions.
    BlockedByQuestions(Vec<String>),
    /// The REQ names a ticket the plan does not have.
    NotInPlan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TicketProof {
    pub id: String,
    pub title: String,
    pub state: TicketState,
}

/// One REQ row of the plan's spec traceability matrix: the three proofs
/// mapped to it. Docs carry their Living Docs status once that read answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatrixRow {
    pub req_id: String,
    pub text: String,
    pub tickets: Vec<TicketProof>,
    pub commands: Vec<String>,
    pub docs: Vec<String>,
}

/// The matrix of a plan's source. `None` for a plan that does not parse or
/// has no `requirements` (the matrix is opt-in).
pub(crate) fn matrix_rows(plan_source: &str) -> Option<Vec<MatrixRow>> {
    let plan = mast_proto::plan::Plan::parse(plan_source).ok()?;
    let tickets = plan.tickets.unwrap_or_default();
    Some(
        plan.requirements?
            .into_iter()
            .map(|req| MatrixRow {
                req_id: req.id,
                text: req.text,
                tickets: req
                    .tickets
                    .iter()
                    .map(|id| match tickets.iter().find(|t| &t.id == id) {
                        None => TicketProof {
                            id: id.clone(),
                            title: String::new(),
                            state: TicketState::NotInPlan,
                        },
                        Some(t) => TicketProof {
                            id: id.clone(),
                            title: t.title.clone(),
                            state: match t.status.state.as_str() {
                                "blocked-by-questions" => {
                                    TicketState::BlockedByQuestions(t.status.questions.clone())
                                }
                                "blocked-by-tickets" => TicketState::BlockedByTickets,
                                _ => TicketState::Buildable,
                            },
                        },
                    })
                    .collect(),
                commands: req.acceptance_commands,
                docs: req.doc_requirements,
            })
            .collect(),
    )
}

/// What the matrix can say about a REQ from the plan and the Living Docs.
/// "Verified" needs landed tickets and passing command runs, which the app
/// does not receive; a fully mapped REQ with fresh docs reads "Traced".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ReqState {
    Traced,
    DocsOwed,
    Blocked,
    Gap,
    /// The Living Docs read is loading or failed, so the row's docs have no
    /// status yet. Never shown as Traced: unread drift would be hidden.
    DocsNotRead,
}

impl ReqState {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Traced => "Traced",
            Self::DocsOwed => "Docs owed",
            Self::Blocked => "Blocked",
            Self::Gap => "Gap",
            Self::DocsNotRead => "Not read",
        }
    }
}

/// One doc proof of a REQ. `status` is `None` when the doc is not a
/// registered Living Doc, or when the docs read has not answered (see
/// `ReqRow::docs_read`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocProof {
    pub doc: String,
    pub status: Option<DocDriftStatus>,
}

/// A matrix row with its docs resolved and its state worked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReqRow {
    pub req_id: String,
    pub text: String,
    pub tickets: Vec<TicketProof>,
    pub commands: Vec<String>,
    pub docs: Vec<DocProof>,
    /// The Living Docs read answered, so a doc without a status is not a
    /// Living Doc rather than not read.
    pub docs_read: bool,
    pub state: ReqState,
    /// Why the row is not Traced, one reason per entry.
    pub reasons: Vec<String>,
    /// Plan questions blocking its tickets, in order, without repeats.
    pub questions: Vec<String>,
}

/// Whether a Living Doc is the doc a REQ names: the same id, or the same path
/// under the doc's `repo:` style prefix.
fn names_doc(row: &LivingDocRow, doc: &str) -> bool {
    row.doc_id == doc
        || row
            .doc_id
            .split_once(':')
            .is_some_and(|(_, path)| path == doc)
}

/// Resolve each REQ's docs against the Living Docs and work out its state.
/// A Living Doc that links a REQ (`linkedReqIds`) joins its docs too.
/// `docs` is `None` while the Living Docs read is loading or has failed: a row
/// that would otherwise be Traced or Docs owed is then `DocsNotRead`.
pub(crate) fn req_rows(rows: &[MatrixRow], docs: Option<&[LivingDocRow]>) -> Vec<ReqRow> {
    let docs_read = docs.is_some();
    let docs = docs.unwrap_or_default();
    rows.iter()
        .map(|row| {
            let mut proofs: Vec<DocProof> = row
                .docs
                .iter()
                .map(|doc| DocProof {
                    doc: doc.clone(),
                    status: docs
                        .iter()
                        .find(|d| names_doc(d, doc))
                        .map(|d| d.drift_status),
                })
                .collect();
            for linked in docs
                .iter()
                .filter(|d| d.linked_req_ids.contains(&row.req_id))
            {
                if !row.docs.iter().any(|doc| names_doc(linked, doc)) {
                    proofs.push(DocProof {
                        doc: doc_display(&linked.doc_id).to_owned(),
                        status: Some(linked.drift_status),
                    });
                }
            }
            let mut reasons = Vec::new();
            let mut gap = false;
            for (missing, what) in [
                (row.tickets.is_empty(), "no ticket"),
                (row.commands.is_empty(), "no acceptance command"),
                (proofs.is_empty(), "no doc"),
            ] {
                if missing {
                    gap = true;
                    reasons.push(format!("maps to {what}"));
                }
            }
            for ticket in row
                .tickets
                .iter()
                .filter(|t| t.state == TicketState::NotInPlan)
            {
                gap = true;
                reasons.push(format!("{} is not in the plan", ticket.id));
            }
            for doc in &proofs {
                if doc.status == Some(DocDriftStatus::DriftDetected) {
                    gap = true;
                    reasons.push(format!("{} drifted", doc.doc));
                }
            }
            let mut questions: Vec<String> = Vec::new();
            for ticket in &row.tickets {
                if let TicketState::BlockedByQuestions(ids) = &ticket.state {
                    for id in ids {
                        if !questions.contains(id) {
                            questions.push(id.clone());
                        }
                    }
                }
            }
            if !questions.is_empty() {
                reasons.push(format!("blocked on {}", questions.join(", ")));
            }
            let owed: Vec<&str> = proofs
                .iter()
                .filter(|d| {
                    matches!(
                        d.status,
                        Some(DocDriftStatus::OwedUpdate | DocDriftStatus::PendingReview)
                    )
                })
                .map(|d| d.doc.as_str())
                .collect();
            if !owed.is_empty() {
                reasons.push(format!("update owed: {}", owed.join(", ")));
            }
            if !docs_read && !proofs.is_empty() {
                reasons.push("doc status not read".to_owned());
            }
            let state = if gap {
                ReqState::Gap
            } else if !questions.is_empty() {
                ReqState::Blocked
            } else if !docs_read {
                ReqState::DocsNotRead
            } else if !owed.is_empty() {
                ReqState::DocsOwed
            } else {
                ReqState::Traced
            };
            ReqRow {
                req_id: row.req_id.clone(),
                text: row.text.clone(),
                tickets: row.tickets.clone(),
                commands: row.commands.clone(),
                docs: proofs,
                docs_read,
                state,
                reasons,
                questions,
            }
        })
        .collect()
}

/// The matrix filter chips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum MatrixFilter {
    #[default]
    All,
    Gaps,
    Blocked,
    DocsOwed,
}

impl MatrixFilter {
    pub(crate) const ALL: [Self; 4] = [Self::All, Self::Gaps, Self::Blocked, Self::DocsOwed];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Gaps => "Gaps",
            Self::Blocked => "Blocked",
            Self::DocsOwed => "Docs owed",
        }
    }

    /// The chip's selector, `swarm-filter-<slug>`.
    pub(crate) fn selector(self) -> &'static str {
        match self {
            Self::All => "swarm-filter-all",
            Self::Gaps => "swarm-filter-gaps",
            Self::Blocked => "swarm-filter-blocked",
            Self::DocsOwed => "swarm-filter-docs-owed",
        }
    }

    pub(crate) fn matches(self, row: &ReqRow) -> bool {
        match self {
            Self::All => true,
            Self::Gaps => row.state == ReqState::Gap,
            Self::Blocked => row.state == ReqState::Blocked,
            Self::DocsOwed => row.state == ReqState::DocsOwed,
        }
    }

    /// Secondary filters drop in Compact, like the mockup's `.mg` chips.
    pub(crate) fn secondary(self) -> bool {
        matches!(self, Self::Blocked | Self::DocsOwed)
    }

    /// The filter in force: a secondary filter chosen in Minimal or Guided
    /// has no chip in Compact, so Compact shows every row instead of
    /// filtering by a chip it hides.
    pub(crate) fn effective(self, secondary_columns: bool) -> Self {
        if self.secondary() && !secondary_columns {
            Self::All
        } else {
            self
        }
    }
}

/// Rows per state, in the progress bar's order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReqCounts {
    pub traced: usize,
    pub docs_owed: usize,
    pub blocked: usize,
    pub gap: usize,
    pub docs_not_read: usize,
}

impl ReqCounts {
    pub(crate) fn of(rows: &[ReqRow]) -> Self {
        let mut out = Self::default();
        for row in rows {
            match row.state {
                ReqState::Traced => out.traced += 1,
                ReqState::DocsOwed => out.docs_owed += 1,
                ReqState::Blocked => out.blocked += 1,
                ReqState::Gap => out.gap += 1,
                ReqState::DocsNotRead => out.docs_not_read += 1,
            }
        }
        out
    }
}

/// How many rows each filter keeps.
pub(crate) fn filter_count(rows: &[ReqRow], filter: MatrixFilter) -> usize {
    rows.iter().filter(|row| filter.matches(row)).count()
}

/// Compact shows this many matrix rows until "Show all".
pub(crate) const COMPACT_MATRIX_ROWS: usize = 8;

/// The rows the matrix draws under `filter`, and how many match it. Compact
/// (`limited`) draws the first `COMPACT_MATRIX_ROWS` until `show_all`.
pub(crate) fn matrix_page(
    rows: &[ReqRow],
    filter: MatrixFilter,
    limited: bool,
    show_all: bool,
) -> (Vec<&ReqRow>, usize) {
    let matching: Vec<&ReqRow> = rows.iter().filter(|row| filter.matches(row)).collect();
    let total = matching.len();
    let limit = if limited && !show_all {
        COMPACT_MATRIX_ROWS
    } else {
        usize::MAX
    };
    (matching.into_iter().take(limit).collect(), total)
}

/// The matrix note while doc freshness is not known, so no row reads as
/// Traced on an unread ledger; `None` once the Living Docs have answered.
pub(crate) fn docs_not_read_note(docs: &Load<Vec<LivingDocRow>>) -> Option<&'static str> {
    match docs {
        Load::Idle | Load::Loading => Some(
            "Reading doc freshness\u{2026} Doc status not read yet, so no requirement counts as traced.",
        ),
        Load::Failed => Some(
            "Doc freshness unavailable: doc status not read, so no requirement counts as traced.",
        ),
        Load::Ready(_) => None,
    }
}

/// Where a read of the Swarm section stands. A read that has not answered is
/// never shown as an empty result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum Load<T> {
    /// Not asked for: the section has not been opened.
    #[default]
    Idle,
    Loading,
    Ready(T),
    Failed,
}

/// The REQ matrix of the project's pinned plan.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum MatrixState {
    #[default]
    Idle,
    Loading,
    NoPinnedPlan,
    /// The plan has no `requirements` (the matrix is opt-in), or does not parse.
    NoRequirements,
    Unavailable,
    Ready(Vec<MatrixRow>),
}

/// What the Swarm section holds. Nothing is read until the section is opened.
#[derive(Default)]
pub(crate) struct SwarmState {
    /// The reads of the current open have been started; cleared when the
    /// section closes so the next open reads again.
    pub started: bool,
    /// Lead digests are not stored yet, so this stays empty; the Lead rows
    /// take their state from the standing roles and their chats.
    pub digests: Vec<LeadDigest>,
    pub docs: Load<Vec<LivingDocRow>>,
    pub headroom: Load<QuotaHeadroom>,
    pub matrix: MatrixState,
    pub filter: MatrixFilter,
    /// The REQ whose row is expanded, if any.
    pub expanded: Option<String>,
    /// Compact: every matrix row is shown, not only the first eight.
    pub show_all: bool,
    /// The matrix rows resolved against the docs, kept so a render does not
    /// rebuild them; `refresh_reqs` updates it whenever `matrix` or `docs`
    /// changes. `None` until the plan's matrix is read.
    pub reqs: Option<Vec<ReqRow>>,
}

impl SwarmState {
    /// Rebuild `reqs` from `matrix` and `docs`. Docs that are loading or
    /// failed resolve as not read.
    pub(crate) fn refresh_reqs(&mut self) {
        self.reqs = match &self.matrix {
            MatrixState::Ready(rows) => Some(req_rows(
                rows,
                match &self.docs {
                    Load::Ready(docs) => Some(docs.as_slice()),
                    _ => None,
                },
            )),
            _ => None,
        };
    }
}

fn percent(fraction: f32) -> String {
    format!("{:.0}%", (fraction * 100.0).clamp(0.0, 100.0))
}

/// Why the matrix has no rows, or `None` when it has them.
pub(crate) fn matrix_empty_line(matrix: &MatrixState) -> Option<&'static str> {
    match matrix {
        MatrixState::Idle | MatrixState::Loading => Some("Reading the pinned plan\u{2026}"),
        MatrixState::NoPinnedPlan => Some("No pinned plan."),
        MatrixState::NoRequirements => Some("The pinned plan has no requirements matrix."),
        MatrixState::Unavailable => Some("Pinned plan unavailable."),
        MatrixState::Ready(_) => None,
    }
}

/// Why the docs list is empty, or `None` when it has rows.
pub(crate) fn docs_empty_line(docs: &Load<Vec<LivingDocRow>>) -> Option<&'static str> {
    match docs {
        Load::Idle | Load::Loading => Some("Reading Living Docs\u{2026}"),
        Load::Failed => Some("Living Docs unavailable."),
        Load::Ready(rows) if rows.is_empty() => Some("No Living Docs recorded."),
        Load::Ready(_) => None,
    }
}

/// The text of one quota line for a provider with nothing to chart, or `None`
/// when it has windows (or an estimate) to draw.
pub(crate) fn quota_note(row: &QuotaRow) -> Option<String> {
    let (name, _) = provider_name(&row.provider);
    if row.needs_sign_in {
        Some(format!("{name}: sign in to read usage"))
    } else if row.pending {
        Some(format!("{name}: reading\u{2026}"))
    } else if row.window.is_empty() {
        Some(format!("{name}: usage unavailable"))
    } else {
        None
    }
}

/// The quota chip on the section header: the fullest provider, e.g. "Claude 62%".
pub(crate) fn fullest_quota(rows: &[QuotaRow]) -> Option<(String, f32)> {
    rows.iter()
        .filter(|row| !row.window.is_empty())
        .max_by(|a, b| a.used.total_cmp(&b.used))
        .map(|row| {
            (
                format!("{} {}", provider_name(&row.provider).0, percent(row.used)),
                row.used,
            )
        })
}

/// The spec loop's stages, as the control-loop strip names them.
pub(crate) const SPEC_STAGES: [&str; 8] = [
    "S0 spec",
    "S1 plan",
    "S2 trace",
    "S3 execute",
    "S4 merge",
    "S5 docs",
    "S6 audit",
    "S7 done",
];

/// Parameters for `GET_LIVING_DOCS`. `targetDeviceId` names the device that
/// owns the project so a remote project is read there; it is null (read
/// locally) when the owner is unknown or empty.
pub(super) fn living_docs_params(
    space_id: &str,
    project_id: &str,
    owner_device_id: Option<&str>,
) -> serde_json::Value {
    let owner = owner_device_id.filter(|id| !id.is_empty());
    serde_json::json!({"spaceId": space_id, "projectId": project_id, "targetDeviceId": owner})
}

impl WorkItemDetails {
    /// Follow the Swarm section's open state. Opening reads quota, the
    /// project's Living Docs and its pinned plan again; a closed section reads
    /// nothing.
    pub(super) fn sync_swarm_reads(&mut self, open: bool, cx: &mut Context<Self>) {
        if !open {
            self.swarm.started = false;
        } else if !self.swarm.started {
            self.swarm.started = true;
            self.load_swarm_headroom(cx);
            self.load_swarm_docs(cx);
            self.load_swarm_matrix(cx);
        }
    }

    /// Read the project's pinned plan and take its REQ matrix.
    fn load_swarm_matrix(&mut self, cx: &mut Context<Self>) {
        let Some(artifact_id) = self.pinned_plan_id(&self.item_id, cx) else {
            self.swarm.matrix = MatrixState::NoPinnedPlan;
            self.swarm.refresh_reqs();
            return;
        };
        let target_device_id = self
            .artifact_params(&artifact_id, cx)
            .and_then(|(local, device)| (!local).then_some(device));
        let call = self.state.read(cx).artifact_actions().content(mast_proto::ArtifactContentParams {
            artifact_id,
            revision: None,
            companion: None,
            target_device_id,
        });
        self.swarm.matrix = MatrixState::Loading;
        self.swarm.refresh_reqs();
        let project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let reply = call.await;
            this.update(cx, |this, cx| {
                if this.item_id == project {
                    this.swarm.matrix = match reply {
                        Err(_) => MatrixState::Unavailable,
                        Ok(reply) => match matrix_rows(&reply.content) {
                            Some(rows) => MatrixState::Ready(rows),
                            None => MatrixState::NoRequirements,
                        },
                    };
                    this.swarm.refresh_reqs();
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Read the project's Living Doc rows from the device that owns the
    /// project, as the documentation inventory does. An engine that cannot
    /// answer shows "unavailable", never an empty ledger.
    fn load_swarm_docs(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.swarm.docs = Load::Failed;
            self.swarm.refresh_reqs();
            return;
        };
        let owner = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.execution_space.as_ref())
            .map(|space| space.device_id.as_str());
        let params = living_docs_params(&self.space_id, &self.item_id, owner);
        self.swarm.docs = Load::Loading;
        self.swarm.refresh_reqs();
        let project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(mast_rpc::methods::GET_LIVING_DOCS, params).await;
            this.update(cx, |this, cx| {
                if this.item_id == project {
                    this.swarm.docs = result
                        .ok()
                        .and_then(|reply| reply.get("rows").cloned())
                        .and_then(|rows| serde_json::from_value(rows).ok())
                        .map_or(Load::Failed, Load::Ready);
                    this.swarm.refresh_reqs();
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_swarm_headroom(&mut self, cx: &mut Context<Self>) {
        if self.swarm.headroom == Load::Loading {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.swarm.headroom = Load::Failed;
            return;
        };
        self.swarm.headroom = Load::Loading;
        let params = serde_json::json!({"spaceId": self.space_id});
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(mast_rpc::methods::GET_QUOTA_HEADROOM, params)
                .await;
            this.update(cx, |this, cx| {
                this.swarm.headroom = result
                    .ok()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .map_or(Load::Failed, Load::Ready);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The Swarm section of a project item; `None` for anything else, so a
    /// plain item does no work here.
    pub(super) fn render_swarm_section(
        &mut self,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.item()?.is_project {
            return None;
        }
        let open = self.section_open("swarm", false, cx);
        self.sync_swarm_reads(open, cx);
        let summary = if matches!(self.swarm.docs, Load::Idle) {
            Vec::new()
        } else {
            let leads = lead_rows(snapshot, &self.item_id, &self.swarm.digests, &self.chats).len();
            view::swarm_summary(leads, self.swarm.reqs.as_deref())
        };
        Some(
            self.section("swarm", "Swarm", summary, false, theme, cx, |this, cx| {
                this.swarm_body(snapshot, theme, cx)
            }),
        )
    }
}

#[cfg(test)]
#[path = "details_swarm_tests.rs"]
mod tests;

/// Preview fixture data: `launch` becomes a project whose API and UI items
/// each have a Lead.
#[cfg(feature = "snapshot")]
pub(crate) fn preview_snapshot(mut snapshot: WorkOutlineSnapshot) -> WorkOutlineSnapshot {
    use crate::work_outline::store::fixture_ids::{API, LAUNCH, UI};
    if let Some(item) = snapshot.items.iter_mut().find(|item| item.id == LAUNCH) {
        item.is_project = true;
    }
    let lead = |scope: &str, chat: &str| mast_proto::StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Lead, scope),
        role: StandingRoleKind::Lead,
        scope_item_id: scope.into(),
        current_chat_id: Some(chat.into()),
        chain: vec![chat.into()],
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    };
    snapshot.standing_roles = vec![lead(API, "lead-api"), lead(UI, "lead-ui")];
    snapshot
}

/// Preview chats: the two Lead chats and the workers under their items.
#[cfg(feature = "snapshot")]
pub(crate) fn preview_chats() -> Vec<OutlineChat> {
    use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_AUTH, CHAT_UI};
    let now = chrono::Utc::now().timestamp_millis();
    let chat = |id: &str, title: &str, status, minutes: i64| OutlineChat {
        id: id.into(),
        space_id: Some("s1".into()),
        parent_chat_id: None,
        title: title.into(),
        status,
        archived: false,
        stale: false,
        branch: None,
        harness: None,
        pr_number: None,
        visible: true,
        activity: now - minutes * 60_000,
        tool_failures: None,
        launch_role: None,
    };
    vec![
        chat("lead-api", "Lead \u{00b7} API", ChatIndicator::Working, 2),
        chat(
            "lead-ui",
            "Lead \u{00b7} UI",
            ChatIndicator::AwaitingInput,
            9,
        ),
        chat(CHAT_API, "Token refresh", ChatIndicator::Working, 1),
        chat(CHAT_AUTH, "Session store", ChatIndicator::AwaitingInput, 4),
        chat(CHAT_UI, "Tracker rows", ChatIndicator::Working, 3),
    ]
}

#[cfg(feature = "snapshot")]
impl WorkItemDetails {
    /// Open the Swarm section with fixed data, so the preview needs no engine.
    /// The matrix has one row in each state, so every chip and filter shows.
    pub(crate) fn set_preview_swarm(&mut self, cx: &mut Context<Self>) {
        use mast_engine::quota_probes::ProviderHeadroom;
        use mast_proto::{ScopedUsageWindow, UsageWindowScope};
        let now = chrono::Utc::now();
        let window = |label: &str, used, resets_in_hours: i64| ScopedUsageWindow {
            label: label.into(),
            used_fraction: used,
            resets_at: Some(now + chrono::Duration::hours(resets_in_hours)),
            scope: UsageWindowScope::AccountWide,
            credit_budget_fraction: None,
            models: Vec::new(),
        };
        let doc = |id: &str, status| LivingDocRow {
            doc_id: id.into(),
            drift_status: status,
            ..LivingDocRow::default()
        };
        let ticket = |id: &str, title: &str, state| TicketProof {
            id: id.into(),
            title: title.into(),
            state,
        };
        let strings = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let row = |id: &str, text: &str, tickets, commands: &[&str], docs: &[&str]| MatrixRow {
            req_id: id.into(),
            text: text.into(),
            tickets,
            commands: strings(commands),
            docs: strings(docs),
        };
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        self.sections.reveal(
            crate::work_outline::section_state::DetailKind::Project,
            "swarm",
        );
        self.swarm = SwarmState {
            started: true,
            docs: Load::Ready(vec![
                doc(
                    "repo:docs/guide/work-outline.md",
                    DocDriftStatus::OwedUpdate,
                ),
                doc("repo:ARCHITECTURE.md", DocDriftStatus::Fresh),
                doc("repo:docs/mcp.md", DocDriftStatus::DriftDetected),
                doc("repo:README.md", DocDriftStatus::Fresh),
                doc("repo:docs/quota.md", DocDriftStatus::Fresh),
            ]),
            headroom: Load::Ready(QuotaHeadroom {
                providers: vec![
                    ProviderHeadroom {
                        harness: "claude-code".into(),
                        windows: vec![window("5h", 0.41, 2), window("Week", 0.63, 50)],
                        ..Default::default()
                    },
                    ProviderHeadroom {
                        harness: "codex".into(),
                        windows: vec![window("Week", 0.78, 30)],
                        ..Default::default()
                    },
                    ProviderHeadroom {
                        harness: "antigravity".into(),
                        estimated: Some(0.22),
                        ..Default::default()
                    },
                ],
            }),
            matrix: MatrixState::Ready(vec![
                row(
                    "REQ-1",
                    "Leads show in the Tracker",
                    vec![
                        ticket("T1", "Lead rows", TicketState::Buildable),
                        ticket("T2", "Lead digests", TicketState::BlockedByTickets),
                    ],
                    &["cargo nextest run -p mast-ui swarm", "ui-flow swarm"],
                    &["ARCHITECTURE.md"],
                ),
                row(
                    "REQ-2",
                    "Docs show their freshness",
                    vec![ticket("T3", "Docs ledger", TicketState::Buildable)],
                    &["cargo nextest run -p mast-engine living_docs"],
                    &["docs/guide/work-outline.md"],
                ),
                row(
                    "REQ-3",
                    "Quota rolls up per provider",
                    vec![ticket(
                        "T4",
                        "Quota windows",
                        TicketState::BlockedByQuestions(vec!["Q-1".into()]),
                    )],
                    &["cargo nextest run -p mast-engine quota"],
                    &["docs/quota.md"],
                ),
                row(
                    "REQ-4",
                    "MCP tools list the Lead's workers",
                    vec![ticket("T5", "Worker list", TicketState::Buildable)],
                    &["cargo nextest run -p mast-engine mcp_workers"],
                    &["docs/mcp.md"],
                ),
                row(
                    "REQ-5",
                    "A gap row explains itself",
                    vec![ticket("T6", "Gap detail", TicketState::Buildable)],
                    &["cargo nextest run -p mast-ui req_rows"],
                    &["README.md"],
                ),
            ]),
            ..SwarmState::default()
        };
        self.swarm.refresh_reqs();
        cx.notify();
    }
}
