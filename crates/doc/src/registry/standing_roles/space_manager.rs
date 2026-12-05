//! The Space Manager role row: one per Space, scoped by the Space id. Turning
//! it on creates or re-opens the row with no chat; turning it off clears the
//! holder and keeps the chain, so turning it on again continues the chain.
//!
//! Every setting write carries an operation id. Each id is recorded as its own
//! field on the row (`op:<id>`), not in a shared list: registry fields merge
//! last-writer-wins per field, so two devices recording ids at once keep both,
//! and a retry of an old "on" can never undo a newer "off".

use super::*;

/// Prefix of the per-operation marker fields on a Space Manager row.
const OP_FIELD_PREFIX: &str = "op:";

/// Newest operation markers kept on one row; older ones are deleted when a new
/// one is written, which keeps the row far under the op size limit.
const KEEP_OPS: usize = 32;

/// Longest operation id accepted, so a marker field name stays small.
pub const MAX_SPACE_MANAGER_OPERATION_ID_LEN: usize = 128;

/// Field set once the Space owner has acted on a turn-off: holds the
/// `disabledAtMs` it handled, so each turn-off is acted on once, whichever
/// device wrote it.
const DISABLE_HANDLED: &str = "disableHandledAtMs";

/// Fields recording the newest turn-off as an event: its time and the chat
/// that held the role. Turning on again clears `disabledAtMs` but keeps
/// these, so an off-then-on before the owner's pass is still acted on.
const LAST_DISABLED_AT: &str = "lastDisabledAtMs";
const LAST_DISABLED_HOLDER: &str = "lastDisabledHolder";

/// Field on a chat row naming the Space whose Space Manager the chat has
/// been. Written with each change of holder (on the new holder, the one
/// before it and any chat trimmed off the chain), never cleared, so a former
/// holder stays read-only however long the chain grows.
pub(super) const FORMER_SPACE_MANAGER: &str = "formerSpaceManagerOf";

/// Field holding the user's choice to skip the bulk-change confirmation for
/// this Space Manager. Written only by the user-facing RPC.
const SKIP_BULK_CONFIRMATION: &str = "skipBulkConfirmation";

/// What a turn-on or turn-off did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceManagerToggle {
    /// `false` for a replayed operation or a role already in that state.
    pub changed: bool,
    /// The chat that held the role when a turn-off cleared it.
    pub previous_holder: Option<String>,
}

/// A turn-off the Space owner has not acted on yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceManagerDisablePending {
    pub space_id: String,
    pub disabled_at_ms: i64,
    /// The last chat to hold the role, which is told and whose wakes clear.
    pub last_holder: Option<String>,
}

impl RegistryDoc {
    /// The Space's Space Manager row, on or off.
    pub fn space_manager(&self, space_id: &str) -> Option<StandingRole> {
        self.standing_role(StandingRoleKind::SpaceManager, space_id)
    }

    /// Whether the Space has a Space Manager row that is turned on. A Space
    /// that no longer exists has none: the row is inert.
    pub fn space_manager_enabled(&self, space_id: &str) -> bool {
        self.space_manager(space_id).is_some_and(|role| role.is_enabled_space_manager())
            && self.space(space_id).ok().flatten().is_some()
    }

    fn space_manager_row_fields(&self, space_id: &str) -> Option<BTreeMap<String, Value>> {
        self.overlay_row(KIND_STANDING_ROLES, &standing_role_id(StandingRoleKind::SpaceManager, space_id))
            .map(|row| row.fields)
    }

    fn space_manager_op_seen(&self, space_id: &str, operation_id: &str) -> bool {
        self.space_manager_row_fields(space_id).is_some_and(|fields| {
            fields
                .get(&format!("{OP_FIELD_PREFIX}{operation_id}"))
                .is_some_and(|value| !value.is_null())
        })
    }

    /// The fields that record `operation_id` and delete the oldest markers
    /// past [`KEEP_OPS`].
    fn space_manager_op_fields(&self, space_id: &str, operation_id: &str) -> BTreeMap<String, Value> {
        let now = Self::now_ms();
        let mut markers: Vec<(i64, String)> = self
            .space_manager_row_fields(space_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|(key, value)| key.starts_with(OP_FIELD_PREFIX) && !value.is_null())
            .map(|(key, value)| (value.as_i64().unwrap_or_default(), key))
            .collect();
        markers.sort();
        let mut set = BTreeMap::new();
        let excess = (markers.len() + 1).saturating_sub(KEEP_OPS);
        for (_, key) in markers.into_iter().take(excess) {
            set.insert(key, Value::Null);
        }
        set.insert(format!("{OP_FIELD_PREFIX}{operation_id}"), json!(now));
        set
    }

    fn check_space_manager_operation(operation_id: &str) -> Result<(), String> {
        if operation_id.is_empty() || operation_id.len() > MAX_SPACE_MANAGER_OPERATION_ID_LEN {
            return Err(format!(
                "an operation id is 1 to {MAX_SPACE_MANAGER_OPERATION_ID_LEN} characters"
            ));
        }
        Ok(())
    }

    /// Write `set` to the Space Manager row with the operation marker, creating
    /// the placeholder (identity only, no holder) when there is no row.
    fn write_space_manager_fields(
        &mut self,
        space_id: &str,
        operation_id: &str,
        mut set: BTreeMap<String, Value>,
    ) -> Result<(), String> {
        let id = standing_role_id(StandingRoleKind::SpaceManager, space_id);
        set.extend(self.space_manager_op_fields(space_id, operation_id));
        let op = if self.overlay_row(KIND_STANDING_ROLES, &id).is_some() {
            OpKind::Update
        } else {
            set.insert("id".into(), json!(id));
            set.insert("role".into(), json!(StandingRoleKind::SpaceManager));
            set.insert("scopeItemId".into(), json!(space_id));
            OpKind::Upsert
        };
        self.commit_rows(vec![(KIND_STANDING_ROLES, id, op, set)])
    }

    /// Turn the Space's Space Manager on or off. On creates the row with no
    /// chat, or clears `disabledAtMs` on an existing one; the chain stays. Off
    /// sets `disabledAtMs` and clears the holder; the chain stays, and the
    /// Space owner then clears the old holder's wakes and tells it. Refused:
    /// a missing Space (on), and turning off while a hand-off is pending.
    /// Turning off a role that has no row writes nothing. A repeated
    /// operation id applies nothing, even after a later change.
    pub fn set_space_manager_enabled(
        &mut self,
        space_id: &str,
        enabled: bool,
        operation_id: &str,
    ) -> Result<SpaceManagerToggle, String> {
        Self::check_space_manager_operation(operation_id)?;
        let unchanged = SpaceManagerToggle { changed: false, previous_holder: None };
        if self.space_manager_op_seen(space_id, operation_id) {
            return Ok(unchanged);
        }
        let existing = self.space_manager(space_id);
        if enabled {
            self.space(space_id)
                .map_err(|e| e.to_string())?
                .ok_or("the Space does not exist")?;
            if existing.as_ref().is_some_and(StandingRole::is_enabled_space_manager) {
                self.write_space_manager_fields(space_id, operation_id, BTreeMap::new())?;
                return Ok(unchanged);
            }
            // Clear the holder too: one a concurrent adoption wrote after an
            // older turn-off must not come back with the role.
            self.write_space_manager_fields(
                space_id,
                operation_id,
                fields([("disabledAtMs", Value::Null), ("currentChatId", Value::Null)]),
            )?;
            return Ok(SpaceManagerToggle { changed: true, previous_holder: None });
        }
        // Off with no row (or no Space) leaves nothing behind: no
        // placeholder is written for a role that was never on.
        let Some(existing) = existing else { return Ok(unchanged) };
        if existing.disabled_at_ms.is_some() {
            self.write_space_manager_fields(space_id, operation_id, BTreeMap::new())?;
            return Ok(unchanged);
        }
        if let Some(pending) = self.pending_standing_hand_off(StandingRoleKind::SpaceManager, space_id) {
            return Err(format!(
                "the Space Manager is handing off to chat {}; turn it off once the hand-off finishes",
                pending.to_chat_id
            ));
        }
        let previous_holder = existing.current_chat_id;
        // Later than the previous turn-off, so two in one millisecond are
        // still two events.
        let previous_disable = self
            .space_manager_row_fields(space_id)
            .and_then(|fields| fields.get(LAST_DISABLED_AT).and_then(Value::as_i64));
        let now = previous_disable.map_or(Self::now_ms(), |at| Self::now_ms().max(at + 1));
        self.write_space_manager_fields(
            space_id,
            operation_id,
            fields([
                ("disabledAtMs", json!(now)),
                (LAST_DISABLED_AT, json!(now)),
                (LAST_DISABLED_HOLDER, json!(previous_holder)),
                ("currentChatId", Value::Null),
                ("state", json!(StandingRoleState::Idle)),
            ]),
        )?;
        Ok(SpaceManagerToggle { changed: true, previous_holder })
    }

    /// Whether the user chose to let this Space's Space Manager apply bulk
    /// outline changes without a confirmation.
    pub fn space_manager_skips_bulk_confirmation(&self, space_id: &str) -> bool {
        self.space_manager_row_fields(space_id)
            .and_then(|fields| fields.get(SKIP_BULK_CONFIRMATION).and_then(Value::as_bool))
            .unwrap_or(false)
    }

    /// Record the user's bulk-confirmation choice on the role row, so it
    /// follows the role through hand-offs and to paired devices. Same replay
    /// rule as [`Self::set_space_manager_enabled`]; the row must exist.
    pub fn set_space_manager_skip_bulk_confirmation(
        &mut self,
        space_id: &str,
        skip: bool,
        operation_id: &str,
    ) -> Result<(), String> {
        Self::check_space_manager_operation(operation_id)?;
        if self.space_manager_op_seen(space_id, operation_id) {
            return Ok(());
        }
        self.space_manager(space_id).ok_or("the Space has no Space Manager")?;
        self.write_space_manager_fields(space_id, operation_id, fields([(SKIP_BULK_CONFIRMATION, json!(skip))]))
    }

    /// Whether `chat_id` is, or is about to become, a Space Manager: the
    /// holder of a role that is on, the successor a reserved hand-off names,
    /// or a provisional first start. All count, so its runs are read-only
    /// before anything adopted it.
    pub fn chat_is_space_manager(&self, chat_id: &str) -> bool {
        let held = self.standing_roles().into_iter().any(|role| {
            role.is_enabled_space_manager()
                && (role.current_chat_id.as_deref() == Some(chat_id)
                    || self
                        .pending_hand_off_of(&role.id)
                        .is_some_and(|pending| pending.to_chat_id == chat_id))
        });
        held || self
            .chat(chat_id)
            .ok()
            .flatten()
            .is_some_and(|chat| chat.standing_role_provisional_scope(StandingRoleKind::SpaceManager).is_some())
    }

    /// Whether `chat_id` ever held a Space Manager role: it carries the
    /// `formerSpaceManagerOf` mark, or it is in a chain, on or off (rows
    /// written before the mark existed, and a holder whose row was not
    /// synced when it was adopted). Such a chat stays read-only after the
    /// role is turned off or handed on: it never gains write access by
    /// losing the role, however far the chain moves past it.
    pub fn chat_was_space_manager(&self, chat_id: &str) -> bool {
        let marked = self.overlay_row(KIND_CHATS, chat_id).is_some_and(|row| {
            !row.deleted && row.fields.get(FORMER_SPACE_MANAGER).and_then(Value::as_str).is_some_and(|space| !space.is_empty())
        });
        marked
            || self.standing_roles().into_iter().any(|role| {
                role.role == StandingRoleKind::SpaceManager && role.chain.iter().any(|id| id == chat_id)
            })
    }

    /// [`Self::standing_role_of_chat`], [`Self::chat_is_space_manager`] and
    /// [`Self::chat_was_space_manager`] for every chat at once: the roles are
    /// decoded once and the chat rows visited once, instead of once per chat.
    /// Chat ingest reads this on every chat-list change.
    pub fn chat_role_flags(&self) -> ChatRoleFlags {
        let raws = self.read_kind::<RawStandingRole>(KIND_STANDING_ROLES);
        let mut flags = ChatRoleFlags::default();
        // The first role in read order wins, as in `standing_role_of_chat`.
        for raw in &raws {
            if let Some(holder) = raw.holder() {
                flags.held.entry(holder.to_owned()).or_insert(raw.role);
            }
        }
        for role in raws.into_iter().map(StandingRole::from) {
            if role.is_enabled_space_manager() {
                if let Some(chat) = &role.current_chat_id {
                    flags.space_managers.insert(chat.clone());
                }
                if let Some(pending) = self.pending_hand_off_of(&role.id) {
                    flags.space_managers.insert(pending.to_chat_id);
                }
            }
            if role.role == StandingRoleKind::SpaceManager {
                flags.space_managers.extend(role.chain.iter().cloned());
            }
        }
        // Marked former holders; provisional first starts are rare, so only
        // those rows are decoded to read their scope.
        let mut provisional = Vec::new();
        self.visit_rows(KIND_CHATS, |row| {
            if row.fields.get(FORMER_SPACE_MANAGER).and_then(Value::as_str).is_some_and(|space| !space.is_empty()) {
                flags.space_managers.insert(row.id.clone());
            } else if row
                .fields
                .get("standingRoleSuccessor")
                .and_then(Value::as_str)
                .is_some_and(|marker| marker.starts_with(mast_proto::STANDING_ROLE_PROVISIONAL_PREFIX))
            {
                provisional.push(row.id.clone());
            }
        });
        for id in provisional {
            if self.chat(&id).ok().flatten().is_some_and(|chat| {
                chat.standing_role_provisional_scope(StandingRoleKind::SpaceManager).is_some()
            }) {
                flags.space_managers.insert(id);
            }
        }
        flags
    }

    /// The rows marking each of `chats` as a former holder of `space_id`'s
    /// Space Manager: one per chat whose row exists and is not marked yet.
    /// A registry update on a missing row is dropped, so a chat not here yet
    /// is marked when it next leaves the role or the chain.
    pub(super) fn space_manager_holder_marks<'a>(
        &self,
        space_id: &str,
        chats: impl Iterator<Item = &'a str>,
    ) -> Vec<RegistryUpdate> {
        let mut seen = BTreeSet::new();
        chats
            .filter(|chat| seen.insert(*chat))
            .filter(|chat| {
                self.overlay_row(KIND_CHATS, chat).is_some_and(|row| {
                    !row.deleted && row.fields.get(FORMER_SPACE_MANAGER).and_then(Value::as_str) != Some(space_id)
                })
            })
            .map(|chat| {
                (
                    KIND_CHATS,
                    chat.to_owned(),
                    OpKind::Update,
                    fields([(FORMER_SPACE_MANAGER, json!(space_id))]),
                )
            })
            .collect()
    }

    /// The Space whose Space Manager `chat_id` is right now: the current
    /// holder of a role that is on, in a Space that exists and is the chat's
    /// own. Read on every call, so turning the role off or handing it on
    /// takes the rights away at the next call.
    pub fn space_manager_space_of_chat(&self, chat_id: &str) -> Option<String> {
        let role = self.standing_role_of_chat(chat_id)?;
        self.space_manager_space_of_role(chat_id, &role)
    }

    /// [`Self::space_manager_space_of_chat`] given the role `chat_id` holds
    /// (already looked up by the caller).
    pub fn space_manager_space_of_role(&self, chat_id: &str, role: &StandingRole) -> Option<String> {
        if !role.is_enabled_space_manager() || !self.space_manager_enabled(&role.scope_item_id) {
            return None;
        }
        let chat = self.chat(chat_id).ok().flatten()?;
        (chat.space_id.as_deref() == Some(role.scope_item_id.as_str())).then(|| role.scope_item_id.clone())
    }

    /// The Space Manager turned off whose last chat `chat_id` was, if any.
    pub(super) fn disabled_space_manager_of_last_holder(&self, chat_id: &str) -> Option<StandingRole> {
        self.standing_roles().into_iter().find(|role| {
            role.role == StandingRoleKind::SpaceManager
                && role.disabled_at_ms.is_some()
                && role.chain.last().map(String::as_str) == Some(chat_id)
        })
    }

    /// Turn-offs of Space Managers in Spaces `device_id` owns that the owner
    /// has not acted on yet, whichever device wrote them. Keyed to the newest
    /// turn-off event, not the current state: one followed by a turn-on
    /// before the owner's pass is still pending.
    pub fn space_manager_disables_pending(&self, device_id: &str) -> Vec<SpaceManagerDisablePending> {
        self.standing_roles()
            .into_iter()
            .filter(|role| role.role == StandingRoleKind::SpaceManager)
            .filter_map(|role| {
                let fields = self.space_manager_row_fields(&role.scope_item_id)?;
                let disabled_at_ms = fields
                    .get(LAST_DISABLED_AT)
                    .and_then(Value::as_i64)
                    .or(role.disabled_at_ms)?;
                let owner = self.space(&role.scope_item_id).ok().flatten()?;
                if owner.device_id != device_id {
                    return None;
                }
                let handled = fields.get(DISABLE_HANDLED).and_then(Value::as_i64);
                if handled == Some(disabled_at_ms) {
                    return None;
                }
                // Still off: the chain's last chat, which also covers one a
                // concurrent adoption added. Back on: the chat that held it
                // at the turn-off, not a later holder, and none when that
                // chat holds the role again.
                let last_holder = if role.disabled_at_ms.is_some() {
                    role.chain.last().cloned()
                } else {
                    fields
                        .get(LAST_DISABLED_HOLDER)
                        .and_then(Value::as_str)
                        .filter(|holder| role.current_chat_id.as_deref() != Some(*holder))
                        .map(str::to_owned)
                };
                Some(SpaceManagerDisablePending {
                    space_id: role.scope_item_id.clone(),
                    disabled_at_ms,
                    last_holder,
                })
            })
            .collect()
    }

    /// Record that the owner acted on the turn-off at `disabled_at_ms`.
    pub fn mark_space_manager_disable_handled(
        &mut self,
        space_id: &str,
        disabled_at_ms: i64,
    ) -> Result<(), String> {
        let id = standing_role_id(StandingRoleKind::SpaceManager, space_id);
        self.space_manager(space_id).ok_or("the Space has no Space Manager")?;
        self.commit_rows(vec![(
            KIND_STANDING_ROLES,
            id,
            OpKind::Update,
            fields([(DISABLE_HANDLED, json!(disabled_at_ms))]),
        )])
    }

    /// The adoption checks only a Space Manager has: the scope is the chat's
    /// own Space, which exists, and the role is turned on.
    pub(super) fn check_space_manager_adoption(&self, space_id: &str, chat: &Chat) -> Result<(), String> {
        if chat.space_id.as_deref() != Some(space_id) {
            return Err("a Space Manager must be a chat in its own Space".into());
        }
        self.space(space_id)
            .map_err(|e| e.to_string())?
            .ok_or("the Space does not exist")?;
        match self.space_manager(space_id) {
            Some(role) if role.disabled_at_ms.is_none() => Ok(()),
            Some(_) => Err("the Space Manager is turned off; turn it on first".into()),
            None => Err("the Space has no Space Manager; turn it on first".into()),
        }
    }
}

/// Role facts of every chat, from [`RegistryDoc::chat_role_flags`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChatRoleFlags {
    /// Chat → kind of the role it holds now (what `standing_role_of_chat`
    /// returns for it).
    pub held: std::collections::HashMap<String, StandingRoleKind>,
    /// Chats that are, will be, or ever were a Space Manager
    /// (`chat_is_space_manager || chat_was_space_manager`).
    pub space_managers: std::collections::HashSet<String>,
}

#[cfg(test)]
#[path = "space_manager_tests.rs"]
mod tests;
