//! Directive ledger rows (instruction supersession, IS-T1): `directives`,
//! `directiveCopies` and `directiveSetRevisions`.
//!
//! Mechanism layer, same write rules as the other outline kinds
//! (create-if-absent that never revives a tombstone, `update` ops without
//! immutable fields, clock observation, size gate, one batch per logical
//! mutation):
//!
//! - directives: id `derive_id(operationId, "directive")`; `spaceId`,
//!   `projectItemId`, `seq`, `scope`, `kind`, `topic`, `text`, `source`,
//!   `supersedes`, `expiresWhen`, `rationale`, `createdBy`, `createdAt` and
//!   `inputsHash` are written once. `approval`, `rejection` and `expiry` are
//!   ONE last-writer-wins field each; the status is derived at read time by
//!   [`mast_proto::directives::resolve_directives`] (an approval beats any
//!   rejection, so concurrent reviews converge to approved).
//! - copies and set revisions are immutable rows (`derive_id(operationId,
//!   "directiveCopy" / "directiveSetRevision")`).
//!
//! Only a user actor writes `approval`, `rejection` or `seen`; the system
//! writes only `expiry` and set revisions; agents propose and record copies.
//! The engine verifies a `userMessage` source before an agent's proposal gets
//! here; this layer only checks that the cited Chat is the agent's own.
//!
//! New rows are ledger v2 (`ledgerVersion: 2`): kinds focus, task, override
//! and decision; the lapse is stored in `expiresWhen` (written at creation,
//! rewritten by an approval, Renew or a user-set time) so older peers agree
//! on the date. `expiresWhen` is otherwise written once.
//!
//! Routing (T16, [`routing`]): a user's `move` re-scopes a row in place:
//! `scope`, `projectItemId`, `expiresWhen` and `lapseBasis` are rewritten
//! and `routedBy` grows by one step. `routeProposal` is ONE last-writer-wins
//! field (a Manager writes it, the user resolves it).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mast_proto::directives::{
    CopyRetirement, DirectiveAcceptScope, DirectiveCopy, DirectiveCopyKind,
    DirectiveDecisionAction, DirectiveExpiry, DirectiveKind, DirectiveOverrides, DirectiveRecord,
    DirectiveScope, DirectiveScopeKind,
    DirectiveSetRevision, DirectiveSource, DirectiveView,
    DismissDirectiveCopyParams, ExpireDirectiveParams, ProposeDirectiveParams,
    RecordDirectiveCopyParams, RecordDirectiveSetRevisionParams, RetireDirectiveCopyParams,
    LEDGER_VERSION_2, RetirementOutcome, ReviewDirectivesParams, current_entries, default_lapse_for, effective_expiry,
    in_project_set, label_for, old_reader_safe_at, renewed_lapse_for, LapseBasis,
    limits as dlimits, resolution_window, resolve_directives, retire_target, roles as droles, set_hash,
    supersedes_cycle,
};
use mast_proto::work_outline::{SetDirectiveAutoAcceptParams, WorkItemStatus, WorkOutlineActorKind};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::materialize::{actor_field, i64_field, str_field};
use super::*;

pub const KIND_DIRECTIVES: &str = "directives";
pub const KIND_DIRECTIVE_COPIES: &str = "directiveCopies";
pub const KIND_DIRECTIVE_SET_REVISIONS: &str = "directiveSetRevisions";

/// Work-items row field holding the recent `setDirectiveAutoAccept` operation ids.
const AUTO_ACCEPT_OPS_FIELD: &str = "directiveAutoAcceptOps";
const KEEP_AUTO_ACCEPT_OPS: usize = 16;

/// The resolved directive ledger of each Space (D-118 F5). Kept on the
/// registry replica; every read path shares one resolve per change.
#[derive(Default)]
pub struct DirectiveLedgerCache {
    spaces: std::sync::Mutex<HashMap<String, ResolvedLedger>>,
    resolves: AtomicU64,
}

/// What [`RegistryDoc::directive_ledger_inputs`] copied out of the registry.
#[derive(Debug, Clone)]
pub struct DirectiveLedgerInputs {
    ledger_generation: u64,
    items_generation: u64,
    completed: BTreeSet<String>,
    copies: Vec<DirectiveCopy>,
    records: Vec<DirectiveRecord>,
}

impl DirectiveLedgerInputs {
    /// Resolve at `now_ms`; needs no registry access.
    pub fn resolve(self, now_ms: i64) -> ResolvedLedger {
        let views = resolve_directives(&self.records, &self.copies, &self.completed, now_ms);
        let (from, until) = resolution_window(&self.records, now_ms);
        ResolvedLedger {
            ledger_generation: self.ledger_generation,
            items_generation: self.items_generation,
            completed: self.completed,
            from,
            until,
            views: Arc::new(views),
        }
    }
}

/// One Space's resolved views and what they were resolved from.
#[derive(Debug, Clone)]
pub struct ResolvedLedger {
    ledger_generation: u64,
    items_generation: u64,
    completed: BTreeSet<String>,
    from: i64,
    until: i64,
    pub views: Arc<Vec<DirectiveView>>,
}

fn unauthorized(message: impl Into<String>) -> WorkOutlineError {
    WorkOutlineError::unauthorized(message)
}

fn field<T: DeserializeOwned>(row: &RegistryRow, key: &str) -> Option<T> {
    row.fields
        .get(key)
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

/// One `directives` row, every field decoded on its own (an unreadable
/// field degrades to its default instead of dropping the row).
fn decode_directive(row: &RegistryRow) -> Option<DirectiveRecord> {
    Some(DirectiveRecord {
        id: row.id.clone(),
        space_id: str_field(row, "spaceId").filter(|s| !s.is_empty())?,
        project_item_id: str_field(row, "projectItemId"),
        seq: field(row, "seq").unwrap_or(0),
        scope: field(row, "scope").unwrap_or_default(),
        kind: field(row, "kind").unwrap_or(DirectiveKind::Unknown),
        topic: str_field(row, "topic").unwrap_or_default(),
        text: str_field(row, "text").unwrap_or_default(),
        source: field(row, "source").unwrap_or_default(),
        supersedes: field(row, "supersedes").unwrap_or_default(),
        expires_when: field(row, "expiresWhen"),
        rationale: str_field(row, "rationale"),
        created_by: actor_field(row, "createdBy"),
        created_at: i64_field(row, "createdAt").unwrap_or(0),
        approval: field(row, "approval"),
        rejection: field(row, "rejection"),
        expiry: field(row, "expiry"),
        ledger_version: field(row, "ledgerVersion").unwrap_or(0),
        overrides: field(row, "overrides"),
        seen: field(row, "seen"),
        lapse_basis: field(row, "lapseBasis"),
        routed_by: field(row, "routedBy").unwrap_or_default(),
        routing_reason: str_field(row, "routingReason"),
        route_proposal: field(row, "routeProposal"),
    })
}

/// The `expiresWhen` and `lapseBasis` an approval at `now_ms` writes on a
/// ledger-v2 row, or `None` to leave them: the user's time when given (an
/// explicit date), else the default lapse from approval when the row was not
/// approved before: the resolved `lifetime_ms` (T15), 24 hours for an
/// override. An item-scoped row keeps `itemCompleted`, a `commitLanded` row
/// its commit.
fn approval_lapse(
    record: &DirectiveRecord,
    was_approved: bool,
    user_at: Option<i64>,
    now_ms: i64,
    lifetime_ms: i64,
) -> Outcome<Option<BTreeMap<String, Value>>> {
    if !record.is_v2() {
        if user_at.is_some() {
            return Err(invalid("Only a current-model directive takes a lapse time"));
        }
        return Ok(None);
    }
    if let Some(at) = user_at {
        if at <= now_ms {
            return Err(invalid("A lapse time must be in the future"));
        }
        let at = old_reader_safe_at(record.kind, &record.scope, record.created_at, Some(now_ms), at);
        return Ok(Some(lapse_fields(&DirectiveExpiry::At { at }, Some(&LapseBasis::Explicit))));
    }
    if was_approved
        || matches!(
            record.expires_when,
            Some(DirectiveExpiry::ItemCompleted { .. } | DirectiveExpiry::CommitLanded { .. })
        )
    {
        return Ok(None);
    }
    let lapse = match default_lapse_for(record.kind, &record.scope, true, now_ms, lifetime_ms) {
        DirectiveExpiry::At { at } => DirectiveExpiry::At {
            at: old_reader_safe_at(record.kind, &record.scope, record.created_at, Some(now_ms), at),
        },
        other => other,
    };
    let basis = lifetime::default_basis(record.kind, &lapse, now_ms);
    Ok(Some(lapse_fields(&lapse, basis.as_ref())))
}

/// The `expiresWhen` (and `lapseBasis`, when given) fields of a lapse.
fn lapse_fields(lapse: &DirectiveExpiry, basis: Option<&LapseBasis>) -> BTreeMap<String, Value> {
    let mut fields =
        BTreeMap::from([("expiresWhen".to_owned(), serde_json::to_value(lapse).unwrap_or(Value::Null))]);
    if let Some(basis) = basis {
        fields.insert("lapseBasis".to_owned(), lifetime::basis_value(basis));
    }
    fields
}

fn decode_copy(row: &RegistryRow) -> Option<DirectiveCopy> {
    Some(DirectiveCopy {
        id: row.id.clone(),
        directive_id: str_field(row, "directiveId")?,
        kind: field(row, "kind").unwrap_or(DirectiveCopyKind::Unknown),
        locator: str_field(row, "locator").unwrap_or_default(),
        device_id: str_field(row, "deviceId"),
        hash: str_field(row, "hash"),
        retired_at: i64_field(row, "retiredAt"),
        retirement: field(row, "retirement"),
        state: Default::default(),
        recorded_by: actor_field(row, "recordedBy"),
        recorded_at: i64_field(row, "recordedAt").unwrap_or(0),
    })
}

fn decode_set_revision(row: &RegistryRow) -> Option<DirectiveSetRevision> {
    Some(DirectiveSetRevision {
        id: row.id.clone(),
        space_id: str_field(row, "spaceId")?,
        project_item_id: str_field(row, "projectItemId"),
        generation: field(row, "generation").unwrap_or(0),
        entries: field(row, "entries").unwrap_or_default(),
        hash: str_field(row, "hash").unwrap_or_default(),
        approved_by: actor_field(row, "approvedBy"),
        approved_at: i64_field(row, "approvedAt"),
        holder_chat_id: str_field(row, "holderChatId"),
        created_by: actor_field(row, "createdBy"),
        created_at: i64_field(row, "createdAt").unwrap_or(0),
        reason: str_field(row, "reason"),
    })
}

fn check_topic(topic: &str) -> Outcome<()> {
    if topic.chars().count() > dlimits::MAX_TOPIC_CHARS {
        return Err(err(
            WorkOutlineErrorCode::LimitExceeded,
            format!("The topic is limited to {} characters", dlimits::MAX_TOPIC_CHARS),
        ));
    }
    let valid = topic
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    if !valid {
        return Err(invalid("A topic is a lowercase slug such as cargo.slots"));
    }
    Ok(())
}

fn check_directive_text(text: &str) -> Outcome<()> {
    check_text("The directive text", text, dlimits::MAX_TEXT_CHARS, true)
}

fn is_hex(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl RegistryDoc {
    // ── reads ──────────────────────────────────────────────────────────────

    /// The stored directive rows of `space_id`.
    pub fn directive_records(&self, space_id: &str) -> Vec<DirectiveRecord> {
        self.overlay_rows(KIND_DIRECTIVES)
            .iter()
            .filter_map(decode_directive)
            .filter(|r| r.space_id == space_id)
            .collect()
    }

    /// The copy rows of `space_id`'s directives.
    pub fn directive_copies(&self, space_id: &str) -> Vec<DirectiveCopy> {
        let ids: BTreeSet<String> =
            self.directive_records(space_id).into_iter().map(|r| r.id).collect();
        self.overlay_rows(KIND_DIRECTIVE_COPIES)
            .iter()
            .filter_map(decode_copy)
            .filter(|c| ids.contains(&c.directive_id))
            .collect()
    }

    /// The set revisions of `space_id`, oldest generation first.
    pub fn directive_set_revisions(&self, space_id: &str) -> Vec<DirectiveSetRevision> {
        let mut revisions: Vec<DirectiveSetRevision> = self
            .overlay_rows(KIND_DIRECTIVE_SET_REVISIONS)
            .iter()
            .filter_map(decode_set_revision)
            .filter(|r| r.space_id == space_id)
            .collect();
        revisions.sort_by(|a, b| (a.generation, a.created_at, &a.id).cmp(&(b.generation, b.created_at, &b.id)));
        revisions
    }

    /// Ids of `space_id`'s completed work items (the `itemCompleted` expiry).
    pub fn completed_work_items(&self, space_id: &str) -> BTreeSet<String> {
        self.outline_tree(space_id)
            .items
            .values()
            .filter(|item| item.status == WorkItemStatus::Completed)
            .map(|item| item.id.clone())
            .collect()
    }

    /// `space_id`'s directives resolved at `now_ms`.
    pub fn directive_views(&self, space_id: &str, now_ms: i64) -> Vec<DirectiveView> {
        self.directive_views_shared(space_id, now_ms).as_ref().clone()
    }

    /// [`Self::directive_views`] without the copy: the cached resolve when it
    /// still holds, else one resolve here, cached for the next read.
    pub fn directive_views_shared(&self, space_id: &str, now_ms: i64) -> Arc<Vec<DirectiveView>> {
        if let Some(views) = self.cached_directive_views(space_id, now_ms) {
            return views;
        }
        let resolved = self.directive_ledger_inputs(space_id).resolve(now_ms);
        let views = resolved.views.clone();
        self.store_resolved_ledger(space_id, resolved);
        views
    }

    /// The generations a resolved ledger depends on: the directive and copy
    /// rows, and the work items (for completed items).
    fn directive_ledger_generations(&self) -> (u64, u64) {
        (
            self.kinds_generation(&[KIND_DIRECTIVES, KIND_DIRECTIVE_COPIES]),
            self.kinds_generation(&[KIND_WORK_ITEMS]),
        )
    }

    /// The cached resolve of `space_id` when it holds at `now_ms`: no
    /// directive or copy row changed since, the completed items are the same,
    /// and `now_ms` is inside its resolver window.
    pub fn cached_directive_views(&self, space_id: &str, now_ms: i64) -> Option<Arc<Vec<DirectiveView>>> {
        let (ledger, items) = self.directive_ledger_generations();
        let mut spaces = self.directive_cache.spaces.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = spaces.get_mut(space_id)?;
        if entry.ledger_generation != ledger || now_ms < entry.from || now_ms >= entry.until {
            return None;
        }
        if entry.items_generation != items {
            // Work items changed: the resolve still holds when no item
            // completed or reopened.
            if self.completed_work_items(space_id) != entry.completed {
                return None;
            }
            entry.items_generation = items;
        }
        Some(entry.views.clone())
    }

    /// Everything resolving `space_id`'s ledger reads, copied out so the
    /// caller can resolve without holding the registry (D-118 F7).
    pub fn directive_ledger_inputs(&self, space_id: &str) -> DirectiveLedgerInputs {
        let (ledger_generation, items_generation) = self.directive_ledger_generations();
        let records = self.directive_records(space_id);
        let ids: BTreeSet<&str> = records.iter().map(|r| r.id.as_str()).collect();
        let copies = self
            .overlay_rows(KIND_DIRECTIVE_COPIES)
            .iter()
            .filter_map(decode_copy)
            .filter(|c| ids.contains(c.directive_id.as_str()))
            .collect();
        DirectiveLedgerInputs {
            ledger_generation,
            items_generation,
            completed: self.completed_work_items(space_id),
            copies,
            records,
        }
    }

    /// Keep `resolved` as `space_id`'s cached ledger, unless a row it read
    /// changed while it was resolved elsewhere (then it is dropped).
    pub fn store_resolved_ledger(&self, space_id: &str, resolved: ResolvedLedger) {
        self.directive_cache.resolves.fetch_add(1, Ordering::Relaxed);
        let (ledger, _) = self.directive_ledger_generations();
        if resolved.ledger_generation != ledger {
            return;
        }
        let mut spaces = self.directive_cache.spaces.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        spaces.insert(space_id.to_owned(), resolved);
    }

    /// How many times a ledger was resolved into the cache (a test hook for
    /// the D-118 budget: at most one resolve per change).
    pub fn directive_resolve_count(&self) -> u64 {
        self.directive_cache.resolves.load(Ordering::Relaxed)
    }

    /// The nearest project (an `isProject` item) at or above `work_item_id`.
    pub fn project_of_item(&self, space_id: &str, work_item_id: &str) -> Option<String> {
        let tree = self.outline_tree(space_id);
        let mut current = Some(work_item_id.to_owned());
        let mut seen = BTreeSet::new();
        while let Some(id) = current {
            if !seen.insert(id.clone()) {
                return None;
            }
            if tree.items.get(&id).is_some_and(|item| item.is_project) {
                return Some(id);
            }
            current = tree.parent.get(&id).cloned().flatten();
        }
        None
    }

    /// `item` and its effective ancestors, nearest first (empty for an item
    /// not in the Space).
    pub fn item_ancestry(&self, space_id: &str, item: &str) -> Vec<String> {
        let tree = self.outline_tree(space_id);
        let mut chain = Vec::new();
        let mut current = Some(item.to_owned()).filter(|id| tree.items.contains_key(id));
        while let Some(id) = current {
            if chain.contains(&id) {
                break;
            }
            current = tree.parent.get(&id).cloned().flatten();
            chain.push(id);
        }
        chain
    }

    /// Whether `ancestor` is `item` or one of its effective ancestors.
    pub(super) fn item_or_ancestor(&self, space_id: &str, item: &str, ancestor: &str) -> bool {
        self.item_ancestry(space_id, item).iter().any(|id| id == ancestor)
    }

    fn live_directive(&self, id: &str) -> Outcome<DirectiveRecord> {
        check_id("directive", id)?;
        let row = self
            .overlay_row(KIND_DIRECTIVES, id)
            .ok_or_else(|| not_found("Directive not found"))?;
        decode_directive(&row).ok_or_else(|| invalid("Directive row is malformed"))
    }

    /// `Ok(Some(id))` when `id` is live with the same inputs (a replay),
    /// `Ok(None)` when absent.
    fn created_replay(&self, kind: &str, id: &str, hash: &str, what: &str) -> Outcome<Option<String>> {
        match self.row_state(kind, id) {
            RowState::Live => {
                let stored = self
                    .overlay_row(kind, id)
                    .and_then(|row| row.fields.get("inputsHash").cloned());
                if stored == Some(json!(hash)) {
                    Ok(Some(id.to_owned()))
                } else {
                    Err(err(
                        WorkOutlineErrorCode::OperationConflict,
                        format!("operationId was already used for a different {what}"),
                    ))
                }
            }
            RowState::Tombstoned => Err(not_found(format!("This {what} was deleted"))),
            RowState::Absent => Ok(None),
        }
    }

    // ── mutations ──────────────────────────────────────────────────────────

    /// `proposeDirective`. A user's directive is approved in the same batch.
    pub fn propose_directive(
        &mut self,
        p: &ProposeDirectiveParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        check_directive_text(&p.text)?;
        check_topic(&p.topic)?;
        if p.kind == DirectiveKind::Unknown {
            return Err(invalid("Unknown directive kind"));
        }
        if !p.kind.is_proposable() {
            return Err(invalid(format!(
                "A {} directive can no longer be proposed; use focus, task, override or decision",
                p.kind.as_str()
            )));
        }
        match (p.kind, &p.overrides) {
            (DirectiveKind::Override, None) => {
                return Err(invalid(
                    "An override names what it overrides: one instruction id, or a scope plus the quoted instruction text",
                ));
            }
            (DirectiveKind::Override, Some(_)) | (_, None) => {}
            (_, Some(_)) => return Err(invalid("Only an override directive names what it overrides")),
        }
        if let Some(rationale) = &p.rationale {
            check_text("The rationale", rationale, dlimits::MAX_REASON_CHARS, false)?;
        }
        if let Some(reason) = &p.routing_reason {
            check_text("The routing reason", reason, dlimits::MAX_REASON_CHARS, false)?;
        }
        if p.supersedes.len() > dlimits::MAX_SUPERSEDES {
            return Err(err(
                WorkOutlineErrorCode::LimitExceeded,
                format!("A directive supersedes at most {} others", dlimits::MAX_SUPERSEDES),
            ));
        }
        let id = derive_id(&p.operation_id, droles::DIRECTIVE);
        let hash = inputs_hash(p);
        if let Some(id) = self.created_replay(KIND_DIRECTIVES, &id, &hash, "directive")? {
            return Ok(id);
        }

        let actor_space = match &actor.chat_id {
            Some(chat) if actor.kind == WorkOutlineActorKind::Agent => self
                .chat(chat)
                .ok()
                .flatten()
                .and_then(|c| c.space_id)
                .filter(|s| !s.is_empty()),
            _ => None,
        };
        let (space_id, work_item_id) = match p.scope.scope {
            DirectiveScopeKind::SpaceRoot => {
                if p.scope.work_item_id.is_some() {
                    return Err(invalid("A Space-root directive cannot name a work item"));
                }
                let space = p
                    .space_id
                    .clone()
                    .or_else(|| actor_space.clone())
                    .ok_or_else(|| invalid("A Space-root directive needs a spaceId"))?;
                (space, None)
            }
            DirectiveScopeKind::WorkItem => {
                let item_id = p
                    .scope
                    .work_item_id
                    .as_deref()
                    .ok_or_else(|| invalid("A work-item directive needs a workItemId"))?;
                let item = self.live_item(item_id)?;
                if item.archived() {
                    return Err(err(WorkOutlineErrorCode::Archived, "The work item is archived"));
                }
                if p.space_id.as_ref().is_some_and(|s| *s != item.space_id) {
                    return Err(err(
                        WorkOutlineErrorCode::CrossSpace,
                        "The work item belongs to another Space",
                    ));
                }
                (item.space_id, Some(item_id.to_owned()))
            }
            DirectiveScopeKind::Unknown => return Err(invalid("Unknown directive scope")),
        };
        self.require_space(&space_id)?;
        if actor_space.as_ref().is_some_and(|s| *s != space_id) {
            return Err(err(
                WorkOutlineErrorCode::CrossSpace,
                "The agent's Chat belongs to another Space",
            ));
        }

        // H2: ledger-v2 rows only once every paired device reads them; until
        // then a decision is written as a legacy (v1) row and the new kinds
        // wait.
        let blocking = self.ledger_v2_blocking_devices(now_ms);
        let ledger_v2 = blocking.is_empty();
        if !ledger_v2 && p.kind != DirectiveKind::Decision {
            return Err(invalid(format!(
                "Update Mast on {} to record a {} directive; a decision works now",
                blocking.join(", "),
                p.kind.as_str()
            )));
        }
        let source = self.checked_directive_source(p.source.as_ref(), actor, &space_id)?;
        if let Some(overrides) = &p.overrides {
            self.check_overrides(overrides, &space_id)?;
        }
        let approved_now = actor.kind == WorkOutlineActorKind::User || source.is_user_message();
        // A legacy row has no default lapse (the v1 resolver lapses an
        // unreviewed proposal itself).
        // T15: a dated default lapse follows the lifetime resolved for the
        // directive's item (else the Space, the global setting, 7 days).
        let lifetime = self.directive_lifetime_levels(&space_id, work_item_id.as_deref()).resolved;
        let default_expiry =
            ledger_v2.then(|| default_lapse_for(p.kind, &p.scope, approved_now, now_ms, lifetime.ms));
        if let Some(expiry) = &p.expires_when
            && actor.kind != WorkOutlineActorKind::User
        {
            // D-99 / D-106: only the user sets a lapse beyond the default.
            // M3: an agent's lapse is bounded: its own scope item completing,
            // or a time within the resolved lifetime (T15). A commit may never
            // land, and another item may live for months.
            match expiry {
                _ if p.kind == DirectiveKind::Override => {
                    return Err(unauthorized("The user sets an override's lapse when approving it"));
                }
                DirectiveExpiry::At { at } if *at > now_ms.saturating_add(lifetime.ms) => {
                    return Err(invalid(format!(
                        "An agent's directive lapses within {}; the user can Renew it",
                        lifetime::describe_lifetime(&lifetime)
                    )));
                }
                DirectiveExpiry::At { .. } => {}
                DirectiveExpiry::ItemCompleted { work_item_id }
                    if p.scope.scope == DirectiveScopeKind::WorkItem
                        && p.scope.work_item_id.as_deref() == Some(work_item_id.as_str()) => {}
                DirectiveExpiry::ItemCompleted { .. } => {
                    return Err(invalid(format!(
                        "An agent's directive lapses when its own scope item completes, or within {}",
                        lifetime::describe_lifetime(&lifetime)
                    )));
                }
                DirectiveExpiry::CommitLanded { .. } | DirectiveExpiry::Unknown => {
                    return Err(invalid(format!(
                        "An agent's directive lapses when its own scope item completes, or within {}",
                        lifetime::describe_lifetime(&lifetime)
                    )));
                }
            }
        }
        // An override outranks instructions only with a dated lapse; one tied
        // to an item lapses on its completion through its scope (D-99), so
        // the lapse it carries is always `at`.
        if p.kind == DirectiveKind::Override
            && p.expires_when.as_ref().is_some_and(|e| !matches!(e, DirectiveExpiry::At { .. }))
        {
            return Err(invalid(
                "An override needs an `at` lapse; scope it to the work item to also lapse when the item completes",
            ));
        }
        if let Some(expiry) = &p.expires_when {
            match expiry {
                DirectiveExpiry::ItemCompleted { work_item_id } => {
                    if self.live_item(work_item_id).map(|i| i.space_id).ok().as_deref()
                        != Some(space_id.as_str())
                    {
                        return Err(not_found("The expiry's work item is not in this Space"));
                    }
                }
                DirectiveExpiry::At { at } if *at <= 0 => {
                    return Err(invalid("An expiry time must be a positive timestamp"));
                }
                DirectiveExpiry::At { .. } => {}
                DirectiveExpiry::CommitLanded { sha } if !is_hex(sha, 7, 64) => {
                    return Err(invalid("A commit expiry needs a hex SHA"));
                }
                DirectiveExpiry::CommitLanded { .. } => {}
                DirectiveExpiry::Unknown => return Err(invalid("Unknown expiry condition")),
            }
        }

        let records = self.directive_records(&space_id);
        let mut supersedes: Vec<String> = Vec::new();
        for target in &p.supersedes {
            check_id("superseded directive", target)?;
            if !records.iter().any(|r| r.id == *target) {
                return Err(not_found(format!("Superseded directive {target} is not in this Space")));
            }
            if !supersedes.contains(target) {
                supersedes.push(target.clone());
            }
        }
        let links: Vec<(String, String)> =
            supersedes.iter().map(|t| (id.clone(), t.clone())).collect();
        if let Some((from, to)) = supersedes_cycle(&records, &links, now_ms) {
            return Err(invalid(format!(
                "Refused: {} superseding {} would create a supersedes cycle",
                label_or_id(&records, &from),
                label_or_id(&records, &to),
            )));
        }

        let project_item_id = work_item_id
            .as_deref()
            .and_then(|item| self.project_of_item(&space_id, item));
        // T16 (R3, R8): an upper Manager's directive below its own project
        // records the routing step; an agent's directive may not retire an
        // upper project's directive that is not about its project.
        let routed = self.capture_routing(actor, &space_id, work_item_id.as_deref(), now_ms);
        if actor.kind == WorkOutlineActorKind::Agent {
            let upper = self.upper_supersession(
                &records,
                &space_id,
                project_item_id.as_deref(),
                &supersedes,
                routed.is_some(),
            );
            if let Some(first) = upper.first() {
                return Err(unauthorized(format!(
                    "{} belongs to an upper project's set: it coexists (the more specific applies in your project), or ask the upper Manager to route or retire it",
                    label_or_id(&records, first)
                )));
            }
        }
        let seq = records.iter().map(|r| r.seq).max().unwrap_or(0) + 1;
        let mut set = BTreeMap::from([
            ("spaceId".to_owned(), json!(space_id)),
            ("seq".to_owned(), json!(seq)),
            ("scope".to_owned(), serde_json::to_value(&p.scope).unwrap_or(Value::Null)),
            ("kind".to_owned(), json!(p.kind.as_str())),
            ("topic".to_owned(), json!(p.topic)),
            ("text".to_owned(), json!(p.text.trim())),
            ("source".to_owned(), serde_json::to_value(&source).unwrap_or(Value::Null)),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        if ledger_v2 {
            set.insert("ledgerVersion".to_owned(), json!(LEDGER_VERSION_2));
        }
        if let Some(project) = &project_item_id {
            set.insert("projectItemId".to_owned(), json!(project));
        }
        if !supersedes.is_empty() {
            set.insert("supersedes".to_owned(), json!(supersedes));
        }
        let basis = match (&p.expires_when, &default_expiry) {
            // A caller's date stands; an override's is always its own.
            (Some(expiry @ DirectiveExpiry::At { .. }), _) if ledger_v2 && !p.kind.is_legacy() => {
                let _ = expiry;
                Some(LapseBasis::Explicit)
            }
            (None, Some(expiry)) => lifetime::default_basis(p.kind, expiry, now_ms),
            _ => None,
        };
        if let Some(expiry) = p.expires_when.clone().or(default_expiry) {
            set.insert("expiresWhen".to_owned(), serde_json::to_value(&expiry).unwrap_or(Value::Null));
        }
        if let Some(basis) = &basis {
            set.insert("lapseBasis".to_owned(), lifetime::basis_value(basis));
        }
        if let Some(overrides) = &p.overrides {
            set.insert("overrides".to_owned(), serde_json::to_value(overrides).unwrap_or(Value::Null));
        }
        if let Some(rationale) = p.rationale.as_ref().filter(|r| !r.trim().is_empty()) {
            set.insert("rationale".to_owned(), json!(rationale));
        }
        if let Some(reason) = p.routing_reason.as_ref().filter(|r| !r.trim().is_empty()) {
            set.insert("routingReason".to_owned(), json!(reason.trim()));
        }
        if let Some(routed) = &routed {
            set.insert("routedBy".to_owned(), serde_json::to_value([routed]).unwrap_or(Value::Null));
        }
        if actor.kind == WorkOutlineActorKind::User {
            set.insert(
                "approval".to_owned(),
                json!({ "by": actor_row_value(actor), "at": now_ms }),
            );
        }
        let extra: Vec<(&str, &str)> =
            work_item_id.as_deref().map(|w| (KIND_WORK_ITEMS, w)).into_iter().collect();
        self.commit(vec![Planned::upsert(KIND_DIRECTIVES, &id, set)], &extra)?;
        Ok(id)
    }

    /// The names of the paired devices that hold back ledger-v2 rows: those
    /// seen within `LEDGER_GATE_RECENT_DEVICE_MS` (or the writing device
    /// itself) that do not advertise `directive-ledger-v2`. Such a device
    /// would read a v2 row with v1 semantics (an agent's row as a proposal, a
    /// user-cited one as provisional), so while any blocks, rows are written
    /// as v1. A device never seen (`lastSeenAt` missing) or not seen for 30
    /// days does not block. Empty when v2 rows may be written.
    fn ledger_v2_blocking_devices(&self, now_ms: i64) -> Vec<String> {
        let me = self.device_id().to_owned();
        let since = now_ms.saturating_sub(dlimits::LEDGER_GATE_RECENT_DEVICE_MS);
        let Ok(devices) = self.read_devices() else { return vec!["this device".to_owned()] };
        devices
            .iter()
            .filter(|device| {
                device.id == me
                    || device.last_seen_at.is_some_and(|seen| seen.timestamp_millis() >= since)
            })
            .filter(|device| !device.supports(mast_proto::capabilities::DIRECTIVE_LEDGER_V2))
            .map(|device| if device.name.trim().is_empty() { device.id.clone() } else { device.name.clone() })
            .collect()
    }

    /// The source a proposal is stored with: the default for the actor, or
    /// the given one when that actor may claim it.
    fn checked_directive_source(
        &self,
        source: Option<&DirectiveSource>,
        actor: &WorkOutlineActor,
        space_id: &str,
    ) -> Outcome<DirectiveSource> {
        let own_chat = actor.chat_id.clone().unwrap_or_default();
        let source = match (actor.kind, source) {
            (WorkOutlineActorKind::User, None) => return Ok(DirectiveSource::User {}),
            (WorkOutlineActorKind::Agent, None) => {
                return Ok(DirectiveSource::Agent { chat_id: own_chat });
            }
            (WorkOutlineActorKind::System, None) => {
                return Err(invalid("A system directive needs a source"));
            }
            (_, Some(source)) => source,
        };
        match source {
            DirectiveSource::UserMessage { chat_id, message_id, excerpt, content_hash } => {
                if actor.kind == WorkOutlineActorKind::System {
                    return Err(unauthorized("The system cannot cite a user message"));
                }
                if actor.kind == WorkOutlineActorKind::Agent && *chat_id != own_chat {
                    return Err(unauthorized("Agents may only cite a message in their own Chat"));
                }
                check_id("cited Chat", chat_id)?;
                check_text("The cited message id", message_id, 256, true)?;
                check_text("The excerpt", excerpt, dlimits::MAX_EXCERPT_CHARS, true)?;
                if !is_hex(content_hash, 64, 64) {
                    return Err(invalid("The cited message needs a sha256 content hash"));
                }
            }
            DirectiveSource::Agent { chat_id } => {
                if actor.kind != WorkOutlineActorKind::Agent || *chat_id != own_chat {
                    return Err(unauthorized("An agent source names the proposing agent's own Chat"));
                }
            }
            DirectiveSource::Instruction { instruction_id } => {
                let instruction = self.live_instruction(instruction_id)?;
                if instruction.space_id != space_id {
                    return Err(err(
                        WorkOutlineErrorCode::CrossSpace,
                        "The instruction belongs to another Space",
                    ));
                }
            }
            DirectiveSource::Import { locator } => {
                if actor.kind == WorkOutlineActorKind::Agent {
                    return Err(unauthorized("Agents cannot record imported directives"));
                }
                check_text("The import locator", locator, dlimits::MAX_LOCATOR_CHARS, true)?;
            }
            DirectiveSource::User {} => {
                if actor.kind != WorkOutlineActorKind::User {
                    return Err(unauthorized("Only the user can record a directive as their own"));
                }
            }
            DirectiveSource::Unknown => return Err(invalid("Unknown directive source")),
        }
        Ok(source.clone())
    }

    /// An override's target: a live instruction of this Space, or a valid
    /// scope plus non-empty quoted text.
    fn check_overrides(&self, overrides: &DirectiveOverrides, space_id: &str) -> Outcome<()> {
        match overrides {
            DirectiveOverrides::Instruction { instruction_id } => {
                let instruction = self.live_instruction(instruction_id)?;
                if instruction.space_id != space_id {
                    return Err(err(
                        WorkOutlineErrorCode::CrossSpace,
                        "The overridden instruction belongs to another Space",
                    ));
                }
                Ok(())
            }
            DirectiveOverrides::Text { scope, quote } => {
                check_text("The overridden text", quote, dlimits::MAX_OVERRIDE_QUOTE_CHARS, true)?;
                self.check_scope_in_space(scope, space_id)
            }
            DirectiveOverrides::Unknown => Err(invalid("Unknown override target")),
        }
    }

    fn check_scope_in_space(&self, scope: &DirectiveScope, space_id: &str) -> Outcome<()> {
        match (&scope.scope, &scope.work_item_id) {
            (DirectiveScopeKind::SpaceRoot, None) => Ok(()),
            (DirectiveScopeKind::WorkItem, Some(item)) => {
                if self.live_item(item)?.space_id != space_id {
                    return Err(err(WorkOutlineErrorCode::CrossSpace, "The work item belongs to another Space"));
                }
                Ok(())
            }
            _ => Err(invalid("A scope is the Space root, or a work item with its id")),
        }
    }

    /// `reviewDirectives` (user only; checked by the dispatcher). Decisions
    /// first, then `acceptAll` for the pending directives no decision names.
    /// One batch.
    pub fn review_directives(
        &mut self,
        p: &ReviewDirectivesParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_operation_id(&p.operation_id)?;
        self.require_space(&p.space_id)?;
        if p.decisions.len() > dlimits::MAX_DECISIONS {
            return Err(err(
                WorkOutlineErrorCode::LimitExceeded,
                format!("At most {} decisions per review", dlimits::MAX_DECISIONS),
            ));
        }
        if let Some(project) = &p.project_item_id
            && self.live_item(project)?.space_id != p.space_id
        {
            return Err(err(WorkOutlineErrorCode::CrossSpace, "The project belongs to another Space"));
        }
        let records = self.directive_records(&p.space_id);
        // The shared resolve (D-118 F5): warm from the card's own reads, so
        // a review never resolves the whole ledger under the registry lock.
        let views = self.directive_views_shared(&p.space_id, now_ms);
        let record_of = |id: &str| records.iter().find(|r| r.id == id);
        let view_of = |id: &str| views.iter().find(|v| v.id == id);
        let by = actor_row_value(actor);
        let mut plan = Vec::new();
        let mut named = BTreeSet::new();
        let mut new_links: Vec<(String, String)> = Vec::new();
        let mut next_seq = records.iter().map(|r| r.seq).max().unwrap_or(0);
        let mut global: Option<migrate::GlobalInstruction> = None;
        let mut made = false;
        for decision in &p.decisions {
            let record = record_of(&decision.directive_id)
                .ok_or_else(|| not_found(format!("Directive {} is not in this Space", decision.directive_id)))?;
            let view = view_of(&record.id).ok_or_else(|| not_found("Directive not found"))?;
            if !named.insert(record.id.clone()) {
                return Err(invalid(format!("{} is named twice in one review", view.label)));
            }
            if let Some(reason) = &decision.reason {
                check_text("The reason", reason, dlimits::MAX_REASON_CHARS, false)?;
            }
            match decision.action {
                DirectiveDecisionAction::Approve | DirectiveDecisionAction::Edit if view.migration_choice => {
                    return Err(invalid(format!(
                        "{} is a legacy rule: make it an instruction, keep it as an override, or retire it",
                        view.label
                    )));
                }
                DirectiveDecisionAction::MakeInstruction
                | DirectiveDecisionAction::MakeGlobalInstruction
                | DirectiveDecisionAction::KeepAsOverride => {
                    let making = decision.action != DirectiveDecisionAction::KeepAsOverride;
                    if making && std::mem::replace(&mut made, true) {
                        return Err(invalid("Make one legacy rule an instruction per review"));
                    }
                    let (writes, instruction) =
                        self.plan_migration_choice(p, decision, record, view, actor, &mut next_seq, now_ms)?;
                    plan.extend(writes);
                    if instruction.is_some() {
                        global = instruction;
                    }
                }
                DirectiveDecisionAction::Approve | DirectiveDecisionAction::Edit => {
                    let text = match decision.action {
                        DirectiveDecisionAction::Edit => {
                            let text = decision
                                .text
                                .as_deref()
                                .ok_or_else(|| invalid("An edit needs the new text"))?;
                            check_directive_text(text)?;
                            Some(text.trim().to_owned())
                        }
                        _ => None,
                    };
                    if view.status.is_retired() {
                        return Err(invalid(format!(
                            "{} is {}; propose a new directive instead",
                            view.label,
                            view.status.as_str()
                        )));
                    }
                    let previous = record.approval.as_ref();
                    // A v2 user-cited row is approved at creation.
                    let lifetime_ms = self.directive_lifetime_of(record).ms;
                    let lapse = approval_lapse(record, view.approved, decision.expires_at, now_ms, lifetime_ms)?;
                    if text.is_none() && decision.supersedes.is_none() && previous.is_some() && lapse.is_none() {
                        continue;
                    }
                    let supersedes = match &decision.supersedes {
                        Some(targets) => {
                            if targets.len() > dlimits::MAX_SUPERSEDES {
                                return Err(err(
                                    WorkOutlineErrorCode::LimitExceeded,
                                    format!("A directive supersedes at most {} others", dlimits::MAX_SUPERSEDES),
                                ));
                            }
                            let mut unique: Vec<String> = Vec::new();
                            for target in targets {
                                if record_of(target).is_none() {
                                    return Err(not_found(format!("Superseded directive {target} is not in this Space")));
                                }
                                if !unique.contains(target) {
                                    unique.push(target.clone());
                                }
                            }
                            new_links.extend(unique.iter().map(|t| (record.id.clone(), t.clone())));
                            Some(unique)
                        }
                        None => previous.and_then(|a| a.supersedes.clone()),
                    };
                    let text = text.or_else(|| previous.and_then(|a| a.text.clone()));
                    let mut approval = json!({ "by": by, "at": now_ms });
                    if let Some(text) = text {
                        approval["text"] = json!(text);
                    }
                    if let Some(supersedes) = supersedes {
                        approval["supersedes"] = json!(supersedes);
                    }
                    let mut fields = BTreeMap::from([("approval".to_owned(), approval)]);
                    fields.extend(lapse.unwrap_or_default());
                    plan.push(Planned::update(KIND_DIRECTIVES, &record.id, fields));
                }
                DirectiveDecisionAction::Reject => {
                    if record.approval.is_some() {
                        return Err(invalid(format!(
                            "{} was already approved; retire it instead",
                            view.label
                        )));
                    }
                    // A v2 user-cited row is undoable only until the user
                    // has looked at it.
                    if record.is_v2()
                        && record.source.is_user_message()
                        && record.seen.is_some()
                        && record.rejection.is_none()
                    {
                        return Err(invalid(format!(
                            "{} was already reviewed; retire it instead",
                            view.label
                        )));
                    }
                    if record.rejection.is_some() {
                        continue;
                    }
                    let mut mark = json!({ "by": by, "at": now_ms });
                    if let Some(reason) = decision.reason.as_ref().filter(|r| !r.trim().is_empty()) {
                        mark["reason"] = json!(reason);
                    }
                    plan.push(Planned::update(
                        KIND_DIRECTIVES,
                        &record.id,
                        BTreeMap::from([("rejection".to_owned(), mark)]),
                    ));
                }
                DirectiveDecisionAction::Retire => {
                    if !view.in_force() {
                        return Err(invalid(format!(
                            "{} is {}, not in force",
                            view.label,
                            view.status.as_str()
                        )));
                    }
                    let reason = decision
                        .reason
                        .clone()
                        .filter(|r| !r.trim().is_empty())
                        .unwrap_or_else(|| "retired by the user".to_owned());
                    plan.push(Planned::update(
                        KIND_DIRECTIVES,
                        &record.id,
                        BTreeMap::from([("expiry".to_owned(), json!({ "by": by, "at": now_ms, "reason": reason }))]),
                    ));
                }
                DirectiveDecisionAction::Renew => {
                    if !record.is_v2() || !view.in_force() {
                        return Err(invalid(format!("{} cannot be renewed: it is not in force", view.label)));
                    }
                    let Some(DirectiveExpiry::At { .. }) = &effective_expiry(record) else {
                        return Err(invalid(format!(
                            "{} lapses when its work item completes; there is no date to renew",
                            view.label
                        )));
                    };
                    // D4: a renewal resets the row to the configured window
                    // from now (24 hours for an override) and puts it back on
                    // the lifetime, anchored at the renewal.
                    let lifetime_ms = self.directive_lifetime_of(record).ms;
                    let at = old_reader_safe_at(
                        record.kind,
                        &record.scope,
                        record.created_at,
                        record.approval.as_ref().map(|a| a.at),
                        renewed_lapse_for(record.kind, now_ms, lifetime_ms),
                    );
                    let renewed = DirectiveExpiry::At { at };
                    let basis = lifetime::default_basis(record.kind, &renewed, now_ms);
                    plan.push(Planned::update(KIND_DIRECTIVES, &record.id, lapse_fields(&renewed, basis.as_ref())));
                }
                DirectiveDecisionAction::Seen => {
                    // Only a v2 user-cited row has an undo window to close.
                    if record.seen.is_some() || !record.is_v2() || !record.source.is_user_message() {
                        continue;
                    }
                    plan.push(Planned::update(
                        KIND_DIRECTIVES,
                        &record.id,
                        BTreeMap::from([("seen".to_owned(), json!({ "by": by, "at": now_ms }))]),
                    ));
                }
                DirectiveDecisionAction::Move => {
                    let fields = self.route_move_fields(record, view, actor, now_ms)?;
                    plan.push(Planned::update(KIND_DIRECTIVES, &record.id, fields));
                }
                DirectiveDecisionAction::KeepHere => {
                    let fields = self.route_keep_fields(record, view, actor, now_ms)?;
                    plan.push(Planned::update(KIND_DIRECTIVES, &record.id, fields));
                }
                DirectiveDecisionAction::Unknown => {
                    return Err(invalid("Unknown review action"));
                }
            }
        }
        if let Some((from, to)) = supersedes_cycle(&records, &new_links, now_ms) {
            return Err(invalid(format!(
                "Refused: {} superseding {} would create a supersedes cycle",
                label_or_id(&records, &from),
                label_or_id(&records, &to),
            )));
        }
        match p.accept_all {
            None => {}
            Some(DirectiveAcceptScope::Unknown) => return Err(invalid("Unknown acceptAll scope")),
            Some(scope) => {
                for view in views.iter() {
                    let in_set = match &p.project_item_id {
                        Some(project) => in_project_set(view, Some(project)),
                        None => true,
                    };
                    let pending = match scope {
                        DirectiveAcceptScope::All => view.awaits_review(),
                        _ => view.provisional || view.undoable,
                    };
                    if !in_set || named.contains(&view.id) {
                        continue;
                    }
                    // T16 (R5): Accept all applies every Move in one batch.
                    let mut fields = BTreeMap::new();
                    if scope == DirectiveAcceptScope::All
                        && view.open_route_proposal().is_some()
                        && let Some(record) = record_of(&view.id)
                    {
                        fields.extend(self.route_move_fields(record, view, actor, now_ms)?);
                    }
                    // A legacy rule waits for its own choice (T5).
                    if !pending || view.migration_choice {
                        if !fields.is_empty() {
                            plan.push(Planned::update(KIND_DIRECTIVES, &view.id, fields));
                        }
                        continue;
                    }
                    fields.insert("approval".to_owned(), json!({ "by": by, "at": now_ms }));
                    if let Some(record) = record_of(&view.id)
                        && let Some(lapse) = approval_lapse(
                            record,
                            view.approved,
                            None,
                            now_ms,
                            self.directive_lifetime_of(record).ms,
                        )?
                    {
                        // A Move's item-tied lapse stands.
                        if !fields.contains_key("routedBy") {
                            fields.extend(lapse);
                        }
                    }
                    plan.push(Planned::update(KIND_DIRECTIVES, &view.id, fields));
                }
            }
        }
        match global {
            None => self.commit(plan, &[]),
            // A Mast-global instruction is user config: the review joins its
            // batch (one commit).
            Some(instruction) => {
                let joined = plan
                    .into_iter()
                    .map(|w| {
                        if !w.keep_clocks.is_empty() || w.stamp_hlc.is_some() {
                            return Err(invalid("The review cannot join a user-config write"));
                        }
                        Ok((w.kind, w.id, w.op, w.set))
                    })
                    .collect::<Outcome<Vec<_>>>()?;
                self.approve_user_instruction_proposal(
                    &instruction.row_id,
                    &instruction.text,
                    &instruction.source_proposal_id,
                    instruction.provenance,
                    actor,
                    now_ms,
                    joined,
                )
            }
        }
    }

    /// `recordDirectiveCopy`.
    pub fn record_directive_copy(
        &mut self,
        p: &RecordDirectiveCopyParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        let directive = self.live_directive(&p.directive_id)?;
        if p.kind == DirectiveCopyKind::Unknown {
            return Err(invalid("Unknown copy kind"));
        }
        check_text("The copy locator", &p.locator, dlimits::MAX_LOCATOR_CHARS, true)?;
        if let Some(hash) = &p.hash {
            check_text("The copy hash", hash, 128, true)?;
        }
        let id = derive_id(&p.operation_id, droles::COPY);
        let hash = inputs_hash(p);
        if let Some(id) = self.created_replay(KIND_DIRECTIVE_COPIES, &id, &hash, "copy")? {
            return Ok(id);
        }
        let device = p.device_id.clone().unwrap_or_else(|| actor.device_id.clone());
        let mut set = BTreeMap::from([
            ("directiveId".to_owned(), json!(directive.id)),
            ("spaceId".to_owned(), json!(directive.space_id)),
            ("kind".to_owned(), serde_json::to_value(p.kind).unwrap_or(Value::Null)),
            ("locator".to_owned(), json!(p.locator.trim())),
            ("deviceId".to_owned(), json!(device)),
            ("recordedBy".to_owned(), actor_row_value(actor)),
            ("recordedAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        if let Some(hash) = &p.hash {
            set.insert("hash".to_owned(), json!(hash));
        }
        self.commit(vec![Planned::upsert(KIND_DIRECTIVE_COPIES, &id, set)], &[(KIND_DIRECTIVES, directive.id.as_str())])?;
        Ok(id)
    }

    /// `recordDirectiveSetRevision` (user or system; checked by the
    /// dispatcher): the next generation of the project's set.
    pub fn record_directive_set_revision(
        &mut self,
        p: &RecordDirectiveSetRevisionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        self.require_space(&p.space_id)?;
        if let Some(project) = &p.project_item_id
            && self.live_item(project)?.space_id != p.space_id
        {
            return Err(err(WorkOutlineErrorCode::CrossSpace, "The project belongs to another Space"));
        }
        if let Some(chat) = &p.holder_chat_id {
            check_id("holder Chat", chat)?;
        }
        let id = derive_id(&p.operation_id, droles::SET_REVISION);
        let hash = inputs_hash(p);
        if let Some(id) = self.created_replay(KIND_DIRECTIVE_SET_REVISIONS, &id, &hash, "directive set revision")? {
            return Ok(id);
        }
        let entries = current_entries(&self.directive_views_shared(&p.space_id, now_ms), p.project_item_id.as_deref());
        if entries.len() > dlimits::MAX_REVISION_ENTRIES {
            return Err(err(
                WorkOutlineErrorCode::LimitExceeded,
                format!(
                    "The directive set has {} entries, over the {} limit; consolidate it first",
                    entries.len(),
                    dlimits::MAX_REVISION_ENTRIES
                ),
            ));
        }
        let generation = self
            .directive_set_revisions(&p.space_id)
            .iter()
            .filter(|r| r.project_item_id == p.project_item_id)
            .map(|r| r.generation)
            .max()
            .unwrap_or(0)
            + 1;
        let mut set = BTreeMap::from([
            ("spaceId".to_owned(), json!(p.space_id)),
            ("generation".to_owned(), json!(generation)),
            ("hash".to_owned(), json!(set_hash(&entries))),
            ("entries".to_owned(), serde_json::to_value(&entries).unwrap_or(Value::Null)),
            ("createdBy".to_owned(), actor_row_value(actor)),
            ("createdAt".to_owned(), json!(now_ms)),
            ("inputsHash".to_owned(), json!(hash)),
            ("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION)),
        ]);
        if let Some(project) = &p.project_item_id {
            set.insert("projectItemId".to_owned(), json!(project));
        }
        if let Some(chat) = &p.holder_chat_id {
            set.insert("holderChatId".to_owned(), json!(chat));
        }
        if p.approved {
            if actor.kind != WorkOutlineActorKind::User {
                return Err(unauthorized("Only the user can approve a directive set"));
            }
            set.insert("approvedBy".to_owned(), actor_row_value(actor));
            set.insert("approvedAt".to_owned(), json!(now_ms));
        }
        self.commit(vec![Planned::upsert(KIND_DIRECTIVE_SET_REVISIONS, &id, set)], &[])?;
        Ok(id)
    }

    /// `expireDirective` (user or system; checked by the dispatcher). An
    /// already expired directive is a no-op.
    pub fn expire_directive(
        &mut self,
        p: &ExpireDirectiveParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        check_text("The expiry reason", &p.reason, dlimits::MAX_REASON_CHARS, true)?;
        let directive = self.live_directive(&p.directive_id)?;
        if directive.expiry.is_none() {
            let value = json!({ "by": actor_row_value(actor), "at": now_ms, "reason": p.reason.trim() });
            self.commit(
                vec![Planned::update(KIND_DIRECTIVES, &directive.id, BTreeMap::from([("expiry".to_owned(), value)]))],
                &[],
            )?;
        }
        Ok(directive.id)
    }

    fn live_copy(&self, id: &str) -> Outcome<DirectiveCopy> {
        check_id("directive copy", id)?;
        let row = self
            .overlay_row(KIND_DIRECTIVE_COPIES, id)
            .ok_or_else(|| not_found("Directive copy not found"))?;
        decode_copy(&row).ok_or_else(|| invalid("Directive copy row is malformed"))
    }

    /// Write a copy's `retirement` value, and `retiredAt` with it (set for
    /// `retired`, cleared otherwise). A write that changes no field of the
    /// value is skipped.
    fn write_copy_retirement(
        &mut self,
        copy: &DirectiveCopy,
        retirement: Option<CopyRetirement>,
    ) -> Outcome<()> {
        let (value, retired_at) = match &retirement {
            Some(r) => (
                serde_json::to_value(r).unwrap_or(Value::Null),
                (r.outcome == RetirementOutcome::Retired).then_some(r.at),
            ),
            None => (Value::Null, None),
        };
        let fields = BTreeMap::from([
            ("retirement".to_owned(), value),
            ("retiredAt".to_owned(), retired_at.map_or(Value::Null, |at| json!(at))),
        ]);
        self.commit(vec![Planned::update(KIND_DIRECTIVE_COPIES, &copy.id, fields)], &[])
    }

    /// `retireDirectiveCopy`: system only, from the device that owns the
    /// copy (checked here and by the dispatcher). State based: the
    /// directive is re-resolved now, so a replay after a reversal, or one
    /// naming a replaced terminal, is refused instead of re-retiring.
    pub fn retire_directive_copy(
        &mut self,
        p: &RetireDirectiveCopyParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        if actor.kind != WorkOutlineActorKind::System {
            return Err(unauthorized("Only the engine retires directive copies"));
        }
        let copy = self.live_copy(&p.copy_id)?;
        if copy.device_id.as_deref() != Some(actor.device_id.as_str()) {
            return Err(unauthorized("Only the device that owns a copy retires it"));
        }
        if let Some(reason) = &p.reason {
            check_text("The retirement reason", reason, dlimits::MAX_REASON_CHARS, true)?;
        }
        let directive = self.live_directive(&copy.directive_id)?;
        let views = self.directive_views_shared(&directive.space_id, now_ms);
        let view = views
            .iter()
            .find(|v| v.id == directive.id)
            .ok_or_else(|| invalid("Directive not found"))?;
        let target = retire_target(&views, view, now_ms);
        if p.clear {
            if target.is_some() {
                return Err(invalid("The directive is still retired; there is nothing to restore"));
            }
            // A restore keeps a tombstone (outcome `unknown`, this operation's
            // id) instead of removing the value. The engine chains each write's
            // operation id from the previous value's, and its replay ledger is
            // permanent: with the value gone, retire, restore, retire again
            // would reuse the first retire's id and replay as a no-op.
            let tombstoned = copy.retired_at.is_none()
                && copy.retirement.as_ref().is_some_and(|r| r.outcome == RetirementOutcome::Unknown);
            if (copy.retirement.is_some() || copy.retired_at.is_some()) && !tombstoned {
                let tombstone = CopyRetirement {
                    at: now_ms,
                    by_device_id: actor.device_id.clone(),
                    outcome: RetirementOutcome::Unknown,
                    reason: None,
                    terminal_id: None,
                    terminal_state: None,
                    op_id: p.operation_id.clone(),
                };
                self.write_copy_retirement(&copy, Some(tombstone))?;
            }
            return Ok(copy.id);
        }
        if p.outcome == RetirementOutcome::Unknown {
            return Err(invalid("Unknown retirement outcome"));
        }
        if p.outcome.is_done() {
            let Some(target) = target else {
                return Err(invalid("The directive is not retired, or was never in force"));
            };
            if target.terminal_id != p.terminal_id || target.terminal_state != p.terminal_state {
                return Err(invalid("The replacement changed; retire the copy again"));
            }
        }
        let next = CopyRetirement {
            at: now_ms,
            by_device_id: actor.device_id.clone(),
            outcome: p.outcome,
            reason: p.reason.as_ref().map(|r| r.trim().to_owned()),
            terminal_id: p.terminal_id.clone(),
            terminal_state: p.terminal_state,
            op_id: p.operation_id.clone(),
        };
        let unchanged = copy.retirement.as_ref().is_some_and(|cur| {
            (cur.outcome, &cur.reason, &cur.terminal_id, cur.terminal_state)
                == (next.outcome, &next.reason, &next.terminal_id, next.terminal_state)
        });
        if !unchanged {
            self.write_copy_retirement(&copy, Some(next))?;
        }
        Ok(copy.id)
    }

    /// `dismissDirectiveCopy`: the user leaves a copy as it is. Never
    /// touches a file; the owning host keeps the outcome until the
    /// directive stops being retired.
    pub fn dismiss_directive_copy(
        &mut self,
        p: &DismissDirectiveCopyParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_operation_id(&p.operation_id)?;
        if actor.kind != WorkOutlineActorKind::User {
            return Err(unauthorized("Only the user dismisses a directive copy"));
        }
        if let Some(reason) = &p.reason {
            check_text("The dismissal reason", reason, dlimits::MAX_REASON_CHARS, true)?;
        }
        let copy = self.live_copy(&p.copy_id)?;
        if copy.retirement.as_ref().is_some_and(|r| r.outcome == RetirementOutcome::Dismissed) {
            return Ok(copy.id);
        }
        let next = CopyRetirement {
            at: now_ms,
            by_device_id: actor.device_id.clone(),
            outcome: RetirementOutcome::Dismissed,
            reason: p.reason.as_ref().map(|r| r.trim().to_owned()),
            terminal_id: None,
            terminal_state: None,
            op_id: p.operation_id.clone(),
        };
        self.write_copy_retirement(&copy, Some(next))?;
        Ok(copy.id)
    }

    /// `setDirectiveAutoAccept`: the project's rule for directives that cite
    /// the user. One boolean on the work-items row plus a short ring of applied
    /// operation ids, so a delayed retry of an earlier toggle changes nothing
    /// and cannot override a later one. User action only (checked by the
    /// dispatcher). It never approves anything.
    pub fn set_directive_auto_accept(
        &mut self,
        p: &SetDirectiveAutoAcceptParams,
        now_ms: i64,
    ) -> Outcome<()> {
        check_operation_id(&p.operation_id)?;
        check_id("work item", &p.work_item_id)?;
        let item = self.live_item(&p.work_item_id)?;
        self.require_space(&item.space_id)?;
        if !item.is_project {
            return Err(invalid("Only a project has this setting"));
        }
        let row = self.overlay_row(KIND_WORK_ITEMS, &p.work_item_id);
        let mut ops: Vec<String> = row
            .as_ref()
            .and_then(|row| row.fields.get(AUTO_ACCEPT_OPS_FIELD))
            .and_then(Value::as_array)
            .map(|ops| ops.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        if ops.contains(&p.operation_id) {
            return Ok(());
        }
        ops.push(p.operation_id.clone());
        if ops.len() > KEEP_AUTO_ACCEPT_OPS {
            ops.drain(..ops.len() - KEEP_AUTO_ACCEPT_OPS);
        }
        let set = BTreeMap::from([
            ("directiveAutoAccept".to_owned(), json!(p.enabled)),
            (AUTO_ACCEPT_OPS_FIELD.to_owned(), json!(ops)),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]);
        self.commit(vec![Planned::update(KIND_WORK_ITEMS, &p.work_item_id, set)], &[])
    }

    /// Agent policy for the directive ops (called from
    /// `authorize_agent_mutation`): propose for the agent's Space root, its
    /// item or an ancestor of it; record copies of its Space's directives.
    pub(super) fn authorize_agent_directive(
        &self,
        chat_id: &str,
        space: &str,
        mutation: &WorkOutlineMutation,
    ) -> Outcome<()> {
        match mutation {
            WorkOutlineMutation::ProposeDirective(p) => {
                if p.space_id.as_ref().is_some_and(|s| s != space) {
                    return Err(unauthorized("Agents may only propose directives in their own Space"));
                }
                match p.scope.scope {
                    DirectiveScopeKind::SpaceRoot => Ok(()),
                    DirectiveScopeKind::WorkItem => {
                        let target = p.scope.work_item_id.as_deref().unwrap_or_default();
                        let own = self.chat_assigned_work_item(chat_id, space).ok_or_else(|| {
                            unauthorized("The agent's Chat is not associated with a work item")
                        })?;
                        if self.item_or_ancestor(space, &own, target)
                            || self.routing_manager_scope(chat_id, space, target).is_some()
                        {
                            Ok(())
                        } else {
                            Err(unauthorized(
                                "Agents may only propose directives for their work item, an item above it, or the Space root; a Manager also for items below its project",
                            ))
                        }
                    }
                    DirectiveScopeKind::Unknown => Err(invalid("Unknown directive scope")),
                }
            }
            // D3: a Manager or a Coordinator sets the lifetime only on the
            // user's word; `set_directive_lifetime` verifies the citation
            // names the agent's own Chat. The engine tool gates the role.
            WorkOutlineMutation::SetDirectiveLifetime(p) => {
                if p.space_id != space {
                    return Err(unauthorized("Agents may only set the directive lifetime from their own Space"));
                }
                match &p.citation {
                    Some(DirectiveSource::UserMessage { .. }) => Ok(()),
                    _ => Err(unauthorized(
                        "Only the user sets the directive lifetime: ask David, then cite the message where he asked",
                    )),
                }
            }
            // T16 (R5): a Manager proposes moving a directive of its own
            // project's subtree (or the Space root, for a top-level project)
            // to an item strictly below its project.
            WorkOutlineMutation::ProposeDirectiveRoute(p) => {
                let directive = self.live_directive(&p.directive_id)?;
                if directive.space_id != space {
                    return Err(unauthorized("Agents may only route their own Space's directives"));
                }
                let scope = self
                    .routing_manager_scope(chat_id, space, &p.target_work_item_id)
                    .ok_or_else(|| {
                        unauthorized("Only the Manager of a project above the target may propose a route")
                    })?;
                let home = match (&directive.scope.scope, &directive.scope.work_item_id) {
                    (DirectiveScopeKind::WorkItem, Some(item)) => Some(item.clone()),
                    _ => directive.project_item_id.clone(),
                };
                let within = match home {
                    Some(home) => self.item_or_ancestor(space, &home, &scope),
                    None => self.item_ancestry(space, &scope).len() == 1,
                };
                if within {
                    Ok(())
                } else {
                    Err(unauthorized("A Manager may only route directives of its own project's subtree"))
                }
            }
            WorkOutlineMutation::RecordDirectiveCopy(p) => match self.live_directive(&p.directive_id) {
                Ok(directive) if directive.space_id != space => {
                    Err(unauthorized("Agents may only record copies of their own Space's directives"))
                }
                _ => Ok(()),
            },
            other => Err(unauthorized(format!(
                "Agents cannot {} (only the user reviews directives)",
                other.op_name()
            ))),
        }
    }
}

fn label_or_id(records: &[DirectiveRecord], id: &str) -> String {
    records
        .iter()
        .find(|r| r.id == id)
        .map(|r| label_for(r.seq))
        .unwrap_or_else(|| id.to_owned())
}

/// Whether a `WorkOutlineMutate` `op` tag names a directive op.
pub fn is_directive_op(op: &str) -> bool {
    matches!(
        op,
        "proposeDirective"
            | "reviewDirectives"
            | "recordDirectiveCopy"
            | "recordDirectiveSetRevision"
            | "expireDirective"
            | "retireDirectiveCopy"
            | "dismissDirectiveCopy"
            | "setDirectiveAutoAccept"
            | "setDirectiveLifetime"
            | "reconcileDirectiveLapses"
            | "proposeDirectiveRoute"
    )
}

/// Whether a mutation is a directive op. Nothing in production calls this:
/// the dispatcher's actor checks are explicit `matches!` blocks (user-only
/// `ReviewDirectives`, `DismissDirectiveCopy` and `SetDirectiveAutoAccept`, system-only
/// `RetireDirectiveCopy`), and a test covers each.
pub fn is_directive_mutation(mutation: &WorkOutlineMutation) -> bool {
    matches!(
        mutation,
        WorkOutlineMutation::ProposeDirective(_)
            | WorkOutlineMutation::ReviewDirectives(_)
            | WorkOutlineMutation::RecordDirectiveCopy(_)
            | WorkOutlineMutation::RecordDirectiveSetRevision(_)
            | WorkOutlineMutation::ExpireDirective(_)
            | WorkOutlineMutation::RetireDirectiveCopy(_)
            | WorkOutlineMutation::DismissDirectiveCopy(_)
            | WorkOutlineMutation::SetDirectiveAutoAccept(_)
            | WorkOutlineMutation::SetDirectiveLifetime(_)
            | WorkOutlineMutation::ReconcileDirectiveLapses(_)
            | WorkOutlineMutation::ProposeDirectiveRoute(_)
    )
}

mod lifetime;
mod migrate;
mod routing;
pub use routing::SubtreeItem;
pub use lifetime::{DirectiveLifetimeLevels, GLOBAL_LIFETIME_ROW, LapseReconcile};
pub(crate) use lifetime::{LIFETIME_FIELD, lifetime_value};
pub use migrate::LedgerMigration;

#[cfg(test)]
mod retire_tests;
#[cfg(test)]
mod routing_tests;
#[cfg(test)]
mod tests;
