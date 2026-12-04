//! The directive review card and its notices (instruction supersession IS-T3;
//! `docs/internal/is-t3-acceptance.md` D1, D3, D4 and section 5).
//!
//! Directive status is derived at read time, so nothing writes when a change
//! needs review, when a row confirms itself or when a proposal lapses. This
//! module is the level-triggered writer that turns the ledger into Needs You
//! requests, per project:
//!
//! - one `directives:<project>` Review card while rows of the project's set
//!   are pending (provisional or proposed). It is a pointer plus counts: the
//!   ledger is the truth, and the UI draws every row from `ListDirectives`.
//!   The card is always `fyi`, and its text, facts and priority hold no local
//!   time and no value that depends on the device that wrote them, so two
//!   devices write the same content;
//! - one `directive-autoconfirm:<project>` and one `directive-lapsed:<project>`
//!   Notice, updated in place while open.
//!
//! [`plan`] is a pure function of the ledger rows and the requests it reads.
//! The registry makes the writes safe to repeat: a create carries a derived
//! operation id (an `OperationConflict` on it means the request already
//! exists), an update only happens when the content hash differs, and a
//! resolve is monotone. Only a resolution written by a person suppresses a
//! re-raise; one written by this reconciler never does.
//!
//! The loop ([`spawn`]) is its own task: startup, a registry change (debounced
//! as the copy retirement loop is), and a timer that sleeps until the next
//! auto-confirm or lapse instant, at most five minutes.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use mast_proto::directives::{
    CARD_FACT_AGENT_PROPOSALS, CARD_FACT_AUTO_CONFIRMS_AT, CARD_FACT_CHANGED, CARD_FACT_DROPPED, CARD_FACT_LEGACY_RULES,
    CARD_FACT_NEW, CARD_FACT_ROUTE_PROPOSALS, CARD_FACT_ROUTED_IN,
    DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX, DIRECTIVE_CARD_KEY_PREFIX, DIRECTIVE_LAPSED_NOTICE_PREFIX, DirectiveExpiry,
    DirectiveSource, DirectiveStatus, DirectiveView, UNREVIEWED_REASON, in_project_set, limits, text_hash,
};
use mast_proto::work_outline::{WorkOutlineActor, WorkOutlineActorKind, WorkOutlineErrorCode};
use mast_proto::work_outline_user_actions::{
    CreateUserActionRequestParams, RequestFact, ResolveUserActionRequestParams, UpdateUserActionRequestParams,
    UserActionKind, UserActionOriginKind, UserActionPriority, UserActionRequestOrigin, UserActionRequestView,
    user_action_limits,
};
use mast_proto::WorkOutlineMutation;

use crate::WorkspaceHost;

/// Facts on one request, and the characters of a fact's label and value
/// (the registry's limits).
const MAX_FACTS: usize = 8;
const MAX_FACT_LABEL_CHARS: usize = 40;
const MAX_FACT_VALUE_CHARS: usize = 120;
/// Labels a notice names before it counts the rest.
const MAX_NOTICE_LABELS: usize = 5;
/// The resolution note of a card whose project has nothing left to review.
pub const NO_PENDING_NOTE: &str = "No pending directive changes";
const PROJECT_GONE_NOTE: &str = "The project is archived or removed";
/// How often the loop runs without a registry change or a deadline.
const TICK_MS: i64 = 5 * 60 * 1000;
/// Our own writes and a burst of synced frames settle first.
const DEBOUNCE: Duration = Duration::from_secs(2);
/// A deadline is acted on this long after it, so the resolver has crossed it.
const DEADLINE_SLACK_MS: i64 = 1_000;

// ── pure planning ───────────────────────────────────────────────────────────

/// A live (not archived) project of the Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: String,
    pub title: String,
    /// The project's "skip review for changes citing the user" rule.
    pub auto_accept: bool,
}

/// What one request should say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub project: String,
    pub key: String,
    pub kind: UserActionKind,
    pub text: String,
    pub facts: Vec<RequestFact>,
    pub operation_id: String,
}

impl Draft {
    /// The request content: system origin, `fyi` in every case.
    fn params(&self) -> CreateUserActionRequestParams {
        CreateUserActionRequestParams {
            options: Vec::new(),
            links: Vec::new(),
            facts: self.facts.clone(),
            kind: Some(self.kind),
            priority: Some(UserActionPriority::Fyi),
            work_item_id: self.project.clone(),
            origin: UserActionRequestOrigin {
                kind: UserActionOriginKind::System,
                chat_id: String::new(),
                message_id: None,
                tool_call_id: None,
            },
            text: self.text.clone(),
            info: None,
            dedupe_key: Some(self.key.clone()),
            operation_id: self.operation_id.clone(),
        }
    }

    fn hash(&self) -> String {
        content_hash(&self.text, &self.facts, Some(UserActionPriority::Fyi))
    }
}

/// One write the reconciler wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Create(Draft),
    /// Replace the content of an open request.
    Update { request_id: String, draft: Draft },
    Resolve { request_id: String, note: &'static str },
}

/// Everything [`plan`] reads for one Space.
pub struct Inputs<'a> {
    pub space_id: &'a str,
    /// The Space's directives resolved at `now_ms`.
    pub views: &'a [DirectiveView],
    pub projects: &'a [ProjectInfo],
    /// The Space's requests (open ones and the recently resolved).
    pub requests: &'a [UserActionRequestView],
    pub now_ms: i64,
}

/// Hash of what a user sees on a request: its text, facts and priority.
pub fn content_hash(text: &str, facts: &[RequestFact], priority: Option<UserActionPriority>) -> String {
    let facts: String = facts.iter().map(|fact| format!("{}={}\n", fact.label, fact.value)).collect();
    text_hash(&format!("{text}\n{facts}{priority:?}"))
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// `<prefix>:<32 hex>` over `parts`; at most 64 characters, as an operation
/// id may be.
fn derived_id(prefix: &str, parts: &[&str]) -> String {
    let seed = std::iter::once(prefix).chain(parts.iter().copied()).collect::<Vec<_>>().join("\n");
    format!("{prefix}:{}", &text_hash(&seed)[..32])
}

/// The operation id of a card's create. The requests the reconciler reads
/// are only the open ones and the most recently resolved, so the id is built
/// from what the ledger keeps for good: the pending rows and the newest of
/// their creation times. `previous` (the card the key last had, when it is
/// still visible) only separates a card that came back for the same rows.
fn card_operation_id(space_id: &str, project: &str, pending: &[&DirectiveView], previous: Option<&str>) -> String {
    let mut ids: Vec<&str> = pending.iter().map(|view| view.id.as_str()).collect();
    ids.sort_unstable();
    let newest = pending.iter().map(|view| view.created_at).max().unwrap_or_default().to_string();
    derived_id("directive-card", &[space_id, project, &ids.join(","), &newest, previous.unwrap_or("none")])
}

/// The operation id of a notice's create: the events it names (their labels
/// and the newest time), not the notices that happen to be visible.
fn notice_operation_id(
    kind: NoticeKind,
    space_id: &str,
    project: &str,
    events: &[(i64, &str)],
    previous: Option<&str>,
) -> String {
    let mut labels: Vec<&str> = events.iter().map(|(_, label)| *label).collect();
    labels.sort_unstable();
    let newest = events.iter().map(|(at, _)| *at).max().unwrap_or_default().to_string();
    derived_id(
        "directive-notice",
        &[kind.tag(), space_id, project, &labels.join(","), &newest, previous.unwrap_or("none")],
    )
}

fn fact(label: &str, value: impl ToString) -> RequestFact {
    RequestFact {
        label: truncate_chars(label, MAX_FACT_LABEL_CHARS),
        value: truncate_chars(&value.to_string(), MAX_FACT_VALUE_CHARS),
    }
}

/// A row waits for review when it is provisional or proposed, or (ledger v2)
/// in force unapproved, or approved from the user's own words but not yet
/// seen (still undoable), or a legacy rule waiting for its migration choice
/// (T5). With the project's skip-review rule on, a row citing the user does
/// not wait: it stays in force. A row with an open route proposal (T16)
/// waits for Move or Keep here.
fn is_pending(view: &DirectiveView, auto_accept: bool) -> bool {
    awaits_review(view, auto_accept) || view.open_route_proposal().is_some()
}

/// A row that waits only for its route proposal's answer: in force and
/// otherwise settled.
fn route_only(view: &DirectiveView) -> bool {
    view.open_route_proposal().is_some() && !awaits_review(view, true)
}

fn awaits_review(view: &DirectiveView, auto_accept: bool) -> bool {
    match &view.status {
        DirectiveStatus::Proposed => true,
        DirectiveStatus::Active if view.migration_choice => true,
        DirectiveStatus::Active if view.provisional || view.undoable => !auto_accept,
        DirectiveStatus::Active => view.unapproved(),
        _ => false,
    }
}

/// The pending rows of a project's set: the Space-root directives plus the
/// project's own.
fn pending_rows<'a>(views: &'a [DirectiveView], project: &str, auto_accept: bool) -> Vec<&'a DirectiveView> {
    views
        .iter()
        .filter(|view| in_project_set(view, Some(project)))
        .filter(|view| is_pending(view, auto_accept))
        .collect()
}

/// The card's text and facts for the pending rows. Counts are by what a row
/// does: `New` adds, `Changed` replaces an earlier directive, `Dropped` is
/// the number of directives the pending rows replace; `Legacy rules` wait
/// for their migration choice and count in neither.
fn card_content(project: &ProjectInfo, all_pending: &[&DirectiveView]) -> (String, Vec<RequestFact>) {
    let routes = all_pending.iter().filter(|view| view.open_route_proposal().is_some()).count();
    let pending: Vec<&DirectiveView> = all_pending.iter().copied().filter(|view| !route_only(view)).collect();
    let routed_in = pending.iter().filter(|view| !view.routed_by.is_empty()).count();
    let import_only =
        !pending.is_empty() && pending.iter().all(|view| matches!(view.source, DirectiveSource::Import { .. }));
    let text = if import_only {
        format!("Import {} directives: {}", pending.len(), project.title)
    } else {
        format!("Hand-off contents: {}", project.title)
    };
    let legacy = pending.iter().filter(|view| view.migration_choice).count();
    let new = pending.iter().filter(|view| !view.migration_choice && view.supersedes.is_empty()).count();
    let changed = pending.len() - legacy - new;
    let replaced: BTreeSet<&str> =
        pending.iter().copied().flat_map(|view| view.supersedes.iter().map(String::as_str)).collect();
    let agent = pending
        .iter()
        .filter(|view| {
            (view.status == DirectiveStatus::Proposed || view.unapproved())
                && !matches!(view.source, DirectiveSource::Import { .. })
        })
        .count();
    let earliest = pending
        .iter()
        .filter(|view| view.provisional)
        .map(|view| view.created_at.saturating_add(limits::AUTO_CONFIRM_MS))
        .min();
    let mut facts = Vec::new();
    if new > 0 {
        facts.push(fact(CARD_FACT_NEW, new));
    }
    if !replaced.is_empty() {
        facts.push(fact(CARD_FACT_DROPPED, replaced.len()));
    }
    if changed > 0 {
        facts.push(fact(CARD_FACT_CHANGED, changed));
    }
    if agent > 0 {
        facts.push(fact(CARD_FACT_AGENT_PROPOSALS, agent));
    }
    if legacy > 0 {
        facts.push(fact(CARD_FACT_LEGACY_RULES, legacy));
    }
    if routes > 0 {
        facts.push(fact(CARD_FACT_ROUTE_PROPOSALS, routes));
    }
    if routed_in > 0 {
        facts.push(fact(CARD_FACT_ROUTED_IN, routed_in));
    }
    if let Some(at) = earliest {
        facts.push(fact(CARD_FACT_AUTO_CONFIRMS_AT, at));
    }
    facts.truncate(MAX_FACTS);
    (truncate_chars(&text, user_action_limits::MAX_REQUEST_TEXT_CHARS), facts)
}

fn requests_with_key<'a>(requests: &'a [UserActionRequestView], key: &str) -> Vec<&'a UserActionRequestView> {
    requests.iter().filter(|request| request.dedupe_key.as_deref() == Some(key)).collect()
}

/// The open request the dedupe fold keeps (a duplicate resolves with it).
fn canonical_open<'a>(existing: &[&'a UserActionRequestView]) -> Option<&'a UserActionRequestView> {
    existing
        .iter()
        .copied()
        .filter(|request| request.is_open())
        .min_by(|a, b| (a.deduped, a.created_at, &a.id).cmp(&(b.deduped, b.created_at, &b.id)))
}

/// The newest request with the key, whatever its state.
fn latest<'a>(existing: &[&'a UserActionRequestView]) -> Option<&'a UserActionRequestView> {
    existing.iter().copied().max_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)))
}

/// The project a directive request belongs to, from its dedupe key.
fn keyed_project(request: &UserActionRequestView) -> Option<&str> {
    let key = request.dedupe_key.as_deref()?;
    [DIRECTIVE_CARD_KEY_PREFIX, DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX, DIRECTIVE_LAPSED_NOTICE_PREFIX]
        .iter()
        .find_map(|prefix| key.strip_prefix(*prefix))
}

/// A person (not this reconciler) closed the card, and every pending row was
/// created at or before that moment: they have seen these rows.
fn suppressed_by_user(card: &UserActionRequestView, pending: &[&DirectiveView]) -> bool {
    let Some(resolution) = &card.resolution else { return false };
    resolution.by.kind != WorkOutlineActorKind::System && pending.iter().all(|row| row.created_at <= resolution.at)
}

/// What the registry should hold for every project of the Space.
pub fn plan(input: &Inputs<'_>) -> Vec<Step> {
    let mut ids: BTreeSet<String> = input.projects.iter().map(|project| project.id.clone()).collect();
    for request in input.requests {
        if let Some(project) = keyed_project(request) {
            ids.insert(project.to_owned());
        }
    }
    let mut steps = Vec::new();
    for id in &ids {
        let info = input.projects.iter().find(|project| project.id == *id);
        plan_card(input, id, info, &mut steps);
        plan_notice(input, id, info, NoticeKind::AutoConfirm, &mut steps);
        plan_notice(input, id, info, NoticeKind::Lapsed, &mut steps);
    }
    steps
}

fn plan_card(input: &Inputs<'_>, project: &str, info: Option<&ProjectInfo>, steps: &mut Vec<Step>) {
    let key = format!("{DIRECTIVE_CARD_KEY_PREFIX}{project}");
    let existing = requests_with_key(input.requests, &key);
    let open = canonical_open(&existing);
    let Some(info) = info else {
        // Archived or removed: the card closes and nothing new is raised.
        if let Some(card) = open {
            steps.push(Step::Resolve { request_id: card.id.clone(), note: PROJECT_GONE_NOTE });
        }
        return;
    };
    let pending = pending_rows(input.views, project, info.auto_accept);
    match open {
        Some(card) if pending.is_empty() => {
            steps.push(Step::Resolve { request_id: card.id.clone(), note: NO_PENDING_NOTE });
        }
        Some(card) => {
            let (text, facts) = card_content(info, &pending);
            let draft = Draft {
                project: project.to_owned(),
                key,
                kind: UserActionKind::Review,
                text,
                facts,
                operation_id: String::new(),
            };
            push_update(card, draft, steps);
        }
        None if pending.is_empty() => {}
        None => {
            let previous = latest(&existing);
            if previous.is_some_and(|card| suppressed_by_user(card, &pending)) {
                return;
            }
            let (text, facts) = card_content(info, &pending);
            let operation_id =
                card_operation_id(input.space_id, project, &pending, previous.map(|card| card.id.as_str()));
            steps.push(Step::Create(Draft {
                project: project.to_owned(),
                key,
                kind: UserActionKind::Review,
                text,
                facts,
                operation_id,
            }));
        }
    }
}

/// An update only when the content differs from the open request's. Its
/// operation id only has to be valid: updates have no operation ledger.
fn push_update(card: &UserActionRequestView, mut draft: Draft, steps: &mut Vec<Step>) {
    let hash = draft.hash();
    if content_hash(&card.text, &card.facts, card.priority) == hash {
        return;
    }
    draft.operation_id = derived_id("directive-update", &[card.id.as_str(), hash.as_str()]);
    steps.push(Step::Update { request_id: card.id.clone(), draft });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeKind {
    AutoConfirm,
    Lapsed,
}

impl NoticeKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::AutoConfirm => DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX,
            Self::Lapsed => DIRECTIVE_LAPSED_NOTICE_PREFIX,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::AutoConfirm => "autoconfirm",
            Self::Lapsed => "lapsed",
        }
    }
}

/// When `view` confirmed itself or lapsed, if it did. A row a person approved
/// or rejected has neither (the resolver reads it as reviewed), and with the
/// project's rule on a row citing the user raises no auto-confirm notice.
fn notice_event(view: &DirectiveView, kind: NoticeKind, auto_accept: bool) -> Option<i64> {
    match kind {
        NoticeKind::AutoConfirm => {
            if auto_accept || view.review.is_some() {
                return None;
            }
            view.auto_confirmed_at
        }
        NoticeKind::Lapsed => {
            let lapsed = matches!(
                &view.status,
                DirectiveStatus::Rejected { reason } if reason.as_deref() == Some(UNREVIEWED_REASON)
            );
            (lapsed && view.rejection.is_none()).then(|| view.created_at.saturating_add(limits::UNREVIEWED_EXPIRY_MS))
        }
    }
}

fn label_list(labels: &[&str]) -> String {
    if labels.len() <= MAX_NOTICE_LABELS {
        return labels.join(", ");
    }
    format!("{} and {} more", labels[..MAX_NOTICE_LABELS].join(", "), labels.len() - MAX_NOTICE_LABELS)
}

fn notice_text(kind: NoticeKind, labels: &[&str]) -> String {
    let text = match (kind, labels.len()) {
        (NoticeKind::AutoConfirm, 1) => format!("{} confirmed itself after 24 hours", labels[0]),
        (NoticeKind::AutoConfirm, _) => format!("{} confirmed themselves after 24 hours", label_list(labels)),
        (NoticeKind::Lapsed, 1) => format!("1 proposed directive lapsed unreviewed: {}", labels[0]),
        (NoticeKind::Lapsed, count) => format!("{count} proposed directives lapsed unreviewed: {}", label_list(labels)),
    };
    truncate_chars(&text, user_action_limits::MAX_REQUEST_TEXT_CHARS)
}

/// One keyed notice per project and kind. The events it lists are the ones
/// after the last resolution of the key (by anyone); an open notice is
/// updated in place, and one a person closed returns only for a newer event.
fn plan_notice(input: &Inputs<'_>, project: &str, info: Option<&ProjectInfo>, kind: NoticeKind, steps: &mut Vec<Step>) {
    let key = format!("{}{project}", kind.prefix());
    let existing = requests_with_key(input.requests, &key);
    let open = canonical_open(&existing);
    let Some(info) = info else {
        if let Some(notice) = open {
            steps.push(Step::Resolve { request_id: notice.id.clone(), note: PROJECT_GONE_NOTE });
        }
        return;
    };
    let resolved_at = existing
        .iter()
        .filter_map(|request| request.resolution.as_ref().map(|resolution| resolution.at))
        .max()
        .unwrap_or(i64::MIN);
    let mut events: Vec<(i64, &str)> = input
        .views
        .iter()
        .filter(|view| in_project_set(view, Some(project)))
        .filter_map(|view| notice_event(view, kind, info.auto_accept).map(|at| (at, view.label.as_str())))
        .filter(|(at, _)| *at > resolved_at && *at <= input.now_ms)
        .collect();
    if events.is_empty() {
        return;
    }
    events.sort();
    let labels: Vec<&str> = events.iter().map(|(_, label)| *label).collect();
    let draft = Draft {
        project: project.to_owned(),
        key,
        kind: UserActionKind::Notice,
        text: notice_text(kind, &labels),
        facts: Vec::new(),
        operation_id: String::new(),
    };
    match open {
        Some(notice) => push_update(notice, draft, steps),
        None => {
            let previous = latest(&existing).map(|notice| notice.id.as_str());
            let operation_id = notice_operation_id(kind, input.space_id, project, &events, previous);
            steps.push(Step::Create(Draft { operation_id, ..draft }));
        }
    }
}

/// The earliest instant a provisional row confirms itself, a proposal lapses
/// or a row's `At` expiry passes, in epoch milliseconds.
pub fn next_deadline(views: &[DirectiveView]) -> Option<i64> {
    views
        .iter()
        .filter_map(|view| {
            let own = match &view.status {
                DirectiveStatus::Active if view.provisional => Some(view.created_at.saturating_add(limits::AUTO_CONFIRM_MS)),
                DirectiveStatus::Proposed => Some(view.created_at.saturating_add(limits::UNREVIEWED_EXPIRY_MS)),
                _ => None,
            };
            let expiry = match (&view.status, &view.expires_when) {
                (DirectiveStatus::Active | DirectiveStatus::Proposed, Some(DirectiveExpiry::At { at })) => Some(*at),
                _ => None,
            };
            own.into_iter().chain(expiry).min()
        })
        .min()
}

/// How long the loop sleeps: until the next deadline (just after it), at most
/// five minutes, at least a second.
fn sleep_for(next_deadline_ms: Option<i64>, now_ms: i64) -> Duration {
    let until = next_deadline_ms.map(|at| at.saturating_sub(now_ms).saturating_add(DEADLINE_SLACK_MS));
    let ms = until.map_or(TICK_MS, |ms| ms.min(TICK_MS)).max(1_000);
    Duration::from_millis(u64::try_from(ms).unwrap_or(1_000))
}

// ── writing ─────────────────────────────────────────────────────────────────

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub created: usize,
    pub updated: usize,
    pub resolved: usize,
    /// Writes the registry refused (the project moved on first).
    pub failed: usize,
    /// The earliest instant a pending row changes by the clock alone.
    pub next_deadline_ms: Option<i64>,
}

impl Report {
    pub fn writes(&self) -> usize {
        self.created + self.updated + self.resolved
    }

    fn absorb(&mut self, other: &Report) {
        self.created += other.created;
        self.updated += other.updated;
        self.resolved += other.resolved;
        self.failed += other.failed;
        self.next_deadline_ms = match (self.next_deadline_ms, other.next_deadline_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
}

/// What the last clean pass of each Space read: when the outline inputs and
/// the resolved rows are the same, the plan is too, so a registry change that
/// touches neither (a heartbeat, a transcript append) costs no read of the
/// outline.
#[derive(Default)]
pub struct Seen(HashMap<String, SeenSpace>);

/// One Space's read inputs and the rows resolved from them.
type SeenSpace = ((u64, u64, bool), Vec<DirectiveView>);

fn system_actor(workspace: &WorkspaceHost) -> WorkOutlineActor {
    WorkOutlineActor {
        kind: WorkOutlineActorKind::System,
        device_id: workspace.device_id().to_owned(),
        chat_id: None,
        message_id: None,
    }
}

struct Applied {
    report: Report,
    /// Creates the registry answered with `OperationConflict`: the request
    /// already exists with other content.
    conflicts: usize,
    /// Creates left out because the round did not allow them.
    skipped: usize,
}

fn write(workspace: &WorkspaceHost, mutation: WorkOutlineMutation) -> Result<(), mast_proto::work_outline::WorkOutlineError> {
    workspace.work_outline_mutate(&mutation, &system_actor(workspace), &[]).map(|_| ())
}

/// Run the steps as the system actor of this device. A create the registry
/// answers with `OperationConflict` counts as already created: the caller
/// reads again and updates it.
fn apply(workspace: &WorkspaceHost, steps: &[Step], allow_create: bool) -> Applied {
    let mut applied = Applied { report: Report::default(), conflicts: 0, skipped: 0 };
    for step in steps {
        match step {
            Step::Create(draft) => {
                if !allow_create {
                    applied.skipped += 1;
                    continue;
                }
                match write(workspace, WorkOutlineMutation::CreateUserActionRequest(draft.params())) {
                    Ok(()) => applied.report.created += 1,
                    Err(error) if error.code == WorkOutlineErrorCode::OperationConflict => applied.conflicts += 1,
                    Err(error) => {
                        applied.report.failed += 1;
                        tracing::debug!(project = %draft.project, message = %error.message, "directive card not created");
                    }
                }
            }
            Step::Update { request_id, draft } => {
                let mutation = WorkOutlineMutation::UpdateUserActionRequest(UpdateUserActionRequestParams {
                    user_action_request_id: request_id.clone(),
                    request: draft.params(),
                });
                match write(workspace, mutation) {
                    Ok(()) => applied.report.updated += 1,
                    Err(error) => {
                        applied.report.failed += 1;
                        tracing::debug!(project = %draft.project, message = %error.message, "directive card not updated");
                    }
                }
            }
            Step::Resolve { request_id, note } => {
                let mutation = WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
                    outcome: Some("done".to_owned()),
                    values: None,
                    via: None,
                    user_action_request_id: request_id.clone(),
                    note: Some((*note).to_owned()),
                    answer: None,
                    operation_id: derived_id("directive-resolve", &[request_id.as_str()]),
                });
                match write(workspace, mutation) {
                    Ok(()) => applied.report.resolved += 1,
                    Err(error) => {
                        applied.report.failed += 1;
                        tracing::debug!(request = %request_id, message = %error.message, "directive request not resolved");
                    }
                }
            }
        }
    }
    applied
}

/// The live projects and the requests of a Space, or `None` while the Space
/// has not synced (an empty outline then means "not heard yet").
fn read_outline(workspace: &WorkspaceHost, space_id: &str) -> Option<(Vec<ProjectInfo>, Vec<UserActionRequestView>)> {
    let inputs = workspace.work_outline_inputs(space_id);
    let snapshot = mast_doc::materialize_work_outline(space_id, &inputs);
    if !snapshot.available || !snapshot.synced {
        return None;
    }
    let projects = snapshot
        .items
        .iter()
        .filter(|item| item.is_project && item.archived_at.is_none())
        .map(|item| ProjectInfo { id: item.id.clone(), title: item.title.clone(), auto_accept: item.directive_auto_accept })
        .collect();
    Some((projects, snapshot.user_action_requests))
}

/// Bring one Space's cards and notices to what its ledger says. Blocking.
pub fn reconcile_card_space(workspace: &WorkspaceHost, space_id: &str, now_ms: i64) -> Report {
    reconcile_with(workspace, space_id, now_ms, &mut Seen::default())
}

fn reconcile_with(workspace: &WorkspaceHost, space_id: &str, now_ms: i64, seen: &mut Seen) -> Report {
    let mut report = Report::default();
    let views = workspace.directive_views(space_id, now_ms);
    if views.is_empty() {
        return report;
    }
    report.next_deadline_ms = next_deadline(&views);
    let marker = workspace.work_outline_inputs_marker(space_id);
    if seen.0.get(space_id).is_some_and(|(last, rows)| *last == marker && *rows == views) {
        return report;
    }
    // A create that meets `OperationConflict` means the request exists with
    // other content: read again and update it. Creating is not retried.
    // The Space is only remembered as clean when the last round had nothing
    // left to do: a create that was skipped or failed must run again.
    let mut settled = false;
    for round in 0..2 {
        let Some((projects, requests)) = read_outline(workspace, space_id) else { return report };
        let steps = plan(&Inputs { space_id, views: &views, projects: &projects, requests: &requests, now_ms });
        if steps.is_empty() {
            settled = true;
            break;
        }
        let applied = apply(workspace, &steps, round == 0);
        report.absorb(&applied.report);
        settled = applied.skipped == 0 && applied.report.failed == 0;
        if applied.conflicts == 0 {
            break;
        }
    }
    if settled && report.writes() == 0 && report.failed == 0 {
        seen.0.insert(space_id.to_owned(), (marker, views));
    }
    report
}

/// One pass over every Space. Blocking: call it from `spawn_blocking`.
pub fn run_pass(workspace: &WorkspaceHost, now_ms: i64, seen: &mut Seen) -> Report {
    let mut total = Report::default();
    if crate::work_outline::writes_disabled() {
        return total;
    }
    let Ok(spaces) = workspace.read_spaces() else { return total };
    for space in spaces {
        // The host migrates the Space's ledger to v2 first (T5); a no-op
        // once nothing is left on the first model.
        super::migrate::run_space(workspace, &space.id, &space.device_id, now_ms);
        // Then it keeps every dated lapse on the configured lifetime (T15).
        super::lapse::run_space(workspace, &space.id, &space.device_id, now_ms);
        let report = reconcile_with(workspace, &space.id, now_ms, seen);
        total.absorb(&report);
    }
    total
}

/// A user review (Accept, Accept all, Accept David's only, Undo, Reject),
/// then the card of its Space brought up to date in the same call (D-118
/// F6): the user sees the card change at once, not after the loop's
/// debounce. The ledger is resolved off the registry lock first (F7); the
/// card resolves the ledger after the review's commit once, and the loop's
/// later pass finds that resolve cached. Blocking.
pub fn review_and_reconcile(
    service: &crate::work_outline::WorkOutlineService,
    workspace: &WorkspaceHost,
    params: &mast_proto::directives::ReviewDirectivesParams,
    now_ms: i64,
) -> Result<(mast_proto::WorkOutlineMutateReply, Report), mast_proto::WorkOutlineError> {
    workspace.directive_views_shared(&params.space_id, now_ms);
    let reply = service.mutate(&WorkOutlineMutation::ReviewDirectives(Box::new(params.clone())))?;
    let report = if crate::work_outline::writes_disabled() {
        Report::default()
    } else {
        reconcile_card_space(workspace, &params.space_id, now_ms)
    };
    Ok((reply, report))
}

// ── the loop ────────────────────────────────────────────────────────────────

/// Run the pass at startup, on every registry change (debounced), and when the
/// next auto-confirm or lapse instant arrives (at most every five minutes),
/// until `cancel` fires. One pass at a time; the card's own writes are
/// registry changes, and the pass they cause writes nothing.
pub fn spawn(workspace: WorkspaceHost, cancel: tokio_util::sync::CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut changes = workspace.watch_changes();
        let mut seen = Seen::default();
        loop {
            let pass_workspace = workspace.clone();
            let now = chrono::Utc::now().timestamp_millis();
            let handle = tokio::task::spawn_blocking(move || {
                let report = run_pass(&pass_workspace, now, &mut seen);
                (report, seen)
            });
            let next_deadline = match handle.await {
                Ok((report, returned)) => {
                    seen = returned;
                    if report.writes() > 0 || report.failed > 0 {
                        tracing::debug!(?report, "directive card reconcile");
                    }
                    report.next_deadline_ms
                }
                Err(error) => {
                    tracing::warn!(%error, "directive card reconcile panicked");
                    seen = Seen::default();
                    None
                }
            };
            let wait = sleep_for(next_deadline, chrono::Utc::now().timestamp_millis());
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(DEBOUNCE) => {}
                    }
                    let _ = changes.borrow_and_update();
                }
            }
        }
    })
}

#[cfg(test)]
mod tests;
