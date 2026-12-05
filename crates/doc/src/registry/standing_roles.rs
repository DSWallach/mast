use super::*;
use mast_proto::{
    PendingStandingHandOff, StandingRole, StandingRoleKind, StandingRoleModel, StandingRoleState,
    standing_role_id,
};

mod space_manager;
#[cfg(test)]
#[path = "standing_roles/check_role_tests.rs"]
mod check_role_tests;
pub use space_manager::{MAX_SPACE_MANAGER_OPERATION_ID_LEN, SpaceManagerDisablePending, SpaceManagerToggle};
use space_manager::FORMER_SPACE_MANAGER;

pub const KIND_STANDING_ROLES: &str = "standingRoles";

/// Newest chain entries kept on the role row so its op stays far under the
/// registry op size limit. Superseded chats keep their own
/// `standingRoleSuccessor` marker, so dropping old ids loses no visibility,
/// and a Space Manager holder keeps its `formerSpaceManagerOf` mark (see
/// [`RegistryDoc::chat_was_space_manager`]).
const MAX_CHAIN: usize = 64;

/// Field on a chat row naming the chat a terminal hand-off made out of it.
const HANDED_OFF_TO: &str = "handedOffTo";
/// The operation of the `move_standing_role` call that gave the chat its
/// role, so a retry can be bound to that call.
const ROLE_MOVE_OPERATION: &str = "roleMoveOperationId";
/// Field on a role chat's row: a `move_standing_role` that started and has
/// not rotated the role yet (see [`RoleMoveIntent`]).
const ROLE_MOVE_INTENT: &str = "roleMoveIntent";

/// A role move written down before it changes anything, so a restart in the
/// middle (target re-parented or assigned, workers moved, role not rotated)
/// can finish it. The rotation clears it in the same batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleMoveIntent {
    pub target_chat_id: String,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The target's parent and item before the move, to put back if it is
    /// refused after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_parent_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_work_item_id: Option<String>,
}

/// Field on a handed-off chat's row, set once its turn and everything the turn
/// started were confirmed stopped. Until then the successor's turns wait.
const HANDED_OFF_STOPPED: &str = "handedOffStopped";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStandingRole {
    id: String,
    role: StandingRoleKind,
    scope_item_id: String,
    #[serde(default)]
    current_chat_id: Option<String>,
    #[serde(default)]
    chain: Vec<String>,
    #[serde(default)]
    fallback_chain: Vec<StandingRoleModel>,
    #[serde(default)]
    state: StandingRoleState,
    #[serde(default)]
    worker_model: Option<StandingRoleModel>,
    #[serde(default)]
    read_only: Option<bool>,
    /// Recent Manager setting operation ids (`setManagerReadOnly`, `setManagerWorkerModel`), so a retry replays once.
    #[serde(default)]
    read_only_ops: Vec<String>,
    #[serde(default)]
    pending_hand_off: Option<PendingStandingHandOff>,
    /// The completion pass already ran for this role's item (final status sent,
    /// sub-roles re-parented). Additive: older rows read as `false`.
    #[serde(default)]
    completion_notified: bool,
    /// Set on a Space Manager that is turned off.
    #[serde(default)]
    disabled_at_ms: Option<i64>,
    /// Space Manager: skip the bulk-change confirmation. Older rows: off.
    #[serde(default)]
    skip_bulk_confirmation: bool,
}

impl RawStandingRole {
    /// The chat holding the role. A Space Manager that is turned off has
    /// none, even when a concurrent adoption on another device wrote its
    /// holder after the turn-off: fields merge last-writer-wins, and the
    /// adoption must not bring a holder back over the turn-off.
    fn holder(&self) -> Option<&str> {
        if self.role == StandingRoleKind::SpaceManager && self.disabled_at_ms.is_some() {
            return None;
        }
        self.current_chat_id.as_deref()
    }
}

impl From<RawStandingRole> for StandingRole {
    fn from(raw: RawStandingRole) -> Self {
        let current_chat_id = raw.holder().map(str::to_owned);
        Self {
            id: raw.id,
            role: raw.role,
            scope_item_id: raw.scope_item_id,
            current_chat_id,
            chain: raw.chain,
            fallback_chain: raw.fallback_chain,
            state: raw.state,
            worker_model: raw.worker_model,
            read_only: raw.read_only,
            disabled_at_ms: raw.disabled_at_ms,
        }
    }
}

impl RegistryDoc {
    pub fn standing_role(
        &self,
        role: StandingRoleKind,
        scope_item_id: &str,
    ) -> Option<StandingRole> {
        self.standing_role_by_id(&standing_role_id(role, scope_item_id))
    }

    fn standing_role_by_id(&self, id: &str) -> Option<StandingRole> {
        self.overlay_row(KIND_STANDING_ROLES, id)
            .and_then(|row| row_to::<RawStandingRole>(&row))
            .map(StandingRole::from)
    }

    /// Role id → `true` for each role that skips the bulk-change
    /// confirmation (the Work Outline snapshot's map).
    pub fn standing_role_bulk_skips(&self) -> std::collections::BTreeMap<String, bool> {
        self.read_kind::<RawStandingRole>(KIND_STANDING_ROLES)
            .into_iter()
            .filter(|raw| raw.skip_bulk_confirmation)
            .map(|raw| (raw.id, true))
            .collect()
    }

    pub fn standing_roles(&self) -> Vec<StandingRole> {
        let mut roles: Vec<StandingRole> = self
            .read_kind::<RawStandingRole>(KIND_STANDING_ROLES)
            .into_iter()
            .map(StandingRole::from)
            .collect();
        roles.sort_by(|a, b| a.id.cmp(&b.id));
        roles
    }

    /// The chat currently holding the role: the one answer every caller uses
    /// instead of remembering a chat id.
    pub fn standing_role_chat(
        &self,
        role: StandingRoleKind,
        scope_item_id: &str,
    ) -> Option<String> {
        self.standing_role(role, scope_item_id)?.current_chat_id
    }

    /// The role `chat_id` currently holds, if any. A superseded chat holds
    /// nothing.
    pub fn standing_role_of_chat(&self, chat_id: &str) -> Option<StandingRole> {
        // Decode and convert only the match: this runs on every agent call.
        self.read_kind::<RawStandingRole>(KIND_STANDING_ROLES)
            .into_iter()
            .find(|raw| raw.holder() == Some(chat_id))
            .map(StandingRole::from)
    }

    /// Whether `chat_id` is, or is about to become, a project's Manager: the
    /// role's current chat, the successor a reserved hand-off names, or a
    /// provisional first start of a Manager, which the role adopts only once
    /// its first message is queued. All count, so a Manager's first run is
    /// restricted before anything has adopted it.
    pub fn chat_is_manager(&self, chat_id: &str) -> bool {
        let held = self
            .read_kind::<RawStandingRole>(KIND_STANDING_ROLES)
            .into_iter()
            .any(|raw| {
                raw.role == StandingRoleKind::Manager
                    && (raw.current_chat_id.as_deref() == Some(chat_id)
                        || raw
                            .pending_hand_off
                            .as_ref()
                            .is_some_and(|pending| pending.to_chat_id == chat_id))
            });
        held || self.is_provisional_manager(chat_id)
    }

    /// The Manager role `chat_id` holds, will hold (a reserved hand-off
    /// successor) or is first starting (a provisional first start whose role
    /// id the marker names), read now. `None` for a chat that is none of
    /// those, and for a provisional start whose role has no record yet.
    fn manager_role_of_chat(&self, chat_id: &str) -> Option<StandingRole> {
        let provisional_role_id = self
            .chat(chat_id)
            .ok()
            .flatten()
            .and_then(|chat| {
                chat.standing_role_provisional()
                    .and_then(|tag| tag.strip_prefix(mast_proto::STANDING_ROLE_PROVISIONAL_PREFIX).map(str::to_owned))
            })
            .map(|rest| rest.split('|').next().unwrap_or_default().to_owned());
        self.read_kind::<RawStandingRole>(KIND_STANDING_ROLES)
            .into_iter()
            .find(|raw| {
                raw.role == StandingRoleKind::Manager
                    && (raw.current_chat_id.as_deref() == Some(chat_id)
                        || raw.pending_hand_off.as_ref().is_some_and(|pending| pending.to_chat_id == chat_id)
                        || provisional_role_id.as_deref() == Some(raw.id.as_str()))
            })
            .map(StandingRole::from)
    }

    /// The project `chat_id` manages, holds the reserved successor role of or
    /// is first starting as the Manager of: the scope of
    /// [`Self::manager_role_of_chat`]. Wider than the grant a Manager's tools
    /// get, which only the current holder has.
    pub fn manager_scope_item_of_chat(&self, chat_id: &str) -> Option<String> {
        self.manager_role_of_chat(chat_id)
            .map(|role| role.scope_item_id)
            .or_else(|| {
                // A first start before the project has any role record.
                self.chat(chat_id)
                    .ok()
                    .flatten()
                    .and_then(|chat| chat.standing_role_provisional_scope(StandingRoleKind::Manager).map(str::to_owned))
            })
    }

    /// Whether `chat_id` is, or is about to become, a Lead: the role's current
    /// chat, the successor a reserved hand-off names, or a provisional first
    /// start of a Lead. A Lead's runs are always read-only.
    pub fn chat_is_lead(&self, chat_id: &str) -> bool {
        let held = self
            .read_kind::<RawStandingRole>(KIND_STANDING_ROLES)
            .into_iter()
            .any(|raw| {
                raw.role == StandingRoleKind::Lead
                    && (raw.current_chat_id.as_deref() == Some(chat_id)
                        || raw
                            .pending_hand_off
                            .as_ref()
                            .is_some_and(|pending| pending.to_chat_id == chat_id))
            });
        let lead_prefix = mast_proto::standing_role_provisional_tag(StandingRoleKind::Lead, "");
        held || self.chat(chat_id).ok().flatten().is_some_and(|chat| {
            chat.standing_role_provisional().is_some_and(|tag| tag.starts_with(&lead_prefix))
        })
    }

    /// Whether `chat_id` is a Manager whose runs are read-only: the setting of
    /// the role it holds, will hold (a reserved hand-off successor) or is
    /// first starting, read now. A Manager of a project that never chose is
    /// read-only; a chat that is no Manager is not.
    ///
    /// A Space Manager (holder, reserved successor or first start) always
    /// runs read-only, so the hand-off and credit-fallback successors are too.
    pub fn manager_runs_read_only(&self, chat_id: &str) -> bool {
        if self.chat_is_space_manager(chat_id) || self.chat_was_space_manager(chat_id) {
            return true;
        }
        if !self.chat_is_manager(chat_id) {
            return false;
        }
        StandingRole::manager_runs_read_only(self.manager_role_of_chat(chat_id).as_ref())
    }

    /// Set whether a project's Manager runs read-only, creating the role's
    /// placeholder record when the project has no Manager yet. An operation id
    /// seen before applies nothing, even after a later change.
    pub fn set_manager_read_only(
        &mut self,
        scope_item_id: &str,
        read_only: bool,
        operation_id: &str,
    ) -> Result<(), String> {
        self.set_manager_setting(scope_item_id, operation_id, "readOnly", json!(read_only))
    }

    /// Set the model a project's Manager starts workers on (`None` restores
    /// the built-in default); same placeholder and replay rules as
    /// [`Self::set_manager_read_only`].
    pub fn set_manager_worker_model(
        &mut self,
        scope_item_id: &str,
        worker_model: Option<&StandingRoleModel>,
        operation_id: &str,
    ) -> Result<(), String> {
        let id = standing_role_id(StandingRoleKind::Manager, scope_item_id);
        let existing = self.standing_role_by_id(&id);
        let replayed = self
            .overlay_row(KIND_STANDING_ROLES, &id)
            .and_then(|row| row_to::<RawStandingRole>(&row))
            .is_some_and(|raw| raw.read_only_ops.iter().any(|seen| seen == operation_id));
        if !replayed {
            // The role text follows the worker model, so the item must still
            // fit its budget with the resulting model. A rejected change
            // writes nothing.
            let mut role = existing.unwrap_or_else(|| StandingRole {
                id,
                role: StandingRoleKind::Manager,
                scope_item_id: scope_item_id.to_owned(),
                current_chat_id: None,
                chain: Vec::new(),
                fallback_chain: Vec::new(),
                state: StandingRoleState::Idle,
                worker_model: None,
                read_only: None,
                disabled_at_ms: None,
            });
            role.worker_model = worker_model.cloned();
            self.check_manager_role_budget(scope_item_id, &role, "Changing the worker model")?;
        }
        self.set_manager_setting(scope_item_id, operation_id, "workerModel", json!(worker_model))
    }

    /// Replace a Manager's credit fallback chain; same placeholder and replay
    /// rules as [`Self::set_manager_read_only`]. The caller validates the chain.
    pub fn set_manager_fallback_chain(
        &mut self,
        scope_item_id: &str,
        fallback_chain: &[StandingRoleModel],
        operation_id: &str,
    ) -> Result<(), String> {
        self.set_manager_setting(scope_item_id, operation_id, "fallbackChain", json!(fallback_chain))
    }

    fn set_manager_setting(
        &mut self,
        scope_item_id: &str,
        operation_id: &str,
        field: &str,
        value: Value,
    ) -> Result<(), String> {
        const KEEP_OPS: usize = 16;
        let id = standing_role_id(StandingRoleKind::Manager, scope_item_id);
        let existing = self
            .overlay_row(KIND_STANDING_ROLES, &id)
            .and_then(|row| row_to::<RawStandingRole>(&row));
        let mut ops = existing.as_ref().map(|raw| raw.read_only_ops.clone()).unwrap_or_default();
        if ops.iter().any(|seen| seen == operation_id) {
            return Ok(());
        }
        ops.push(operation_id.to_owned());
        if ops.len() > KEEP_OPS {
            ops.drain(..ops.len() - KEEP_OPS);
        }
        let (op, mut set) = match existing {
            Some(_) => (OpKind::Update, BTreeMap::new()),
            // A placeholder carries its identity and the one setting, nothing
            // of who holds the role: another device may already have adopted a
            // Manager, and defaults written here must not unseat it.
            None => (
                OpKind::Upsert,
                fields([
                    ("id", json!(id)),
                    ("role", json!(StandingRoleKind::Manager)),
                    ("scopeItemId", json!(scope_item_id)),
                ]),
            ),
        };
        set.insert(field.to_owned(), value);
        set.insert("readOnlyOps".to_owned(), json!(ops));
        self.commit_rows(vec![(KIND_STANDING_ROLES, id, op, set)])
    }

    fn is_provisional_manager(&self, chat_id: &str) -> bool {
        let manager_prefix = mast_proto::standing_role_provisional_tag(StandingRoleKind::Manager, "");
        self.chat(chat_id)
            .ok()
            .flatten()
            .is_some_and(|chat| {
                chat.standing_role_provisional()
                    .is_some_and(|tag| tag.starts_with(&manager_prefix))
            })
    }

    /// Write rows as one checked registry batch: every op is size-gated first
    /// and nothing is enqueued unless all pass, and the ops go out together,
    /// so a second device never sees half of a role change.
    pub(super) fn commit_rows(
        &mut self,
        rows: Vec<RegistryUpdate>,
    ) -> Result<(), String> {
        // Every affected row is observed before the one shared clock is
        // minted (rule R3), so the clock beats the newest clock on any of
        // them. Minting first would let a row with a newer synced or restored
        // clock reject its half of the batch while the other half applies.
        for (kind, id, _, _) in &rows {
            self.observe_row(kind, id);
        }
        let hlc = self.mint_hlc();
        let mut ops = Vec::with_capacity(rows.len());
        for (kind, id, op, set) in rows {
            ops.push(RowOp {
                kind: kind.to_owned(),
                id,
                op,
                set: Some(set),
                hlc: hlc.clone(),
                clocks: None,
            });
        }
        self.write_ops(ops).map_err(|e| e.to_string())
    }

    fn pending_hand_off_of(&self, role_id: &str) -> Option<PendingStandingHandOff> {
        self.overlay_row(KIND_STANDING_ROLES, role_id)
            .and_then(|row| row_to::<RawStandingRole>(&row))
            .and_then(|raw| raw.pending_hand_off)
    }

    /// The hand-off reserved on this role and not yet committed, if any.
    pub fn pending_standing_hand_off(
        &self,
        role: StandingRoleKind,
        scope_item_id: &str,
    ) -> Option<PendingStandingHandOff> {
        self.pending_hand_off_of(&standing_role_id(role, scope_item_id))
    }

    /// Whether the hand-off `from -> to` already moved workers: the point
    /// after which it must be finished by retrying it, not replaced.
    pub fn hand_off_recorded(&self, from: &str, to: &str) -> bool {
        self.overlay_row(KIND_CHATS, to)
            .and_then(|row| row.fields.get("orchestratorHandOff").cloned())
            .is_some_and(|p| p.get("fromChatId").and_then(Value::as_str) == Some(from))
    }

    /// The workers the recorded hand-off `from -> to` moved, if one is recorded.
    pub fn hand_off_workers(&self, from: &str, to: &str) -> Option<Vec<String>> {
        let provenance = self.overlay_row(KIND_CHATS, to)?.fields.get("orchestratorHandOff").cloned()?;
        if provenance.get("fromChatId").and_then(Value::as_str) != Some(from) {
            return None;
        }
        serde_json::from_value(provenance["workerChatIds"].clone()).ok()
    }

    /// Make `chat_id` the role's chat, creating the record on first use.
    /// Replays of the same adoption succeed. Refused: a different live
    /// holder (rotation is the only way to change holders), a chat that
    /// already holds another role, a scope item that is missing or in another
    /// Space, a chat whose host does not own its Space, and an oversized
    /// fallback chain.
    pub fn adopt_standing_role(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        chat_id: &str,
        fallback_chain: &[StandingRoleModel],
    ) -> Result<StandingRole, String> {
        self.adopt_standing_role_inner(role, scope_item_id, chat_id, fallback_chain, false)
    }

    /// Put an existing chat into an item role (a Lead or Coordinator), with
    /// the same checks as [`Self::adopt_standing_role`], and move it under
    /// `parent_chat_id` (its parent role's chat) in the same batch, so it
    /// reports where a started role would. The engine checks the launch
    /// rules (depth, cap, scope, budget) first, under its launch gate.
    pub fn adopt_item_role(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        chat_id: &str,
        parent_chat_id: Option<&str>,
    ) -> Result<StandingRole, String> {
        let replay = self
            .standing_role_by_id(&standing_role_id(role, scope_item_id))
            .is_some_and(|existing| existing.current_chat_id.as_deref() == Some(chat_id));
        // The caller checked the chat before taking the launch gate; check
        // again in this batch, so a chat that gained a parent or became a
        // side chat since is refused rather than re-parented.
        if !replay {
            let chat = self.chat(chat_id).map_err(|error| error.to_string())?.ok_or("the chat does not exist")?;
            if chat.parent_chat_id.is_some() || chat.side_of.is_some() {
                return Err("the chat now reports to another chat or is a side chat; choose a top-level chat".into());
            }
        }
        let adopted = self.adopt_standing_role_inner(role, scope_item_id, chat_id, &[], false)?;
        if !replay && let Some(parent) = parent_chat_id {
            self.write(KIND_CHATS, chat_id, OpKind::Update, fields([("parentChatId", json!(parent))]));
        }
        Ok(adopted)
    }

    /// Adopt the role's provisional first-start chat: the same checks as
    /// [`Self::adopt_standing_role`], plus the chat must carry this role's
    /// provisional marker, which the same batch clears so the chat appears
    /// as the role's chat in one step.
    pub fn activate_standing_role_chat(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        chat_id: &str,
        fallback_chain: &[StandingRoleModel],
    ) -> Result<StandingRole, String> {
        self.adopt_standing_role_inner(role, scope_item_id, chat_id, fallback_chain, true)
    }

    fn adopt_standing_role_inner(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        chat_id: &str,
        fallback_chain: &[StandingRoleModel],
        activate_provisional: bool,
    ) -> Result<StandingRole, String> {
        let chat = self
            .chat(chat_id)
            .map_err(|e| e.to_string())?
            .ok_or("chat does not exist")?;
        let id = standing_role_id(role, scope_item_id);
        let existing = self.standing_role_by_id(&id);
        if let Some(existing) = &existing
            && existing.current_chat_id.as_deref() == Some(chat_id)
        {
            return Ok(existing.clone());
        }
        if role == StandingRoleKind::Manager {
            self.check_project_manager_adoption(scope_item_id)
                .map_err(|error| error.to_wire_message())?;
        }
        if role == StandingRoleKind::Coordinator {
            self.check_project_coordinator_adoption(scope_item_id)
                .map_err(|error| error.to_wire_message())?;
        }
        StandingRoleModel::validate_chain(fallback_chain)?;
        let space_id = chat
            .space_id
            .clone()
            .ok_or("a role chat belongs to a Space")?;
        if role == StandingRoleKind::SpaceManager {
            // Scoped by the Space itself, not by a work item.
            self.check_space_manager_adoption(scope_item_id, &chat)?;
        } else {
            match self.work_item_space(scope_item_id) {
                Some(scope_space) if scope_space == space_id => {}
                Some(_) => return Err("the scope item belongs to another Space".into()),
                None => return Err("the scope item does not exist".into()),
            }
        }
        let owner = self
            .space(&space_id)
            .map_err(|e| e.to_string())?
            .ok_or("the chat's Space does not exist")?;
        if owner.device_id != chat.device_id {
            return Err("the chat's host does not own its Space".into());
        }
        if self.standing_role_of_chat(chat_id).is_some() {
            return Err("this chat already holds another role".into());
        }
        let provisional = chat.is_provisional_for(role, scope_item_id);
        if activate_provisional && !provisional {
            return Err("only this role's provisional first-start chat can be activated".into());
        }
        if chat.archived || (chat.is_standing_role_predecessor() && !activate_provisional) {
            return Err("an archived or superseded chat cannot hold a role".into());
        }
        let existed = existing.is_some();
        // A Reviewer or Verifier whose chat is archived has left its item: a
        // new check of the same kind takes the vacant row over. Only a chat
        // read back as archived counts; a read error or a missing row keeps
        // the holder, so the item never gets a second one by mistake.
        let vacated_check = existing.as_ref().is_some_and(|existing| {
            role.is_check_role()
                && existing
                    .current_chat_id
                    .as_deref()
                    .is_some_and(|holder| matches!(self.chat(holder), Ok(Some(chat)) if chat.archived))
        });
        let record = match existing {
            Some(existing) if existing.current_chat_id.is_some() && !vacated_check => {
                return Err("role already has a different chat; rotate it instead".into());
            }
            Some(existing) => existing,
            None => StandingRole {
                id: id.clone(),
                role,
                scope_item_id: scope_item_id.to_owned(),
                current_chat_id: None,
                chain: Vec::new(),
                fallback_chain: fallback_chain.to_vec(),
                state: StandingRoleState::Idle,
                worker_model: None,
                read_only: None,
                disabled_at_ms: None,
            },
        };
        // A Space Manager's chain survives turning it off and on: a new
        // holder continues it. Other roles start a fresh chain on adoption.
        let mut trimmed = Vec::new();
        let chain = if role == StandingRoleKind::SpaceManager {
            let mut chain = record.chain.clone();
            if chain.last().map(String::as_str) != Some(chat_id) {
                chain.push(chat_id.to_owned());
            }
            if chain.len() > MAX_CHAIN {
                trimmed.extend(chain.drain(..chain.len() - MAX_CHAIN));
            }
            chain
        } else {
            vec![chat_id.to_owned()]
        };
        // A Space Manager's new holder, the holder before it and any chat
        // trimmed off the chain keep a mark of their own, so each stays
        // read-only for good. A provisional chat's mark rides on its
        // activation row below.
        let space_manager = role == StandingRoleKind::SpaceManager;
        let marks = if space_manager {
            let holder = (!activate_provisional).then_some(chat_id);
            let previous = record.chain.last().map(String::as_str).filter(|previous| *previous != chat_id);
            self.space_manager_holder_marks(
                scope_item_id,
                holder.into_iter().chain(previous).chain(trimmed.iter().map(String::as_str)),
            )
        } else {
            Vec::new()
        };
        let record = StandingRole {
            current_chat_id: Some(chat_id.to_owned()),
            chain,
            ..record
        };
        // Adoption writes only what it changes: who holds the role, plus a
        // fallback chain it was asked to seed when it creates the record. A
        // setting chosen on another device and not synced yet (so there may be
        // no record here at all) is never overwritten with a default or with
        // the value this device read, and `readOnlyOps` is never touched. An
        // empty chain is not written: an absent field already reads as empty.
        // A first start's provisional chat already carries the immutable
        // revision (role included) that the launch checked before writing, so
        // activating it never re-checks text that grew since.
        if role == StandingRoleKind::Manager && !activate_provisional {
            self.check_manager_role_budget(scope_item_id, &record, "Adopting this chat as the Manager")?;
        }
        let mut role_set = holder_fields(&record);
        if !existed && !record.fallback_chain.is_empty() {
            role_set.insert("fallbackChain".to_owned(), json!(record.fallback_chain));
        }
        // A new holder of a vacated role has not been told its item is
        // complete: a reopened item completes again and tells it once more.
        if existed && self.standing_role_completion_notified(role, scope_item_id) {
            role_set.insert("completionNotified".to_owned(), json!(false));
        }
        let mut rows = vec![(KIND_STANDING_ROLES, id, OpKind::Upsert, role_set)];
        rows.extend(marks);
        if activate_provisional {
            let mut activation = fields([("standingRoleSuccessor", Value::Null)]);
            if space_manager {
                activation.insert(FORMER_SPACE_MANAGER.into(), json!(scope_item_id));
            }
            rows.push((KIND_CHATS, chat_id.to_owned(), OpKind::Update, activation));
        }
        self.commit_rows(rows)?;
        Ok(record)
    }

    fn check_rotation_destination(
        &self,
        source: &Chat,
        to: &str,
        to_space: Option<&str>,
    ) -> Result<(), String> {
        let (unusable, space) = match self.chat(to).map_err(|e| e.to_string())? {
            Some(destination) => (
                destination.archived || destination.is_standing_role_predecessor(),
                destination.space_id,
            ),
            None => (false, to_space.map(str::to_owned)),
        };
        if unusable {
            return Err("an archived or superseded chat cannot take over a role".into());
        }
        if source.space_id.is_none() || source.space_id != space {
            return Err("chats must belong to the same Space".into());
        }
        // The same invariants adoption enforces: one role per chat, and the
        // chat lives on the device that owns the Space.
        if let Some(destination) = self.chat(to).map_err(|e| e.to_string())? {
            if self.standing_role_of_chat(to).is_some() {
                return Err("the destination chat already holds a role".into());
            }
            let owner = self
                .space(space.as_deref().unwrap_or_default())
                .map_err(|e| e.to_string())?
                .ok_or("the chat's Space does not exist")?;
            if owner.device_id != destination.device_id {
                return Err("the destination chat's host does not own its Space".into());
            }
        }
        Ok(())
    }

    /// What handing `from` off to `to` would do to a standing role, without
    /// writing. `Ok(None)`: nothing to rotate (an ordinary chat, or a retry
    /// of a hand-off whose role has since moved on). `Ok(Some((role, true)))`:
    /// the role already moved. Errors: `from` was already replaced by some
    /// other chat, or the destination cannot take the role. `to_space` stands
    /// in for a destination chat that does not exist yet.
    fn plan_standing_role_hand_off(
        &self,
        from: &str,
        to: &str,
        to_space: Option<&str>,
    ) -> Result<Option<(StandingRole, bool)>, String> {
        if let Some(role) = self
            .standing_roles()
            .into_iter()
            .find(|role| role.replays_rotation(from, to))
        {
            return Ok(Some((role, true)));
        }
        let source = self
            .chat(from)
            .map_err(|e| e.to_string())?
            .ok_or("source chat does not exist")?;
        if let Some(next) = source.standing_role_successor.as_deref() {
            return if next == to {
                Ok(None)
            } else {
                Err(format!(
                    "the source chat was already replaced by chat {next}"
                ))
            };
        }
        let Some(role) = self.standing_role_of_chat(from) else {
            if self.disabled_space_manager_of_last_holder(from).is_some() {
                return Err("the Space Manager is turned off; turn it on before handing it off".into());
            }
            return Ok(None);
        };
        if from == to {
            return Err("a chat cannot take over its own role".into());
        }
        if let Some(pending) = self.pending_hand_off_of(&role.id)
            && pending.to_chat_id != to
            && self.hand_off_recorded(&pending.from_chat_id, &pending.to_chat_id)
        {
            return Err(format!(
                "a hand-off to chat {} is part-done; retry it to finish",
                pending.to_chat_id
            ));
        }
        self.check_rotation_destination(&source, to, to_space)?;
        Ok(Some((role, false)))
    }

    /// Persist the source's choice of successor before the launch creates,
    /// moves or queues anything. The reservation blocks a different successor
    /// only once the hand-off has moved workers (until then it is replaceable,
    /// since nothing irreversible happened); the rotation clears it.
    /// Ordinary chats and replays reserve nothing.
    pub fn reserve_standing_role_hand_off(
        &mut self,
        from: &str,
        to: &str,
        operation_id: &str,
        to_space: Option<&str>,
    ) -> Result<(), String> {
        let Some((role, false)) = self.plan_standing_role_hand_off(from, to, to_space)? else {
            return Ok(());
        };
        let pending = PendingStandingHandOff {
            from_chat_id: from.to_owned(),
            to_chat_id: to.to_owned(),
            operation_id: operation_id.to_owned(),
        };
        if role.state == StandingRoleState::HandingOff
            && self.pending_hand_off_of(&role.id).as_ref() == Some(&pending)
        {
            return Ok(());
        }
        let mut rows = Vec::new();
        // Replacing a reservation whose successor was created but never got
        // workers or a turn: hide that provisional chat in the same batch, so
        // it does not linger as a stray empty session.
        if let Some(old) = self.pending_hand_off_of(&role.id)
            && old.to_chat_id != to
            && !self.hand_off_recorded(&old.from_chat_id, &old.to_chat_id)
            && let Some(provisional) = self.chat(&old.to_chat_id).map_err(|e| e.to_string())?
            && !provisional.archived
        {
            rows.push((
                KIND_CHATS,
                old.to_chat_id,
                OpKind::Update,
                fields([("archived", json!(true))]),
            ));
        }
        rows.push((
            KIND_STANDING_ROLES,
            role.id,
            OpKind::Update,
            fields([
                ("state", json!(StandingRoleState::HandingOff)),
                ("pendingHandOff", json!(pending)),
            ]),
        ));
        self.commit_rows(rows)
    }

    /// Abandon the uncommitted hand-off `from -> to` reserved under
    /// `operation_id`, in one batch: the role stays with `from` and goes back
    /// to idle, the unused successor is archived and its recorded hand-off is
    /// set aside (so no chain or replay follows it), and every chat under the
    /// successor moves back under `from`. Returns the chats moved back.
    /// Refused unless that exact reservation is still on the role `from`
    /// holds, so a committed hand-off or another operation is never undone.
    pub fn abandon_standing_role_hand_off(
        &mut self,
        from: &str,
        to: &str,
        operation_id: &str,
    ) -> Result<Vec<String>, String> {
        let role = self
            .standing_role_of_chat(from)
            .filter(|role| role.current_chat_id.as_deref() == Some(from))
            .ok_or("the source no longer holds the role")?;
        let expected = PendingStandingHandOff {
            from_chat_id: from.to_owned(),
            to_chat_id: to.to_owned(),
            operation_id: operation_id.to_owned(),
        };
        if self.pending_hand_off_of(&role.id).as_ref() != Some(&expected) {
            return Err("the role no longer reserves this hand-off".into());
        }
        let mut rows = vec![(
            KIND_STANDING_ROLES,
            role.id.clone(),
            OpKind::Update,
            fields([
                ("state", json!(StandingRoleState::Idle)),
                ("pendingHandOff", Value::Null),
            ]),
        )];
        let mut moved = Vec::new();
        if self.chat(to).map_err(|e| e.to_string())?.is_some() {
            let mut successor = fields([("archived", json!(true))]);
            if let Some(provenance) = self
                .overlay_row(KIND_CHATS, to)
                .and_then(|row| row.fields.get("orchestratorHandOff").cloned())
                .filter(|provenance| !provenance.is_null())
            {
                successor.insert("orchestratorHandOff".into(), Value::Null);
                successor.insert(
                    "abandonedHandOff".into(),
                    json!({ "operationId": operation_id, "provenance": provenance }),
                );
            }
            rows.push((KIND_CHATS, to.to_owned(), OpKind::Update, successor));
        }
        // Even when the successor's row is gone (its chat was deleted), its
        // children still name it: they come back, or a retry under a new key
        // would not find them under `from`.
        for chat in self.read_chats().map_err(|e| e.to_string())? {
            if chat.id != from && chat.parent_chat_id.as_deref() == Some(to) {
                rows.push((
                    KIND_CHATS,
                    chat.id.clone(),
                    OpKind::Update,
                    fields([("parentChatId", json!(from))]),
                ));
                moved.push(chat.id);
            }
        }
        self.commit_rows(rows)?;
        Ok(moved)
    }

    /// The part-done hand-off reserved on the role `from` holds: workers
    /// already moved to its successor, the role has not. A new request from
    /// `from` that carries the same inputs resumes this operation.
    pub fn part_done_hand_off_from(&self, from: &str) -> Option<PendingStandingHandOff> {
        let role = self.standing_role_of_chat(from)?;
        let pending = self.pending_hand_off_of(&role.id)?;
        (pending.from_chat_id == from
            && self.hand_off_recorded(&pending.from_chat_id, &pending.to_chat_id))
        .then_some(pending)
    }

    /// Read-only precheck for a hand-off launch, run before anything is
    /// written. The launch holds the engine's launch gate and the hand-off
    /// runs on the source chat's host, so the plan stays true until
    /// [`Self::rotate_standing_role_for_chat`] commits it.
    pub fn check_standing_role_hand_off(
        &self,
        from: &str,
        to: &str,
        to_space: Option<&str>,
    ) -> Result<(), String> {
        self.plan_standing_role_hand_off(from, to, to_space)
            .map(drop)
    }

    /// Rotate the role `from` holds (if any) to `to`. Same planning rules as
    /// [`Self::check_standing_role_hand_off`], so a stale or invalid hand-off
    /// is an error here rather than a silent no-op.
    pub fn rotate_standing_role_for_chat(
        &mut self,
        from: &str,
        to: &str,
    ) -> Result<Option<StandingRole>, String> {
        match self.plan_standing_role_hand_off(from, to, None)? {
            None => Ok(None),
            Some((role, true)) => Ok(Some(role)),
            Some((role, false)) => self
                .rotate_standing_role(role.role, &role.scope_item_id, from, to)
                .map(|(role, _)| Some(role)),
        }
    }

    /// [`Self::rotate_standing_role_for_chat`] for a role move: the move's
    /// `operation` is recorded on `to` in the same batch as the rotation.
    pub fn rotate_standing_role_for_move(
        &mut self,
        from: &str,
        to: &str,
        operation: &str,
    ) -> Result<Option<StandingRole>, String> {
        match self.plan_standing_role_hand_off(from, to, None)? {
            None => Ok(None),
            Some((role, true)) => Ok(Some(role)),
            Some((role, false)) => self
                .rotate_standing_role_with(role.role, &role.scope_item_id, from, to, Some(operation))
                .map(|(role, _)| Some(role)),
        }
    }

    /// Write down the move of `from`'s role before the move changes anything.
    pub fn record_role_move_intent(&mut self, from: &str, intent: &RoleMoveIntent) -> Result<(), String> {
        let value = serde_json::to_value(intent).map_err(|e| e.to_string())?;
        self.commit_rows(vec![(KIND_CHATS, from.to_owned(), OpKind::Update, fields([(ROLE_MOVE_INTENT, value)]))])
    }

    /// Drop `from`'s move intent (a refused move that undid its writes).
    pub fn clear_role_move_intent(&mut self, from: &str) -> Result<(), String> {
        if self.role_move_intent(from).is_none() {
            return Ok(());
        }
        self.commit_rows(vec![(KIND_CHATS, from.to_owned(), OpKind::Update, fields([(ROLE_MOVE_INTENT, Value::Null)]))])
    }

    /// The move `from` started and has not rotated yet.
    pub fn role_move_intent(&self, from: &str) -> Option<RoleMoveIntent> {
        let value = self.overlay_row(KIND_CHATS, from)?.fields.get(ROLE_MOVE_INTENT)?.clone();
        serde_json::from_value(value).ok()
    }

    /// Every chat with an unfinished move, as `(source chat, intent)`.
    pub fn role_move_intents(&self) -> Vec<(String, RoleMoveIntent)> {
        self.overlay_rows(KIND_CHATS)
            .into_iter()
            .filter(|row| !row.deleted)
            .filter_map(|row| {
                let intent = serde_json::from_value(row.fields.get(ROLE_MOVE_INTENT)?.clone()).ok()?;
                Some((row.id, intent))
            })
            .collect()
    }

    /// The operation of the role move that gave `chat` its role, if a move
    /// did.
    pub fn role_move_operation(&self, chat: &str) -> Option<String> {
        self.row(KIND_CHATS, chat)?
            .fields
            .get(ROLE_MOVE_OPERATION)?
            .as_str()
            .map(str::to_owned)
    }

    /// Move the role from `from` to `to`, archiving and hiding `from` in the
    /// same batch. Returns the role and whether this was a replay (the role
    /// already named `to`). Callers create `to` and move workers first; this
    /// only changes who holds the role.
    pub fn rotate_standing_role(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        from: &str,
        to: &str,
    ) -> Result<(StandingRole, bool), String> {
        self.rotate_standing_role_with(role, scope_item_id, from, to, None)
    }

    fn rotate_standing_role_with(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        from: &str,
        to: &str,
        move_operation: Option<&str>,
    ) -> Result<(StandingRole, bool), String> {
        let id = standing_role_id(role, scope_item_id);
        let mut record = self.standing_role_by_id(&id).ok_or("role does not exist")?;
        if record.replays_rotation(from, to) {
            return Ok((record, true));
        }
        if from == to || record.current_chat_id.as_deref() != Some(from) {
            return Err("role is not held by the source chat".into());
        }
        let source = self
            .chat(from)
            .map_err(|e| e.to_string())?
            .ok_or("source chat does not exist")?;
        self.chat(to)
            .map_err(|e| e.to_string())?
            .ok_or("destination chat does not exist")?;
        self.check_rotation_destination(&source, to, None)?;
        let mut rows = self.standing_role_rotation_rows(&mut record, from, to, true);
        rows.extend(self.sidebar_pin_transfer_rows(from, to));
        if move_operation.is_some() {
            rows.push((KIND_CHATS, from.to_owned(), OpKind::Update, fields([(ROLE_MOVE_INTENT, Value::Null)])));
        }
        rows.push((
            KIND_CHATS,
            to.to_owned(),
            OpKind::Update,
            match move_operation {
                Some(operation) => fields([
                    ("agentHandOffCompleted", json!(true)),
                    (ROLE_MOVE_OPERATION, json!(operation)),
                ]),
                None => fields([("agentHandOffCompleted", json!(true))]),
            },
        ));
        self.commit_rows(rows)?;
        Ok((record, false))
    }

    /// Rows for the role rotation and the user's archive choice, ready to
    /// commit alongside the sidebar pin and hand-off completion marker.
    pub(super) fn user_hand_off_role_rows(
        &self,
        from: &str,
        to: &str,
        archive: Option<bool>,
    ) -> Result<Vec<RegistryUpdate>, String> {
        if let Some((mut record, false)) = self.plan_standing_role_hand_off(from, to, None)? {
            return Ok(self.standing_role_rotation_rows(
                &mut record,
                from,
                to,
                archive.unwrap_or(true),
            ));
        }
        Ok(if archive == Some(true) {
            vec![(
                KIND_CHATS,
                from.to_owned(),
                OpKind::Update,
                fields([("archived", json!(true)), (HANDED_OFF_TO, json!(to))]),
            )]
        } else {
            Vec::new()
        })
    }

    /// The chat a terminal hand-off made out of `chat_id`, read only from the
    /// marker on the chat's own row: `handedOffTo`, or a rotated standing
    /// role's `standingRoleSuccessor`. The successor's row plays no part, so a
    /// successor that is deleted or not synced yet cannot bring the chat back.
    /// A hand-off that archived nothing (credit limit, archive declined) leaves
    /// no marker.
    pub fn superseded_by(&self, chat_id: &str) -> Option<String> {
        let row = self.overlay_row(KIND_CHATS, chat_id)?;
        [HANDED_OFF_TO, "standingRoleSuccessor"]
            .into_iter()
            .find_map(|key| row.fields.get(key).and_then(Value::as_str))
            .filter(|successor| !successor.is_empty() && !successor.starts_with(mast_proto::STANDING_ROLE_PROVISIONAL_PREFIX))
            .map(str::to_owned)
    }

    fn hand_off_stopped(&self, chat_id: &str) -> bool {
        self.overlay_row(KIND_CHATS, chat_id)
            .is_some_and(|row| row.fields.get(HANDED_OFF_STOPPED).and_then(Value::as_bool) == Some(true))
    }

    /// The predecessor `chat_id` waits on: set when `chat_id` is the successor
    /// of a terminal hand-off whose predecessor is not yet confirmed stopped.
    /// Read only from registry rows, so a restart finds the same answer: the
    /// successor's turns keep waiting until the stop is confirmed again and
    /// recorded.
    pub fn hand_off_awaiting_stop(&self, chat_id: &str) -> Option<String> {
        let row = self.overlay_row(KIND_CHATS, chat_id)?;
        let from = row
            .fields
            .get("orchestratorHandOff")
            .and_then(|handoff| handoff.get("fromChatId"))
            .and_then(Value::as_str)?;
        (self.superseded_by(from).as_deref() == Some(chat_id) && !self.hand_off_stopped(from))
            .then(|| from.to_owned())
    }

    /// The newest successors of terminal hand-offs whose predecessor is
    /// confirmed stopped (the takeover is complete), newest first.
    pub fn recent_terminal_hand_off_successors(&self, limit: usize) -> Vec<String> {
        let mut found: Vec<(i64, String)> = self
            .read_chats()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|chat| {
                let row = self.overlay_row(KIND_CHATS, &chat.id)?;
                let provenance = row.fields.get("orchestratorHandOff")?;
                let from = provenance.get("fromChatId")?.as_str()?;
                (self.superseded_by(from).as_deref() == Some(chat.id.as_str()) && self.hand_off_stopped(from))
                    .then(|| (provenance.get("at").and_then(Value::as_i64).unwrap_or_default(), chat.id))
            })
            .collect();
        found.sort_by(|a, b| b.cmp(a));
        found.into_iter().take(limit).map(|(_, id)| id).collect()
    }

    /// Chats a terminal hand-off ended whose stop is not confirmed yet.
    pub fn hand_off_stops_pending(&self) -> Vec<String> {
        self.read_chats()
            .unwrap_or_default()
            .into_iter()
            .filter(|chat| self.superseded_by(&chat.id).is_some() && !self.hand_off_stopped(&chat.id))
            .map(|chat| chat.id)
            .collect()
    }

    /// Record that the chat's turn and its in-flight effects are stopped.
    /// `false` when the chat was not handed off or the record already exists.
    pub fn mark_hand_off_stopped(&mut self, chat_id: &str) -> Result<bool, String> {
        if self.superseded_by(chat_id).is_none() || self.hand_off_stopped(chat_id) {
            return Ok(false);
        }
        self.commit_rows(vec![(
            KIND_CHATS,
            chat_id.to_owned(),
            OpKind::Update,
            fields([(HANDED_OFF_STOPPED, json!(true))]),
        )])
        .map(|()| true)
    }

    /// End a chat with no standing role by an agent's own hand-off: archive it
    /// and write the marker, with the pin moved to the successor, in one batch.
    /// A replay changes nothing; a chat already handed off to another
    /// successor is an error.
    pub fn end_chat_by_hand_off(&mut self, from: &str, to: &str) -> Result<(), String> {
        if !self.hand_off_recorded(from, to) {
            return Err("the chat hand-off was not recorded".into());
        }
        match self.superseded_by(from) {
            Some(existing) if existing == to => return Ok(()),
            Some(_) => return Err("source already handed off to another chat".into()),
            None => {}
        }
        let mut rows: Vec<RegistryUpdate> = vec![(
            KIND_CHATS,
            from.to_owned(),
            OpKind::Update,
            fields([("archived", json!(true)), (HANDED_OFF_TO, json!(to))]),
        )];
        rows.extend(self.sidebar_pin_transfer_rows(from, to));
        self.commit_rows(rows)
    }

    fn standing_role_rotation_rows(
        &self,
        record: &mut StandingRole,
        from: &str,
        to: &str,
        archive: bool,
    ) -> Vec<RegistryUpdate> {
        record.current_chat_id = Some(to.to_owned());
        record.chain.push(to.to_owned());
        let mut trimmed = Vec::new();
        if record.chain.len() > MAX_CHAIN {
            let excess = record.chain.len() - MAX_CHAIN;
            trimmed.extend(record.chain.drain(..excess));
        }
        // A Space Manager's holders, leaving or trimmed off the chain, keep
        // a mark of their own so they stay read-only for good.
        let space_manager = record.role == StandingRoleKind::SpaceManager;
        let marks = if space_manager {
            self.space_manager_holder_marks(
                &record.scope_item_id,
                std::iter::once(to).chain(trimmed.iter().map(String::as_str)),
            )
        } else {
            Vec::new()
        };
        record.state = StandingRoleState::Idle;
        // Only the holder fields: the settings on the row (read-only, worker
        // model, fallback chain, `readOnlyOps`) are never rewritten with the
        // values read for the plan, so an edit made meanwhile, here or on
        // another device, is kept.
        let mut role_set = holder_fields(record);
        role_set.insert("pendingHandOff".into(), Value::Null);
        let mut source_set = fields([("standingRoleSuccessor", json!(to))]);
        if archive {
            source_set.insert("archived".into(), json!(true));
        }
        if space_manager {
            source_set.insert(FORMER_SPACE_MANAGER.into(), json!(record.scope_item_id));
        }
        let mut rows = vec![
            (
                KIND_STANDING_ROLES,
                record.id.clone(),
                OpKind::Update,
                role_set,
            ),
            (KIND_CHATS, from.to_owned(), OpKind::Update, source_set),
        ];
        rows.extend(marks);
        rows
    }

    /// Set the model a Manager's workers start on; `None` restores the
    /// default. The role must already have a record.
    pub fn set_standing_role_worker_model(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        worker_model: Option<StandingRoleModel>,
    ) -> Result<(), String> {
        if let Some(model) = &worker_model {
            StandingRoleModel::validate_chain(std::slice::from_ref(model))?;
        }
        let id = standing_role_id(role, scope_item_id);
        let mut record = self.standing_role_by_id(&id).ok_or("role does not exist")?;
        if role == StandingRoleKind::Manager {
            record.worker_model = worker_model.clone();
            self.check_manager_role_budget(scope_item_id, &record, "Changing the worker model")?;
        }
        self.commit_rows(vec![(
            KIND_STANDING_ROLES,
            id,
            OpKind::Update,
            fields([("workerModel", json!(worker_model))]),
        )])
    }

    /// Whether the completion pass already ran for this role.
    pub fn standing_role_completion_notified(&self, role: StandingRoleKind, scope_item_id: &str) -> bool {
        let id = standing_role_id(role, scope_item_id);
        self.overlay_row(KIND_STANDING_ROLES, &id)
            .and_then(|row| row_to::<RawStandingRole>(&row))
            .is_some_and(|raw| raw.completion_notified)
    }

    /// Record that the completion pass ran (`true`), or that the item
    /// reopened so its next completion is told again (`false`); synced, so
    /// it survives restarts and wake TTL expiry. Repeating it writes nothing.
    pub fn set_standing_role_completion_notified(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        notified: bool,
    ) -> Result<(), String> {
        if self.standing_role_completion_notified(role, scope_item_id) == notified {
            return Ok(());
        }
        let id = standing_role_id(role, scope_item_id);
        self.standing_role_by_id(&id).ok_or("role does not exist")?;
        self.commit_rows(vec![(
            KIND_STANDING_ROLES,
            id,
            OpKind::Update,
            fields([("completionNotified", json!(notified))]),
        )])
    }

    pub fn set_standing_role_state(
        &mut self,
        role: StandingRoleKind,
        scope_item_id: &str,
        state: StandingRoleState,
    ) -> Result<(), String> {
        let id = standing_role_id(role, scope_item_id);
        self.standing_role_by_id(&id).ok_or("role does not exist")?;
        self.commit_rows(vec![(
            KIND_STANDING_ROLES,
            id,
            OpKind::Update,
            fields([("state", json!(state))]),
        )])
    }
}

/// The fields a role's holder changes: who holds it, the chain of holders and
/// its state, plus the identity an upsert needs. Settings are not among them.
fn holder_fields(role: &StandingRole) -> BTreeMap<String, Value> {
    fields([
        ("id", json!(role.id)),
        ("role", json!(role.role)),
        ("scopeItemId", json!(role.scope_item_id)),
        ("currentChatId", json!(role.current_chat_id)),
        ("chain", json!(role.chain)),
        ("state", json!(role.state)),
    ])
}
