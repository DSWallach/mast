//! The pending-message queue on a session doc.
//!
//! What you typed while the agent was busy, held where every device can see it
//! (and edit it) until the host has somewhere to put it. Distinct from the
//! `commands` ledger next door: commands are append-only and immutable by
//! design (rule 1), and a queue whose rows can be retyped, reordered and
//! dropped is the opposite of that. So it gets its own container.
//!
//! `queue` is a **LoroMovableList** rather than the plain `LoroList` the rest
//! of the doc uses. A plain list has no move: reordering means delete+insert,
//! which two devices doing it at once resolve into duplicated or lost rows.
//! MovableList carries a real move op, so concurrent reorders converge on one
//! order with every row still present exactly once.
//!
//! Writers: any device (unlike `messages`, which is host-only). The host is
//! the only one that *takes* from the queue — see `DocHost::drain_queue`.

use loro::ToJson;
use serde::{Deserialize, Serialize};

use crate::schema::{DocError, SessionDoc};

/// One unsent message waiting its turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    /// Stable through promotion: the host uses this as the transcript user
    /// message id when the row is finally dispatched.
    pub id: String,
    /// What the user typed. Never empty — emptying it deletes the row.
    pub text: String,
    /// Committed upload paths, staged at queue time so the row never points at
    /// files that only exist on the device that typed it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// Do not automatically steer this row into a live turn. The row remains
    /// visible until turn end or an explicit Steer now / Send now action.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hold_for_turn_end: bool,
    /// Device that queued it.
    pub issued_by: String,
    /// Epoch millis.
    pub issued_at: i64,
    /// Epoch millis of the last text edit, when there has been one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<i64>,
    /// Host-authoritative barrier preventing this row from reaching the
    /// agent while a client has an edit open. Expired edits fail closed into
    /// `ReviewRequired`; they never silently become sendable again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_gate: Option<QueueDeliveryGate>,
    /// The agent chat whose `send_message` queued this row. Absent on rows a
    /// person typed and on rows written before the field existed; such rows
    /// are never folded into a later note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_chat_id: Option<String>,
    /// Who started this row's turn. Written by the sender, never inferred
    /// from `source_chat_id`; absent on older rows, which are agent-led.
    #[serde(default, skip_serializing_if = "mast_proto::TurnOrigin::is_agent")]
    pub origin: mast_proto::TurnOrigin,
}

/// Most queued rows one delivery may fold in ahead of a new note from the
/// same sender, not counting the note.
pub const FOLD_MAX_ROWS: usize = 8;
/// Most bytes of folded row text one delivery may carry, not counting the
/// note. Rows past either cap stay queued and are delivered after the note.
pub const FOLD_MAX_BYTES: usize = 24_000;
/// Budget for rows held until work arrives, checked at send time only.
pub const HELD_MAX_ROWS: usize = 32;
pub const HELD_MAX_BYTES: usize = 96_000;

/// Why a queued row is not currently eligible for automatic or explicit
/// delivery. Kept on the row so moves preserve it and deleting the row cannot
/// leave an orphaned lease behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum QueueDeliveryGate {
    Editing {
        lease_id: String,
        owner_device_id: String,
        owner_instance_id: String,
        acquired_at_ms: i64,
        expires_at_ms: i64,
        base_text_hash: String,
    },
    ReviewRequired {
        previous_lease_id: String,
        owner_device_id: String,
        since_ms: i64,
        base_text_hash: String,
    },
    /// The host refused to start this row: its pinned Work Outline
    /// instruction revision differs from what the harness's native session
    /// carries, and the harness can only apply it in a fresh session
    /// (`instructionContextResetRequired`). The row waits, blocking the
    /// queue head, until the user confirms with the
    /// `confirmInstructionContextReset` command (which clears this gate and
    /// marks the row confirmed) or edits / removes the row. Older hosts read
    /// the unknown kind as `ReviewRequired` (fail closed).
    InstructionContextResetRequired {
        harness: mast_proto::HarnessId,
        revision_id: String,
        revision_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_revision_id: Option<String>,
        since_ms: i64,
    },
    /// An instruction-only note from another chat. It sends nothing and wakes
    /// nobody; the next delivery that starts or steers a turn for this chat
    /// takes it along (`take_release_rows`). Older hosts read the unknown
    /// kind as `ReviewRequired` (fail closed).
    HeldUntilWork { since_ms: i64 },
}

/// Root map of rows taken for delivery whose dispatch is not yet settled,
/// keyed by queue row id. Independent of the queue so older readers ignore it.
const DELIVERY_CLAIMS_KEY: &str = "queueDeliveryClaims";
const CLAIMED_BY_KEY: &str = "claimedBy";
const CLAIMED_AT_KEY: &str = "claimedAtMs";

/// A queue row taken for delivery, with what dispatch needs to put it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueDeliveryClaim {
    pub item: QueuedMessage,
    /// Device whose host took the row, and when (epoch millis).
    pub claimed_by: String,
    pub claimed_at_ms: i64,
    pub pin: Option<mast_proto::InstructionRevisionPin>,
    pub reset_confirmed: bool,
}

/// Row-map key holding a queued row's captured instruction revision pin.
const QUEUED_INSTRUCTIONS_KEY: &str = "instructions";

/// Row-map key: the user confirmed a context reset for this row's revision
/// (kept on the row so the confirmation survives the Turn boundary).
const QUEUED_CONTEXT_RESET_CONFIRMED_KEY: &str = "contextResetConfirmed";
const QUEUE_RELEASES_KEY: &str = "queueReleases";

fn is_false(value: &bool) -> bool {
    !*value
}

impl QueuedMessage {
    pub fn new(
        id: impl Into<String>,
        text: impl Into<String>,
        issued_by: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            attachments: Vec::new(),
            hold_for_turn_end: false,
            issued_by: issued_by.into(),
            issued_at: 0,
            edited_at: None,
            delivery_gate: None,
            source_chat_id: None,
            origin: mast_proto::TurnOrigin::Agent,
        }
    }
}

const ATTACHMENT_ONLY_PROMPT: &str = "See the attached image(s).";
const ATTACHMENT_PROMPT_HEADER: &str = "Attached images (local files — open them to view):";

/// Queue rows keep the user's editable text separate from attachment paths.
/// Rebuild the transcript/harness transport only when the row is dispatched.
///
/// Older clients stored the already-expanded prompt in `text`; recognize the
/// exact trailer implied by `attachments` so those rows are not expanded a
/// second time after an upgrade.
pub fn queued_message_prompt(text: &str, attachments: &[String]) -> String {
    if attachments.is_empty() {
        return text.to_string();
    }
    let refs = attachments
        .iter()
        .map(|path| format!("- {path}"))
        .collect::<Vec<_>>()
        .join("\n");
    let trailer = format!("\n\n{ATTACHMENT_PROMPT_HEADER}\n{refs}");
    let body = text.strip_suffix(&trailer).unwrap_or(text);
    let body = if body.trim().is_empty() {
        ATTACHMENT_ONLY_PROMPT
    } else {
        body
    };
    format!("{body}{trailer}")
}

#[cfg(debug_assertions)]
thread_local! {
    /// The docs whose queue lock this thread holds (debug builds only).
    static QUEUE_LOCKS_HELD: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A held `queue_mutation`; see [`SessionDoc::lock_queue`].
struct QueueLock<'a> {
    _guard: std::sync::MutexGuard<'a, ()>,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    doc: usize,
}

impl Drop for QueueLock<'_> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        QUEUE_LOCKS_HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(at) = held.iter().rposition(|doc| *doc == self.doc) { held.swap_remove(at); }
        });
    }
}

impl SessionDoc {
    // The independent map survives a queue take followed by a failed
    // dispatch and reinsert. Older session snapshots omit it.
    pub fn is_recovered_steer(&self, id: &str) -> bool {
        matches!(self.doc().get_map("queuedSteerRecovery").get(id),
            Some(loro::ValueOrContainer::Value(loro::LoroValue::Bool(true))))
    }

    pub fn was_discarded_steer(&self, id: &str) -> bool {
        matches!(self.doc().get_map("queuedSteerRecovery").get(id),
            Some(loro::ValueOrContainer::Value(loro::LoroValue::Bool(false))))
    }

    pub fn recovered_steer_edit_matches(&self, id: &str, receipt: &str) -> bool {
        matches!(self.doc().get_map("queuedSteerEdits").get(id),
            Some(loro::ValueOrContainer::Value(loro::LoroValue::String(saved))) if saved.as_str() == receipt)
    }

    pub fn finish_recovered_steer_dispatch(&self, id: &str) -> Result<(), DocError> {
        let _queue = self.lock_queue();
        if self.is_recovered_steer(id) {
            self.doc().get_map("queuedSteerRecovery").delete(id)?;
            self.doc().commit();
        }
        Ok(())
    }

    /// Restore a review-gated row without adopting a conflicting existing ID.
    /// A retry is a no-op only when every stored recovery input agrees.
    pub fn restore_queued_for_review(
        &self,
        index: usize,
        item: &QueuedMessage,
        pin: Option<&mast_proto::InstructionRevisionPin>,
        reset_confirmed: bool,
    ) -> Result<(), DocError> {
        let _queue = self.lock_queue();
        if item.id.trim().is_empty() || item.text.trim().is_empty()
            || !matches!(&item.delivery_gate, Some(QueueDeliveryGate::ReviewRequired { .. }))
        {
            return Err(DocError::Schema("invalid review recovery row".into()));
        }
        let queue = self.doc().get_movable_list("queue");
        if let Some(found) = index_of(&queue, &item.id) {
            let rows = self.read_queue_locked()?;
            let mut matching = rows.iter().filter(|row| row.id == item.id);
            let existing = matching.next();
            let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(found) else {
                return Err(DocError::Schema("invalid recovery row".into()));
            };
            let raw = map.get_deep_value().to_json_value();
            let expected_pin = pin.map(serde_json::to_value).transpose()?;
            let expected_gate = serde_json::to_value(&item.delivery_gate)?;
            let stored_pin = raw.get(QUEUED_INSTRUCTIONS_KEY);
            let stored_confirmation = raw.get(QUEUED_CONTEXT_RESET_CONFIRMED_KEY);
            if existing == Some(item) && matching.next().is_none()
                && raw.get("deliveryGate") == Some(&expected_gate)
                && stored_pin == expected_pin.as_ref()
                && match stored_confirmation {
                    None => !reset_confirmed,
                    Some(serde_json::Value::Bool(value)) => *value == reset_confirmed,
                    Some(_) => false,
                }
            {
                if !self.is_recovered_steer(&item.id) {
                    self.doc().get_map("queuedSteerRecovery").insert(&item.id, true)?;
                    self.doc().commit();
                }
                return Ok(());
            }
            return Err(DocError::Schema(format!("conflicting recovery row at index {found}")));
        }
        use loro::ContainerTrait;
        let map = queue.insert_container(index.min(queue.len()), loro::LoroMap::new())?;
        let result = (|| -> Result<(), DocError> {
            write_queued_map(&map, item)?;
            if let Some(pin) = pin {
                map.insert(QUEUED_INSTRUCTIONS_KEY, crate::schema::loro_value_from_json(&serde_json::to_value(pin)?))?;
            }
            if reset_confirmed {
                map.insert(QUEUED_CONTEXT_RESET_CONFIRMED_KEY, true)?;
            }
            self.doc().get_map("queuedSteerEdits").delete(&item.id)?;
            self.doc().get_map("queuedSteerRecovery").insert(&item.id, true)?;
            Ok(())
        })();
        if let Err(error) = result {
            let id = map.id();
            if let Some(index) = (0..queue.len()).find(|&index| {
                matches!(queue.get(index), Some(loro::ValueOrContainer::Container(loro::Container::Map(row))) if row.id() == id)
            }) {
                queue.delete(index, 1)?;
            }
            return Err(error);
        }
        self.doc().commit();
        Ok(())
    }

    /// Look up an ID without decoding unrelated queue rows.
    pub fn has_queued_id(&self, id: &str) -> bool {
        index_of(&self.doc().get_movable_list("queue"), id).is_some()
    }

    /// The queue in send order. Malformed rows skip rather than poison the read.
    /// Take `queue_mutation`. It is not re-entrant: a debug build panics when
    /// this thread already holds this doc's queue lock, where a release build
    /// would deadlock.
    fn lock_queue(&self) -> QueueLock<'_> {
        let doc = self as *const Self as usize;
        #[cfg(debug_assertions)]
        QUEUE_LOCKS_HELD.with(|held| {
            assert!(!held.borrow().contains(&doc), "queue_mutation taken again on the thread that holds it");
        });
        let guard = self.queue_mutation.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(debug_assertions)]
        QUEUE_LOCKS_HELD.with(|held| held.borrow_mut().push(doc));
        QueueLock { _guard: guard, doc }
    }

    pub fn read_queue(&self) -> Result<Vec<QueuedMessage>, DocError> {
        // A writer adds a row's map before it fills it in, and this process
        // sees that half-written row at once: read under the same lock.
        let _queue = self.lock_queue();
        self.read_queue_locked()
    }

    /// [`Self::read_queue`] for a caller that already holds `queue_mutation`.
    fn read_queue_locked(&self) -> Result<Vec<QueuedMessage>, DocError> {
        let raw = self
            .doc()
            .get_movable_list("queue")
            .get_deep_value()
            .to_json_value();
        let items: Vec<serde_json::Value> = serde_json::from_value(raw)?;
        items
            .into_iter()
            .map(|item| queued_from_json(item).ok_or_else(|| DocError::Schema("invalid queued message".into())))
            .collect()
    }

    /// Append to the back of the queue.
    pub fn push_queued(&self, item: &QueuedMessage) -> Result<(), DocError> {
        let _queue = self.lock_queue();
        if item.id.trim().is_empty() {
            return Err(DocError::Schema("queued message id required".into()));
        }
        if item.text.trim().is_empty() {
            return Err(DocError::Schema("queued message text required".into()));
        }
        let queue = self.doc().get_movable_list("queue");
        let map = queue.push_container(loro::LoroMap::new())?;
        write_queued_map(&map, item)?;
        self.doc().commit();
        Ok(())
    }

    /// Put a row back at `index` (clamped). The host's undo for a send that
    /// failed after the row was taken: it goes back where it was rather than to
    /// the back of the queue, so a failed "send now" doesn't demote the message
    /// the user just called urgent.
    pub fn insert_queued(&self, index: usize, item: &QueuedMessage) -> Result<(), DocError> {
        let _queue = self.lock_queue();
        if item.id.trim().is_empty() {
            return Err(DocError::Schema("queued message id required".into()));
        }
        if item.text.trim().is_empty() {
            return Err(DocError::Schema("queued message text required".into()));
        }
        let queue = self.doc().get_movable_list("queue");
        let map = queue.insert_container(index.min(queue.len()), loro::LoroMap::new())?;
        write_queued_map(&map, item)?;
        self.doc().commit();
        Ok(())
    }

    /// Retype one row. Empty text means "I don't want to send this after all",
    /// so the row goes — that is the delete gesture, not an error.
    /// `false` when there is no such row, or the text is unchanged.
    pub fn set_queued_text(&self, id: &str, text: &str, now_ms: i64) -> Result<bool, DocError> {
        if text.trim().is_empty() {
            return self.remove_queued(id);
        }
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(false);
        };
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return Ok(false);
        };
        let unchanged = matches!(
            map.get("text"),
            Some(loro::ValueOrContainer::Value(loro::LoroValue::String(s))) if s.as_str() == text
        );
        if unchanged {
            return Ok(false);
        }
        if self.is_recovered_steer(id) {
            let attachments = queued_attachments(&map)?;
            self.reconcile_recovered_user_entry(id, Some(&queued_message_prompt(text, &attachments)))?;
        }
        map.insert("text", text)?;
        map.insert("editedAt", now_ms)?;
        self.doc().commit();
        Ok(true)
    }

    /// Install, replace or clear a host-authoritative delivery barrier.
    /// Callers serialize this with the host's queue drain lock.
    pub fn set_queued_delivery_gate(
        &self,
        id: &str,
        gate: Option<&QueueDeliveryGate>,
    ) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(false);
        };
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return Ok(false);
        };
        match gate {
            Some(gate) => map.insert(
                "deliveryGate",
                crate::schema::loro_value_from_json(&serde_json::to_value(gate)?),
            )?,
            None => {
                map.delete("deliveryGate")?;
            }
        }
        self.doc().commit();
        Ok(true)
    }

    /// Resolve an edit in one document commit. `None` cancels and preserves
    /// the old text; an empty replacement discards the row; any other value
    /// updates the text and clears the delivery gate atomically.
    ///
    /// Lease ownership is deliberately checked by `DocHost` while holding
    /// its drain lock immediately before this method is called.
    pub fn finish_queued_edit(
        &self,
        id: &str,
        replacement: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, DocError> {
        self.finish_queued_edit_with_attachments(id, replacement, None, now_ms)
    }

    /// Replace text and optional attachment paths in the same CRDT commit
    /// that releases the row. `None` preserves attachments for older clients;
    /// an empty slice explicitly removes all attachments.
    pub fn finish_queued_edit_with_attachments(
        &self,
        id: &str,
        replacement: Option<&str>,
        attachments: Option<&[String]>,
        now_ms: i64,
    ) -> Result<bool, DocError> {
        self.finish_queued_edit_recording(id, replacement, attachments, now_ms, None)
    }

    /// Resolve a host-validated review and write its replay receipt alongside
    /// the canonical transcript, queue edit and gate in one commit.
    pub fn finish_queued_edit_recording(
        &self,
        id: &str,
        replacement: Option<&str>,
        attachments: Option<&[String]>,
        now_ms: i64,
        receipt: Option<&str>,
    ) -> Result<bool, DocError> {
        if replacement.is_some_and(|text| text.trim().is_empty()) {
            return self.remove_queued_recording(id, receipt);
        }
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(false);
        };
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return Ok(false);
        };
        if self.is_recovered_steer(id) {
            let existing_text = match map.get("text") {
                Some(loro::ValueOrContainer::Value(loro::LoroValue::String(text))) => text,
                _ => return Err(DocError::Schema("recovered queue row is missing text".into())),
            };
            let existing_attachments = queued_attachments(&map)?;
            self.reconcile_recovered_user_entry(id, Some(&queued_message_prompt(
                replacement.unwrap_or(existing_text.as_str()),
                attachments.unwrap_or(&existing_attachments),
            )))?;
            self.record_recovered_steer_edit(id, receipt)?;
        }
        if let Some(text) = replacement {
            let unchanged = matches!(
                map.get("text"),
                Some(loro::ValueOrContainer::Value(loro::LoroValue::String(s)))
                    if s.as_str() == text
            );
            if !unchanged {
                map.insert("text", text)?;
                map.insert("editedAt", now_ms)?;
            }
        }
        if let Some(attachments) = attachments {
            map.insert(
                "attachments",
                crate::schema::loro_value_from_json(&serde_json::to_value(attachments)?),
            )?;
            map.insert("editedAt", now_ms)?;
        }
        map.delete("deliveryGate")?;
        self.doc().commit();
        Ok(true)
    }

    /// Move a row to `to` (clamped to the queue's bounds). `false` when the row
    /// is missing or already sits there.
    pub fn move_queued(&self, id: &str, to: usize) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(from) = index_of(&queue, id) else {
            return Ok(false);
        };
        let to = to.min(queue.len().saturating_sub(1));
        if from == to {
            return Ok(false);
        }
        queue.mov(from, to)?;
        self.doc().commit();
        Ok(true)
    }

    /// Drop a row. `false` when it was already gone (another device took it).
    pub fn remove_queued(&self, id: &str) -> Result<bool, DocError> {
        self.remove_queued_recording(id, None)
    }

    fn remove_queued_recording(&self, id: &str, receipt: Option<&str>) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(false);
        };
        if self.is_recovered_steer(id) {
            self.reconcile_recovered_user_entry(id, None)?;
            self.doc().get_map("queuedSteerRecovery").insert(id, false)?;
            self.record_recovered_steer_edit(id, receipt)?;
        }
        queue.delete(index, 1)?;
        self.doc().get_map(QUEUE_RELEASES_KEY).delete(id)?;
        self.doc().commit();
        Ok(true)
    }

    fn record_recovered_steer_edit(&self, id: &str, receipt: Option<&str>) -> Result<(), DocError> {
        if let Some(receipt) = receipt {
            self.doc().get_map("queuedSteerEdits").insert(id, receipt)?;
        }
        Ok(())
    }

    /// Remove a row and hand it back — the host's "send this one" path.
    /// `None` when it is already gone, which is the race we want: two devices
    /// popping the same row means exactly one of them gets it.
    pub fn take_queued(&self, id: &str) -> Result<Option<QueuedMessage>, DocError> {
        self.take_queued_inner(id, false, None, false)
    }

    /// Only the delivery host may take a reviewed recovered row, after a
    /// checked flush while holding its drain lock.
    pub fn take_queued_for_delivery(&self, id: &str) -> Result<Option<QueuedMessage>, DocError> {
        self.take_queued_inner(id, true, None, false)
    }

    /// [`Self::take_queued_for_delivery`] that also leaves a durable
    /// delivery claim (see [`Self::delivery_claims`]) in the same commit as
    /// the removal, so a crash before the message lands cannot lose the row.
    /// Only for rows the host would otherwise have no record of; wake and
    /// system rows have their own ledgers and use the plain take.
    pub fn take_queued_for_delivery_claimed(
        &self,
        id: &str,
        claimed_by: &str,
        now_ms: i64,
    ) -> Result<Option<QueuedMessage>, DocError> {
        self.take_queued_inner(id, true, Some((claimed_by, now_ms)), false)
    }

    /// `allow_held` lets a release take a `HeldUntilWork` row; every other
    /// gate still refuses the take.
    fn take_queued_inner(
        &self,
        id: &str,
        delivering: bool,
        claim: Option<(&str, i64)>,
        allow_held: bool,
    ) -> Result<Option<QueuedMessage>, DocError> {
        let _queue = self.lock_queue();
        if self.is_recovered_steer(id) && !delivering {
            return Ok(None);
        }
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(None);
        };
        let item = self.read_queue_locked()?.into_iter().find(|item| item.id == id);
        // Delivery gates are a model invariant, not merely a UI/engine
        // convention. This keeps future take call sites from accidentally
        // sending a row that is being edited or awaiting review.
        if item.as_ref().is_some_and(|item| match &item.delivery_gate {
            Some(QueueDeliveryGate::HeldUntilWork { .. }) => !allow_held,
            Some(_) => true,
            None => false,
        }) {
            return Ok(None);
        }
        // A claiming take leaves a durable claim in the same commit as the
        // removal, so a hard crash before the message reaches the transcript
        // cannot lose the row. Recovered steers already have their own
        // durable record (and a transcript entry).
        if let Some((claimed_by, now_ms)) = claim
            && delivering
            && !self.is_recovered_steer(id)
            && let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        {
            let mut raw = map.get_deep_value().to_json_value();
            if let Some(row) = raw.as_object_mut() {
                row.insert(CLAIMED_BY_KEY.into(), claimed_by.into());
                row.insert(CLAIMED_AT_KEY.into(), now_ms.into());
            }
            self.doc()
                .get_map(DELIVERY_CLAIMS_KEY)
                .insert(id, crate::schema::loro_value_from_json(&raw))?;
        }
        queue.delete(index, 1)?;
        // A take that is not a delivery (a withdrawal, a discard) ends the row
        // for good, so its release mark goes with it. A delivering take keeps
        // the mark until the message lands.
        if !delivering {
            self.doc().get_map(QUEUE_RELEASES_KEY).delete(id)?;
        }
        self.doc().commit();
        Ok(item)
    }

    /// Delivery claims still open: rows taken for delivery whose dispatch has
    /// not been settled (cleared on success, or on restore after a failure).
    /// After a restart these are the deliveries that were interrupted.
    pub fn delivery_claims(&self) -> Result<Vec<QueueDeliveryClaim>, DocError> {
        let raw = self.doc().get_map(DELIVERY_CLAIMS_KEY).get_deep_value().to_json_value();
        let Some(claims) = raw.as_object() else {
            return Ok(Vec::new());
        };
        let mut out: Vec<QueueDeliveryClaim> = claims
            .values()
            .filter_map(|row| {
                Some(QueueDeliveryClaim {
                    item: queued_from_json(row.clone())?,
                    claimed_by: row
                        .get(CLAIMED_BY_KEY)
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    claimed_at_ms: row.get(CLAIMED_AT_KEY).and_then(|value| value.as_i64()).unwrap_or(0),
                    pin: row
                        .get(QUEUED_INSTRUCTIONS_KEY)
                        .and_then(|pin| serde_json::from_value(pin.clone()).ok()),
                    reset_confirmed: row
                        .get(QUEUED_CONTEXT_RESET_CONFIRMED_KEY)
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                })
            })
            .collect();
        out.sort_by(|a, b| (a.item.issued_at, &a.item.id).cmp(&(b.item.issued_at, &b.item.id)));
        Ok(out)
    }

    /// Keys of claims whose row cannot be read back (no id, or no text), which
    /// [`Self::delivery_claims`] skips. Read-only: the rows stay in the
    /// document, so a payload this build cannot read survives for a build that
    /// can. The keys are the queue row ids; payloads are never returned.
    pub fn unreadable_delivery_claim_ids(&self) -> Vec<String> {
        let raw = self.doc().get_map(DELIVERY_CLAIMS_KEY).get_deep_value().to_json_value();
        let mut ids: Vec<String> = raw
            .as_object()
            .map(|rows| {
                rows.iter()
                    .filter(|(_, row)| queued_from_json((*row).clone()).is_none())
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids
    }

    /// Settle a claim: the dispatch finished, or the row is back in the queue.
    /// `false` when there was none.
    pub fn clear_delivery_claim(&self, id: &str) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        // The delivery has landed: the row's release mark has done its job, and
        // a row taken without a claim has none to clear. A claim also settles
        // when the row goes back in the queue, and then the mark must stay.
        let releases = self.doc().get_map(QUEUE_RELEASES_KEY);
        let queued = index_of(&self.doc().get_movable_list("queue"), id).is_some();
        let marked = !queued && releases.get(id).is_some();
        if marked {
            releases.delete(id)?;
        }
        let claims = self.doc().get_map(DELIVERY_CLAIMS_KEY);
        if claims.get(id).is_none() {
            if marked {
                self.doc().commit();
            }
            return Ok(false);
        }
        claims.delete(id)?;
        self.doc().commit();
        Ok(true)
    }

    /// Put an interrupted delivery back at the head of the queue behind
    /// `gate` and settle its claim in one commit, together with `notice`
    /// (skipped when a message with its id is already in the transcript), so a
    /// crash cannot leave a restored row without its notice. Idempotent: when
    /// the row is already queued only the claim is settled. `true` when a row
    /// was inserted. All-or-nothing: when any write fails part way, the notice,
    /// the row and the claim settle are all undone and the claim stays for the
    /// next pass.
    pub fn restore_interrupted_delivery(
        &self,
        id: &str,
        gate: &QueueDeliveryGate,
        notice: &crate::schema::SessionMessageEntry,
    ) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        let Some(claim) = self.delivery_claims()?.into_iter().find(|claim| claim.item.id == id) else {
            return Ok(false);
        };
        let queue = self.doc().get_movable_list("queue");
        if index_of(&queue, id).is_none() {
            // Reads and the serialized pin come before the first change, so a
            // failure there leaves the document as it was. Every write after
            // that can still fail part way (the notice, the row's fields, the
            // claim settle), so the writes run as one unit: any failure
            // removes what this call added, and nothing half-written is left
            // for the next commit to publish. The claim stays for the retry.
            let notice_written = self.read_entries()?.iter().any(|entry| entry.id == notice.id);
            let pin = claim
                .pin
                .as_ref()
                .map(|pin| serde_json::to_value(pin).map(|json| crate::schema::loro_value_from_json(&json)))
                .transpose()?;
            let mut item = claim.item.clone();
            item.delivery_gate = Some(gate.clone());
            let mut notice_pushed = false;
            let mut row_inserted = false;
            let written = (|| -> Result<(), DocError> {
                // Skipped when already in the transcript, so a retry never
                // writes it twice.
                if !notice_written {
                    self.push_message_uncommitted(notice)?;
                    notice_pushed = true;
                }
                let map = queue.insert_container(0, loro::LoroMap::new())?;
                row_inserted = true;
                write_queued_map(&map, &item)?;
                #[cfg(test)]
                crate::schema::fault::hit(crate::schema::fault::Point::QueueRowWrite)?;
                if let Some(pin) = pin {
                    map.insert(QUEUED_INSTRUCTIONS_KEY, pin)?;
                }
                if claim.reset_confirmed {
                    map.insert(QUEUED_CONTEXT_RESET_CONFIRMED_KEY, true)?;
                }
                #[cfg(test)]
                crate::schema::fault::hit(crate::schema::fault::Point::ClaimSettle)?;
                self.doc().get_map(DELIVERY_CLAIMS_KEY).delete(id)?;
                Ok(())
            })();
            if let Err(error) = written {
                let mut failures = Vec::new();
                // By id: a concurrent insert at the head cannot shift the target.
                if row_inserted
                    && let Some(at) = index_of(&queue, id)
                    && let Err(e) = queue.delete(at, 1)
                {
                    failures.push(format!("removing the restored row: {e}"));
                }
                if notice_pushed && let Err(e) = self.remove_uncommitted_message(&notice.id) {
                    failures.push(format!("removing the notice: {e}"));
                }
                if failures.is_empty() {
                    return Err(error);
                }
                return Err(DocError::Schema(format!(
                    "restoring an interrupted delivery failed ({error}) and so did undoing it ({})",
                    failures.join("; ")
                )));
            }
            self.doc().commit();
            return Ok(true);
        }
        self.doc().get_map(DELIVERY_CLAIMS_KEY).delete(id)?;
        self.doc().commit();
        Ok(false)
    }

    /// Claim the queued rows a note from agent chat `sender` carries with it,
    /// oldest first. Rows from other senders and rows a person typed stay put.
    /// The walk stops at the first same-sender row that is not eligible (a
    /// gate, a recovery mark, an attachment, a differing instruction pin or a
    /// confirmed context reset) so a later row never overtakes it, and at
    /// [`FOLD_MAX_ROWS`] or [`FOLD_MAX_BYTES`]; rows past a cap stay queued.
    /// A row another writer removed since the listing is skipped.
    /// `revision_id` is the delivery's instruction revision, `None` for a
    /// delivery that carries none: only an unpinned row, or one pinned to
    /// that same revision, may fold.
    pub fn take_foldable_for_delivery(
        &self,
        sender: &str,
        revision_id: Option<&str>,
        claimed_by: &str,
        now_ms: i64,
    ) -> Result<Vec<QueuedMessage>, DocError> {
        self.take_release_rows(Some(sender), revision_id, claimed_by, now_ms, false)
    }

    /// [`Self::take_foldable_for_delivery`] for a delivery that starts or
    /// steers a turn. With `release_held` it also claims every
    /// `HeldUntilWork` row from every sender, in queue order among the
    /// sender's own rows. Held rows ignore pins, attachments and both caps,
    /// and a held row never stops the walk. `sender` is `None` for a user
    /// row or a delivery with no sending chat, which takes held rows only.
    pub fn take_release_rows(
        &self,
        sender: Option<&str>,
        revision_id: Option<&str>,
        claimed_by: &str,
        now_ms: i64,
        release_held: bool,
    ) -> Result<Vec<QueuedMessage>, DocError> {
        let mut taken: Vec<QueuedMessage> = Vec::new();
        let (mut ordinary, mut bytes, mut stopped) = (0usize, 0usize, false);
        for row in self.read_queue()? {
            if release_held && matches!(row.delivery_gate, Some(QueueDeliveryGate::HeldUntilWork { .. })) {
                if let Some(item) = self.take_queued_inner(&row.id, true, Some((claimed_by, now_ms)), true)? {
                    taken.push(item);
                }
                continue;
            }
            if stopped || sender.is_none() || row.source_chat_id.as_deref() != sender {
                continue;
            }
            let pin_differs = self
                .queued_instructions(&row.id)
                .is_some_and(|pin| Some(pin.revision_id.as_str()) != revision_id);
            if row.delivery_gate.is_some()
                || !row.attachments.is_empty()
                || self.is_recovered_steer(&row.id)
                || pin_differs
                || self.queued_context_reset_confirmed(&row.id)
                || ordinary >= FOLD_MAX_ROWS
                || bytes + row.text.len() > FOLD_MAX_BYTES
            {
                stopped = true;
                continue;
            }
            match self.take_queued_for_delivery_claimed(&row.id, claimed_by, now_ms)? {
                Some(item) => {
                    ordinary += 1;
                    bytes += item.text.len();
                    taken.push(item);
                }
                None if self.has_queued_id(&row.id) => stopped = true,
                None => {}
            }
        }
        Ok(taken)
    }

    /// Held rows already waiting, as (rows, bytes), for the send-time budget.
    pub fn held_totals(&self) -> Result<(usize, usize), DocError> {
        Ok(self
            .read_queue()?
            .iter()
            .filter(|row| matches!(row.delivery_gate, Some(QueueDeliveryGate::HeldUntilWork { .. })))
            .fold((0, 0), |(rows, bytes), row| (rows + 1, bytes + row.text.len())))
    }

    /// Put rows claimed by [`Self::take_foldable_for_delivery`] back at the
    /// head of the queue in their original order and settle their claims, in
    /// one commit. For a delivery that failed before the provider accepted
    /// it, so no transcript entry exists. Idempotent per row.
    pub fn restore_folded_rows(&self, rows: &[QueuedMessage]) -> Result<(), DocError> {
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let claims = self.delivery_claims()?;
        let mut position = 0;
        for row in rows {
            let claim = claims.iter().find(|claim| claim.item.id == row.id);
            if index_of(&queue, &row.id).is_none()
                && let Some(claim) = claim
            {
                let map = queue.insert_container(position.min(queue.len()), loro::LoroMap::new())?;
                write_queued_map(&map, &claim.item)?;
                if let Some(pin) = &claim.pin {
                    map.insert(QUEUED_INSTRUCTIONS_KEY, crate::schema::loro_value_from_json(&serde_json::to_value(pin)?))?;
                }
                if claim.reset_confirmed {
                    map.insert(QUEUED_CONTEXT_RESET_CONFIRMED_KEY, true)?;
                }
                position += 1;
            }
            if claim.is_some() {
                self.doc().get_map(DELIVERY_CLAIMS_KEY).delete(&row.id)?;
            }
        }
        self.doc().commit();
        Ok(())
    }

    /// Append a row that captured a Work Outline instruction revision at
    /// queue time (`m0-contract.md` 5.3, acceptance 10). The pin is a key on
    /// the row map — not a `QueuedMessage` field — so it moves with the row,
    /// survives text edits, and older readers simply ignore it.
    pub fn push_queued_with_instructions(
        &self,
        item: &QueuedMessage,
        instructions: Option<&mast_proto::InstructionRevisionPin>,
    ) -> Result<(), DocError> {
        self.push_queued_with_instructions_using(item, instructions, || Ok(()))
    }

    /// [`Self::push_queued_with_instructions`] that, when `releases_held` is
    /// set, records the row's release mark in the same commit as the row, so a
    /// crash or a racing drain can never see a person's row unmarked.
    pub fn push_queued_marked(
        &self,
        item: &QueuedMessage,
        instructions: Option<&mast_proto::InstructionRevisionPin>,
        releases_held: bool,
    ) -> Result<(), DocError> {
        self.push_queued_with_instructions_using(item, instructions, || {
            if releases_held {
                self.doc().get_map(QUEUE_RELEASES_KEY).insert(&item.id, true)?;
            }
            Ok(())
        })
    }

    fn push_queued_with_instructions_using(
        &self,
        item: &QueuedMessage,
        instructions: Option<&mast_proto::InstructionRevisionPin>,
        mut after_write: impl FnMut() -> Result<(), DocError>,
    ) -> Result<(), DocError> {
        let _queue = self.lock_queue();
        if item.id.trim().is_empty() {
            return Err(DocError::Schema("queued message id required".into()));
        }
        if item.text.trim().is_empty() {
            return Err(DocError::Schema("queued message text required".into()));
        }
        use loro::ContainerTrait;

        let queue = self.doc().get_movable_list("queue");
        let mut append = || -> Result<(), (DocError, bool)> {
            // Insert an empty container first: once this succeeds its identity
            // lets us remove exactly this row if writing a field fails.
            let map = queue.push_container(loro::LoroMap::new())
                .map_err(|error| (error.into(), true))?;
            let result = (|| -> Result<(), DocError> {
                write_queued_map(&map, item)?;
                if let Some(pin) = instructions {
                    map.insert(
                        QUEUED_INSTRUCTIONS_KEY,
                        crate::schema::loro_value_from_json(&serde_json::to_value(pin)?),
                    )?;
                }
                after_write()?;
                Ok(())
            })();
            if let Err(error) = result {
                let id = map.id();
                let index = (0..queue.len()).find(|&index| {
                    matches!(queue.get(index), Some(loro::ValueOrContainer::Container(loro::Container::Map(row))) if row.id() == id)
                });
                if let Some(index) = index {
                    queue.delete(index, 1).map_err(|cleanup| (cleanup.into(), false))?;
                }
                return Err((error, true));
            }
            Ok(())
        };
        if let Err((error, retry_safe)) = append() {
            if !retry_safe {
                return Err(error);
            }
            append().map_err(|(error, _)| error)?;
        }
        self.doc().commit();
        Ok(())
    }

    /// The instruction revision a queued row captured, if any.
    pub fn queued_instructions(&self, id: &str) -> Option<mast_proto::InstructionRevisionPin> {
        let queue = self.doc().get_movable_list("queue");
        let index = index_of(&queue, id)?;
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return None;
        };
        let value = map.get_deep_value().to_json_value();
        serde_json::from_value(value.get(QUEUED_INSTRUCTIONS_KEY)?.clone()).ok()
    }

    /// Re-attach a captured pin to a row (the host's undo after a failed
    /// send re-inserts the row without it).
    pub fn set_queued_instructions(
        &self,
        id: &str,
        instructions: &mast_proto::InstructionRevisionPin,
    ) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(false);
        };
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return Ok(false);
        };
        map.insert(
            QUEUED_INSTRUCTIONS_KEY,
            crate::schema::loro_value_from_json(&serde_json::to_value(instructions)?),
        )?;
        self.doc().commit();
        Ok(true)
    }

    /// Drop a row's captured pin (`keepQueuedInstructionSession`): the row
    /// then runs under its Execution Session's revision. `false` when there
    /// is no such row.
    pub fn clear_queued_instructions(&self, id: &str) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(false);
        };
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return Ok(false);
        };
        map.delete(QUEUED_INSTRUCTIONS_KEY)?;
        self.doc().commit();
        Ok(true)
    }

    /// Whether the user confirmed a context reset for this row.
    pub fn queued_context_reset_confirmed(&self, id: &str) -> bool {
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return false;
        };
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return false;
        };
        matches!(
            map.get(QUEUED_CONTEXT_RESET_CONFIRMED_KEY),
            Some(loro::ValueOrContainer::Value(loro::LoroValue::Bool(true)))
        )
    }

    /// Record (or clear) a row's context-reset confirmation. `false` when
    /// there is no such row.
    pub fn set_queued_context_reset_confirmed(
        &self,
        id: &str,
        confirmed: bool,
    ) -> Result<bool, DocError> {
        let _queue = self.lock_queue();
        let queue = self.doc().get_movable_list("queue");
        let Some(index) = index_of(&queue, id) else {
            return Ok(false);
        };
        let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) = queue.get(index)
        else {
            return Ok(false);
        };
        if confirmed {
            map.insert(QUEUED_CONTEXT_RESET_CONFIRMED_KEY, true)?;
        } else {
            map.delete(QUEUED_CONTEXT_RESET_CONFIRMED_KEY)?;
        }
        self.doc().commit();
        Ok(true)
    }

    /// Record that a person's own message may release held rows when it is
    /// delivered. Kept beside the queue, keyed by row id, so it survives a
    /// take, a restore, a move and a restart. A row with no record (a wake, a
    /// context row, or any row written before this existed) never releases.
    pub fn mark_queue_row_releases_held(&self, id: &str) -> Result<(), DocError> {
        self.doc().get_map(QUEUE_RELEASES_KEY).insert(id, true)?;
        self.doc().commit();
        Ok(())
    }

    pub fn queue_row_releases_held(&self, id: &str) -> bool {
        matches!(
            self.doc().get_map(QUEUE_RELEASES_KEY).get(id),
            Some(loro::ValueOrContainer::Value(loro::LoroValue::Bool(true)))
        )
    }

    /// Remove and return the head — the host's turn-end flush.
    pub fn take_queue_head(&self) -> Result<Option<QueuedMessage>, DocError> {
        let Some(head) = self.read_queue()?.into_iter().next() else {
            return Ok(None);
        };
        self.take_queued(&head.id)
    }
}

fn index_of(queue: &loro::LoroMovableList, id: &str) -> Option<usize> {
    (0..queue.len()).find(|&i| {
        matches!(
            queue.get(i),
            Some(loro::ValueOrContainer::Container(loro::Container::Map(map)))
                if matches!(
                    map.get("id"),
                    Some(loro::ValueOrContainer::Value(loro::LoroValue::String(s)))
                        if s.as_str() == id
                )
        )
    })
}

fn queued_attachments(map: &loro::LoroMap) -> Result<Vec<String>, DocError> {
    let raw = map.get_deep_value().to_json_value();
    match raw.get("attachments") {
        Some(value) => Ok(serde_json::from_value(value.clone())?),
        None => Ok(Vec::new()),
    }
}

fn write_queued_map(map: &loro::LoroMap, item: &QueuedMessage) -> Result<(), DocError> {
    map.insert("id", item.id.as_str())?;
    map.insert("text", item.text.as_str())?;
    map.insert("issuedBy", item.issued_by.as_str())?;
    map.insert("issuedAt", item.issued_at)?;
    if !item.attachments.is_empty() {
        map.insert(
            "attachments",
            crate::schema::loro_value_from_json(&serde_json::to_value(&item.attachments)?),
        )?;
    }
    if item.hold_for_turn_end {
        map.insert("holdForTurnEnd", true)?;
    }
    if let Some(edited_at) = item.edited_at {
        map.insert("editedAt", edited_at)?;
    }
    if let Some(gate) = &item.delivery_gate {
        map.insert(
            "deliveryGate",
            crate::schema::loro_value_from_json(&serde_json::to_value(gate)?),
        )?;
    }
    if let Some(source) = &item.source_chat_id {
        map.insert("sourceChatId", source.as_str())?;
    }
    if item.origin == mast_proto::TurnOrigin::User {
        map.insert("turnOrigin", "user")?;
    }
    Ok(())
}

fn queued_from_json(v: serde_json::Value) -> Option<QueuedMessage> {
    let id = v.get("id")?.as_str()?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let text = v.get("text")?.as_str()?.to_string();
    if text.trim().is_empty() {
        return None;
    }
    Some(QueuedMessage {
        id,
        text,
        attachments: v
            .get("attachments")
            .and_then(|a| serde_json::from_value(a.clone()).ok())
            .unwrap_or_default(),
        hold_for_turn_end: v
            .get("holdForTurnEnd")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        issued_by: v
            .get("issuedBy")
            .and_then(|d| d.as_str())
            .unwrap_or_default()
            .to_string(),
        issued_at: v.get("issuedAt").and_then(|t| t.as_i64()).unwrap_or(0),
        edited_at: v.get("editedAt").and_then(|t| t.as_i64()),
        delivery_gate: match v.get("deliveryGate") {
            None | Some(serde_json::Value::Null) => None,
            Some(gate) => serde_json::from_value(gate.clone()).ok().or_else(|| {
                // A future gate kind must fail closed on an older host. Treat
                // it as review-required instead of silently sending the row.
                Some(QueueDeliveryGate::ReviewRequired {
                    previous_lease_id: String::new(),
                    owner_device_id: String::new(),
                    since_ms: 0,
                    base_text_hash: String::new(),
                })
            }),
        },
        source_chat_id: v
            .get("sourceChatId")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        origin: match v.get("turnOrigin").and_then(|value| value.as_str()) {
            Some("user") => mast_proto::TurnOrigin::User,
            _ => mast_proto::TurnOrigin::Agent,
        },
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn review_recovery_retries_only_identical_rows() {
        let doc = super::SessionDoc::init("chat").unwrap();
        let mut item = super::QueuedMessage::new("q1", "keep me", "dev");
        item.delivery_gate = Some(super::QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "recovery".into(), owner_device_id: "dev".into(),
            since_ms: 1, base_text_hash: "hash".into(),
        });
        item.attachments = vec!["attachment".into()];
        let pin = mast_proto::InstructionRevisionPin { revision_id: "revision".into(), revision_hash: "hash".into() };
        doc.restore_queued_for_review(0, &item, Some(&pin), true).unwrap();
        doc.restore_queued_for_review(0, &item, Some(&pin), true).unwrap();
        assert_eq!(doc.read_queue().unwrap(), vec![item.clone()]);
        assert_eq!(doc.queued_instructions("q1"), Some(pin.clone()));
        assert!(doc.queued_context_reset_confirmed("q1"));
        assert!(doc.restore_queued_for_review(0, &item, Some(&pin), false).is_err());
        assert!(doc.restore_queued_for_review(0, &item, None, true).is_err());
        item.text = "different".into();
        assert!(doc.restore_queued_for_review(0, &item, Some(&pin), true).is_err());
        assert_eq!(doc.read_queue().unwrap().len(), 1);
    }

    #[test]
    fn failed_append_removes_partial_row_and_retries_once() {
        let doc = super::SessionDoc::init("chat").unwrap();
        let item = super::QueuedMessage::new("q1", "keep me", "dev");
        let mut attempts = 0;
        let result = doc.push_queued_with_instructions_using(&item, None, || {
            attempts += 1;
            Err(super::DocError::Schema("injected append failure".into()))
        });
        assert!(result.is_err());
        assert_eq!(attempts, 2);
        assert!(doc.read_queue().unwrap().is_empty());

        attempts = 0;
        doc.push_queued_with_instructions_using(&item, None, || {
            attempts += 1;
            if attempts == 1 {
                Err(super::DocError::Schema("injected append failure".into()))
            } else {
                Ok(())
            }
        }).unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(doc.read_queue().unwrap().len(), 1);
        assert_eq!(doc.read_queue().unwrap()[0].text, "keep me");
    }

    #[test]
    fn malformed_queue_row_is_not_silently_discarded() {
        let doc = super::SessionDoc::init("chat").unwrap();
        doc.doc().get_movable_list("queue").push_container(loro::LoroMap::new()).unwrap();
        assert!(doc.read_queue().is_err());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn taking_the_queue_lock_twice_on_one_thread_panics_in_debug_builds() {
        let doc = super::SessionDoc::init("chat").unwrap();
        let other = super::SessionDoc::init("other").unwrap();
        let held = doc.lock_queue();
        // Another doc's lock on the same thread is fine.
        drop(other.lock_queue());
        let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| doc.read_queue()));
        assert!(again.is_err(), "re-entry must panic, not deadlock");
        drop(held);
        assert!(doc.read_queue().unwrap().is_empty(), "released once dropped");
    }

    #[test]
    fn append_waits_for_queue_removal() {
        use std::sync::{Arc, Barrier};

        let doc = Arc::new(super::SessionDoc::init("chat").unwrap());
        doc.push_queued(&super::QueuedMessage::new("first", "first", "dev"))
            .unwrap();
        let guard = doc.queue_mutation.lock().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let worker_doc = doc.clone();
        let worker_barrier = barrier.clone();
        let worker = std::thread::spawn(move || {
            worker_barrier.wait();
            worker_doc.push_queued_with_instructions(
                &super::QueuedMessage::new("second", "second", "dev"),
                None,
            )
        });
        barrier.wait();
        // Model the drain's list removal while it holds the mutation lock.
        doc.doc().get_movable_list("queue").delete(0, 1).unwrap();
        doc.doc().commit();
        drop(guard);
        worker.join().unwrap().unwrap();
        let rows = doc.read_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "second");
        assert_eq!(doc.take_queued("second").unwrap().unwrap().text, "second");
        assert!(doc.take_queued("second").unwrap().is_none());
    }
    use super::*;

    #[test]
    fn queued_rows_keep_their_captured_instruction_pin() {
        let doc = SessionDoc::init("chat").unwrap();
        let pin = mast_proto::InstructionRevisionPin {
            revision_id: "rev-1".into(),
            revision_hash: "abc".into(),
        };
        doc.push_queued_with_instructions(&QueuedMessage::new("q1", "first", "dev"), Some(&pin))
            .unwrap();
        doc.push_queued(&QueuedMessage::new("q2", "second", "dev"))
            .unwrap();
        assert_eq!(doc.queued_instructions("q1"), Some(pin.clone()));
        assert_eq!(doc.queued_instructions("q2"), None);
        // Edits and moves keep the pin; the row still reads normally.
        doc.set_queued_text("q1", "first, edited", 5).unwrap();
        assert_eq!(doc.queued_instructions("q1"), Some(pin.clone()));
        assert_eq!(doc.read_queue().unwrap()[0].text, "first, edited");
        // A row re-inserted after a failed send gets its pin back.
        let taken = doc.take_queued("q1").unwrap().unwrap();
        doc.insert_queued(0, &taken).unwrap();
        assert_eq!(doc.queued_instructions("q1"), None);
        assert!(doc.set_queued_instructions("q1", &pin).unwrap());
        assert_eq!(doc.queued_instructions("q1"), Some(pin));
    }

    #[test]
    fn context_reset_gate_and_confirmation_round_trip() {
        let doc = SessionDoc::init("chat").unwrap();
        doc.push_queued(&QueuedMessage::new("q1", "first", "dev"))
            .unwrap();
        let gate = QueueDeliveryGate::InstructionContextResetRequired {
            harness: mast_proto::HarnessId::Codex,
            revision_id: "rev-b".into(),
            revision_hash: "hb".into(),
            previous_revision_id: Some("rev-a".into()),
            since_ms: 7,
        };
        assert!(doc.set_queued_delivery_gate("q1", Some(&gate)).unwrap());
        assert_eq!(doc.read_queue().unwrap()[0].delivery_gate, Some(gate));
        // A gated row is not takeable.
        assert!(doc.take_queued("q1").unwrap().is_none());
        assert!(!doc.queued_context_reset_confirmed("q1"));
        assert!(doc.set_queued_context_reset_confirmed("q1", true).unwrap());
        assert!(doc.queued_context_reset_confirmed("q1"));
        assert!(doc.set_queued_context_reset_confirmed("q1", false).unwrap());
        assert!(!doc.queued_context_reset_confirmed("q1"));
        assert!(
            !doc.set_queued_context_reset_confirmed("missing", true)
                .unwrap()
        );
    }

    fn doc() -> SessionDoc {
        SessionDoc::init("chat-1").unwrap()
    }

    fn message(id: &str, role: crate::schema::MessageRole) -> crate::schema::SessionMessageEntry {
        crate::schema::SessionMessageEntry {
            id: id.into(),
            role,
            parts: vec![crate::parts::MessagePart::Text { id: "t0".into(), text: id.into() }],
            created_at: 1,
            device_id: "device-a".into(),
            status: Some(crate::parts::MessageStatus::Complete),
            continuation_of: None,
        }
    }

    #[test]
    fn messages_insert_before_the_anchor_in_order_skip_duplicates_and_append_without_one() {
        use crate::schema::MessageRole::{Assistant, User};
        let doc = doc();
        for entry in [message("note", User), message("streamed", Assistant)] {
            doc.push_message(&entry).unwrap();
        }
        let ids = |doc: &SessionDoc| doc.read_entries().unwrap().into_iter().map(|e| e.id).collect::<Vec<_>>();
        doc.insert_messages_before("note", &[message("held", User), message("typed", User), message("note", User)])
            .unwrap();
        assert_eq!(ids(&doc), ["held", "typed", "note", "streamed"]);
        doc.insert_messages_before("missing", &[message("late", User)]).unwrap();
        assert_eq!(ids(&doc), ["held", "typed", "note", "streamed", "late"]);
    }

    #[test]
    fn a_release_mark_survives_a_take_a_restore_and_a_reload_and_a_row_without_one_has_none() {
        let doc = doc();
        doc.push_queued(&item("user-row", "typed")).unwrap();
        doc.push_queued(&item("wake-row", "2 build jobs finished")).unwrap();
        doc.mark_queue_row_releases_held("user-row").unwrap();
        assert!(doc.queue_row_releases_held("user-row"));
        assert!(!doc.queue_row_releases_held("wake-row"));
        let taken = doc.take_queued_for_delivery_claimed("user-row", "device-a", 2_000).unwrap().unwrap();
        assert!(doc.queue_row_releases_held("user-row"), "a claimed row keeps its mark");
        doc.push_queued(&taken).unwrap();
        let loaded = loro::LoroDoc::new();
        loaded.import(&doc.export_snapshot().unwrap()).unwrap();
        let reloaded = SessionDoc::from_doc(loaded);
        assert!(reloaded.queue_row_releases_held("user-row"));
        assert!(!reloaded.queue_row_releases_held("wake-row"));
    }

    #[test]
    fn a_marked_push_writes_the_mark_with_the_row_and_landing_deletes_it() {
        let doc = doc();
        doc.push_queued_marked(&item("user-row", "typed"), None, true).unwrap();
        doc.push_queued_marked(&item("wake-row", "2 build jobs finished"), None, false).unwrap();
        assert!(doc.queue_row_releases_held("user-row"));
        assert!(!doc.queue_row_releases_held("wake-row"));

        let taken = doc.take_queued_for_delivery_claimed("user-row", "device-a", 2_000).unwrap();
        assert!(taken.is_some());
        assert!(doc.queue_row_releases_held("user-row"), "a claimed row keeps its mark until it lands");
        assert!(doc.clear_delivery_claim("user-row").unwrap());
        assert!(!doc.queue_row_releases_held("user-row"), "landing settles the claim and the mark");
    }

    #[test]
    fn removing_a_row_deletes_its_mark() {
        let doc = doc();
        doc.push_queued_marked(&item("user-row", "typed"), None, true).unwrap();
        assert!(doc.remove_queued("user-row").unwrap());
        assert!(!doc.queue_row_releases_held("user-row"));
        assert!(ids(&doc).is_empty());
    }

    #[test]
    fn withdrawing_a_row_deletes_its_mark() {
        let doc = doc();
        doc.push_queued_marked(&item("user-row", "typed"), None, true).unwrap();
        assert!(doc.take_queued("user-row").unwrap().is_some());
        assert!(!doc.queue_row_releases_held("user-row"));
        assert!(ids(&doc).is_empty());
    }

    #[test]
    fn a_restored_row_keeps_its_mark_until_it_finally_lands() {
        let doc = doc();
        doc.push_queued_marked(&item("user-row", "typed"), None, true).unwrap();
        let taken = doc.take_queued_for_delivery_claimed("user-row", "device-a", 2_000).unwrap().unwrap();
        doc.restore_folded_rows(&[taken]).unwrap();
        assert_eq!(ids(&doc), ["user-row"]);
        assert!(doc.queue_row_releases_held("user-row"), "a restore keeps the mark");

        assert!(!doc.clear_delivery_claim("user-row").unwrap(), "settling a requeued row keeps its mark");
        assert!(doc.queue_row_releases_held("user-row"));

        let again = doc.take_queued_for_delivery_claimed("user-row", "device-a", 3_000).unwrap();
        assert!(again.is_some());
        assert!(doc.clear_delivery_claim("user-row").unwrap());
        assert!(!doc.queue_row_releases_held("user-row"));
    }

    fn item(id: &str, text: &str) -> QueuedMessage {
        QueuedMessage {
            origin: Default::default(),
            id: id.into(),
            text: text.into(),
            attachments: Vec::new(),
            hold_for_turn_end: false,
            issued_by: "device-a".into(),
            issued_at: 1_000,
            edited_at: None,
            delivery_gate: None,
            source_chat_id: None,
        }
    }

    fn from_sender(id: &str, text: &str, sender: &str) -> QueuedMessage {
        QueuedMessage {
            origin: Default::default(),
            source_chat_id: Some(sender.into()),
            ..item(id, text)
        }
    }

    fn ids(doc: &SessionDoc) -> Vec<String> {
        doc.read_queue().unwrap().into_iter().map(|i| i.id).collect()
    }

    #[test]
    fn fold_takes_only_the_same_senders_rows() {
        let doc = doc();
        doc.push_queued(&from_sender("a1", "one", "chat-a")).unwrap();
        doc.push_queued(&item("typed", "typed by a person")).unwrap();
        doc.push_queued(&from_sender("b1", "other sender", "chat-b")).unwrap();
        doc.push_queued(&from_sender("a2", "two", "chat-a")).unwrap();
        let taken = doc.take_foldable_for_delivery("chat-a", None, "dev", 5).unwrap();
        assert_eq!(taken.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["a1", "a2"]);
        assert_eq!(ids(&doc), ["typed", "b1"]);
        let claims = doc.delivery_claims().unwrap();
        assert_eq!(claims.len(), 2);
    }

    #[test]
    fn fold_stops_at_the_first_ineligible_same_sender_row() {
        let doc = doc();
        doc.push_queued(&from_sender("a1", "one", "chat-a")).unwrap();
        let mut gated = from_sender("a2", "gated", "chat-a");
        gated.delivery_gate = Some(QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "l".into(),
            owner_device_id: "d".into(),
            since_ms: 1,
            base_text_hash: "h".into(),
        });
        doc.push_queued(&gated).unwrap();
        doc.push_queued(&from_sender("a3", "three", "chat-a")).unwrap();
        let taken = doc.take_foldable_for_delivery("chat-a", None, "dev", 5).unwrap();
        assert_eq!(taken.len(), 1);
        assert_eq!(ids(&doc), ["a2", "a3"], "a3 never overtakes the gated row");
    }

    #[test]
    fn fold_skips_rows_pinned_to_another_revision_and_confirmed_resets() {
        let pin = mast_proto::InstructionRevisionPin {
            revision_id: "rev-a".into(),
            revision_hash: "ha".into(),
        };
        let doc = doc();
        doc.push_queued_with_instructions(&from_sender("p1", "pinned", "chat-a"), Some(&pin)).unwrap();
        assert!(doc.take_foldable_for_delivery("chat-a", None, "dev", 5).unwrap().is_empty());
        assert!(doc.take_foldable_for_delivery("chat-a", Some("rev-b"), "dev", 5).unwrap().is_empty());
        doc.set_queued_context_reset_confirmed("p1", true).unwrap();
        assert!(doc.take_foldable_for_delivery("chat-a", Some("rev-a"), "dev", 5).unwrap().is_empty());
        doc.set_queued_context_reset_confirmed("p1", false).unwrap();
        let taken = doc.take_foldable_for_delivery("chat-a", Some("rev-a"), "dev", 5).unwrap();
        assert_eq!(taken.len(), 1);
    }

    fn held(id: &str, text: &str, sender: &str) -> QueuedMessage {
        QueuedMessage {
            origin: Default::default(),
            delivery_gate: Some(QueueDeliveryGate::HeldUntilWork { since_ms: 7 }),
            ..from_sender(id, text, sender)
        }
    }

    #[test]
    fn the_held_gate_round_trips_and_an_unknown_gate_is_never_delivered() {
        let doc = doc();
        doc.push_queued(&held("h1", "keep", "chat-a")).unwrap();
        assert_eq!(
            doc.read_queue().unwrap()[0].delivery_gate,
            Some(QueueDeliveryGate::HeldUntilWork { since_ms: 7 })
        );
        let unknown = serde_json::json!({"id": "u", "text": "x", "deliveryGate": {"kind": "somethingNew"}});
        let row = queued_from_json(unknown).unwrap();
        assert!(matches!(row.delivery_gate, Some(QueueDeliveryGate::ReviewRequired { .. })));
    }

    #[test]
    fn a_held_row_is_untakeable_except_by_a_release() {
        let doc = doc();
        doc.push_queued(&held("h1", "keep", "chat-a")).unwrap();
        assert!(doc.take_queued_for_delivery_claimed("h1", "dev", 1).unwrap().is_none());
        assert!(doc.take_foldable_for_delivery("chat-a", None, "dev", 1).unwrap().is_empty());
        assert_eq!(ids(&doc), ["h1"]);
        assert_eq!(doc.held_totals().unwrap(), (1, 4));
    }

    #[test]
    fn held_release_orders_rows_from_several_senders_by_queue_position() {
        let doc = doc();
        doc.push_queued(&held("hA", "a held", "chat-a")).unwrap();
        doc.push_queued(&from_sender("b1", "b ordinary", "chat-b")).unwrap();
        doc.push_queued(&held("hB", "b held", "chat-b")).unwrap();
        doc.push_queued(&from_sender("a1", "a ordinary", "chat-a")).unwrap();
        doc.push_queued(&item("typed", "typed")).unwrap();
        let taken = doc.take_release_rows(Some("chat-a"), None, "dev", 5, true).unwrap();
        assert_eq!(taken.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["hA", "hB", "a1"]);
        assert_eq!(ids(&doc), ["b1", "typed"]);
        assert_eq!(doc.delivery_claims().unwrap().len(), 3);
    }

    #[test]
    fn a_release_takes_every_held_row_even_past_the_caps() {
        let doc = doc();
        let big = "z".repeat(FOLD_MAX_BYTES);
        for i in 0..(FOLD_MAX_ROWS + 3) {
            doc.push_queued(&held(&format!("h{i}"), &big, "chat-a")).unwrap();
        }
        let taken = doc.take_release_rows(None, None, "dev", 5, true).unwrap();
        assert_eq!(taken.len(), FOLD_MAX_ROWS + 3);
        assert!(ids(&doc).is_empty());
    }

    #[test]
    fn a_failed_release_restores_held_rows_with_the_held_gate() {
        let doc = doc();
        doc.push_queued(&held("h1", "one", "chat-a")).unwrap();
        doc.push_queued(&held("h2", "two", "chat-b")).unwrap();
        let taken = doc.take_release_rows(None, None, "dev", 5, true).unwrap();
        doc.restore_folded_rows(&taken).unwrap();
        let rows = doc.read_queue().unwrap();
        assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["h1", "h2"]);
        assert!(rows.iter().all(|r| matches!(r.delivery_gate, Some(QueueDeliveryGate::HeldUntilWork { .. }))));
        assert!(doc.delivery_claims().unwrap().is_empty());
    }

    #[test]
    fn a_held_row_survives_an_instruction_revision_change() {
        let pin = mast_proto::InstructionRevisionPin {
            revision_id: "rev-a".into(),
            revision_hash: "ha".into(),
        };
        let doc = doc();
        doc.push_queued(&held("h1", "keep", "chat-a")).unwrap();
        doc.push_queued_with_instructions(&from_sender("p1", "pinned", "chat-a"), Some(&pin)).unwrap();
        let taken = doc.take_release_rows(Some("chat-a"), Some("rev-b"), "dev", 5, true).unwrap();
        assert_eq!(taken.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["h1"]);
        assert_eq!(ids(&doc), ["p1"], "the pinned ordinary row still waits for its own revision");
    }

    #[test]
    fn a_release_takes_every_held_row_even_past_the_budget() {
        let doc = doc();
        let total = HELD_MAX_ROWS + 4;
        for i in 0..total {
            doc.push_queued(&held(&format!("h{i}"), "x", "chat-a")).unwrap();
        }
        assert_eq!(doc.held_totals().unwrap().0, total);
        let taken = doc.take_release_rows(None, None, "dev", 5, true).unwrap();
        assert_eq!(taken.len(), total);
        assert_eq!(taken[0].id, "h0");
        assert!(ids(&doc).is_empty());
    }

    #[test]
    fn a_row_without_the_hold_gate_is_an_ordinary_note() {
        let old = serde_json::json!({
            "id": "q1", "text": "from an old host", "issuedBy": "dev", "issuedAt": 7,
            "sourceChatId": "chat-a"
        });
        let row: QueuedMessage = serde_json::from_value(old).unwrap();
        assert_eq!(row.delivery_gate, None);
        let doc = doc();
        doc.push_queued(&row).unwrap();
        assert_eq!(doc.held_totals().unwrap(), (0, 0));
        let taken = doc.take_queued_for_delivery_claimed("q1", "dev", 1).unwrap();
        assert_eq!(taken.map(|r| r.id), Some("q1".to_owned()));
    }

    #[test]
    fn fold_caps_leave_the_rest_queued_in_order() {
        let doc = doc();
        for i in 0..(FOLD_MAX_ROWS + 2) {
            doc.push_queued(&from_sender(&format!("r{i}"), "x", "chat-a")).unwrap();
        }
        let taken = doc.take_foldable_for_delivery("chat-a", None, "dev", 5).unwrap();
        assert_eq!(taken.len(), FOLD_MAX_ROWS);
        assert_eq!(ids(&doc), [format!("r{FOLD_MAX_ROWS}"), format!("r{}", FOLD_MAX_ROWS + 1)]);

        let doc = self::doc();
        let big = "y".repeat(FOLD_MAX_BYTES / 2 + 1);
        doc.push_queued(&from_sender("big1", &big, "chat-a")).unwrap();
        doc.push_queued(&from_sender("big2", &big, "chat-a")).unwrap();
        let taken = doc.take_foldable_for_delivery("chat-a", None, "dev", 5).unwrap();
        assert_eq!(taken.len(), 1, "the second row would pass the byte cap");
        assert_eq!(ids(&doc), ["big2"]);
    }

    #[test]
    fn restore_folded_rows_returns_them_to_the_head_in_order() {
        let doc = doc();
        doc.push_queued(&item("typed", "typed")).unwrap();
        doc.push_queued(&from_sender("a1", "one", "chat-a")).unwrap();
        doc.push_queued(&from_sender("a2", "two", "chat-a")).unwrap();
        let taken = doc.take_foldable_for_delivery("chat-a", None, "dev", 5).unwrap();
        assert_eq!(ids(&doc), ["typed"]);
        doc.restore_folded_rows(&taken).unwrap();
        assert_eq!(ids(&doc), ["a1", "a2", "typed"]);
        assert!(doc.delivery_claims().unwrap().is_empty());
        assert_eq!(doc.read_queue().unwrap()[0].source_chat_id.as_deref(), Some("chat-a"));
        doc.restore_folded_rows(&taken).unwrap();
        assert_eq!(ids(&doc), ["a1", "a2", "typed"], "a repeat adds nothing");
    }

    #[test]
    fn a_row_without_source_chat_id_round_trips_unchanged() {
        let old = serde_json::json!({
            "id": "q1", "text": "old row", "issuedBy": "dev", "issuedAt": 7
        });
        let row: QueuedMessage = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(row.source_chat_id, None);
        assert_eq!(serde_json::to_value(&row).unwrap(), old);
        let stamped = from_sender("q2", "new", "chat-a");
        let json = serde_json::to_value(&stamped).unwrap();
        assert_eq!(json["sourceChatId"], "chat-a");
        let doc = doc();
        doc.push_queued(&stamped).unwrap();
        assert_eq!(doc.read_queue().unwrap(), vec![stamped]);
    }

    fn texts(doc: &SessionDoc) -> Vec<String> {
        doc.read_queue()
            .unwrap()
            .into_iter()
            .map(|i| i.text)
            .collect()
    }

    /// A send that fails after the row was taken puts it back where it was,
    /// not at the end: the queue is an order the user chose.
    #[test]
    fn insert_restores_a_taken_row_at_the_head() {
        let doc = doc();
        for (id, text) in [("q1", "first"), ("q2", "second"), ("q3", "third")] {
            doc.push_queued(&item(id, text)).unwrap();
        }
        let taken = doc.take_queued("q2").unwrap().expect("row taken");
        assert_eq!(texts(&doc), vec!["first", "third"]);

        doc.insert_queued(0, &taken).unwrap();
        assert_eq!(texts(&doc), vec!["second", "first", "third"]);
    }

    #[test]
    fn insert_past_the_end_appends_rather_than_failing() {
        let doc = doc();
        doc.push_queued(&item("q1", "first")).unwrap();
        doc.insert_queued(99, &item("q2", "second")).unwrap();
        assert_eq!(texts(&doc), vec!["first", "second"]);
    }

    #[test]
    fn push_and_read_round_trip() {
        let doc = doc();
        assert!(doc.read_queue().unwrap().is_empty());
        let mut first = item("q1", "first");
        first.attachments = vec!["uploads/a.png".into()];
        doc.push_queued(&first).unwrap();
        doc.push_queued(&item("q2", "second")).unwrap();
        assert_eq!(doc.read_queue().unwrap(), vec![first, item("q2", "second")]);
    }

    #[test]
    fn hold_policy_round_trips_and_old_rows_default_to_automatic_steering() {
        let doc = doc();
        let mut held = item("q1", "hold this");
        held.hold_for_turn_end = true;
        doc.push_queued(&held).unwrap();
        doc.push_queued(&item("q2", "legacy behavior")).unwrap();

        let rows = doc.read_queue().unwrap();
        assert!(rows[0].hold_for_turn_end);
        assert!(!rows[1].hold_for_turn_end);
    }

    #[test]
    fn delivery_gate_round_trips_and_finish_clears_it_atomically() {
        let doc = doc();
        let mut queued = item("q1", "original");
        queued.delivery_gate = Some(QueueDeliveryGate::Editing {
            lease_id: "lease-1".into(),
            owner_device_id: "phone".into(),
            owner_instance_id: "view-1".into(),
            acquired_at_ms: 1_000,
            expires_at_ms: 61_000,
            base_text_hash: "hash".into(),
        });
        doc.push_queued(&queued).unwrap();
        assert_eq!(doc.read_queue().unwrap(), vec![queued]);
        let json = serde_json::to_value(doc.read_queue().unwrap()).unwrap();
        assert_eq!(json[0]["deliveryGate"]["leaseId"], "lease-1");
        assert_eq!(json[0]["deliveryGate"]["ownerDeviceId"], "phone");
        assert!(json[0]["deliveryGate"].get("lease_id").is_none());

        assert!(
            doc.finish_queued_edit("q1", Some("revised"), 2_000)
                .unwrap()
        );
        let row = doc.read_queue().unwrap().pop().unwrap();
        assert_eq!(row.text, "revised");
        assert_eq!(row.edited_at, Some(2_000));
        assert_eq!(row.delivery_gate, None);
    }

    #[test]
    fn editing_attachments_preserves_row_identity_order_and_policy() {
        let doc = doc();
        doc.push_queued(&item("before", "first")).unwrap();
        let mut edited = item("edited", "old text");
        edited.attachments = vec!["old.png".into()];
        edited.hold_for_turn_end = true;
        doc.push_queued(&edited).unwrap();
        doc.push_queued(&item("after", "last")).unwrap();
        let paths = vec!["new.png".to_string(), "second.png".to_string()];
        assert!(
            doc.finish_queued_edit_with_attachments(
                "edited",
                Some("new text"),
                Some(&paths),
                2_000,
            )
            .unwrap()
        );
        let rows = doc.read_queue().unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["before", "edited", "after"]
        );
        assert_eq!(rows[1].text, "new text");
        assert_eq!(rows[1].attachments, paths);
        assert_eq!(rows[1].issued_at, edited.issued_at);
        assert!(rows[1].hold_for_turn_end);
        assert!(
            doc.finish_queued_edit_with_attachments("edited", Some("text only"), Some(&[]), 3_000,)
                .unwrap()
        );
        assert!(doc.read_queue().unwrap()[1].attachments.is_empty());
    }

    #[test]
    fn cancelling_an_edit_only_clears_the_gate_and_empty_commit_discards() {
        let doc = doc();
        doc.push_queued(&item("q1", "original")).unwrap();
        let review = QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "lease-1".into(),
            owner_device_id: "phone".into(),
            since_ms: 2_000,
            base_text_hash: "hash".into(),
        };
        assert!(doc.set_queued_delivery_gate("q1", Some(&review)).unwrap());
        assert!(doc.finish_queued_edit("q1", None, 3_000).unwrap());
        let row = doc.read_queue().unwrap().pop().unwrap();
        assert_eq!(row.text, "original");
        assert_eq!(row.delivery_gate, None);

        assert!(doc.set_queued_delivery_gate("q1", Some(&review)).unwrap());
        assert!(doc.finish_queued_edit("q1", Some("  "), 4_000).unwrap());
        assert!(doc.read_queue().unwrap().is_empty());
    }

    #[test]
    fn empty_ids_and_text_are_rejected() {
        let doc = doc();
        assert!(doc.push_queued(&item(" ", "hi")).is_err());
        assert!(doc.push_queued(&item("q1", "  ")).is_err());
        assert!(doc.read_queue().unwrap().is_empty());
    }

    #[test]
    fn editing_to_empty_deletes_the_row() {
        let doc = doc();
        doc.push_queued(&item("q1", "first")).unwrap();
        doc.push_queued(&item("q2", "second")).unwrap();

        assert!(doc.set_queued_text("q1", "edited", 2_000).unwrap());
        let rows = doc.read_queue().unwrap();
        assert_eq!(rows[0].text, "edited");
        assert_eq!(rows[0].edited_at, Some(2_000));

        // Same text again is not a write.
        assert!(!doc.set_queued_text("q1", "edited", 3_000).unwrap());

        assert!(doc.set_queued_text("q1", "   ", 3_000).unwrap());
        assert_eq!(texts(&doc), vec!["second"]);
        // Editing a row that is already gone is a no-op, not an error.
        assert!(!doc.set_queued_text("q1", "again", 4_000).unwrap());
    }

    #[test]
    fn move_reorders_and_clamps() {
        let doc = doc();
        for (id, text) in [("q1", "a"), ("q2", "b"), ("q3", "c")] {
            doc.push_queued(&item(id, text)).unwrap();
        }
        assert!(doc.move_queued("q3", 0).unwrap());
        assert_eq!(texts(&doc), vec!["c", "a", "b"]);
        // Past the end clamps to the back rather than failing.
        assert!(doc.move_queued("q3", 99).unwrap());
        assert_eq!(texts(&doc), vec!["a", "b", "c"]);
        // Already there, and unknown ids: no write.
        assert!(!doc.move_queued("q3", 2).unwrap());
        assert!(!doc.move_queued("nope", 0).unwrap());
    }

    #[test]
    fn take_head_pops_in_order_and_take_is_once_only() {
        let doc = doc();
        doc.push_queued(&item("q1", "first")).unwrap();
        doc.push_queued(&item("q2", "second")).unwrap();

        let head = doc.take_queue_head().unwrap().unwrap();
        assert_eq!(head.text, "first");
        assert_eq!(texts(&doc), vec!["second"]);

        assert_eq!(doc.take_queued("q2").unwrap().unwrap().text, "second");
        assert!(doc.take_queued("q2").unwrap().is_none());
        assert!(doc.take_queue_head().unwrap().is_none());
    }

    #[test]
    fn delivery_gate_makes_row_untakeable() {
        let doc = doc();
        let mut row = item("q1", "still editing");
        row.delivery_gate = Some(QueueDeliveryGate::Editing {
            lease_id: "lease-1".into(),
            owner_device_id: "device-a".into(),
            owner_instance_id: "window-a".into(),
            acquired_at_ms: 1_000,
            expires_at_ms: 61_000,
            base_text_hash: "hash".into(),
        });
        doc.push_queued(&row).unwrap();

        assert!(doc.take_queued("q1").unwrap().is_none());
        assert!(doc.take_queue_head().unwrap().is_none());
        assert_eq!(texts(&doc), vec!["still editing"]);
    }

    #[test]
    fn concurrent_reorder_converges_without_losing_rows() {
        let a = doc();
        for (id, text) in [("q1", "a"), ("q2", "b"), ("q3", "c")] {
            a.push_queued(&item(id, text)).unwrap();
        }
        let b = {
            let forked = loro::LoroDoc::new();
            forked.import(&a.export_snapshot().unwrap()).unwrap();
            SessionDoc::from_doc(forked)
        };

        // Two devices reorder at once, and one of them also retypes a row.
        a.move_queued("q3", 0).unwrap();
        b.move_queued("q1", 2).unwrap();
        b.set_queued_text("q2", "b-edited", 5_000).unwrap();

        let from_a = a.doc().export(loro::ExportMode::all_updates()).unwrap();
        let from_b = b.doc().export(loro::ExportMode::all_updates()).unwrap();
        a.doc().import(&from_b).unwrap();
        b.doc().import(&from_a).unwrap();

        let left = a.read_queue().unwrap();
        let right = b.read_queue().unwrap();
        assert_eq!(left, right, "peers converge on one order");
        let mut ids: Vec<&str> = left.iter().map(|i| i.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec!["q1", "q2", "q3"],
            "every row survives exactly once"
        );
        assert!(left.iter().any(|i| i.text == "b-edited"));
    }

    fn notice(id: &str) -> crate::schema::SessionMessageEntry {
        crate::schema::SessionMessageEntry {
            id: id.into(),
            role: crate::schema::MessageRole::System,
            parts: vec![crate::MessagePart::Text { id: "t0".into(), text: "interrupted".into() }],
            created_at: 1,
            device_id: "dev".into(),
            status: Some(crate::MessageStatus::Complete),
            continuation_of: None,
        }
    }

    #[test]
    fn a_delivery_take_leaves_a_claim_that_survives_a_snapshot_and_restores_once() {
        let doc = super::SessionDoc::init("chat").unwrap();
        let mut item = super::QueuedMessage::new("q1", "send me", "dev");
        item.attachments = vec!["a.png".into()];
        item.issued_at = 7;
        let pin = mast_proto::InstructionRevisionPin { revision_id: "r".into(), revision_hash: "h".into() };
        doc.push_queued_with_instructions(&item, Some(&pin)).unwrap();
        doc.set_queued_context_reset_confirmed("q1", true).unwrap();
        // An ordinary take (withdraw, disposal) is not a delivery.
        doc.push_queued(&super::QueuedMessage::new("q2", "other", "dev")).unwrap();
        assert!(doc.take_queued("q2").unwrap().is_some());
        assert!(doc.delivery_claims().unwrap().is_empty());

        // A plain delivery take (wake and system rows) leaves no claim.
        doc.push_queued(&super::QueuedMessage::new("q3", "system", "dev")).unwrap();
        assert!(doc.take_queued_for_delivery("q3").unwrap().is_some());
        assert!(doc.delivery_claims().unwrap().is_empty());

        assert!(doc.take_queued_for_delivery_claimed("q1", "dev-a", 42).unwrap().is_some());
        assert!(doc.read_queue().unwrap().is_empty());

        // The crash: only the persisted bytes survive.
        let reopened = super::SessionDoc::from_doc({
            let raw = loro::LoroDoc::new();
            raw.import(&doc.export_snapshot().unwrap()).unwrap();
            raw
        });
        let claims = reopened.delivery_claims().unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].item, item);
        assert_eq!((claims[0].claimed_by.as_str(), claims[0].claimed_at_ms), ("dev-a", 42));
        assert_eq!(claims[0].pin, Some(pin.clone()));
        assert!(claims[0].reset_confirmed);

        let gate = super::QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "l".into(), owner_device_id: "dev".into(), since_ms: 1, base_text_hash: "x".into(),
        };
        assert!(reopened.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap());
        assert!(!reopened.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap(), "idempotent");
        let notices = |doc: &super::SessionDoc| doc.read_entries().unwrap().into_iter().filter(|e| e.id == "n1").count();
        assert_eq!(notices(&reopened), 1, "the notice is written once, with the restore");
        let rows = reopened.read_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].delivery_gate, Some(gate));
        assert_eq!(reopened.queued_instructions("q1"), Some(pin));
        assert!(reopened.queued_context_reset_confirmed("q1"));
        assert!(reopened.delivery_claims().unwrap().is_empty());
        assert!(reopened.take_queued_for_delivery("q1").unwrap().is_none(), "the review gate still blocks delivery");
    }

    #[test]
    fn settling_a_claim_and_restoring_a_queued_row_do_not_duplicate() {
        let doc = super::SessionDoc::init("chat").unwrap();
        doc.push_queued(&super::QueuedMessage::new("q1", "send me", "dev")).unwrap();
        doc.take_queued_for_delivery_claimed("q1", "dev", 1).unwrap();
        // The failed-send path put the row back but crashed before settling.
        doc.insert_queued(0, &super::QueuedMessage::new("q1", "send me", "dev")).unwrap();
        let gate = super::QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "l".into(), owner_device_id: "dev".into(), since_ms: 1, base_text_hash: "x".into(),
        };
        assert!(!doc.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap());
        assert!(doc.read_entries().unwrap().is_empty(), "a row that was already queued gets no notice");
        assert_eq!(doc.read_queue().unwrap().len(), 1);
        assert_eq!(doc.read_queue().unwrap()[0].delivery_gate, None);
        assert!(!doc.clear_delivery_claim("q1").unwrap());
    }

    #[test]
    fn a_claim_that_cannot_be_read_back_is_reported_and_left_in_place() {
        let doc = super::SessionDoc::init("chat").unwrap();
        doc.push_queued(&super::QueuedMessage::new("good", "send me", "dev")).unwrap();
        doc.take_queued_for_delivery_claimed("good", "dev", 1).unwrap();
        let claims = doc.doc().get_map(super::DELIVERY_CLAIMS_KEY);
        for (id, row) in [
            ("no-text", serde_json::json!({ "id": "no-text", "text": "  " })),
            ("no-id", serde_json::json!({ "text": "orphan" })),
        ] {
            claims.insert(id, crate::schema::loro_value_from_json(&row)).unwrap();
        }
        doc.doc().commit();
        assert_eq!(doc.delivery_claims().unwrap().len(), 1, "the unreadable rows are skipped");

        assert_eq!(doc.unreadable_delivery_claim_ids(), vec!["no-id", "no-text"]);
        assert_eq!(doc.unreadable_delivery_claim_ids(), vec!["no-id", "no-text"], "reporting removes nothing");

        // A readable claim still restores beside them, and they stay put.
        let gate = super::QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "l".into(), owner_device_id: "dev".into(), since_ms: 1, base_text_hash: "x".into(),
        };
        assert!(doc.restore_interrupted_delivery("good", &gate, &notice("n1")).unwrap());
        assert!(doc.delivery_claims().unwrap().is_empty());
        assert_eq!(doc.unreadable_delivery_claim_ids(), vec!["no-id", "no-text"]);
    }

    fn restore_fixture() -> (super::SessionDoc, super::QueueDeliveryGate) {
        let doc = super::SessionDoc::init("chat").unwrap();
        doc.push_queued(&super::QueuedMessage::new("q1", "send me", "dev")).unwrap();
        doc.take_queued_for_delivery_claimed("q1", "dev", 1).unwrap();
        let gate = super::QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "l".into(), owner_device_id: "dev".into(), since_ms: 1, base_text_hash: "x".into(),
        };
        (doc, gate)
    }

    /// After a failed restore the committed document must carry neither a
    /// notice nor a row, and the claim must remain; a later unrelated commit
    /// must not publish any leftovers; a retry succeeds exactly once.
    fn assert_rolled_back_then_retry(point: crate::schema::fault::Point) {
        let (doc, gate) = restore_fixture();
        crate::schema::fault::arm(point);
        let error = doc.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap_err();
        assert!(error.to_string().contains("injected fault"), "{error}");
        // The next change commits whatever was left pending.
        doc.push_message(&notice("unrelated")).unwrap();
        let ids: Vec<_> = doc.read_entries().unwrap().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, vec!["unrelated"], "no notice without its row ({point:?})");
        assert!(doc.read_queue().unwrap().is_empty(), "no row ({point:?})");
        assert_eq!(doc.delivery_claims().unwrap().len(), 1, "claim kept ({point:?})");
        // Also true of a snapshot round trip (what a restart reads).
        let reopened = super::SessionDoc::from_doc({
            let raw = loro::LoroDoc::new();
            raw.import(&doc.export_snapshot().unwrap()).unwrap();
            raw
        });
        assert!(reopened.read_queue().unwrap().is_empty());
        assert_eq!(reopened.delivery_claims().unwrap().len(), 1);

        assert!(doc.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap());
        assert!(!doc.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap());
        let n1 = doc.read_entries().unwrap().iter().filter(|e| e.id == "n1").count();
        assert_eq!(n1, 1, "the retry writes the notice once ({point:?})");
        assert_eq!(doc.read_queue().unwrap().len(), 1);
        assert!(doc.delivery_claims().unwrap().is_empty());
    }

    #[test]
    fn a_failed_row_write_rolls_back_the_notice_too() {
        assert_rolled_back_then_retry(crate::schema::fault::Point::QueueRowWrite);
    }

    #[test]
    fn a_partial_notice_push_leaves_nothing_behind() {
        assert_rolled_back_then_retry(crate::schema::fault::Point::PushMessagePartial);
    }

    #[test]
    fn a_failed_claim_settle_rolls_back_the_row_and_notice() {
        assert_rolled_back_then_retry(crate::schema::fault::Point::ClaimSettle);
    }

    #[test]
    fn a_restore_with_the_notice_already_present_still_rolls_back_only_the_row() {
        let (doc, gate) = restore_fixture();
        doc.push_message(&notice("n1")).unwrap();
        crate::schema::fault::arm(crate::schema::fault::Point::QueueRowWrite);
        doc.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap_err();
        doc.push_message(&notice("unrelated")).unwrap();
        let ids: Vec<_> = doc.read_entries().unwrap().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, vec!["n1", "unrelated"], "the committed notice is not removed by the undo");
        assert!(doc.read_queue().unwrap().is_empty());
    }

    #[test]
    fn a_restore_after_its_notice_was_already_written_does_not_write_it_again() {
        let doc = super::SessionDoc::init("chat").unwrap();
        doc.push_queued(&super::QueuedMessage::new("q1", "send me", "dev")).unwrap();
        doc.take_queued_for_delivery_claimed("q1", "dev", 1).unwrap();
        // The state a failed row insert leaves: the notice, no row, the claim.
        doc.push_message(&notice("n1")).unwrap();
        let gate = super::QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "l".into(), owner_device_id: "dev".into(), since_ms: 1, base_text_hash: "x".into(),
        };
        assert!(doc.restore_interrupted_delivery("q1", &gate, &notice("n1")).unwrap());
        assert_eq!(doc.read_entries().unwrap().iter().filter(|e| e.id == "n1").count(), 1);
        assert_eq!(doc.read_queue().unwrap().len(), 1);
        assert!(doc.delivery_claims().unwrap().is_empty());
    }

    #[test]
    fn open_claims_list_in_send_order() {
        let doc = super::SessionDoc::init("chat").unwrap();
        for (id, at) in [("b", 2), ("a", 1)] {
            let mut row = super::QueuedMessage::new(id, id, "dev");
            row.issued_at = at;
            doc.push_queued(&row).unwrap();
            doc.take_queued_for_delivery_claimed(id, "dev", 9).unwrap();
        }
        let ids: Vec<String> = doc.delivery_claims().unwrap().into_iter().map(|claim| claim.item.id).collect();
        assert_eq!(ids, vec!["a", "b"]);
    }
}
