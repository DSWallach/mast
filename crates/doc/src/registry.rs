//! Workspace registry — the client side of the row-table sidebar sync that
//! replaces the Loro workspace doc (docs/registry-sync.md).
//!
//! [`RegistryDoc`] is a local replica of the per-user registry room:
//! - `authoritative` rows — the server's truth, replaced wholesale by `state`/
//!   `rows` frames (the server merges; clients never re-merge server rows);
//! - `pending` op batches — local writes not yet acked, replayed over the
//!   authoritative rows for every read (optimistic overlay), re-pushed on
//!   reconnect (idempotent by strict-`>` clock compare);
//! - an HLC clock stamping every local write.
//!
//! The merge function [`apply_op`] mirrors `edge/src/registry-core.ts` 1:1 —
//! the shared test vectors live in both files; change them together. The
//! typed API mirrors the old `WorkspaceDoc` surface so `WorkspaceHost` is a
//! drop-in swap.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use mast_proto::{
    Chat, ChatConfig, ChatPrLink, Device, MAX_SIDEBAR_PINS, Session, SessionStatus,
    SidebarPreferences, Space,
};

use crate::schema::DocError;
use crate::workspace::{DeletedSpace, WorkspaceState};

/// Row kinds — synced sidebar entities plus user preferences.
pub const KIND_DEVICES: &str = "devices";
pub const KIND_SPACES: &str = "spaces";
pub const KIND_CHATS: &str = "chats";
pub const KIND_CHAT_PR_LINKS: &str = "chatPrLinks";
pub const KIND_CHAT_DIFF_TARGETS: &str = "chatDiffTargets";
pub const KIND_MODEL_FIT_POLICIES: &str = "modelFitPolicies";
pub const KIND_PROJECT_DOCUMENT_INVENTORY: &str = "projectDocumentInventory";
pub const KIND_ORCHESTRATION_STATES: &str = "orchestrationStates";
pub const KIND_COMMIT_PROVENANCE: &str = "commitProvenance";
pub const KIND_REVIEW_DRAFTS: &str = "reviewDrafts";
pub const KIND_DIFF_REVIEW_STATE: &str = "diffReviewState";
pub const KIND_SESSIONS: &str = "sessions";
pub const KIND_PREFERENCES: &str = "preferences";
/// Daily Briefing row kinds (shapes in `mast_proto::briefing`).
pub use mast_proto::briefing::{
    BRIEFING_KINDS, KIND_BRIEFING_BINDING, KIND_BRIEFING_EDITION, KIND_BRIEFING_FEED,
    KIND_BRIEFING_SETTINGS,
};

/// Readiness only; membership and order live on individual pins.
pub const SIDEBAR_PINS_STATE_ID: &str = "sidebarPins";
pub const KIND_SIDEBAR_PINS: &str = "sidebarPins";

type RegistryUpdate = (&'static str, String, OpKind, BTreeMap<String, Value>);
pub mod artifacts;
mod orchestration_states;
pub mod briefing_rows;
pub mod project_document_inventory;
mod chat_diff_targets;
mod commit_provenance;
pub use commit_provenance::MAX_COMMIT_PROVENANCE_ROWS_PER_REPO;
mod review_drafts;
pub use review_drafts::PostedRecord;
mod diff_review;
pub mod friction;
pub mod final_handback;
pub mod chat_purges;
pub use chat_purges::{ChatPurge, KIND_CHAT_PURGES, PurgeBlocker, PurgeOutcome};
pub mod retention;
mod sidebar_pins;
mod sidebar_sections;
mod standing_roles;
pub use standing_roles::{
    ChatRoleFlags, KIND_STANDING_ROLES, MAX_SPACE_MANAGER_OPERATION_ID_LEN, SpaceManagerDisablePending,
    SpaceManagerToggle,
};
pub mod work_outline;
pub use work_outline::{
    KIND_INSTRUCTION_REVISION_APPLICATIONS, KIND_INSTRUCTION_REVISIONS,
    KIND_WORK_ITEM_CHAT_ASSIGNMENTS, KIND_WORK_ITEM_EXTERNAL_REFERENCES,
    KIND_WORK_ITEM_INSTRUCTIONS, KIND_WORK_ITEMS, OutlineChat, WORK_OUTLINE_KINDS,
    WorkOutlineInputs, materialize_work_outline,
};

/// Whether a row exists in the overlay view, and if not, whether it was
/// tombstoned (registry audit rule R1). `overlay_row` hides tombstones, so
/// a plain existence check cannot tell "never created" from "deleted": a
/// create-if-absent on a deleted id must not revive it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Absent,
    Live,
    Tombstoned,
}

/// Ops per pushed batch. The registry room rejects batches over 500 ops.
const MAX_OPS_PER_BATCH: usize = 400;
/// Serialized size budget of one pushed batch, in UTF-16 code units (JS
/// `.length`). The room closes any socket whose inbound frame exceeds
/// 1,000,000 characters, so a batch must stay well below that (registry
/// audit section 6: 400 ops × 16 KiB would not).
const MAX_BATCH_UTF16_UNITS: usize = 512_000;

/// Serialized length of one op as the edge measures it
/// (`JSON.stringify(op).length`, UTF-16 code units).
pub fn op_utf16_units(op: &RowOp) -> usize {
    serde_json::to_string(op)
        .map(|s| s.encode_utf16().count())
        .unwrap_or(usize::MAX)
}

/// Client-side op size gate (rule R4): an op the edge would reject must never
/// enter the queue, because a rejected batch is never retired and wedges every
/// later registry write.
pub fn check_op_size(op: &RowOp) -> Result<(), DocError> {
    let units = op_utf16_units(op);
    if units > mast_proto::work_outline::limits::MAX_OP_UTF16_UNITS {
        return Err(DocError::Schema(format!(
            "registry op for {}/{} is {units} units, over the {} unit limit",
            op.kind,
            op.id,
            mast_proto::work_outline::limits::MAX_OP_UTF16_UNITS
        )));
    }
    Ok(())
}

/// Snapshot row id in the local `DocsStore` for the persisted registry state.
pub const REGISTRY_DOC_ID: &str = "registry1";

// ── HLC ─────────────────────────────────────────────────────────────────────

/// Encode an HLC string: `{ms:013}-{counter:06}-{device}`. Fixed-width zero
/// padding makes lexicographic order = (ms, counter, device) order, and the
/// device suffix makes the order total (two writers can never tie).
pub fn encode_hlc(ms: i64, counter: u32, device: &str) -> String {
    format!("{ms:013}-{counter:06}-{device}")
}

/// `a` strictly newer than `b` (`None` = never written, loses to any).
fn hlc_newer(a: &str, b: Option<&str>) -> bool {
    match b {
        None => true,
        Some(b) => a > b,
    }
}

/// Monotonic HLC source: never emits the same or an earlier clock twice, even
/// across a wall-clock regression or restart (state persists with the doc).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HlcClock {
    last_ms: i64,
    counter: u32,
}

impl HlcClock {
    fn next(&mut self, now_ms: i64, device: &str) -> String {
        if now_ms > self.last_ms {
            self.last_ms = now_ms;
            self.counter = 0;
        } else {
            self.counter += 1;
            if self.counter > 999_999 {
                self.last_ms += 1;
                self.counter = 0;
            }
        }
        encode_hlc(self.last_ms, self.counter, device)
    }
}

// ── rows and ops (wire-compatible with edge/src/registry-core.ts) ───────────

/// Deserialize a row's fields as a JSON object without copying them.
fn parse_row_fields<T: serde::de::DeserializeOwned>(
    row: &RegistryRow,
) -> Result<T, serde_json::Error> {
    struct Borrowed<'a>(&'a Value);
    impl<'a> serde::de::IntoDeserializer<'a, serde_json::Error> for Borrowed<'a> {
        type Deserializer = &'a Value;
        fn into_deserializer(self) -> &'a Value {
            self.0
        }
    }
    T::deserialize(serde::de::value::MapDeserializer::new(
        row.fields.iter().map(|(k, v)| (k.as_str(), Borrowed(v))),
    ))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryRow {
    pub kind: String,
    pub id: String,
    /// Server seq of the batch that last touched this row (0 locally).
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub deleted: bool,
    /// Tombstone clock — an upsert newer than this revives the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub del_hlc: Option<String>,
    #[serde(default)]
    pub fields: BTreeMap<String, Value>,
    /// Per-field last-write clocks.
    #[serde(default)]
    pub clocks: BTreeMap<String, String>,
}

impl RegistryRow {
    fn tombstone(kind: &str, id: &str, hlc: String) -> Self {
        Self {
            kind: kind.to_string(),
            id: id.to_string(),
            seq: 0,
            deleted: true,
            del_hlc: Some(hlc),
            fields: BTreeMap::new(),
            clocks: BTreeMap::new(),
        }
    }

    /// The newest clock anywhere on the row (delete-vs-live comparison base).
    fn max_clock(&self) -> Option<&str> {
        let mut max = self.del_hlc.as_deref();
        for clock in self.clocks.values() {
            if max.is_none_or(|m| clock.as_str() > m) {
                max = Some(clock);
            }
        }
        max
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpKind {
    /// Creates, and revives tombstones when newer.
    Upsert,
    /// Never creates or revives ("never invent rows").
    Update,
    /// Tombstones when causally newer than the row.
    Delete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowOp {
    pub kind: String,
    pub id: String,
    pub op: OpKind,
    /// Field writes; `Value::Null` deletes the field (still a clocked write).
    /// Absent for deletes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<BTreeMap<String, Value>>,
    /// Clock for every write in `set` without an entry in `clocks`.
    pub hlc: String,
    /// Per-field clock overrides — re-seed pushes carry a row's ORIGINAL
    /// clocks so recovery never coarsens causality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clocks: Option<BTreeMap<String, String>>,
}

impl RowOp {
    fn clock_for<'a>(&'a self, field: &str) -> &'a str {
        self.clocks
            .as_ref()
            .and_then(|c| c.get(field))
            .map_or(self.hlc.as_str(), String::as_str)
    }
}

/// Apply one op to a row — the 1:1 mirror of `applyOp` in
/// `edge/src/registry-core.ts`. Returns the new row (`None` only for an
/// `update` on a missing row) and whether anything changed.
pub fn apply_op(row: Option<&RegistryRow>, op: &RowOp) -> (Option<RegistryRow>, bool) {
    if op.op == OpKind::Delete {
        return match row {
            // Tombstone-on-missing guards against a late create racing the delete.
            None => (
                Some(RegistryRow::tombstone(&op.kind, &op.id, op.hlc.clone())),
                true,
            ),
            Some(row) => {
                let beats = if row.deleted {
                    hlc_newer(&op.hlc, row.del_hlc.as_deref())
                } else {
                    hlc_newer(&op.hlc, row.max_clock())
                };
                if beats {
                    let mut gone = row.clone();
                    gone.deleted = true;
                    gone.del_hlc = Some(op.hlc.clone());
                    gone.fields.clear();
                    gone.clocks.clear();
                    (Some(gone), true)
                } else {
                    (Some(row.clone()), false)
                }
            }
        };
    }

    let mut base = match row {
        None => {
            if op.op == OpKind::Update {
                return (None, false);
            }
            RegistryRow {
                kind: op.kind.clone(),
                id: op.id.clone(),
                seq: 0,
                deleted: false,
                del_hlc: None,
                fields: BTreeMap::new(),
                clocks: BTreeMap::new(),
            }
        }
        Some(row) if row.deleted => {
            if op.op == OpKind::Update || !hlc_newer(&op.hlc, row.del_hlc.as_deref()) {
                return (Some(row.clone()), false);
            }
            // Revival: the tombstone loses wholesale; the upsert's fields are
            // the row.
            RegistryRow {
                kind: row.kind.clone(),
                id: row.id.clone(),
                seq: row.seq,
                deleted: false,
                del_hlc: row.del_hlc.clone(),
                fields: BTreeMap::new(),
                clocks: BTreeMap::new(),
            }
        }
        Some(row) => row.clone(),
    };

    let mut changed = row.is_none() || (row.is_some_and(|r| r.deleted) && !base.deleted);
    if let Some(set) = &op.set {
        for (key, value) in set {
            let clock = op.clock_for(key);
            if !hlc_newer(clock, base.clocks.get(key).map(String::as_str)) {
                continue;
            }
            if value.is_null() {
                base.fields.remove(key);
            } else {
                base.fields.insert(key.clone(), value.clone());
            }
            base.clocks.insert(key.clone(), clock.to_string());
            changed = true;
        }
    }
    if changed {
        base.deleted = false;
        (Some(base), true)
    } else {
        (Some(base), false)
    }
}

/// A row as a re-seed op (server-behind-client recovery): one upsert carrying
/// the row's ORIGINAL per-field clocks, or a delete for tombstones.
pub fn row_to_seed_op(row: &RegistryRow) -> RowOp {
    if row.deleted {
        return RowOp {
            kind: row.kind.clone(),
            id: row.id.clone(),
            op: OpKind::Delete,
            set: None,
            hlc: row
                .del_hlc
                .clone()
                .unwrap_or_else(|| encode_hlc(0, 0, "seed")),
            clocks: None,
        };
    }
    RowOp {
        kind: row.kind.clone(),
        id: row.id.clone(),
        op: OpKind::Upsert,
        set: Some(
            row.fields
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        hlc: row
            .max_clock()
            .map(str::to_string)
            .unwrap_or_else(|| encode_hlc(0, 0, "seed")),
        clocks: Some(row.clocks.clone()),
    }
}

// ── pending batches ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingBatch {
    pub batch: String,
    pub ops: Vec<RowOp>,
    /// True while the batch is in flight on the CURRENT connection (cleared
    /// on disconnect so reconnects re-push). Not persisted meaningfully — a
    /// restart implies a fresh connection.
    #[serde(default, skip_serializing)]
    pub in_flight: bool,
}

// ── the doc ─────────────────────────────────────────────────────────────────

/// What [`RegistryDoc::apply_state`] decided about a `state` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateOutcome {
    /// Delta applied over existing authoritative rows.
    Delta,
    /// Full state replaced local authoritative rows.
    Replaced,
    /// The server is BEHIND this client (wiped/reset storage): local rows were
    /// kept and a re-seed batch was enqueued. The caller must push pending.
    Reseeded,
}

/// Bump to force every client ONE full resync on its next boot (persisted
/// snapshots below this epoch zero their cursor on load). 1 = the
/// cursor-jump healing (ack/gap fixes below).
const CURRENT_RESYNC_EPOCH: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedState {
    v: u32,
    /// Cursor-integrity epoch: bumping [`CURRENT_RESYNC_EPOCH`] forces every
    /// client one full resync on its first load after upgrading (heals
    /// snapshots whose cursor jumped past unapplied rows). Additive —
    /// pre-epoch snapshots default to 0.
    #[serde(default)]
    resync_epoch: u32,
    device_id: String,
    server_seq: u64,
    gc_floor: u64,
    clock: HlcClock,
    rows: Vec<RegistryRow>,
    pending: Vec<PendingBatch>,
}

/// Borrowing twin of [`PersistedState`] for [`RegistryDoc::to_bytes`]: same
/// fields in the same order, so the bytes are identical.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedStateRef<'a> {
    v: u32,
    resync_epoch: u32,
    device_id: &'a str,
    server_seq: u64,
    gc_floor: u64,
    clock: &'a HlcClock,
    rows: RowsRef<'a>,
    pending: &'a [PendingBatch],
}

struct RowsRef<'a>(&'a HashMap<String, HashMap<String, RegistryRow>>);

impl Serialize for RowsRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.values().flat_map(|by_id| by_id.values()))
    }
}

/// See [`RegistryDoc::persist_mark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistMark {
    generation: u64,
    server_seq: u64,
    gc_floor: u64,
    clock_ms: i64,
    clock_counter: u32,
    pending: usize,
    batches_written: u64,
}

/// The local registry replica. Pure data — no I/O, no async; the transport
/// (`mast_sync::RegistryClient`) and the engine host drive it under a lock.
pub struct RegistryDoc {
    device_id: String,
    /// kind → id → row (server truth).
    authoritative: HashMap<String, HashMap<String, RegistryRow>>,
    server_seq: u64,
    gc_floor: u64,
    clock: HlcClock,
    pending: Vec<PendingBatch>,
    /// Bumped on every mutation (local or applied) — the engine host converts
    /// this into watch-channel publishes and snapshot debounces.
    generation: u64,
    /// `generation` at which rows of each kind last changed (a local write,
    /// an applied `rows` frame, or a retired batch). Lets composed watches
    /// skip changes to kinds they do not read.
    kind_generations: HashMap<String, u64>,
    /// `generation` of the last change that may have touched every kind (a
    /// hello `state` frame).
    all_kinds_generation: u64,
    /// Batches this replica wrote since it was loaded (settled or not):
    /// "did that call write anything" for tests and diagnostics, which the
    /// queue length cannot answer once writes settle locally.
    batches_written: u64,
    /// Set only for the span of one admin-chat mutation (see
    /// `set_admin_scope`): the Space the calling agent administers. Never
    /// persisted, never read from a wire value.
    admin_space: Option<String>,
    /// Set only for the span of one guarded manager write (see
    /// `with_manager_request_item`): the project item a bulk approval
    /// request may be raised on. Never persisted or read from the wire.
    manager_request_item: Option<String>,
}

impl RegistryDoc {
    /// Run `f` with the calling agent's admin Space in force (the engine
    /// passes a live user grant's Space, re-checked per call), then clear it.
    pub fn with_admin_scope<R>(&mut self, space_id: Option<&str>, f: impl FnOnce(&mut Self) -> R) -> R {
        self.admin_space = space_id.map(str::to_owned);
        let result = f(self);
        self.admin_space = None;
        result
    }

    /// Run `f` with a manager's project item allowed as the target of one
    /// bulk approval request (the engine passes it only after re-checking
    /// the holder under the registry lock), then clear it.
    pub fn with_manager_request_item<R>(&mut self, item: Option<&str>, f: impl FnOnce(&mut Self) -> R) -> R {
        self.manager_request_item = item.map(str::to_owned);
        let result = f(self);
        self.manager_request_item = None;
        result
    }

    pub fn new(device_id: impl Into<String>) -> Self {
        Self {
            device_id: device_id.into(),
            authoritative: HashMap::new(),
            server_seq: 0,
            gc_floor: 0,
            clock: HlcClock::default(),
            pending: Vec::new(),
            generation: 0,
            kind_generations: HashMap::new(),
            all_kinds_generation: 0,
            batches_written: 0,
            admin_space: None,
            manager_request_item: None,
        }
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Sync cursor: the last server seq this replica has fully applied.
    pub fn cursor(&self) -> u64 {
        self.server_seq
    }

    /// Monotonic local change counter (any mutation bumps it).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The newest [`Self::generation`] at which a row of any of `kinds` may
    /// have changed. Unchanged between two reads ⇒ no row of those kinds
    /// changed in between (a full `state` frame counts for every kind).
    pub fn kinds_generation(&self, kinds: &[&str]) -> u64 {
        kinds
            .iter()
            .filter_map(|kind| self.kind_generations.get(*kind))
            .copied()
            .max()
            .unwrap_or(0)
            .max(self.all_kinds_generation)
    }

    /// The kinds whose rows changed after `generation` (diagnostics: which
    /// kinds a write touched).
    pub fn kinds_changed_since(&self, generation: u64) -> Vec<&str> {
        let mut kinds: Vec<&str> = self
            .kind_generations
            .iter()
            .filter(|(_, at)| **at > generation)
            .map(|(kind, _)| kind.as_str())
            .collect();
        kinds.sort_unstable();
        kinds
    }

    /// Record that rows of `kind` changed at the current generation (call
    /// after bumping it).
    fn touch_kind(&mut self, kind: &str) {
        let generation = self.generation;
        match self.kind_generations.get_mut(kind) {
            Some(at) => *at = generation,
            None => {
                self.kind_generations.insert(kind.to_owned(), generation);
            }
        }
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// See the `batches_written` field.
    pub fn batches_written(&self) -> u64 {
        self.batches_written
    }

    // ── persistence ─────────────────────────────────────────────────────────

    // (see PersistedState::resync_epoch)

    /// Cheap fingerprint of everything [`Self::to_bytes`] writes. Every row,
    /// cursor or queue change bumps [`Self::generation`]. The clock and queue
    /// length are included too, because minting an HLC moves the clock
    /// without a row write. Equal marks mean equal snapshots, so a host can
    /// skip re-encoding and rewriting a snapshot that is already on disk.
    pub fn persist_mark(&self) -> PersistMark {
        PersistMark {
            generation: self.generation,
            server_seq: self.server_seq,
            gc_floor: self.gc_floor,
            clock_ms: self.clock.last_ms,
            clock_counter: self.clock.counter,
            pending: self.pending.len(),
            batches_written: self.batches_written,
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, DocError> {
        // Serialized by reference: the registry is tens of MB, and a deep
        // clone of every row doubled the allocation and the time the caller
        // holds the registry lock. The bytes match `PersistedState`.
        let state = PersistedStateRef {
            v: 1,
            resync_epoch: CURRENT_RESYNC_EPOCH,
            device_id: &self.device_id,
            server_seq: self.server_seq,
            gc_floor: self.gc_floor,
            clock: &self.clock,
            rows: RowsRef(&self.authoritative),
            pending: &self.pending,
        };
        Ok(serde_json::to_vec(&state)?)
    }

    pub fn from_bytes(bytes: &[u8], device_id: &str) -> Result<Self, DocError> {
        let state: PersistedState = serde_json::from_slice(bytes)?;
        if state.v != 1 {
            return Err(DocError::Schema(format!(
                "unknown registry snapshot version {}",
                state.v
            )));
        }
        let mut doc = Self::new(device_id);
        // One-shot healing resync: snapshots from before a cursor-integrity
        // fix may have a cursor that JUMPED past rows this replica never
        // applied (the ack/gap bugs above) — those rows are invisible and no
        // amount of ordinary syncing refetches them. Zeroing the cursor once
        // forces the next hello/pull to return full state; local rows are
        // kept (and local-only ones re-seed through apply_state's full path).
        if state.resync_epoch < CURRENT_RESYNC_EPOCH {
            doc.server_seq = 0;
        } else {
            doc.server_seq = state.server_seq;
        }
        doc.gc_floor = state.gc_floor;
        doc.clock = state.clock;
        doc.pending = state.pending;
        for row in state.rows {
            doc.authoritative
                .entry(row.kind.clone())
                .or_default()
                .insert(row.id.clone(), row);
        }
        Ok(doc)
    }

    // ── server frames ───────────────────────────────────────────────────────

    /// Apply a hello `state` frame. See [`StateOutcome`] for the three shapes.
    pub fn apply_state(
        &mut self,
        seq: u64,
        full: bool,
        gc_floor: u64,
        rows: Vec<RegistryRow>,
    ) -> StateOutcome {
        self.generation += 1;
        self.all_kinds_generation = self.generation;
        if !full {
            for row in rows {
                self.put_authoritative(row);
            }
            self.server_seq = seq;
            self.gc_floor = gc_floor;
            return StateOutcome::Delta;
        }
        if seq < self.server_seq {
            // The server lost state (reset/wipe). Local rows are the only
            // copy: keep them and re-seed the server with ORIGINAL clocks.
            let seed: Vec<RowOp> = self
                .authoritative
                .values()
                .flat_map(|m| m.values())
                .map(row_to_seed_op)
                .collect();
            for row in rows {
                self.put_authoritative(row);
            }
            self.server_seq = seq;
            self.gc_floor = gc_floor;
            if !seed.is_empty() {
                self.enqueue_ops(seed);
            }
            return StateOutcome::Reseeded;
        }
        // Full replace — but local-only rows the server never saw (e.g. it
        // GC-jumped our cursor while we held unseeded rows) re-seed too.
        let mut incoming: HashMap<String, HashMap<String, RegistryRow>> = HashMap::new();
        for row in rows {
            incoming
                .entry(row.kind.clone())
                .or_default()
                .insert(row.id.clone(), row);
        }
        let mut seed: Vec<RowOp> = Vec::new();
        for (kind, by_id) in &self.authoritative {
            for (id, row) in by_id {
                if !incoming.get(kind).is_some_and(|m| m.contains_key(id)) {
                    seed.push(row_to_seed_op(row));
                }
            }
        }
        self.authoritative = incoming;
        self.server_seq = seq;
        self.gc_floor = gc_floor;
        if seed.is_empty() {
            StateOutcome::Replaced
        } else {
            self.enqueue_ops(seed);
            StateOutcome::Reseeded
        }
    }

    /// Apply a `rows` broadcast (merged truth for the touched rows).
    /// Apply one broadcast batch. Returns `false` on a SEQ GAP — frames
    /// between the cursor and this batch were missed (a hibernating DO, a
    /// half-dead socket): the rows still apply (fresh data), but the cursor
    /// holds so the caller can resync (reconnect → hello/pull from the true
    /// cursor backfills the window). Advancing across a gap made the missed
    /// rows permanently invisible.
    #[must_use]
    pub fn apply_rows(&mut self, seq: u64, rows: Vec<RegistryRow>) -> bool {
        self.generation += 1;
        for row in rows {
            self.touch_kind(&row.kind);
            self.put_authoritative(row);
        }
        if seq > self.server_seq + 1 {
            return false;
        }
        if seq > self.server_seq {
            self.server_seq = seq;
        }
        true
    }

    /// Retire an acked batch; returns whether it existed.
    ///
    /// Deliberately does NOT advance the sync cursor: the ack's `seq` is OUR
    /// batch's position, and other devices' batches may sit between the
    /// cursor and it. Jumping the cursor skipped those forever — on the
    /// HTTPS transport the very next pull used the jumped cursor, so a
    /// device that pushed anything (a seen-marker was enough) while behind
    /// permanently missed every row its peers wrote since its last sync
    /// (field incident: new sessions never appeared in a laptop's sidebar
    /// while updates to already-known rows kept flowing). The cursor only
    /// advances with actual row payloads (state/pull/contiguous broadcasts);
    /// re-pulling our own batch is an idempotent LWW no-op.
    pub fn ack_batch(&mut self, batch: &str, _seq: u64) -> bool {
        let before = self.pending.len();
        // The overlay of a retired batch's rows may change (its ops leave the
        // pending layer), so its kinds count as touched.
        let kinds: BTreeSet<String> = self
            .pending
            .iter()
            .filter(|b| b.batch == batch)
            .flat_map(|b| b.ops.iter().map(|op| op.kind.clone()))
            .collect();
        self.pending.retain(|b| b.batch != batch);
        if self.pending.len() != before {
            self.generation += 1;
            for kind in &kinds {
                self.touch_kind(kind);
            }
            true
        } else {
            false
        }
    }

    /// Fold every pending batch into the authoritative rows and clear the
    /// queue. Only for a replica with no server (a local profile): there the
    /// local table IS the whole truth, nothing ever acks a batch, and an
    /// unbounded queue makes every overlay read linear in the device's whole
    /// write history (a two-month-old local profile held 68,000 queued ops for
    /// 1,288 rows, so each Work Outline watch recompute and each list publish
    /// took ~75 ms in release under the registry lock). The overlay view is
    /// unchanged: each row is exactly what [`Self::overlay_row`] returned,
    /// clocks included, so a later full `state` frame still re-seeds these
    /// rows with their original clocks. Returns whether anything was folded.
    ///
    /// Memory only: the caller persists the result with [`Self::to_bytes`],
    /// one snapshot holding rows and queue together, so a crash before that
    /// save leaves the previous snapshot (queue included) intact.
    ///
    /// A replica that has applied server state (cursor > 0) keeps its queue:
    /// its unacked writes still owe that server a push, and a later delta
    /// from it would overwrite a settled row wholesale.
    pub fn settle_pending_locally(&mut self) -> bool {
        if self.pending.is_empty() || self.server_seq > 0 {
            return false;
        }
        for batch in std::mem::take(&mut self.pending) {
            for op in batch.ops {
                let current = self.authoritative.get(&op.kind).and_then(|m| m.get(&op.id));
                if let (Some(next), _) = apply_op(current, &op) {
                    self.put_authoritative(next);
                }
            }
        }
        true
    }

    /// A replica that settled locally is about to meet a server: queue every
    /// row as a re-seed op with its ORIGINAL clocks, so writes that settled
    /// instead of queueing still reach the server and merge by LWW there,
    /// even for rows a full `state` frame would otherwise replace wholesale.
    /// Re-sending a row the server already has is an idempotent no-op.
    pub fn queue_rows_for_server(&mut self) {
        let seed: Vec<RowOp> = self
            .authoritative
            .values()
            .flat_map(|m| m.values())
            .map(row_to_seed_op)
            .collect();
        self.enqueue_ops(seed);
    }

    /// Batches to push: everything not already in flight on this connection.
    pub fn take_pushable(&mut self) -> Vec<PendingBatch> {
        let mut out = Vec::new();
        for batch in &mut self.pending {
            if !batch.in_flight {
                batch.in_flight = true;
                out.push(batch.clone());
            }
        }
        out
    }

    /// Connection dropped: everything unacked becomes pushable again.
    pub fn mark_disconnected(&mut self) {
        for batch in &mut self.pending {
            batch.in_flight = false;
        }
    }

    fn put_authoritative(&mut self, row: RegistryRow) {
        self.authoritative
            .entry(row.kind.clone())
            .or_default()
            .insert(row.id.clone(), row);
    }

    // ── local writes ────────────────────────────────────────────────────────

    fn now_ms() -> i64 {
        Utc::now().timestamp_millis()
    }

    fn next_hlc(&mut self) -> String {
        let device = self.device_id.clone();
        self.clock.next(Self::now_ms(), &device)
    }

    /// Advance the local clock past an observed HLC string. `HlcClock` has no
    /// receive rule, so writers that edit rows another device may have
    /// written with a faster wall clock observe those clocks first (rule R3);
    /// otherwise the causally later local edit loses LWW and snaps back.
    pub(crate) fn observe_clock(&mut self, clock: &str) {
        let mut parts = clock.splitn(3, '-');
        if let (Some(ms), Some(counter)) = (
            parts.next().and_then(|v| v.parse::<i64>().ok()),
            parts.next().and_then(|v| v.parse::<u32>().ok()),
        ) && (ms, counter) > (self.clock.last_ms, self.clock.counter)
        {
            self.clock.last_ms = ms;
            self.clock.counter = counter;
        }
    }

    /// Observe the newest clock of a row (live or tombstoned) before writing
    /// it or a row whose meaning depends on it (rule R3).
    pub(crate) fn observe_row(&mut self, kind: &str, id: &str) {
        if let Some(clock) = self
            .overlay_row_any(kind, id)
            .and_then(|r| r.max_clock().map(str::to_owned))
        {
            self.observe_clock(&clock);
        }
    }

    /// A fresh local HLC (monotonic per device). For callers that build their
    /// own ops for [`Self::write_ops`].
    pub fn mint_hlc(&mut self) -> String {
        self.next_hlc()
    }

    /// Public multi-op batch writer (rule R6): every op is size-gated first
    /// (rule R4) and nothing is enqueued unless all pass; the ops then go out
    /// as one batch when they fit [`MAX_OPS_PER_BATCH`] and the byte budget,
    /// otherwise as ordered chunks (atomic per chunk only, so callers must be
    /// replay-safe).
    pub fn write_ops(&mut self, ops: Vec<RowOp>) -> Result<(), DocError> {
        for op in &ops {
            check_op_size(op)?;
        }
        self.enqueue_ops(ops);
        Ok(())
    }

    fn enqueue_ops(&mut self, ops: Vec<RowOp>) {
        if ops.is_empty() {
            return;
        }
        // The registry room rejects any batch over its op cap (500), and a
        // rejected batch is a PERMANENT wedge: error frames carry no batch
        // id, so the client can never retire it — it replays and fails on
        // every reconnect, and every write queued behind it (session-status
        // rows included) never propagates again. `delete_space` on a
        // ≥250-chat space minted exactly such a batch. Chunk here so no
        // writer can ever produce one; chunks apply in order, each
        // atomically (only cross-chunk atomicity is given up). Chunks are
        // also byte-bounded: the room closes a socket whose frame exceeds
        // 1,000,000 characters, and 400 large ops can.
        self.generation += 1;
        for op in &ops {
            self.touch_kind(&op.kind);
        }
        let mut chunk: Vec<RowOp> = Vec::new();
        let mut chunk_units = 0usize;
        for op in ops {
            let units = op_utf16_units(&op);
            if !chunk.is_empty()
                && (chunk.len() >= MAX_OPS_PER_BATCH
                    || chunk_units.saturating_add(units) > MAX_BATCH_UTF16_UNITS)
            {
                let full = std::mem::take(&mut chunk);
                self.push_pending_batch(full);
                chunk_units = 0;
            }
            chunk_units = chunk_units.saturating_add(units);
            chunk.push(op);
        }
        if !chunk.is_empty() {
            self.push_pending_batch(chunk);
        }
    }

    fn push_pending_batch(&mut self, ops: Vec<RowOp>) {
        // Batch ids only need device-lifetime uniqueness; the HLC of a
        // fresh tick provides exactly that without a rng dependency.
        let batch = format!("b-{}", self.next_hlc());
        self.batches_written += 1;
        self.pending.push(PendingBatch {
            batch,
            ops,
            in_flight: false,
        });
    }

    fn write(&mut self, kind: &str, id: &str, op: OpKind, set: BTreeMap<String, Value>) {
        let hlc = self.next_hlc();
        self.enqueue_ops(vec![RowOp {
            kind: kind.to_string(),
            id: id.to_string(),
            op,
            set: Some(set),
            hlc,
            clocks: None,
        }]);
    }

    fn delete_row_ops(&mut self, keys: &[(&str, &str)]) {
        // R3: the delete clock must beat every clock already on the doomed
        // rows, including ones from a device whose wall clock runs ahead.
        for (kind, id) in keys {
            self.observe_row(kind, id);
        }
        let hlc = self.next_hlc();
        let ops = keys
            .iter()
            .map(|(kind, id)| RowOp {
                kind: (*kind).to_string(),
                id: (*id).to_string(),
                op: OpKind::Delete,
                set: None,
                hlc: hlc.clone(),
                clocks: None,
            })
            .collect();
        self.enqueue_ops(ops);
    }

    // ── overlay reads ───────────────────────────────────────────────────────

    /// The row as this device should display it: authoritative + pending ops.
    fn overlay_row(&self, kind: &str, id: &str) -> Option<RegistryRow> {
        self.overlay_row_any(kind, id).filter(|r| !r.deleted)
    }

    /// [`Self::overlay_row`] including tombstones.
    fn overlay_row_any(&self, kind: &str, id: &str) -> Option<RegistryRow> {
        let mut row = self
            .authoritative
            .get(kind)
            .and_then(|m| m.get(id))
            .cloned();
        for batch in &self.pending {
            for op in &batch.ops {
                if op.kind == kind && op.id == id {
                    let (next, _) = apply_op(row.as_ref(), op);
                    if let Some(next) = next {
                        row = Some(next);
                    }
                }
            }
        }
        row
    }

    /// The overlay row (live or tombstoned) with its per-field clocks.
    pub fn row(&self, kind: &str, id: &str) -> Option<RegistryRow> {
        self.overlay_row_any(kind, id)
    }

    /// Live, tombstoned, or never seen, in the overlay view (rule R1).
    pub fn row_state(&self, kind: &str, id: &str) -> RowState {
        match self.overlay_row_any(kind, id) {
            None => RowState::Absent,
            Some(row) if row.deleted => RowState::Tombstoned,
            Some(_) => RowState::Live,
        }
    }

    /// All live rows of `kind`, overlay applied. One pass over the pending
    /// queue (not one per id), so a large offline queue stays linear; the
    /// result per id is identical to [`Self::overlay_row`] because ops apply
    /// in the same batch order.
    fn overlay_rows(&self, kind: &str) -> Vec<RegistryRow> {
        if !self.pending.iter().any(|batch| batch.ops.iter().any(|op| op.kind == kind)) {
            return self.authoritative.get(kind).into_iter()
                .flat_map(|by_id| by_id.values())
                .filter(|row| !row.deleted)
                .cloned()
                .collect();
        }
        let mut order: Vec<String> = Vec::new();
        let mut rows: HashMap<String, Option<RegistryRow>> = HashMap::new();
        if let Some(by_id) = self.authoritative.get(kind) {
            for (id, row) in by_id {
                order.push(id.clone());
                rows.insert(id.clone(), Some(row.clone()));
            }
        }
        for batch in &self.pending {
            for op in &batch.ops {
                if op.kind != kind {
                    continue;
                }
                let slot = rows.entry(op.id.clone()).or_insert_with(|| {
                    order.push(op.id.clone());
                    None
                });
                let (next, _) = apply_op(slot.as_ref(), op);
                if let Some(next) = next {
                    *slot = Some(next);
                }
            }
        }
        order
            .into_iter()
            .filter_map(|id| rows.remove(&id).flatten())
            .filter(|row| !row.deleted)
            .collect()
    }

    /// Visit every live row of `kind` (overlay applied). Reads stored rows in
    /// place when nothing queued touches the kind, else falls back to
    /// [`Self::overlay_rows`]; row order is unspecified.
    fn visit_rows(&self, kind: &str, visit: impl FnMut(&RegistryRow)) {
        let queued = self
            .pending
            .iter()
            .any(|batch| batch.ops.iter().any(|op| op.kind == kind));
        if queued {
            self.overlay_rows(kind).iter().for_each(visit);
        } else if let Some(by_id) = self.authoritative.get(kind) {
            by_id.values().filter(|row| !row.deleted).for_each(visit);
        }
    }

    /// Visit matching overlay rows without cloning untouched nonmatches.
    fn visit_filtered_rows(&self, kind: &str, matches: impl Fn(&RegistryRow) -> bool, mut visit: impl FnMut(&RegistryRow)) {
        let touched: BTreeSet<&str> = self.pending.iter().flat_map(|batch| &batch.ops)
            .filter(|op| op.kind == kind).map(|op| op.id.as_str()).collect();
        if touched.is_empty() {
            if let Some(by_id) = self.authoritative.get(kind) {
                by_id.values().filter(|row| !row.deleted && matches(row)).for_each(visit);
            }
            return;
        }
        let mut rows: HashMap<String, Option<RegistryRow>> = HashMap::new();
        if let Some(by_id) = self.authoritative.get(kind) {
            for (id, row) in by_id {
                if touched.contains(id.as_str()) || (!row.deleted && matches(row)) {
                    rows.insert(id.clone(), Some(row.clone()));
                }
            }
        }
        for op in self.pending.iter().flat_map(|batch| &batch.ops).filter(|op| op.kind == kind) {
            let slot = rows.entry(op.id.clone()).or_insert(None);
            let (next, _) = apply_op(slot.as_ref(), op);
            if let Some(next) = next { *slot = Some(next); }
        }
        for row in rows.values().flatten().filter(|row| !row.deleted && matches(row)) { visit(row); }
    }

    fn read_kind<T: serde::de::DeserializeOwned>(&self, kind: &str) -> Vec<T> {
        let mut out = Vec::new();
        // Nothing queued touches this kind (the local profile settles its
        // writes at once): parse the stored rows in place, without the two
        // per-row copies the overlay path makes.
        if !self
            .pending
            .iter()
            .any(|batch| batch.ops.iter().any(|op| op.kind == kind))
        {
            if let Some(by_id) = self.authoritative.get(kind) {
                out.reserve(by_id.len());
                for row in by_id.values().filter(|row| !row.deleted) {
                    match parse_row_fields::<T>(row) {
                        Ok(parsed) => out.push(parsed),
                        Err(err) => {
                            tracing::warn!(kind, row = %row.id, error = %err, "skipping malformed registry row");
                        }
                    }
                }
            }
            return out;
        }
        for row in self.overlay_rows(kind) {
            let value = Value::Object(row.fields.clone().into_iter().collect());
            match serde_json::from_value::<T>(value) {
                Ok(parsed) => out.push(parsed),
                Err(err) => {
                    tracing::warn!(kind, row = %row.id, error = %err, "skipping malformed registry row");
                }
            }
        }
        out
    }

    fn row_exists(&self, kind: &str, id: &str) -> bool {
        self.overlay_row(kind, id).is_some()
    }

    // ── typed API (the WorkspaceDoc surface) ────────────────────────────────

    /// Upsert a full device row (writer discipline: callers pass their OWN device).
    pub fn upsert_device(&mut self, device: &Device) -> Result<(), DocError> {
        let set = fields([
            ("id", json!(device.id)),
            ("name", json!(device.name)),
            ("platform", json!(device.platform)),
            ("lastSeenAt", opt_ms(device.last_seen_at)),
            ("createdAt", opt_ms(device.created_at)),
            ("version", opt_str(device.version.as_deref())),
            (
                "cursorSdkVersion",
                opt_str(device.cursor_sdk_version.as_deref()),
            ),
            ("cursorSdkEngineVersion", opt_str(device.version.as_deref())),
            ("capabilities", json!(device.capabilities)),
        ]);
        self.write(KIND_DEVICES, &device.id.clone(), OpKind::Upsert, set);
        Ok(())
    }

    /// LWW rename (settings UI; any device may write). `false` when no such row.
    pub fn rename_device(&mut self, device_id: &str, name: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_DEVICES, device_id) {
            return Ok(false);
        }
        self.write(
            KIND_DEVICES,
            device_id,
            OpKind::Update,
            fields([("name", json!(name))]),
        );
        Ok(true)
    }

    /// Stamp `lastSeenAt` on an existing device row (boot/shutdown only —
    /// periodic liveness rides presence frames, never rows).
    pub fn set_device_last_seen(
        &mut self,
        device_id: &str,
        at: DateTime<Utc>,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_DEVICES, device_id) {
            return Ok(false);
        }
        self.write(
            KIND_DEVICES,
            device_id,
            OpKind::Update,
            fields([("lastSeenAt", json!(at.timestamp_millis()))]),
        );
        Ok(true)
    }

    pub fn read_devices(&self) -> Result<Vec<Device>, DocError> {
        let mut devices: Vec<Device> = self
            .read_kind::<crate::workspace::RawDevice>(KIND_DEVICES)
            .into_iter()
            .map(Device::from)
            .collect();
        devices.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(devices)
    }

    // ── spaces ──────────────────────────────────────────────────────────────

    pub fn upsert_space(&mut self, space: &Space) -> Result<(), DocError> {
        let set = fields([
            ("id", json!(space.id)),
            ("deviceId", json!(space.device_id)),
            ("path", json!(space.path)),
            ("name", opt_str(space.name.as_deref())),
            ("gitDetected", json!(space.git_detected)),
            ("gitCheckedAt", opt_ms(space.git_checked_at)),
            ("checkoutId", opt_str(space.checkout_id.as_deref())),
            ("createdAt", json!(space.created_at.timestamp_millis())),
        ]);
        self.write(KIND_SPACES, &space.id.clone(), OpKind::Upsert, set);
        Ok(())
    }

    /// Create a Space and its initial PR prompts in the same registry batch.
    pub fn create_space_with_pr_prompts(
        &mut self,
        space: &Space,
        prompts: &mast_proto::PrReviewPrompts,
    ) -> Result<(), DocError> {
        let space_set = fields([
            ("id", json!(space.id)),
            ("deviceId", json!(space.device_id)),
            ("path", json!(space.path)),
            ("name", opt_str(space.name.as_deref())),
            ("gitDetected", json!(space.git_detected)),
            ("gitCheckedAt", opt_ms(space.git_checked_at)),
            ("checkoutId", opt_str(space.checkout_id.as_deref())),
            ("createdAt", json!(space.created_at.timestamp_millis())),
        ]);
        let settings_set = fields([
            ("spaceId", json!(space.id)),
            ("prReviewPrompts", json!(prompts)),
            ("updatedAt", json!(space.created_at.timestamp_millis())),
            ("v", json!(work_outline::WORK_OUTLINE_ROW_VERSION)),
        ]);
        self.observe_row(KIND_SPACES, &space.id);
        self.observe_row(work_outline::KIND_WORK_OUTLINE_SPACE_SETTINGS, &space.id);
        let space_hlc = self.next_hlc();
        let settings_hlc = self.next_hlc();
        self.enqueue_ops(vec![
            RowOp {
                kind: KIND_SPACES.into(),
                id: space.id.clone(),
                op: OpKind::Upsert,
                set: Some(space_set),
                hlc: space_hlc,
                clocks: None,
            },
            RowOp {
                kind: work_outline::KIND_WORK_OUTLINE_SPACE_SETTINGS.into(),
                id: space.id.clone(),
                op: OpKind::Upsert,
                set: Some(settings_set),
                hlc: settings_hlc,
                clocks: None,
            },
        ]);
        Ok(())
    }

    pub fn space(&self, space_id: &str) -> Result<Option<Space>, DocError> {
        Ok(self
            .overlay_row(KIND_SPACES, space_id)
            .and_then(|row| row_to::<crate::workspace::RawSpace>(&row))
            .map(Space::from))
    }

    pub fn read_spaces(&self) -> Result<Vec<Space>, DocError> {
        let mut spaces: Vec<Space> = self
            .read_kind::<crate::workspace::RawSpace>(KIND_SPACES)
            .into_iter()
            .map(Space::from)
            .collect();
        spaces.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(spaces)
    }

    /// LWW display-name set from any device; `None` clears back to the derived
    /// name (basename of path). `false` when no such row.
    pub fn rename_space(&mut self, space_id: &str, name: Option<&str>) -> Result<bool, DocError> {
        if !self.row_exists(KIND_SPACES, space_id) {
            return Ok(false);
        }
        self.write(
            KIND_SPACES,
            space_id,
            OpKind::Update,
            fields([("name", opt_str(name))]),
        );
        Ok(true)
    }

    /// Owner-stamped git presence for the space folder (ownership is asserted
    /// by the engine layer, this is mechanism only).
    pub fn set_space_git(
        &mut self,
        space_id: &str,
        detected: bool,
        checkout_id: Option<&str>,
        checked_at: DateTime<Utc>,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_SPACES, space_id) {
            return Ok(false);
        }
        self.write(
            KIND_SPACES,
            space_id,
            OpKind::Update,
            fields([
                ("gitDetected", json!(detected)),
                ("checkoutId", opt_str(checkout_id)),
                ("gitCheckedAt", json!(checked_at.timestamp_millis())),
            ]),
        );
        Ok(true)
    }

    /// Hard-delete a space and cascade to its chats: one batch tombstones the
    /// space row and every chat/session row whose `spaceId` matches — the
    /// server applies the batch atomically. Returns the removed chat ids so
    /// the engine can drop local state.
    pub fn delete_space(&mut self, space_id: &str) -> Result<DeletedSpace, DocError> {
        let existed = self.row_exists(KIND_SPACES, space_id);
        let chat_ids: Vec<String> = self
            .read_chats()?
            .into_iter()
            .filter(|c| c.space_id.as_deref() == Some(space_id))
            .map(|c| c.id)
            .collect();
        let pr_link_ids: Vec<String> = self
            .overlay_rows(KIND_CHAT_PR_LINKS)
            .into_iter()
            .filter(|row| {
                row.fields
                    .get("chatId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| chat_ids.iter().any(|chat_id| chat_id == id))
            })
            .map(|row| row.id)
            .collect();
        let diff_target_ids = {
            let ids: Vec<&str> = chat_ids.iter().map(String::as_str).collect();
            self.chat_diff_target_row_ids(&ids)
        };
        // Work Outline rows owned by the Space go in the same cascade
        // (contract section 3.5); readers suppress them anyway once the Space
        // row is not live, and `sweep_work_outline_orphans` catches rows
        // created concurrently elsewhere.
        let outline_keys = self.work_outline_rows_of_space(space_id);
        let item_ids: Vec<&str> = outline_keys.iter().filter_map(|(kind, id)| (*kind == work_outline::KIND_WORK_ITEMS).then_some(id.as_str())).collect();
        let inventory_ids = self.project_document_inventory_rows_of_space(space_id, &item_ids);
        let orchestration_ids = self.orchestration_state_rows_of_space(space_id);
        // Its briefing settings and editions (bindings and feeds belong to
        // their execution devices; see `briefing_rows_of_space`).
        let briefing_keys = self.briefing_rows_of_space(space_id);
        let mut keys: Vec<(&str, &str)> = Vec::with_capacity(
            chat_ids.len() * 2 + pr_link_ids.len() + diff_target_ids.len() + outline_keys.len() + 1,
        );
        for chat_id in &chat_ids {
            keys.push((KIND_CHATS, chat_id));
            keys.push((KIND_SESSIONS, chat_id));
        }
        for link_id in &pr_link_ids {
            keys.push((KIND_CHAT_PR_LINKS, link_id));
        }
        for id in &diff_target_ids {
            keys.push((KIND_CHAT_DIFF_TARGETS, id));
        }
        for id in &inventory_ids {
            keys.push((KIND_PROJECT_DOCUMENT_INVENTORY, id));
        }
        for id in &orchestration_ids {
            keys.push((KIND_ORCHESTRATION_STATES, id));
        }
        for (kind, id) in &outline_keys {
            keys.push((kind, id));
        }
        for (kind, id) in &briefing_keys {
            keys.push((kind, id));
        }
        keys.push((KIND_SPACES, space_id));
        self.delete_row_ops(&keys);
        Ok(DeletedSpace { existed, chat_ids })
    }

    /// Whether [`Self::fold_space`] may empty and delete `space_id`: it
    /// exists, every chat in it is hosted here (writer discipline) and idle (a
    /// live run's agent grant is pinned to the Space it started in), and it
    /// owns no Work Outline rows beyond its settings row — deleting it would
    /// cascade those away.
    pub fn space_foldable(&self, space_id: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_SPACES, space_id) {
            return Ok(false);
        }
        let chats: Vec<Chat> = self
            .read_chats()?
            .into_iter()
            .filter(|c| c.space_id.as_deref() == Some(space_id))
            .collect();
        if chats.iter().any(|c| c.device_id != self.device_id()) {
            return Ok(false);
        }
        let live: HashSet<String> = self
            .read_sessions()?
            .into_iter()
            .filter(|s| {
                matches!(
                    s.status,
                    SessionStatus::Working | SessionStatus::AwaitingInput
                )
            })
            .map(|s| s.chat_id)
            .collect();
        if chats.iter().any(|c| live.contains(&c.id)) {
            return Ok(false);
        }
        Ok(self
            .work_outline_rows_of_space(space_id)
            .iter()
            .all(|(kind, _)| *kind == work_outline::KIND_WORK_OUTLINE_SPACE_SETTINGS))
    }

    /// Move every chat of `space_id` into `into`, then delete the emptied
    /// Space. Returns the moved chat ids, or `None` without writing anything
    /// when `into` is missing or `space_id` is not [foldable](Self::space_foldable).
    pub fn fold_space(
        &mut self,
        space_id: &str,
        into: &str,
    ) -> Result<Option<Vec<String>>, DocError> {
        if space_id == into
            || !self.row_exists(KIND_SPACES, into)
            || !self.space_foldable(space_id)?
        {
            return Ok(None);
        }
        let moved: Vec<String> = self
            .read_chats()?
            .into_iter()
            .filter(|c| c.space_id.as_deref() == Some(space_id))
            .map(|c| c.id)
            .collect();
        for chat_id in &moved {
            self.set_chat_space(chat_id, into)?;
        }
        let deleted = self.delete_space(space_id)?;
        debug_assert!(deleted.chat_ids.is_empty());
        Ok(Some(moved))
    }

    // ── chats ───────────────────────────────────────────────────────────────

    pub fn upsert_chat(&mut self, chat: &Chat) -> Result<(), DocError> {
        // A purged chat id is never recreated, by a stale writer or a replay.
        if self.chat_purged(&chat.id) {
            return Ok(());
        }
        let config = match &chat.config {
            Some(config) => serde_json::to_value(config)?,
            None => Value::Null,
        };
        let mut set = fields([
            ("id", json!(chat.id)),
            ("deviceId", json!(chat.device_id)),
            ("title", opt_str(chat.title.as_deref())),
            ("archived", json!(chat.archived)),
            ("cwd", opt_str(chat.cwd.as_deref())),
            ("branch", opt_str(chat.branch.as_deref())),
            ("checkoutId", opt_str(chat.checkout_id.as_deref())),
            (
                "sourceContext",
                chat.source_context
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?
                    .unwrap_or(Value::Null),
            ),
            ("config", config),
            (
                "lastMessagePreview",
                opt_str(chat.last_message_preview.as_deref()),
            ),
            ("lastMessageAt", opt_ms(chat.last_message_at)),
            ("createdAt", json!(chat.created_at.timestamp_millis())),
            (
                "harnessSessionId",
                opt_str(chat.harness_session_id.as_deref()),
            ),
            (
                "harnessSessionCwd",
                opt_str(chat.harness_session_cwd.as_deref()),
            ),
            ("actualModel", opt_str(chat.actual_model.as_deref())),
            ("spaceId", opt_str(chat.space_id.as_deref())),
            ("lastSeenAt", opt_ms(chat.last_seen_at)),
            (
                "roomGen",
                chat.room_gen.map(|g| json!(g)).unwrap_or(Value::Null),
            ),
            ("parentChatId", opt_str(chat.parent_chat_id.as_deref())),
            ("sideOf", opt_str(chat.side_of.as_deref())),
            ("followupOf", opt_str(chat.followup_of.as_deref())),
            (
                "sideAbsorbedThrough",
                opt_str(chat.side_absorbed_through.as_deref()),
            ),
            ("linkedPrUrl", opt_str(chat.linked_pr_url.as_deref())),
            ("linkedPrSource", opt_source(chat.linked_pr_source)),
            ("linkedTicketId", opt_str(chat.linked_ticket_id.as_deref())),
            ("linkedTicketSource", opt_source(chat.linked_ticket_source)),
            ("scheduledTaskInfo", serde_json::to_value(&chat.scheduled_task_info)?),
            ("scheduledTask", opt_str(chat.scheduled_task.as_deref())),
        ]);
        set.extend(self.archive_stamp_fields(&chat.id, chat.archived));
        // Write-once marker: omitted when absent so a stale upsert cannot
        // clear a rotation recorded since the read.
        if let Some(successor) = &chat.standing_role_successor {
            set.insert("standingRoleSuccessor".into(), json!(successor));
        }
        self.write(KIND_CHATS, &chat.id.clone(), OpKind::Upsert, set);
        Ok(())
    }

    /// Claim-on-first-command row: ONLY the fields the claim actually knows
    /// (identity, cwd, space). Absent fields carry no clocked write, so the
    /// real `createChat` upsert — racing behind on the registry channel with
    /// older clocks — still lands its `config`/`title` under per-field LWW
    /// instead of losing them to `Null` deletes.
    pub fn claim_chat(
        &mut self,
        chat_id: &str,
        cwd: Option<&str>,
        space_id: Option<&str>,
        created_at: DateTime<Utc>,
    ) {
        if self.chat_purged(chat_id) {
            return;
        }
        let mut set = fields([
            ("id", json!(chat_id)),
            ("deviceId", json!(self.device_id())),
            ("createdAt", json!(created_at.timestamp_millis())),
        ]);
        if let Some(cwd) = cwd {
            set.insert("cwd".into(), json!(cwd));
        }
        if let Some(space_id) = space_id {
            set.insert("spaceId".into(), json!(space_id));
        }
        self.write(KIND_CHATS, chat_id, OpKind::Upsert, set);
    }

    /// Synced seen marker (LWW) with a monotonic guard: no write when the
    /// stored stamp is already >= `at`.
    pub fn set_chat_seen(&mut self, chat_id: &str, at: DateTime<Utc>) -> Result<bool, DocError> {
        let Some(row) = self.overlay_row(KIND_CHATS, chat_id) else {
            return Ok(false);
        };
        let current = row.fields.get("lastSeenAt").and_then(Value::as_i64);
        if current.is_some_and(|ms| ms >= at.timestamp_millis()) {
            return Ok(true);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("lastSeenAt", json!(at.timestamp_millis()))]),
        );
        Ok(true)
    }

    pub fn chat(&self, chat_id: &str) -> Result<Option<Chat>, DocError> {
        Ok(self
            .overlay_row(KIND_CHATS, chat_id)
            .and_then(|row| row_to::<crate::workspace::RawChat>(&row))
            .map(Chat::from))
    }

    /// Whether any chat of `space_id` names `parent` as its parent, read
    /// from the row fields without decoding a chat.
    pub fn has_child_chat_in_space(&self, parent: &str, space_id: &str) -> bool {
        let mut found = false;
        self.visit_rows(KIND_CHATS, |row| {
            found = found
                || (row.fields.get("parentChatId").and_then(Value::as_str) == Some(parent)
                    && row.fields.get("spaceId").and_then(Value::as_str) == Some(space_id));
        });
        found
    }

    pub fn read_chats(&self) -> Result<Vec<Chat>, DocError> {
        let mut chats: Vec<Chat> = self
            .read_kind::<crate::workspace::RawChat>(KIND_CHATS)
            .into_iter()
            .map(Chat::from)
            .collect();
        chats.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(chats)
    }

    /// The live chat a hand-off chain leaves `chat_id`'s parent at: the
    /// recorded parent when it is live, else the first live successor reached
    /// by following recorded hand-offs through archived chats. A parent that is
    /// archived without a recorded hand-off stays as it is. `None` when the
    /// chat has no parent or the chain loops.
    pub fn live_parent(&self, chat_id: &str) -> Option<String> {
        let mut parent = self.chat(chat_id).ok().flatten()?.parent_chat_id?;
        let mut seen = std::collections::HashSet::new();
        loop {
            if !seen.insert(parent.clone()) {
                return None;
            }
            let archived = match self.chat(&parent).ok().flatten() {
                Some(row) => row.archived,
                None => return Some(parent),
            };
            if !archived {
                return Some(parent);
            }
            match self.hand_off_successor(&parent) {
                Some(next) => parent = next,
                None => return Some(parent),
            }
        }
    }

    /// Record the directive set revision a hand-off's successor was given
    /// (IS-T2). A separate field on the successor's row, so the hand-off
    /// provenance register is not rewritten; absent when the set was over the
    /// revision limit or nothing was recorded.
    pub fn record_hand_off_directive_revision(
        &mut self,
        chat_id: &str,
        revision_id: &str,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("directiveRevisionId", json!(revision_id))]),
        );
        Ok(true)
    }

    /// The directive set revision recorded for `chat_id`'s hand-off, if any.
    pub fn hand_off_directive_revision(&self, chat_id: &str) -> Option<String> {
        self.overlay_row(KIND_CHATS, chat_id)?
            .fields
            .get("directiveRevisionId")?
            .as_str()
            .map(str::to_owned)
    }

    /// The chat a recorded hand-off made out of `from` (the latest, when a
    /// retry recorded more than one).
    pub fn hand_off_successor(&self, from: &str) -> Option<String> {
        self.read_chats().ok()?.into_iter()
            .filter_map(|chat| {
                let provenance = self.overlay_row(KIND_CHATS, &chat.id)?
                    .fields.get("orchestratorHandOff")?.clone();
                (provenance.get("fromChatId").and_then(Value::as_str) == Some(from))
                    .then(|| (provenance.get("at").and_then(Value::as_i64).unwrap_or_default(), chat.id))
            })
            .max()
            .map(|(_, id)| id)
    }

    /// Chats a hand-off from `from` owns: those recorded under `from`
    /// directly, and those whose recorded parent chain reaches `from` through
    /// archived hand-off predecessors. Never `except`.
    fn hand_off_children(&self, from: &str, except: &str) -> Vec<String> {
        let chats = self.read_chats().unwrap_or_default();
        let mut parents = HashSet::from([from]);
        if chats.iter().any(|chat| chat.id == from && !chat.archived) {
            let chat_ids: HashSet<&str> = chats.iter().map(|chat| chat.id.as_str()).collect();
            let mut successors = HashMap::new();
            self.visit_rows(KIND_CHATS, |row| {
                if let Some(&id) = chat_ids.get(row.id.as_str())
                    && let Some(provenance) = row.fields.get("orchestratorHandOff")
                    && let Some(predecessor) = provenance.get("fromChatId").and_then(Value::as_str)
                {
                    let at = provenance.get("at").and_then(Value::as_i64).unwrap_or_default();
                    let candidate = (at, id);
                    let latest = successors.entry(predecessor.to_owned()).or_insert(candidate);
                    *latest = (*latest).max(candidate);
                }
            });
            // Work backward from the live source. A live predecessor stops
            // the chain, even if it has recorded a hand-off of its own.
            let mut predecessors: HashMap<&str, Vec<&str>> = HashMap::new();
            for chat in chats.iter().filter(|chat| chat.archived) {
                if let Some(&(_, successor)) = successors.get(&chat.id) {
                    predecessors.entry(successor).or_default().push(&chat.id);
                }
            }
            let mut pending = vec![from];
            while let Some(parent) = pending.pop() {
                for &predecessor in predecessors.get(parent).into_iter().flatten() {
                    if parents.insert(predecessor) {
                        pending.push(predecessor);
                    }
                }
            }
        }
        chats.iter()
            .filter(|chat| chat.id != except
                && chat.parent_chat_id.as_deref().is_some_and(|parent| parents.contains(parent)))
            .map(|chat| chat.id.clone())
            .collect()
    }

    /// Point every live chat whose parent is an archived hand-off predecessor
    /// at the chain's live successor. Idempotent; chats whose parent was
    /// archived without a hand-off are left alone. Returns the chats moved.
    pub fn repair_stale_parents(&mut self) -> Vec<String> {
        let stale: Vec<(String, String)> = self.read_chats().unwrap_or_default().into_iter()
            .filter(|chat| !chat.archived)
            .filter_map(|chat| {
                let live = self.live_parent(&chat.id)?;
                (chat.parent_chat_id.as_deref() != Some(live.as_str())).then_some((chat.id, live))
            })
            .collect();
        for (chat, live) in &stale {
            self.write(KIND_CHATS, chat, OpKind::Update, fields([("parentChatId", json!(live))]));
        }
        stale.into_iter().map(|(chat, _)| chat).collect()
    }

    /// Move every chat whose parent is `from` under `to`, leaving no hand-off
    /// provenance (a role holder's item completed: its children go up one
    /// level). Idempotent: a second call finds nothing under `from`.
    pub fn reparent_chat_children(&mut self, from: &str, to: &str) -> Vec<String> {
        if from == to || !matches!(self.chat(to), Ok(Some(_))) {
            return Vec::new();
        }
        let moved: Vec<String> = self.read_chats().unwrap_or_default().into_iter()
            .filter(|chat| chat.parent_chat_id.as_deref() == Some(from))
            .map(|chat| chat.id)
            .collect();
        for chat in &moved {
            self.write(KIND_CHATS, chat, OpKind::Update, fields([("parentChatId", json!(to))]));
        }
        moved
    }

    /// Undo `hand_off_chat_children(from, to)` before anything else used it:
    /// only `workers` (the chats that call moved) that are still under `to`
    /// go back under `from`, and the hand-off recorded on `to` is cleared
    /// when it names `from`. Chats `to` held before keep their parent.
    /// Returns the chats moved back.
    pub fn undo_chat_hand_off(&mut self, from: &str, to: &str, workers: &[String]) -> Result<Vec<String>, String> {
        let mut moved = Vec::new();
        for worker in workers {
            if matches!(self.chat(worker), Ok(Some(chat)) if chat.parent_chat_id.as_deref() == Some(to)) {
                self.write(KIND_CHATS, worker, OpKind::Update, fields([("parentChatId", json!(from))]));
                moved.push(worker.clone());
            }
        }
        if self.overlay_row(KIND_CHATS, to)
            .and_then(|row| row.fields.get("orchestratorHandOff").cloned())
            .is_some_and(|provenance| provenance.get("fromChatId").and_then(Value::as_str) == Some(from))
        {
            self.write(KIND_CHATS, to, OpKind::Update, fields([("orchestratorHandOff", Value::Null)]));
        }
        Ok(moved)
    }

    /// Reparent worker chats (including archived ones) and record the hand-off on the destination.
    pub fn hand_off_chat_children(
        &mut self,
        from: &str,
        to: &str,
        actor: &str,
        at_ms: i64,
    ) -> Result<(Vec<String>, bool), String> {
        let source = self.chat(from).map_err(|e| e.to_string())?
            .ok_or("source chat does not exist")?;
        let destination = self.chat(to).map_err(|e| e.to_string())?
            .ok_or("destination chat does not exist")?;
        // A recorded hand-off replays before any live check: the source may
        // since have been archived by a standing role rotation, and the
        // destination may itself have handed off again (A to B, then B to C).
        // The saved workers come back and nothing is redone, except that a
        // chat made or restored under the source since is moved too.
        // A cleared record (an undone or abandoned hand-off) is null.
        if let Some(provenance) = self.overlay_row(KIND_CHATS, to)
            .and_then(|row| row.fields.get("orchestratorHandOff").cloned())
            .filter(|provenance| !provenance.is_null())
        {
            if provenance.get("fromChatId").and_then(Value::as_str) != Some(from)
                || provenance.get("actorChatId").and_then(Value::as_str) != Some(actor)
            {
                return Err("destination already has a different hand-off".into());
            }
            let saved = serde_json::from_value(provenance["workerChatIds"].clone())
                .map(|workers| (workers, true))
                .map_err(|e| format!("invalid hand-off provenance: {e}"))?;
            if !destination.archived {
                for late in self.hand_off_children(from, to) {
                    self.write(KIND_CHATS, &late, OpKind::Update, fields([("parentChatId", json!(to))]));
                }
            }
            return Ok(saved);
        }
        if from == to || source.archived || destination.archived {
            return Err("hand-off requires two distinct, active chats".into());
        }
        // Two chats with no Space on one device: the engine hands off only
        // the Mast Manager this way.
        let spaceless = has_no_space(&source) && has_no_space(&destination)
            && source.device_id == destination.device_id;
        if !spaceless {
            if source.space_id.is_none() || source.space_id != destination.space_id {
                return Err("chats must belong to the same Space".into());
            }
            if !self.chats_share_project(source.space_id.as_deref().unwrap(), from, to) {
                return Err("chats must belong to the same project".into());
            }
        }
        let mut ancestor = destination.parent_chat_id.as_deref();
        let chats = self.read_chats().map_err(|e| e.to_string())?;
        let mut remaining = chats.len();
        while let Some(id) = ancestor {
            if id == from {
                return Err("destination cannot be a descendant of the source".into());
            }
            if remaining == 0 {
                return Err("destination has a cyclic parent chain".into());
            }
            remaining -= 1;
            ancestor = chats.iter().find(|chat| chat.id == id)
                .and_then(|chat| chat.parent_chat_id.as_deref());
        }
        let workers = self.hand_off_children(from, to);
        for worker in &workers {
            self.write(KIND_CHATS, worker, OpKind::Update,
                fields([("parentChatId", json!(to))]));
        }
        self.write(KIND_CHATS, to, OpKind::Update, fields([("orchestratorHandOff", json!({
            "fromChatId": from, "actorChatId": actor, "at": at_ms, "workerChatIds": workers,
        }))]));
        Ok((workers, false))
    }

    /// Point `chat_id` at a new parent chat (`None` detaches it). Policy
    /// (who may ask, scope) lives in the engine; this refuses what would
    /// corrupt the tree: a missing or archived chat, another Space, and a
    /// cycle. Returns `Ok(false)` when the parent is already `new_parent`.
    pub fn set_chat_parent(&mut self, chat_id: &str, new_parent: Option<&str>, actor: &str, at_ms: i64) -> Result<bool, String> {
        let chat = self.chat(chat_id).map_err(|e| e.to_string())?.ok_or("chat does not exist")?;
        if chat.parent_chat_id.as_deref() == new_parent {
            return Ok(false);
        }
        if chat.archived {
            return Err("an archived chat cannot be reparented".into());
        }
        if let Some(parent_id) = new_parent {
            let parent = self.chat(parent_id).map_err(|e| e.to_string())?.ok_or("the new parent chat does not exist")?;
            if parent.archived {
                return Err("the new parent chat is archived".into());
            }
            if parent.space_id != chat.space_id {
                return Err("the chats belong to different Spaces".into());
            }
            if self.chat_parent_would_cycle(chat_id, parent_id) {
                return Err("reparenting would create a cycle".into());
            }
        }
        self.write(KIND_CHATS, chat_id, OpKind::Update, fields([
            ("parentChatId", new_parent.map_or(Value::Null, |p| json!(p))),
            ("reparentedBy", json!({"actor": actor, "fromParentChatId": chat.parent_chat_id, "at": at_ms})),
        ]));
        Ok(true)
    }

    /// True when making `new_parent` the parent of `chat_id` closes a loop:
    /// `new_parent` is `chat_id` or one of its descendants, or the existing
    /// chain above `new_parent` is already cyclic.
    pub fn chat_parent_would_cycle(&self, chat_id: &str, new_parent: &str) -> bool {
        let chats = self.read_chats().unwrap_or_default();
        let mut remaining = chats.len() + 1;
        let mut cursor = Some(new_parent);
        while let Some(id) = cursor {
            if id == chat_id || remaining == 0 {
                return true;
            }
            remaining -= 1;
            cursor = chats.iter().find(|chat| chat.id == id).and_then(|chat| chat.parent_chat_id.as_deref());
        }
        false
    }

    pub fn rename_chat(&mut self, chat_id: &str, title: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("title", json!(title))]),
        );
        Ok(true)
    }

    pub fn set_chat_archived(&mut self, chat_id: &str, archived: bool) -> Result<bool, DocError> {
        self.write_chat_archive(chat_id, archived, false)
    }

    pub fn scheduled_success_archived(&self, chat_id: &str) -> bool {
        self.overlay_row(KIND_CHATS, chat_id)
            .and_then(|row| row.fields.get("scheduledSuccessArchived").and_then(Value::as_bool))
            .unwrap_or_default()
    }

    /// The success marker survives a restore and prevents a replay from
    /// archiving a chat the user has since restored.
    pub fn archive_scheduled_success(&mut self, chat_id: &str) -> Result<bool, DocError> {
        self.write_chat_archive(chat_id, true, true)
    }

    fn write_chat_archive(&mut self, chat_id: &str, archived: bool, success: bool) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        let mut archived_fields = fields([("archived", json!(archived))]);
        archived_fields.extend(self.archive_stamp_fields(chat_id, archived));
        if success {
            archived_fields.insert("scheduledSuccessArchived".into(), json!(true));
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            archived_fields,
        );
        Ok(true)
    }

    /// Flip the chat's sync room generation (docs/chat2-sync.md M2). The
    /// host calls this in the same breath as seeding the chat2 checkpoint;
    /// LWW per-field like every registry write, so the flip is per-chat and
    /// instantly revertible by writing 1 back.
    pub fn set_chat_room_gen(&mut self, chat_id: &str, room_gen: u32) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("roomGen", json!(room_gen))]),
        );
        Ok(true)
    }

    pub fn set_chat_branch(&mut self, chat_id: &str, branch: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("branch", json!(branch))]),
        );
        Ok(true)
    }

    pub fn set_chat_source_context(
        &mut self,
        chat_id: &str,
        context: &mast_proto::ConversationSourceContext,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([
                ("sourceContext", serde_json::to_value(context)?),
                ("cwd", json!(context.cwd)),
                ("branch", json!(context.branch)),
                ("checkoutId", json!(context.checkout_id)),
            ]),
        );
        Ok(true)
    }

    /// Re-home the chat into another Space. Only the Space-repair paths use
    /// this: a run's agent grant is pinned to the Space it started in.
    pub fn set_chat_space(&mut self, chat_id: &str, space_id: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("spaceId", json!(space_id))]),
        );
        Ok(true)
    }

    /// Retarget the chat onto another folder — the mid-session "switch to an
    /// existing worktree" move. Harness resume is cwd-scoped, so the next run
    /// in the new folder starts a fresh harness conversation by design.
    pub fn set_chat_cwd(&mut self, chat_id: &str, cwd: &str) -> Result<bool, DocError> {
        self.set_chat_target(chat_id, cwd, None)
    }

    /// Atomically replace cwd and checkout identity. A missing identity is an
    /// explicit invalidation, not permission to retain a stale checkout id.
    pub fn set_chat_target(
        &mut self,
        chat_id: &str,
        cwd: &str,
        checkout_id: Option<&str>,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("cwd", json!(cwd)), ("checkoutId", opt_str(checkout_id))]),
        );
        Ok(true)
    }

    pub fn set_chat_checkout(
        &mut self,
        chat_id: &str,
        checkout_id: &str,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("checkoutId", json!(checkout_id))]),
        );
        Ok(true)
    }

    pub fn set_chat_checkout_for_cwd(
        &mut self,
        chat_id: &str,
        expected_cwd: &str,
        checkout_id: &str,
    ) -> Result<bool, DocError> {
        let Some(row) = self.overlay_row(KIND_CHATS, chat_id) else {
            return Ok(false);
        };
        if row.fields.get("cwd").and_then(Value::as_str) != Some(expected_cwd) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("checkoutId", json!(checkout_id))]),
        );
        Ok(true)
    }

    pub fn set_chat_config(
        &mut self,
        chat_id: &str,
        config: &ChatConfig,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        let value = serde_json::to_value(config)?;
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("config", value)]),
        );
        Ok(true)
    }

    /// Host-side resume continuity. An empty `session_id` is the explicit
    /// "do not resume" tombstone written after a harness rejects a resume.
    pub fn set_chat_harness_session(
        &mut self,
        chat_id: &str,
        session_id: &str,
        cwd: &str,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([
                ("harnessSessionId", json!(session_id)),
                ("harnessSessionCwd", json!(cwd)),
            ]),
        );
        Ok(true)
    }

    pub fn set_chat_scheduled_task_info(
        &mut self,
        chat_id: &str,
        task: &mast_proto::ScheduledChat,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([
                ("scheduledTaskInfo", serde_json::to_value(task)?),
                ("scheduledTask", json!(task.task_name)),
            ]),
        );
        Ok(true)
    }

    /// Engine-owned: the model the harness reported for the latest run.
    pub fn set_chat_actual_model(&mut self, chat_id: &str, model: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("actualModel", json!(model))]),
        );
        Ok(true)
    }

    /// Engine-owned: record how the chat was launched. The first value wins, so
    /// a retry or a later role change never rewrites it.
    pub fn set_chat_launch_role_if_absent(&mut self, chat_id: &str, role: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        if self.row(KIND_CHATS, chat_id).is_some_and(|row| row.fields.contains_key("launchRole")) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("launchRole", json!(role))]),
        );
        Ok(true)
    }

    /// Engine-owned: record that quota failover moved this chat's launch off
    /// the requested harness (a JSON object: requested and actual harness and
    /// model, and the reason). The first value wins, so a replay keeps it.
    pub fn set_chat_launch_failover_if_absent(&mut self, chat_id: &str, failover: Value) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        if self.row(KIND_CHATS, chat_id).is_some_and(|row| row.fields.contains_key("launchFailover")) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("launchFailover", failover)]),
        );
        Ok(true)
    }

    /// Engine-owned: the scheduled task an imported chat is a run of.
    pub fn set_chat_scheduled_task(&mut self, chat_id: &str, task: &str) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("scheduledTask", json!(task))]),
        );
        Ok(true)
    }

    /// LWW write of a side chat's absorbed-through marker (`None` clears it).
    pub fn set_chat_side_absorbed_through(
        &mut self,
        chat_id: &str,
        message_id: Option<&str>,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([("sideAbsorbedThrough", opt_str(message_id))]),
        );
        Ok(true)
    }

    /// LWW write of the durable PR link slot (`linkedPrUrl`/`linkedPrSource`)
    /// — mechanism only, no precedence logic. The caller
    /// (`WorkspaceHost::set_chat_link`, `crates/engine/src/workspace_host.rs`)
    /// enforces the manual > created_in_chat > mentioned write-time gate
    /// BEFORE calling this — by the time a write lands here it's already
    /// cleared to go. `value: None` clears both fields together: a cleared
    /// slot carries no source, matching "absent = fall back to inference".
    pub fn set_chat_pr_link(
        &mut self,
        chat_id: &str,
        value: Option<&str>,
        source: Option<mast_proto::ChatLinkSource>,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([
                ("linkedPrUrl", opt_str(value)),
                ("linkedPrSource", opt_source(source)),
            ]),
        );
        Ok(true)
    }

    /// All independently stored PR links for one chat. The legacy
    /// `chats.linkedPrUrl` slot is intentionally not folded in here; the
    /// engine owns that fallback and the deterministic legacy-primary mirror.
    pub fn chat_pr_links(&self, chat_id: &str) -> Vec<ChatPrLink> {
        let mut links: Vec<ChatPrLink> = self
            .overlay_rows(KIND_CHAT_PR_LINKS)
            .into_iter()
            .filter_map(|row| {
                (row.fields.get("chatId").and_then(Value::as_str) == Some(chat_id))
                    .then(|| row_to::<RawChatPrLink>(&row))
                    .flatten()
                    .map(ChatPrLink::from)
            })
            .collect();
        links.sort_by(|a, b| a.url.cmp(&b.url));
        links
    }

    /// Add or update one independently mergeable PR link row.
    pub fn upsert_chat_pr_link(
        &mut self,
        chat_id: &str,
        link: &ChatPrLink,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        let id = chat_pr_link_row_id(chat_id, &link.url);
        self.write(
            KIND_CHAT_PR_LINKS,
            &id,
            OpKind::Upsert,
            fields([
                ("chatId", json!(chat_id)),
                ("url", json!(link.url)),
                ("source", serde_json::to_value(link.source)?),
            ]),
        );
        Ok(true)
    }

    /// Remove exactly one PR link, leaving every other link untouched.
    pub fn remove_chat_pr_link(&mut self, chat_id: &str, url: &str) -> bool {
        let id = chat_pr_link_row_id(chat_id, url);
        let existed = self.row_exists(KIND_CHAT_PR_LINKS, &id);
        if existed {
            self.delete_row_ops(&[(KIND_CHAT_PR_LINKS, &id)]);
        }
        existed
    }

    /// Remove every independently stored PR link for one chat.
    pub fn clear_chat_pr_links(&mut self, chat_id: &str) -> usize {
        let ids: Vec<String> = self
            .overlay_rows(KIND_CHAT_PR_LINKS)
            .into_iter()
            .filter(|row| row.fields.get("chatId").and_then(Value::as_str) == Some(chat_id))
            .map(|row| row.id)
            .collect();
        let keys: Vec<(&str, &str)> = ids
            .iter()
            .map(|id| (KIND_CHAT_PR_LINKS, id.as_str()))
            .collect();
        self.delete_row_ops(&keys);
        ids.len()
    }

    /// Sibling to [`Self::set_chat_pr_link`] for the ticket-id slot
    /// (`linkedTicketId`/`linkedTicketSource`).
    pub fn set_chat_ticket_link(
        &mut self,
        chat_id: &str,
        value: Option<&str>,
        source: Option<mast_proto::ChatLinkSource>,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([
                ("linkedTicketId", opt_str(value)),
                ("linkedTicketSource", opt_source(source)),
            ]),
        );
        Ok(true)
    }

    /// Host-side sidebar freshness: preview + timestamp of the latest message.
    pub fn set_chat_last_message(
        &mut self,
        chat_id: &str,
        preview: &str,
        at: DateTime<Utc>,
    ) -> Result<bool, DocError> {
        if !self.row_exists(KIND_CHATS, chat_id) {
            return Ok(false);
        }
        self.write(
            KIND_CHATS,
            chat_id,
            OpKind::Update,
            fields([
                ("lastMessagePreview", json!(preview)),
                ("lastMessageAt", json!(at.timestamp_millis())),
            ]),
        );
        Ok(true)
    }

    /// Tombstone: delete the chat row (and its session-status row). The
    /// per-chat session doc remains — this removes the index entry only.
    pub fn delete_chat(&mut self, chat_id: &str) -> Result<bool, DocError> {
        // A role's chat is the one place the role points; deleting it would
        // leave the role naming a chat that no longer exists. Rotate it away
        // (the hand-off archives it) first.
        if self.standing_role_of_chat(chat_id).is_some() {
            return Err(DocError::Schema(
                "this chat holds a standing role (a project's Manager) and cannot be deleted"
                    .into(),
            ));
        }
        let existed = self.row_exists(KIND_CHATS, chat_id);
        let link_ids: Vec<String> = self
            .overlay_rows(KIND_CHAT_PR_LINKS)
            .into_iter()
            .filter(|row| row.fields.get("chatId").and_then(Value::as_str) == Some(chat_id))
            .map(|row| row.id)
            .collect();
        let diff_target_ids = self.chat_diff_target_row_ids(&[chat_id]);
        let mut keys = vec![(KIND_CHATS, chat_id), (KIND_SESSIONS, chat_id)];
        keys.extend(link_ids.iter().map(|id| (KIND_CHAT_PR_LINKS, id.as_str())));
        keys.extend(
            diff_target_ids
                .iter()
                .map(|id| (KIND_CHAT_DIFF_TARGETS, id.as_str())),
        );
        self.delete_row_ops(&keys);
        Ok(existed)
    }

    // ── sessions ────────────────────────────────────────────────────────────

    /// Upsert a session-status row (writer discipline: each device writes only
    /// its own runs' rows). Staleness is checked client-side via `updatedAt`.
    pub fn upsert_session(&mut self, session: &Session) -> Result<(), DocError> {
        let set = fields([
            ("chatId", json!(session.chat_id)),
            ("deviceId", json!(session.device_id)),
            ("status", serde_json::to_value(session.status)?),
            ("lastCompletedTurn", json!(session.last_completed_turn)),
            ("awaitingInput", json!(session.awaiting_input)),
            ("lastTurnToolFailures", json!(session.last_turn_tool_failures)),
            ("todoProgress", json!(session.todo_progress)),
            ("jobWait", json!(session.job_wait)),
            ("startedAt", opt_ms(session.started_at)),
            ("updatedAt", json!(session.updated_at.timestamp_millis())),
        ]);
        self.write(KIND_SESSIONS, &session.chat_id.clone(), OpKind::Upsert, set);
        Ok(())
    }

    pub fn read_sessions(&self) -> Result<Vec<Session>, DocError> {
        let mut sessions: Vec<Session> = self
            .read_kind::<crate::workspace::RawSession>(KIND_SESSIONS)
            .into_iter()
            .map(Session::from)
            .collect();
        sessions.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
        Ok(sessions)
    }

    pub fn session(&self, chat_id: &str) -> Option<Session> {
        self.overlay_row(KIND_SESSIONS, chat_id)
            .and_then(|row| row_to::<crate::workspace::RawSession>(&row))
            .map(Session::from)
    }

    // ── whole-doc read ──────────────────────────────────────────────────────

    pub fn sidebar_preferences(&self) -> Option<SidebarPreferences> {
        self.sidebar_pins_initialized().then(|| SidebarPreferences {
            sections: self.sidebar_sections(),
            pinned_session_ids: self
                .ordered_sidebar_pins()
                .into_iter()
                .map(|(id, _)| id)
                .collect(),
            scheduled_task_order: self.scheduled_task_order(),
            scheduled_pinned_task_ids: self.pinned_scheduled_tasks(),
        })
    }

    /// Initialize readiness and clean deleted pins from one authoritative snapshot.
    pub fn reconcile_sidebar_pins(&mut self, authoritative: bool) -> Result<bool, DocError> {
        if !authoritative {
            return Ok(false);
        }
        let initialized = self.sidebar_pins_initialized();
        self.initialize_sidebar_pins();
        let known: std::collections::HashSet<_> =
            self.read_chats()?.into_iter().map(|c| c.id).collect();
        let removed: Vec<_> = self
            .ordered_sidebar_pins()
            .into_iter()
            .filter(|(id, _)| !known.contains(id))
            .collect();
        for (id, _) in &removed {
            self.change_sidebar_pin(&mast_proto::SidebarPinChange::Unpin {
                session_id: id.clone(),
            })?;
        }
        Ok(!initialized || !removed.is_empty())
    }

    pub fn read_all(&self) -> Result<WorkspaceState, DocError> {
        Ok(WorkspaceState {
            devices: self.read_devices()?,
            spaces: self.read_spaces()?,
            chats: self.read_chats()?,
            sessions: self.read_sessions()?,
        })
    }

    // ── migration ───────────────────────────────────────────────────────────

    /// Seed from the legacy Loro workspace doc's materialized state (first
    /// boot after the update). Every row becomes a pending upsert whose HLC
    /// derives from the row's own newest timestamp — historical, so any
    /// genuinely newer live write beats the migrated value; identical across
    /// devices, so N devices seeding the same converged doc is idempotent
    /// (equal values, deterministic device tie-break).
    pub fn seed_from_workspace(&mut self, state: &WorkspaceState) -> Result<usize, DocError> {
        let mut ops: Vec<RowOp> = Vec::new();
        let mut seed = |kind: &str, id: &str, ms: i64, set: BTreeMap<String, Value>| {
            ops.push(RowOp {
                kind: kind.to_string(),
                id: id.to_string(),
                op: OpKind::Upsert,
                set: Some(set),
                hlc: encode_hlc(ms.max(1), 0, "migration"),
                clocks: None,
            });
        };
        for device in &state.devices {
            let ms = newest(&[device.last_seen_at, device.created_at]);
            seed(
                KIND_DEVICES,
                &device.id,
                ms,
                fields([
                    ("id", json!(device.id)),
                    ("name", json!(device.name)),
                    ("platform", json!(device.platform)),
                    ("lastSeenAt", opt_ms(device.last_seen_at)),
                    ("createdAt", opt_ms(device.created_at)),
                    ("version", opt_str(device.version.as_deref())),
                    (
                        "cursorSdkVersion",
                        opt_str(device.cursor_sdk_version.as_deref()),
                    ),
                    ("cursorSdkEngineVersion", opt_str(device.version.as_deref())),
                    ("capabilities", json!(device.capabilities)),
                ]),
            );
        }
        for space in &state.spaces {
            let ms = newest(&[space.git_checked_at, Some(space.created_at)]);
            seed(
                KIND_SPACES,
                &space.id,
                ms,
                fields([
                    ("id", json!(space.id)),
                    ("deviceId", json!(space.device_id)),
                    ("path", json!(space.path)),
                    ("name", opt_str(space.name.as_deref())),
                    ("gitDetected", json!(space.git_detected)),
                    ("gitCheckedAt", opt_ms(space.git_checked_at)),
                    ("checkoutId", opt_str(space.checkout_id.as_deref())),
                    ("createdAt", json!(space.created_at.timestamp_millis())),
                ]),
            );
        }
        for chat in &state.chats {
            let ms = newest(&[
                chat.last_message_at,
                chat.last_seen_at,
                Some(chat.created_at),
            ]);
            let config = match &chat.config {
                Some(config) => serde_json::to_value(config)?,
                None => Value::Null,
            };
            seed(
                KIND_CHATS,
                &chat.id,
                ms,
                fields([
                    ("id", json!(chat.id)),
                    ("deviceId", json!(chat.device_id)),
                    ("title", opt_str(chat.title.as_deref())),
                    ("archived", json!(chat.archived)),
                    ("cwd", opt_str(chat.cwd.as_deref())),
                    ("branch", opt_str(chat.branch.as_deref())),
                    ("checkoutId", opt_str(chat.checkout_id.as_deref())),
                    ("config", config),
                    (
                        "lastMessagePreview",
                        opt_str(chat.last_message_preview.as_deref()),
                    ),
                    ("lastMessageAt", opt_ms(chat.last_message_at)),
                    ("createdAt", json!(chat.created_at.timestamp_millis())),
                    (
                        "harnessSessionId",
                        opt_str(chat.harness_session_id.as_deref()),
                    ),
                    (
                        "harnessSessionCwd",
                        opt_str(chat.harness_session_cwd.as_deref()),
                    ),
                    ("actualModel", opt_str(chat.actual_model.as_deref())),
                    ("spaceId", opt_str(chat.space_id.as_deref())),
                    ("lastSeenAt", opt_ms(chat.last_seen_at)),
                    ("parentChatId", opt_str(chat.parent_chat_id.as_deref())),
                    ("scheduledTaskInfo", serde_json::to_value(&chat.scheduled_task_info)?),
                    ("scheduledTask", opt_str(chat.scheduled_task.as_deref())),
                    ("sideOf", opt_str(chat.side_of.as_deref())),
                    ("followupOf", opt_str(chat.followup_of.as_deref())),
                ]),
            );
        }
        for session in &state.sessions {
            let ms = newest(&[Some(session.updated_at), session.started_at]);
            seed(
                KIND_SESSIONS,
                &session.chat_id,
                ms,
                fields([
                    ("chatId", json!(session.chat_id)),
                    ("deviceId", json!(session.device_id)),
                    ("status", serde_json::to_value(session.status)?),
                    ("lastCompletedTurn", json!(session.last_completed_turn)),
            ("awaitingInput", json!(session.awaiting_input)),
            ("lastTurnToolFailures", json!(session.last_turn_tool_failures)),
            ("todoProgress", json!(session.todo_progress)),
            ("jobWait", json!(session.job_wait)),
                    ("startedAt", opt_ms(session.started_at)),
                    ("updatedAt", json!(session.updated_at.timestamp_millis())),
                ]),
            );
        }
        let count = ops.len();
        // Chunk so a huge legacy workspace never exceeds the server's batch cap.
        for chunk in ops.chunks(400) {
            self.enqueue_ops(chunk.to_vec());
        }
        Ok(count)
    }
}

// ── field helpers ───────────────────────────────────────────────────────────

fn fields<const N: usize>(entries: [(&str, Value); N]) -> BTreeMap<String, Value> {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChatPrLink {
    url: String,
    source: mast_proto::ChatLinkSource,
}

impl From<RawChatPrLink> for ChatPrLink {
    fn from(raw: RawChatPrLink) -> Self {
        Self {
            url: raw.url,
            source: raw.source,
        }
    }
}

fn chat_pr_link_row_id(chat_id: &str, url: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(chat_id.as_bytes());
    digest.update([0]);
    digest.update(url.as_bytes());
    format!("{:x}", digest.finalize())
}

fn opt_str(value: Option<&str>) -> Value {
    match value {
        Some(v) => json!(v),
        None => Value::Null,
    }
}

fn opt_ms(value: Option<DateTime<Utc>>) -> Value {
    match value {
        Some(at) => json!(at.timestamp_millis()),
        None => Value::Null,
    }
}

fn opt_source(value: Option<mast_proto::ChatLinkSource>) -> Value {
    match value {
        Some(source) => json!(source),
        None => Value::Null,
    }
}

fn newest(candidates: &[Option<DateTime<Utc>>]) -> i64 {
    candidates
        .iter()
        .flatten()
        .map(|at| at.timestamp_millis())
        .max()
        .unwrap_or(1)
}

fn row_to<T: serde::de::DeserializeOwned>(row: &RegistryRow) -> Option<T> {
    let value = Value::Object(row.fields.clone().into_iter().collect());
    match serde_json::from_value::<T>(value) {
        Ok(parsed) => Some(parsed),
        Err(err) => {
            tracing::warn!(kind = %row.kind, row = %row.id, error = %err, "skipping malformed registry row");
            None
        }
    }
}

// SessionStatus needs to serialize to the same strings the loro doc used
// ("idle"/"working"/…) — mast_proto's serde derives already use camelCase;
// the compile-time check lives in the tests below.

/// A chat with no Space: none, or an empty id, as the engine reads it.
fn has_no_space(chat: &Chat) -> bool {
    chat.space_id.as_deref().is_none_or(str::is_empty)
}

#[cfg(test)]
mod tests;
