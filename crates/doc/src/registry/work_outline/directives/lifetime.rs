//! The configurable directive lifetime (T15; plan
//! `docs/plans/t15-directive-lifetime.md`).
//!
//! One duration, set at three levels and resolved most specific first: the
//! nearest work item on the path from a directive's item up to the root
//! (`workItems.directiveLifetimeMs`), the Space
//! (`workOutlineSpaceSettings.directiveLifetimeMs`), the user's global
//! setting (the `preferences` row [`GLOBAL_LIFETIME_ROW`]), then the
//! built-in 7 days. A directive resolves against its scope item, else its
//! project item, else the Space (R2). It governs only dated lapses of
//! non-override rows: an item-scoped row still lapses with its item (D-99)
//! and an approved override 24 hours after approval (D-106).
//!
//! Each `at` lapse records how it was chosen in `lapseBasis` (R7):
//! `{kind: default, anchor}` follows the lifetime (`at = anchor +
//! lifetime`); `{kind: explicit}` keeps its date. [`RegistryDoc::set_directive_lifetime`]
//! writes the setting and moves every default-basis row in force that
//! resolves through it, in one batch (R8).
//!
//! [`RegistryDoc::reconcile_directive_lapses`] is the host's safety net (R9)
//! and the upgrade pass (R13), level-triggered and idempotent:
//!
//! | row | written |
//! |---|---|
//! | ledger v2, in force, dated, no `lapseBasis`, an override | `explicit` |
//! | the same, not an override, `at − 7 d` is its creation, approval or the T5 migration time | `default` with that anchor (and the date the row read as, when an approval on an older device left the creation default stored) |
//! | the same, any other date (a user-set date, a renewed row) | `explicit` |
//! | `default`, approved after its anchor, `at` off the lifetime in force (and not an older peer's approval or Renew, below) | `explicit` (an older peer stored a date the user chose) |
//! | `default`, `at ≠ anchor + resolved lifetime` | `at = anchor + lifetime` |
//! | item-tied, commit-tied, legacy kinds, rows not in force | nothing |
//!
//! While a recently seen paired device lacks `directive-lifetime-v1`, two of
//! its writes on a default-basis row are read for what they meant: an
//! approval that stored `approval + 7 d` moves the anchor to the approval,
//! and a Renew that stored `anchor + lifetime + 7 d` re-anchors on the date
//! it renewed from.
//!
//! An `at` written on an approved row goes through
//! [`old_reader_safe_at`]: it is stored 1 ms earlier when it would equal the
//! creation default, which a reader without `lapseBasis` takes for "not
//! re-dated at approval".

use mast_proto::directives::{
    DirectiveLifetime, DirectiveLifetimeLevel, DirectiveStatus, LapseBasis, LifetimeSource, MIGRATION_REVISION_REASON,
    SetDirectiveLifetimeParams, check_lifetime_ms, format_duration_ms, old_reader_safe_at,
};

use super::*;
use crate::registry::KIND_PREFERENCES;

/// The lifetime field on a work-items row, a Space settings row and the
/// global preferences row.
pub(crate) const LIFETIME_FIELD: &str = "directiveLifetimeMs";
/// Who set the lifetime on that row and on whose word (`{by, source, at}`).
const LIFETIME_BY_FIELD: &str = "directiveLifetimeSetBy";
/// The recent `setDirectiveLifetime` operation ids applied to that row.
const LIFETIME_OPS_FIELD: &str = "directiveLifetimeOps";
const KEEP_LIFETIME_OPS: usize = 16;
/// The `preferences` row that holds the global directive lifetime.
pub const GLOBAL_LIFETIME_ROW: &str = "directiveLifetime";

/// A stored lifetime, or `None` when absent, cleared or out of range.
pub(crate) fn lifetime_value(value: Option<&Value>) -> Option<i64> {
    value
        .and_then(Value::as_i64)
        .filter(|ms| check_lifetime_ms(*ms).is_ok())
}

/// The values set at each level for one directive item, and the lifetime
/// they resolve to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectiveLifetimeLevels {
    pub global: Option<i64>,
    pub space: Option<i64>,
    /// Items on the path from the directive's item up that set a value,
    /// nearest first.
    pub items: Vec<(String, i64)>,
    pub resolved: DirectiveLifetime,
}

/// What a lapse reconcile wrote (directive ids).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LapseReconcile {
    /// Rows given a `lapseBasis` by the upgrade pass.
    pub based: Vec<String>,
    /// Default-basis rows whose `at` moved to anchor plus the lifetime.
    pub restamped: Vec<String>,
}

impl LapseReconcile {
    pub fn wrote(&self) -> bool {
        !self.based.is_empty() || !self.restamped.is_empty()
    }
}

/// A lifetime change not written yet: resolution reads it instead of the
/// stored value of its level.
#[derive(Debug, Clone, Copy)]
pub(super) struct PendingLifetime<'a> {
    pub level: DirectiveLifetimeLevel,
    pub space_id: &'a str,
    pub work_item_id: Option<&'a str>,
    pub ms: Option<i64>,
}

/// The item a directive resolves its lifetime against (R2).
pub(super) fn lifetime_item(record: &DirectiveRecord) -> Option<&str> {
    match (&record.scope.scope, &record.scope.work_item_id) {
        (DirectiveScopeKind::WorkItem, Some(item)) => Some(item.as_str()),
        _ => record.project_item_id.as_deref(),
    }
}

/// The basis a new dated lapse is written with: `default` anchored at
/// `anchor` for a non-override current-model kind, `explicit` for an
/// override, nothing for a legacy kind or an item- or commit-tied lapse.
pub(super) fn default_basis(kind: DirectiveKind, lapse: &DirectiveExpiry, anchor: i64) -> Option<LapseBasis> {
    match lapse {
        DirectiveExpiry::At { .. } if kind == DirectiveKind::Override => Some(LapseBasis::Explicit),
        DirectiveExpiry::At { .. } if !kind.is_legacy() && kind != DirectiveKind::Unknown => {
            Some(LapseBasis::Default { anchor })
        }
        _ => None,
    }
}

pub(super) fn basis_value(basis: &LapseBasis) -> Value {
    serde_json::to_value(basis).unwrap_or(Value::Null)
}

impl RegistryDoc {
    fn stored_lifetime(&self, kind: &str, id: &str) -> Option<i64> {
        let row = self.overlay_row(kind, id)?;
        lifetime_value(row.fields.get(LIFETIME_FIELD))
    }

    /// The lifetime values for a directive on `item` (or the Space root)
    /// and what they resolve to.
    pub fn directive_lifetime_levels(&self, space_id: &str, item: Option<&str>) -> DirectiveLifetimeLevels {
        self.lifetime_levels_with(space_id, item, None)
    }

    pub(super) fn lifetime_levels_with(
        &self,
        space_id: &str,
        item: Option<&str>,
        pending: Option<&PendingLifetime<'_>>,
    ) -> DirectiveLifetimeLevels {
        let pending_at = |level: DirectiveLifetimeLevel, id: &str| {
            pending.filter(|p| {
                p.level == level
                    && match level {
                        DirectiveLifetimeLevel::Global => true,
                        DirectiveLifetimeLevel::Space => p.space_id == id,
                        DirectiveLifetimeLevel::Item => p.work_item_id == Some(id),
                    }
            })
        };
        let global = match pending_at(DirectiveLifetimeLevel::Global, "") {
            Some(p) => p.ms,
            None => self.stored_lifetime(KIND_PREFERENCES, GLOBAL_LIFETIME_ROW),
        };
        let space = match pending_at(DirectiveLifetimeLevel::Space, space_id) {
            Some(p) => p.ms,
            None => self.stored_lifetime(KIND_WORK_OUTLINE_SPACE_SETTINGS, space_id),
        };
        let items: Vec<(String, i64)> = item
            .map(|item| self.item_ancestry(space_id, item))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| {
                let ms = match pending_at(DirectiveLifetimeLevel::Item, &id) {
                    Some(p) => p.ms,
                    None => self.stored_lifetime(KIND_WORK_ITEMS, &id),
                }?;
                Some((id, ms))
            })
            .collect();
        let resolved = match (items.first(), space, global) {
            (Some((id, ms)), _, _) => DirectiveLifetime {
                ms: *ms,
                source: LifetimeSource::Item { work_item_id: id.clone() },
            },
            (None, Some(ms), _) => DirectiveLifetime { ms, source: LifetimeSource::Space },
            (None, None, Some(ms)) => DirectiveLifetime { ms, source: LifetimeSource::Global },
            (None, None, None) => DirectiveLifetime::builtin(),
        };
        DirectiveLifetimeLevels { global, space, items, resolved }
    }

    /// The lifetime `record` resolves to now.
    pub fn directive_lifetime_of(&self, record: &DirectiveRecord) -> DirectiveLifetime {
        self.directive_lifetime_levels(&record.space_id, lifetime_item(record)).resolved
    }

    /// The names of recently seen paired devices without
    /// `directive-lifetime-v1` (their approvals and renewals still write
    /// the built-in 7 days).
    fn lifetime_legacy_devices(&self, now_ms: i64) -> Vec<String> {
        let me = self.device_id().to_owned();
        let since = now_ms.saturating_sub(dlimits::LEDGER_GATE_RECENT_DEVICE_MS);
        let Ok(devices) = self.read_devices() else { return vec!["this device".to_owned()] };
        devices
            .iter()
            .filter(|device| {
                device.id == me || device.last_seen_at.is_some_and(|seen| seen.timestamp_millis() >= since)
            })
            .filter(|device| !device.supports(mast_proto::capabilities::DIRECTIVE_LIFETIME_V1))
            .map(|device| if device.name.trim().is_empty() { device.id.clone() } else { device.name.clone() })
            .collect()
    }

    /// The writes that give `space_id`'s rows in force a `lapseBasis` and
    /// keep every default-basis `at` at anchor plus the lifetime resolved
    /// with `pending` applied (see the module docs).
    pub(super) fn plan_lapse_reconcile(
        &self,
        space_id: &str,
        now_ms: i64,
        pending: Option<&PendingLifetime<'_>>,
        report: &mut LapseReconcile,
    ) -> Vec<Planned> {
        let records = self.directive_records(space_id);
        if !records.iter().any(|r| r.is_v2()) {
            return Vec::new();
        }
        let views = self.directive_views_shared(space_id, now_ms);
        let legacy_peers = !self.lifetime_legacy_devices(now_ms).is_empty();
        let migration_times: BTreeSet<i64> = self
            .directive_set_revisions(space_id)
            .iter()
            .filter(|r| r.reason.as_deref() == Some(MIGRATION_REVISION_REASON))
            .map(|r| r.created_at)
            .collect();
        let mut lifetimes: BTreeMap<Option<String>, i64> = BTreeMap::new();
        let mut lifetimes_in_force: BTreeMap<Option<String>, i64> = BTreeMap::new();
        let mut plan = Vec::new();
        for record in &records {
            if !record.is_v2() || record.kind.is_legacy() || record.kind == DirectiveKind::Unknown {
                continue;
            }
            let Some(view) = views.iter().find(|v| v.id == record.id) else { continue };
            if !matches!(view.status, DirectiveStatus::Active | DirectiveStatus::Proposed) {
                continue;
            }
            // The date the row reads as now (before any basis is written).
            let Some(DirectiveExpiry::At { at: current }) = effective_expiry(record) else { continue };
            let mut fields: BTreeMap<String, Value> = BTreeMap::new();
            let basis = match &record.lapse_basis {
                Some(basis) => basis.clone(),
                None => {
                    let anchor = current.saturating_sub(dlimits::LAPSE_MS);
                    let on_default = record.kind != DirectiveKind::Override
                        && (anchor == record.created_at
                            || record.approval.as_ref().is_some_and(|a| a.at == anchor)
                            || migration_times.contains(&anchor));
                    let basis = if on_default { LapseBasis::Default { anchor } } else { LapseBasis::Explicit };
                    if on_default && record.expires_when != Some(DirectiveExpiry::At { at: current }) {
                        // An approval on an older device left the creation
                        // default stored; keep the date it read as.
                        fields.insert(
                            "expiresWhen".to_owned(),
                            serde_json::to_value(DirectiveExpiry::At { at: current }).unwrap_or(Value::Null),
                        );
                    }
                    fields.insert("lapseBasis".to_owned(), basis_value(&basis));
                    report.based.push(record.id.clone());
                    basis
                }
            };
            if let LapseBasis::Default { anchor: stored_anchor } = basis
                && record.kind != DirectiveKind::Override
            {
                let item = lifetime_item(record).map(str::to_owned);
                let lifetime = *lifetimes.entry(item.clone()).or_insert_with(|| {
                    self.lifetime_levels_with(space_id, item.as_deref(), pending).resolved.ms
                });
                // The lifetime in force before this write (the same as
                // `lifetime` outside a setting change).
                let in_force = match pending {
                    None => lifetime,
                    Some(_) => *lifetimes_in_force
                        .entry(item.clone())
                        .or_insert_with(|| self.lifetime_levels_with(space_id, item.as_deref(), None).resolved.ms),
                };
                let approval_at = record.approval.as_ref().map(|a| a.at);
                let target = |anchor: i64, lifetime: i64| {
                    old_reader_safe_at(record.kind, &record.scope, record.created_at, approval_at, anchor.saturating_add(lifetime))
                };
                let mut anchor = stored_anchor;
                let approved_since = approval_at.filter(|at| *at > stored_anchor);
                if legacy_peers && let Some(approved) = approved_since
                    && current == approved.saturating_add(dlimits::LAPSE_MS)
                {
                    // An older peer's approval: it stored approval + 7 d.
                    anchor = approved;
                } else if legacy_peers
                    && pending.is_none()
                    && current == anchor.saturating_add(lifetime).saturating_add(dlimits::LAPSE_MS)
                {
                    // An older peer's Renew added 7 d. Only the reconcile
                    // reads it: while a setting changes, a row at `anchor +
                    // old lifetime` can equal `anchor + new lifetime + 7 d`
                    // (14 d to 7 d) without being a legacy Renew.
                    anchor = current.saturating_sub(dlimits::LAPSE_MS);
                } else if approved_since.is_some()
                    && record.lapse_basis.is_some()
                    && current != target(anchor, in_force)
                    && current != anchor.saturating_add(in_force)
                {
                    // Approved after its anchor with a date off the lifetime:
                    // an approval on this version re-anchors or writes
                    // `explicit`, so a peer without lapseBasis wrote it with
                    // a date the user chose. Keep that date.
                    fields.insert("lapseBasis".to_owned(), basis_value(&LapseBasis::Explicit));
                    report.based.push(record.id.clone());
                    plan.push(Planned::update(KIND_DIRECTIVES, &record.id, fields));
                    continue;
                }
                let at = target(anchor, lifetime);
                if at != current || anchor != stored_anchor {
                    fields.insert(
                        "expiresWhen".to_owned(),
                        serde_json::to_value(DirectiveExpiry::At { at }).unwrap_or(Value::Null),
                    );
                    fields.insert("lapseBasis".to_owned(), basis_value(&LapseBasis::Default { anchor }));
                    report.restamped.push(record.id.clone());
                }
            }
            if !fields.is_empty() {
                plan.push(Planned::update(KIND_DIRECTIVES, &record.id, fields));
            }
        }
        plan
    }

    /// What [`Self::reconcile_directive_lapses`] would write now, without
    /// writing (the host reads this first, so a settled Space takes no write
    /// lock).
    pub fn directive_lapse_reconcile_preview(&self, space_id: &str, now_ms: i64) -> Outcome<LapseReconcile> {
        self.require_space(space_id)?;
        let mut report = LapseReconcile::default();
        self.plan_lapse_reconcile(space_id, now_ms, None, &mut report);
        Ok(report)
    }

    /// `reconcileDirectiveLapses` (system only): the upgrade pass and the
    /// re-stamp of drifted default-basis rows, in one batch.
    pub fn reconcile_directive_lapses(&mut self, space_id: &str, now_ms: i64) -> Outcome<LapseReconcile> {
        self.require_space(space_id)?;
        let mut report = LapseReconcile::default();
        let plan = self.plan_lapse_reconcile(space_id, now_ms, None, &mut report);
        self.commit(plan, &[(KIND_SPACES, space_id)])?;
        Ok(report)
    }

    /// `setDirectiveLifetime`: write the level's value (or clear it) and
    /// re-date every default-basis row in force that resolves through it, in
    /// one batch (R8). The user may call it; an agent only on a cited user
    /// message of its own Chat (D3; the engine verified the transcript and
    /// the caller's role). A retried operation id applies once.
    pub fn set_directive_lifetime(
        &mut self,
        p: &SetDirectiveLifetimeParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<LapseReconcile> {
        check_operation_id(&p.operation_id)?;
        self.require_space(&p.space_id)?;
        if let Some(ms) = p.lifetime_ms {
            check_lifetime_ms(ms).map_err(invalid)?;
        }
        let authority = match actor.kind {
            WorkOutlineActorKind::User => DirectiveSource::User {},
            WorkOutlineActorKind::Agent => match &p.citation {
                Some(citation @ DirectiveSource::UserMessage { .. }) => {
                    self.checked_directive_source(Some(citation), actor, &p.space_id)?
                }
                _ => {
                    return Err(unauthorized(
                        "Only the user sets the directive lifetime: ask David, then cite the message where he asked",
                    ));
                }
            },
            _ => return Err(unauthorized("Only the user sets the directive lifetime")),
        };
        let (kind, row_id): (&str, String) = match p.level {
            DirectiveLifetimeLevel::Global | DirectiveLifetimeLevel::Space if p.work_item_id.is_some() => {
                return Err(invalid("Only an item-level lifetime names a work item"));
            }
            DirectiveLifetimeLevel::Global => (KIND_PREFERENCES, GLOBAL_LIFETIME_ROW.to_owned()),
            DirectiveLifetimeLevel::Space => (KIND_WORK_OUTLINE_SPACE_SETTINGS, p.space_id.clone()),
            DirectiveLifetimeLevel::Item => {
                let item_id = p
                    .work_item_id
                    .as_deref()
                    .ok_or_else(|| invalid("An item-level lifetime needs a workItemId"))?;
                check_id("work item", item_id)?;
                let item = self.live_item(item_id)?;
                if item.space_id != p.space_id {
                    return Err(err(WorkOutlineErrorCode::CrossSpace, "The work item belongs to another Space"));
                }
                (KIND_WORK_ITEMS, item_id.to_owned())
            }
        };
        let row = self.overlay_row(kind, &row_id);
        let mut ops: Vec<String> = row
            .as_ref()
            .and_then(|row| row.fields.get(LIFETIME_OPS_FIELD))
            .and_then(Value::as_array)
            .map(|ops| ops.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        if ops.contains(&p.operation_id) {
            return Ok(LapseReconcile::default());
        }
        ops.push(p.operation_id.clone());
        if ops.len() > KEEP_LIFETIME_OPS {
            ops.drain(..ops.len() - KEEP_LIFETIME_OPS);
        }
        let mut set = BTreeMap::from([
            (LIFETIME_FIELD.to_owned(), json!(p.lifetime_ms)),
            (
                LIFETIME_BY_FIELD.to_owned(),
                json!({
                    "by": actor_row_value(actor),
                    "source": serde_json::to_value(&authority).unwrap_or(Value::Null),
                    "at": now_ms,
                }),
            ),
            (LIFETIME_OPS_FIELD.to_owned(), json!(ops)),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]);
        let setting = match self.row_state(kind, &row_id) {
            RowState::Live => Planned::update(kind, &row_id, set),
            RowState::Absent => {
                if kind == KIND_WORK_OUTLINE_SPACE_SETTINGS {
                    set.insert("spaceId".to_owned(), json!(p.space_id));
                    set.insert("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION));
                }
                Planned::upsert(kind, &row_id, set)
            }
            RowState::Tombstoned => return Err(not_found("The row that holds this setting was deleted")),
        };
        let pending = PendingLifetime {
            level: p.level,
            space_id: &p.space_id,
            work_item_id: p.work_item_id.as_deref(),
            ms: p.lifetime_ms,
        };
        let spaces: Vec<String> = match p.level {
            DirectiveLifetimeLevel::Global => self
                .overlay_rows(KIND_SPACES)
                .into_iter()
                .map(|row| row.id)
                .filter(|id| self.row_state(KIND_SPACES, id) == RowState::Live)
                .collect(),
            _ => vec![p.space_id.clone()],
        };
        let mut report = LapseReconcile::default();
        let mut plan = vec![setting];
        for space in &spaces {
            plan.extend(self.plan_lapse_reconcile(space, now_ms, Some(&pending), &mut report));
        }
        self.commit(plan, &[(KIND_SPACES, p.space_id.as_str())])?;
        Ok(report)
    }
}

/// `7 d (Space setting)`: a lifetime and where it comes from, for messages.
pub(super) fn describe_lifetime(lifetime: &DirectiveLifetime) -> String {
    let source = match &lifetime.source {
        LifetimeSource::Builtin => "the built-in default".to_owned(),
        LifetimeSource::Global => "the global setting".to_owned(),
        LifetimeSource::Space => "the Space setting".to_owned(),
        LifetimeSource::Item { work_item_id } => format!("the setting on work item {work_item_id}"),
    };
    format!("{} ({source})", format_duration_ms(lifetime.ms))
}
