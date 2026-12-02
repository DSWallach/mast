//! Per-role model defaults on a Space's settings row and on item rows: one
//! `modelDefault:<role>` field per role, so two devices editing different
//! roles never overwrite each other, plus a short ring of applied operation
//! ids so a replayed operation applies once.
//!
//! `SetRoleModelDefault` is the only writer. Values an older build kept in
//! the Space's `managerDefaultModel`, `workerDefaultModel` and
//! `workerContextWindow`, or in a project Manager's `workerModel`, are folded
//! into the role's cell when the row is read and that cell is still inherit.
//! A write of a field clears the old value for it, so resetting a field to
//! inherit does not bring the old value back.

use std::collections::BTreeMap;

use mast_proto::work_outline::{
    FieldPatch, SetRoleModelDefaultParams, WORKER_CONTEXT_WINDOW_SIZES,
};
use mast_proto::{
    FieldSetting, HarnessId, LaunchRole, RoleModelDefaults, RoleModelSetting, StandingRoleModel,
    StandingRoleKind, standing_role_id,
};
use serde_json::{Value, json};

use super::linear::KIND_WORK_OUTLINE_SPACE_SETTINGS;
use super::{
    KIND_WORK_ITEMS, Outcome, Planned, WORK_OUTLINE_ROW_VERSION, check_operation_id, invalid,
    not_found,
};
use crate::registry::{RegistryDoc, RegistryRow, RowState};

/// Row field of one role's setting: `modelDefault:<role>`.
const FIELD_PREFIX: &str = "modelDefault:";
/// Row field holding the recent operation ids.
const OPS_FIELD: &str = "modelDefaultOps";
const KEEP_OPS: usize = 16;
const MAX_DISMISSED_LEN: usize = 200;

fn field_name(role: LaunchRole) -> String {
    format!("{FIELD_PREFIX}{}", role.as_str())
}

fn semantic_field(role: LaunchRole, field: &str) -> String {
    format!("{}:{field}", field_name(role))
}

/// Every role's stored setting on a row. A role this build does not know is
/// kept; an unreadable or empty value reads as unset.
pub(crate) fn decode_role_model_defaults(row: Option<&RegistryRow>) -> RoleModelDefaults {
    let mut defaults = RoleModelDefaults::default();
    let Some(row) = row else { return defaults };
    for (name, value) in &row.fields {
        let Some(role) = name.strip_prefix(FIELD_PREFIX) else { continue };
        if role.contains(':') { continue; }
        if let Ok(setting) = serde_json::from_value::<RoleModelSetting>(value.clone())
            && !setting.is_empty()
        {
            defaults.0.insert(role.to_owned(), setting);
        }
    }
    for role in LaunchRole::ALL {
        let mut setting = defaults.get(role).cloned().unwrap_or_default();
        if let Some(value) = row.fields.get(&semantic_field(role, "model")) {
            if let Ok(value) = serde_json::from_value(value.clone()) { setting.model = value; }
        }
        if let Some(value) = row.fields.get(&semantic_field(role, "effort")) {
            if let Ok(value) = serde_json::from_value(value.clone()) { setting.effort = value; }
        }
        if let Some(value) = row.fields.get(&semantic_field(role, "window")) {
            if let Ok(value) = serde_json::from_value(value.clone()) { setting.context_window = value; }
        }
        defaults.set(role, setting);
    }
    defaults
}

fn patch_semantic_fields(set: &mut BTreeMap<String, Value>, p: &SetRoleModelDefaultParams) {
    if let Some(model) = &p.model { set.insert(semantic_field(p.role, "model"), json!(model)); }
    if let Some(effort) = &p.effort { set.insert(semantic_field(p.role, "effort"), json!(effort)); }
    if let Some(window) = &p.context_window { set.insert(semantic_field(p.role, "window"), json!(window)); }
}

/// A model id an older build stored as a bare Claude Code model name.
fn legacy_claude_model(model: &str) -> FieldSetting<StandingRoleModel> {
    let model = model.trim();
    if model.is_empty() {
        return FieldSetting::Inherit;
    }
    FieldSetting::Value(StandingRoleModel { harness: "claude-code".into(), model: Some(model.to_owned()) })
}

/// The Space's role defaults as launches read them: the stored cells, with
/// each legacy field filling the matching cell that is still inherit. A stored
/// window of 0 meant no cap, which is `auto`.
pub(crate) fn decode_space_role_model_defaults(row: Option<&RegistryRow>) -> RoleModelDefaults {
    let mut defaults = decode_role_model_defaults(row);
    let Some(row) = row else { return defaults };
    for (field, role) in [("managerDefaultModel", LaunchRole::Manager), ("workerDefaultModel", LaunchRole::Worker)] {
        let semantic = semantic_field(role, "model");
        let canonical_clock = row.clocks.get(&semantic);
        let legacy_clock = row.clocks.get(field);
        let legacy_wins = match (canonical_clock, legacy_clock) {
            (Some(c), Some(l)) => l > c,
            (Some(_), None) => false,
            (None, _) => defaults.get(role).is_none_or(|s| s.model.is_inherit()),
        };
        if legacy_wins {
            let model = row.fields.get(field).and_then(Value::as_str).map(legacy_claude_model).unwrap_or(FieldSetting::Inherit);
            fold(&mut defaults, role, |setting| setting.model = model);
        }
    }
    let canonical_clock = row.clocks.get(&semantic_field(LaunchRole::Worker, "window"));
    let legacy_clock = row.clocks.get("workerContextWindow");
    let legacy_wins = match (canonical_clock, legacy_clock) {
        (Some(c), Some(l)) => l > c,
        (Some(_), None) => false,
        (None, _) => defaults.get(LaunchRole::Worker).is_none_or(|s| s.context_window.is_inherit()),
    };
    if legacy_wins && legacy_clock.is_some() {
        let tokens = row.fields.get("workerContextWindow").and_then(Value::as_u64);
        fold(&mut defaults, LaunchRole::Worker, |setting| {
            setting.context_window = match tokens { None => FieldSetting::Inherit, Some(0) => FieldSetting::Auto, Some(n) => FieldSetting::Value(n) };
        });
    }
    defaults
}

/// A project's Worker model cell with the Manager's legacy `workerModel`
/// filled in when the cell is still inherit.
pub(crate) fn fold_project_worker_model(defaults: &mut RoleModelDefaults, canonical_clock: Option<&str>, legacy: &RegistryRow) {
    let legacy_clock = legacy.clocks.get("workerModel").map(String::as_str);
    let legacy_wins = match (canonical_clock, legacy_clock) {
        (Some(c), Some(l)) => l > c,
        (Some(_), None) => false,
        (None, _) => defaults.get(LaunchRole::Worker).is_none_or(|s| s.model.is_inherit()),
    };
    if !legacy_wins { return; }
    let model = legacy.fields.get("workerModel").and_then(|v| serde_json::from_value::<StandingRoleModel>(v.clone()).ok());
    fold(defaults, LaunchRole::Worker, |setting| {
        setting.model = model.map_or(FieldSetting::Inherit, FieldSetting::Value);
    });
}

fn fold(defaults: &mut RoleModelDefaults, role: LaunchRole, apply: impl FnOnce(&mut RoleModelSetting)) {
    let mut setting = defaults.get(role).cloned().unwrap_or_default();
    apply(&mut setting);
    defaults.set(role, setting);
}

fn recent_ops(row: Option<&RegistryRow>) -> Vec<Value> {
    row.and_then(|row| row.fields.get(OPS_FIELD))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn record_operation(ops: &mut Vec<Value>, p: &SetRoleModelDefaultParams) -> Outcome<bool> {
    let input = serde_json::to_value(p).map_err(|_| invalid("Could not encode operation"))?;
    for op in ops.iter() {
        if op.as_str() == Some(&p.operation_id) {
            // Older receipts contain no input. Preserve their replay behavior.
            return Ok(false);
        }
        if op.get("id").and_then(Value::as_str) == Some(&p.operation_id) {
            return if op.get("input") == Some(&input) {
                Ok(false)
            } else {
                Err(invalid("Operation id was already used with different input"))
            };
        }
    }
    ops.push(json!({"id": p.operation_id, "input": input}));
    if ops.len() > KEEP_OPS {
        ops.drain(..ops.len() - KEEP_OPS);
    }
    Ok(true)
}

fn stored_value(setting: &RoleModelSetting) -> Value {
    if setting.is_empty() { Value::Null } else { json!(setting) }
}

fn check_params(p: &SetRoleModelDefaultParams) -> Outcome<()> {
    check_operation_id(&p.operation_id)?;
    if p.role == LaunchRole::Unknown {
        return Err(invalid("That role is not one this host knows"));
    }
    if let Some(FieldSetting::Value(model)) = &p.model {
        if model.model.as_deref().is_some_and(|m| m.len() > 200 || m.chars().any(char::is_control)) {
            return Err(invalid("The model id is not valid"));
        }
        StandingRoleModel::validate_chain(std::slice::from_ref(model)).map_err(invalid)?;
        // The launch path parses the harness the same way and drops one it can't.
        serde_json::from_value::<HarnessId>(Value::String(model.harness.clone()))
            .map_err(|_| invalid(format!("Unknown harness {:?}", model.harness)))?;
    }
    if p.role == LaunchRole::Assistant && p.work_item_id.is_some() {
        return Err(invalid("The assistant's default is set on the Space root only"));
    }
    if let Some(FieldSetting::Value(tokens)) = &p.context_window
        && !WORKER_CONTEXT_WINDOW_SIZES.contains(tokens)
    {
        return Err(invalid("A context window must be one of the offered sizes"));
    }
    if let FieldPatch::Set(fingerprint) = &p.dismissed
        && (fingerprint.chars().count() > MAX_DISMISSED_LEN || fingerprint.chars().any(char::is_control))
    {
        return Err(invalid("The dismissed suggestion is not valid"));
    }
    Ok(())
}

/// `p` with its model id trimmed; an empty id names the harness default.
fn normalized(p: &SetRoleModelDefaultParams) -> SetRoleModelDefaultParams {
    let mut p = p.clone();
    if let Some(FieldSetting::Value(model)) = &mut p.model {
        model.model = model.model.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned);
    }
    p
}

/// The effort and the dismissal, which every level stores the same way.
fn patch_plain_fields(stored: &mut RoleModelSetting, p: &SetRoleModelDefaultParams) {
    if let Some(effort) = &p.effort {
        stored.effort = effort.clone();
    }
    match &p.dismissed {
        FieldPatch::Unchanged => {}
        FieldPatch::Clear => stored.dismissed = None,
        FieldPatch::Set(fingerprint) => stored.dismissed = Some(fingerprint.clone()),
    }
}

/// `p` applied to a Space's stored setting of the role. A field it sets also
/// clears the legacy field that held that value, added to `set`.
fn patch_space(stored: &mut RoleModelSetting, set: &mut BTreeMap<String, Value>, p: &SetRoleModelDefaultParams) {
    if let Some(model) = &p.model {
        stored.model = model.clone();
        let projection = match model {
            FieldSetting::Value(m) if m.harness == "claude-code" => m.model.as_ref().map_or(Value::Null, |m| json!(m)),
            _ => Value::Null,
        };
        match p.role {
            LaunchRole::Manager => set.insert("managerDefaultModel".to_owned(), projection),
            LaunchRole::Worker => set.insert("workerDefaultModel".to_owned(), projection),
            _ => None,
        };
    }
    if let Some(window) = &p.context_window {
        stored.context_window = window.clone();
        if p.role == LaunchRole::Worker {
            set.insert("workerContextWindow".to_owned(), match window { FieldSetting::Inherit => Value::Null, FieldSetting::Auto => json!(0), FieldSetting::Value(n) => json!(n) });
        }
    }
    patch_plain_fields(stored, p);
}

impl RegistryDoc {
    /// `setRoleModelDefault`. User action only (checked by the caller).
    pub fn set_role_model_default(&mut self, p: &SetRoleModelDefaultParams, now_ms: i64) -> Outcome<()> {
        let p = &normalized(p);
        check_params(p)?;
        self.require_space(&p.space_id)?;
        match &p.work_item_id {
            None => self.set_space_role_default(p, now_ms),
            Some(item_id) => self.set_item_role_default(p, item_id, now_ms),
        }
    }

    fn set_space_role_default(&mut self, p: &SetRoleModelDefaultParams, now_ms: i64) -> Outcome<()> {
        let row = self.overlay_row(KIND_WORK_OUTLINE_SPACE_SETTINGS, &p.space_id);
        let mut ops = recent_ops(row.as_ref());
        if !record_operation(&mut ops, p)? {
            return Ok(());
        }
        let mut stored = decode_role_model_defaults(row.as_ref()).get(p.role).cloned().unwrap_or_default();
        let mut set = BTreeMap::new();
        patch_space(&mut stored, &mut set, p);
        patch_semantic_fields(&mut set, p);
        set.insert(field_name(p.role), stored_value(&stored));
        set.insert(OPS_FIELD.to_owned(), json!(ops));
        set.insert("updatedAt".to_owned(), json!(now_ms));
        let planned = match self.row_state(KIND_WORK_OUTLINE_SPACE_SETTINGS, &p.space_id) {
            RowState::Live => Planned::update(KIND_WORK_OUTLINE_SPACE_SETTINGS, &p.space_id, set),
            RowState::Absent => {
                // Even a no-op clear needs a receipt to make a lost reply safe.
                set.insert("spaceId".to_owned(), json!(p.space_id));
                set.insert("v".to_owned(), json!(WORK_OUTLINE_ROW_VERSION));
                Planned::upsert(KIND_WORK_OUTLINE_SPACE_SETTINGS, &p.space_id, set)
            }
            RowState::Tombstoned => return Err(not_found("This Space's settings were deleted")),
        };
        self.commit(vec![planned], &[(super::KIND_SPACES, p.space_id.as_str())])
    }

    fn set_item_role_default(&mut self, p: &SetRoleModelDefaultParams, item_id: &str, now_ms: i64) -> Outcome<()> {
        let item = self.live_item(item_id)?;
        if item.space_id != p.space_id {
            return Err(not_found("Work item not found"));
        }
        let row = self.overlay_row(KIND_WORK_ITEMS, item_id);
        let mut ops = recent_ops(row.as_ref());
        if !record_operation(&mut ops, p)? {
            return Ok(());
        }
        let mut stored = decode_role_model_defaults(row.as_ref()).get(p.role).cloned().unwrap_or_default();
        let mut plan = Vec::new();
        if let Some(model) = &p.model {
            if item.is_project && p.role == LaunchRole::Worker {
                let id = standing_role_id(StandingRoleKind::Manager, item_id);
                let value = match model { FieldSetting::Value(value) => json!(value), _ => Value::Null };
                let mut projection = BTreeMap::from([("workerModel".to_owned(), value)]);
                let planned = match self.row_state(crate::registry::KIND_STANDING_ROLES, &id) {
                    RowState::Live => Planned::update(crate::registry::KIND_STANDING_ROLES, &id, projection),
                    RowState::Absent => {
                        projection.insert("id".into(), json!(id));
                        projection.insert("role".into(), json!(StandingRoleKind::Manager));
                        projection.insert("scopeItemId".into(), json!(item_id));
                        Planned::upsert(crate::registry::KIND_STANDING_ROLES, &id, projection)
                    }
                    RowState::Tombstoned => return Err(not_found("This project's Manager role was deleted")),
                };
                plan.push(planned);
            }
            stored.model = model.clone();
        }
        if let Some(window) = &p.context_window {
            stored.context_window = window.clone();
        }
        patch_plain_fields(&mut stored, p);
        let mut set = BTreeMap::from([
            (field_name(p.role), stored_value(&stored)),
            (OPS_FIELD.to_owned(), json!(ops)),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]);
        patch_semantic_fields(&mut set, p);
        plan.push(Planned::update(KIND_WORK_ITEMS, item_id, set));
        self.commit_atomic(plan, &[(super::KIND_SPACES, p.space_id.as_str())])
    }
}

#[cfg(test)]
mod precedence_tests {
    use super::*;

    #[test]
    fn space_model_clock_precedence_keeps_equal_canonical_and_accepts_newer_legacy_clear() {
        let row = |legacy_clock: &str, legacy: Value| RegistryRow {
            kind: KIND_WORK_OUTLINE_SPACE_SETTINGS.into(), id: "space".into(), seq: 0,
            deleted: false, del_hlc: None,
            fields: BTreeMap::from([
                (semantic_field(LaunchRole::Worker, "model"), json!({"value": {"harness":"codex", "model":"gpt"}})),
                ("workerDefaultModel".into(), legacy),
            ]),
            clocks: BTreeMap::from([
                (semantic_field(LaunchRole::Worker, "model"), "002".into()),
                ("workerDefaultModel".into(), legacy_clock.into()),
            ]),
        };
        let tied = decode_space_role_model_defaults(Some(&row("002", json!("old"))));
        assert_eq!(tied.get(LaunchRole::Worker).unwrap().model, FieldSetting::Value(StandingRoleModel { harness: "codex".into(), model: Some("gpt".into()) }));
        let mut clear = row("003", Value::Null);
        clear.fields.remove("workerDefaultModel");
        let newer = decode_space_role_model_defaults(Some(&clear));
        assert!(newer.get(LaunchRole::Worker).is_none_or(|setting| setting.model.is_inherit()));
    }
}
