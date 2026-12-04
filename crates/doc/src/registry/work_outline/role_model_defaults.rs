//! Per-role model defaults on a Space's settings row and on item rows: one
//! `modelDefault:<role>` field per role, so two devices editing different
//! roles never overwrite each other, plus a short ring of applied operation
//! ids so a replayed operation applies once.
//!
//! A value the legacy fields can hold lives only there (the Space's manager
//! and worker model and worker window other than the built-in size, a
//! project's Manager's worker model),
//! so a legacy writer and `SetRoleModelDefault` change the same cell and the
//! two never disagree.

use std::collections::BTreeMap;

use mast_proto::work_outline::{
    DEFAULT_WORKER_CONTEXT_WINDOW, FieldPatch, SetRoleModelDefaultParams, WORKER_CONTEXT_WINDOW_SIZES,
};
use mast_proto::{
    FieldSetting, HarnessId, LaunchRole, RoleModelDefaults, RoleModelSetting, StandingRoleModel,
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

/// Every role's stored setting on a row. A role this build does not know is
/// kept; an unreadable or empty value reads as unset.
pub(crate) fn decode_role_model_defaults(row: Option<&RegistryRow>) -> RoleModelDefaults {
    let mut defaults = RoleModelDefaults::default();
    let Some(row) = row else { return defaults };
    for (name, value) in &row.fields {
        let Some(role) = name.strip_prefix(FIELD_PREFIX) else { continue };
        if let Ok(setting) = serde_json::from_value::<RoleModelSetting>(value.clone())
            && !setting.is_empty()
        {
            defaults.0.insert(role.to_owned(), setting);
        }
    }
    defaults
}

fn recent_ops(row: Option<&RegistryRow>) -> Vec<String> {
    row.and_then(|row| row.fields.get(OPS_FIELD))
        .and_then(Value::as_array)
        .map(|ops| ops.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn stored_value(setting: &RoleModelSetting) -> Value {
    if setting.is_empty() { Value::Null } else { json!(setting) }
}

/// A Claude Code model the legacy Space fields can hold.
fn legacy_expressible(model: &StandingRoleModel) -> Option<&str> {
    if model.harness != "claude-code" {
        return None;
    }
    model.model.as_deref().map(str::trim).filter(|m| !m.is_empty())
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

/// `p` applied to a Space's stored setting of the role, with the legacy fields
/// that hold the mirrored cells added to `set`.
fn patch_space(stored: &mut RoleModelSetting, set: &mut BTreeMap<String, Value>, p: &SetRoleModelDefaultParams) {
    let legacy_model_field = match p.role {
        LaunchRole::Manager => Some("managerDefaultModel"),
        LaunchRole::Worker => Some("workerDefaultModel"),
        _ => None,
    };
    if let Some(model) = &p.model {
        match (model, legacy_model_field) {
            (FieldSetting::Value(value), Some(field)) if legacy_expressible(value).is_some() => {
                stored.model = FieldSetting::Inherit;
                set.insert(field.to_owned(), json!(legacy_expressible(value)));
            }
            (other, Some(field)) => {
                stored.model = other.clone();
                set.insert(field.to_owned(), Value::Null);
            }
            (other, None) => stored.model = other.clone(),
        }
    }
    if let Some(window) = &p.context_window {
        let worker = p.role == LaunchRole::Worker;
        match window {
            // The legacy cell reads the built-in size whether or not it was
            // saved, so a saved built-in size lives in the role's own cell:
            // the panel can then tell it from a Space where nobody set one.
            // Older builds read the cleared legacy cell as that same size.
            FieldSetting::Value(tokens)
                if worker && WORKER_CONTEXT_WINDOW_SIZES.contains(tokens) && *tokens != DEFAULT_WORKER_CONTEXT_WINDOW =>
            {
                stored.context_window = FieldSetting::Inherit;
                set.insert("workerContextWindow".to_owned(), json!(tokens));
            }
            other => {
                stored.context_window = other.clone();
                if worker {
                    set.insert("workerContextWindow".to_owned(), Value::Null);
                }
            }
        }
    }
    patch_plain_fields(stored, p);
}

/// The field update that turns one cell of `role`'s stored setting back to
/// inherit, for a legacy writer that just took the cell over. `None` when the
/// cell was already inherit.
pub(crate) fn reset_cell(
    row: Option<&RegistryRow>,
    role: LaunchRole,
    reset: impl FnOnce(&mut RoleModelSetting),
) -> Option<(String, Value)> {
    let before = decode_role_model_defaults(row).get(role).cloned()?;
    let mut after = before.clone();
    reset(&mut after);
    (after != before).then(|| (field_name(role), stored_value(&after)))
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
        if ops.contains(&p.operation_id) {
            return Ok(());
        }
        ops.push(p.operation_id.clone());
        if ops.len() > KEEP_OPS {
            ops.drain(..ops.len() - KEEP_OPS);
        }
        let mut stored = decode_role_model_defaults(row.as_ref()).get(p.role).cloned().unwrap_or_default();
        let mut set = BTreeMap::new();
        patch_space(&mut stored, &mut set, p);
        set.insert(field_name(p.role), stored_value(&stored));
        set.insert(OPS_FIELD.to_owned(), json!(ops));
        set.insert("updatedAt".to_owned(), json!(now_ms));
        let planned = match self.row_state(KIND_WORK_OUTLINE_SPACE_SETTINGS, &p.space_id) {
            RowState::Live => Planned::update(KIND_WORK_OUTLINE_SPACE_SETTINGS, &p.space_id, set),
            RowState::Absent => {
                // Clearing on a Space that never stored settings changes
                // nothing, so nothing is written (as the legacy setter did).
                let noop = stored.is_empty()
                    && set.iter().all(|(field, value)| field == OPS_FIELD || field == "updatedAt" || value.is_null());
                if noop {
                    return Ok(());
                }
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
        if ops.contains(&p.operation_id) {
            return Ok(());
        }
        ops.push(p.operation_id.clone());
        if ops.len() > KEEP_OPS {
            ops.drain(..ops.len() - KEEP_OPS);
        }
        let mut stored = decode_role_model_defaults(row.as_ref()).get(p.role).cloned().unwrap_or_default();
        if let Some(model) = &p.model {
            if item.is_project && p.role == LaunchRole::Worker {
                // A project's Worker model is its Manager's `workerModel`, the
                // field the Manager's spawn path and older clients read.
                let standing = match model {
                    FieldSetting::Value(value) => Some(value),
                    _ => None,
                };
                self.set_manager_worker_model(item_id, standing, &p.operation_id).map_err(invalid)?;
                stored.model = if matches!(model, FieldSetting::Auto) { FieldSetting::Auto } else { FieldSetting::Inherit };
            } else {
                stored.model = model.clone();
            }
        }
        if let Some(window) = &p.context_window {
            stored.context_window = window.clone();
        }
        patch_plain_fields(&mut stored, p);
        let set = BTreeMap::from([
            (field_name(p.role), stored_value(&stored)),
            (OPS_FIELD.to_owned(), json!(ops)),
            ("updatedAt".to_owned(), json!(now_ms)),
        ]);
        self.commit(vec![Planned::update(KIND_WORK_ITEMS, item_id, set)], &[])
    }

    /// After a legacy write of a project's worker model, take the new store's
    /// cell back from `auto` so the written value shows.
    pub(crate) fn reset_project_worker_model_cell(&mut self, item_id: &str, now_ms: i64) -> Outcome<()> {
        let row = self.overlay_row(KIND_WORK_ITEMS, item_id);
        let Some((field, value)) =
            reset_cell(row.as_ref(), LaunchRole::Worker, |setting| setting.model = FieldSetting::Inherit)
        else {
            return Ok(());
        };
        let set = BTreeMap::from([(field, value), ("updatedAt".to_owned(), json!(now_ms))]);
        self.commit(vec![Planned::update(KIND_WORK_ITEMS, item_id, set)], &[])
    }
}
