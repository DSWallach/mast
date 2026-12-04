//! The per-scope directives store: one Entity per (Space, project) that every
//! directive surface shares (the item-page section, the Needs You card, the
//! diff view and the hand-off dialog). The ledger is the truth; the store
//! only reads it, sends the user's review actions, and reloads.
//!
//! Using it:
//!
//! - [`store_for`] returns the shared store of a scope (`project: None` is the
//!   Space-level set). A surface calls [`DirectivesStore::open_surface`] once
//!   and keeps the returned [`SurfaceLease`] while it is on screen: opening
//!   reloads, and the deadline timer runs only while a lease is held. The
//!   lease's [`SurfaceId`] is the "generation" of the surface: a reply that
//!   arrives after its lease was dropped still updates the store's data, but
//!   its notice, error and event effects for that surface are dropped.
//! - Read plain data: [`DirectivesStore::views`], [`DirectivesStore::load`],
//!   [`DirectivesStore::approved_base`], [`DirectivesStore::latest_revision`],
//!   [`DirectivesStore::diff`], [`DirectivesStore::conflicts`], and per action
//!   key [`DirectivesStore::is_busy`], [`DirectivesStore::error`] and
//!   [`DirectivesStore::note`]. Observe the entity to repaint; subscribe for
//!   [`DirectivesEvent::Finished`] (an edit field closes on the reply).
//! - Act: [`DirectivesStore::review_row`] (one row's decisions),
//!   [`DirectivesStore::accept_ids`] (Accept all, Accept David's only: the
//!   surface passes the ids it showed), [`DirectivesStore::set_auto_accept`],
//!   [`DirectivesStore::import`], [`DirectivesStore::dismiss_copies`],
//!   [`DirectivesStore::dismiss_owed_update`], [`DirectivesStore::choose_conflict`].
//! - Reload triggers: open, [`DirectivesStore::on_window_focus`], after every
//!   action reply, [`DirectivesStore::note_card`] when the card request
//!   changes, and the deadline timer.
//!
//! The review follow-on belongs to the store, not to a surface: after a review
//! leaves no pending row in the set, the store records the set as approved
//! (`RecordDirectiveSetRevision { approved: true }`), whether or not any
//! surface is still open.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use gpui::{App, AppContext, Context, Entity, EventEmitter, Global, Subscription, Task, Window, WindowId};
use mast_proto::directives::{
    ApprovedBase, CompareDirectiveSetsParams, ConflictPair, DirectiveDecision, DirectiveDiff,
    DirectiveSetReply, DirectiveSetRevision, DirectiveView, DismissDirectiveCopyParams,
    DismissOwedUpdateParams, GetDirectiveSetParams, ImportDirectivesParams, ImportDirectivesReply,
    ListDirectivesParams, ListDirectivesReply, RecordDirectiveSetRevisionParams,
    ReviewDirectivesParams, ReviewDirectivesReply, ReviewedDirectiveState, in_project_set,
};
use mast_proto::work_outline::SetDirectiveAutoAcceptParams;
use mast_proto::{
    WorkOutlineError, WorkOutlineErrorCode, WorkOutlineMutateReply, WorkOutlineMutation,
};
use mast_rpc::methods;

use super::actions::{OperationSlot, WorkOutlineActions, is_transport_failure, is_unsupported, new_operation_id};
use super::directives_model::{self as model, ConflictChoice, ReviewChunk, Side};
use crate::state::AppState;

/// One open surface (the section, the card, the diff view, the dialog).
pub(crate) type SurfaceId = u64;

/// Action keys that are not a row id.
pub(crate) const BATCH_KEY: &str = "batch";
pub(crate) const IMPORT_KEY: &str = "import";
pub(crate) const AUTO_ACCEPT_KEY: &str = "auto-accept";
pub(crate) const CONFLICT_KEY: &str = "conflict";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Load {
    Idle,
    Loading,
    Ready,
    /// The last load failed; the rows already held are still shown.
    Failed(String),
    /// The host cannot serve the directive ledger.
    HostTooOld(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DirectivesEvent {
    /// An action finished (its in-flight key is free again).
    Finished {
        key: String,
        ok: bool,
        surface: SurfaceId,
    },
}

/// The card request of the project, as the store needs it: its id is the
/// `reviewId` of every review, its signature says when to reload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardInfo {
    pub id: String,
    pub signature: String,
}

struct SurfaceInfo {
    needs_diff: bool,
}

type Surfaces = Arc<Mutex<BTreeMap<SurfaceId, SurfaceInfo>>>;

/// Held by a surface while it is open; dropping it closes the surface.
pub(crate) struct SurfaceLease {
    id: SurfaceId,
    surfaces: Surfaces,
}

impl SurfaceLease {
    pub(crate) fn id(&self) -> SurfaceId {
        self.id
    }
}

impl Drop for SurfaceLease {
    fn drop(&mut self) {
        if let Ok(mut surfaces) = self.surfaces.lock() {
            surfaces.remove(&self.id);
        }
    }
}

/// What the host of the Space can do, read when a call is made.
#[derive(Clone)]
struct Host {
    actions: WorkOutlineActions,
    /// The device that hosts the Space when it is not this one.
    target: Option<String>,
    ledger: bool,
    retire: bool,
}

/// After a review reply: what the approved-base write needs.
struct FollowOn {
    current_hash: String,
    latest: Option<DirectiveSetRevision>,
    base: Option<ApprovedBase>,
    current_is_empty: bool,
}

pub(crate) struct DirectivesStore {
    state: Entity<AppState>,
    pub(crate) space_id: String,
    /// The project whose set this is; `None` is the Space-level set.
    pub(crate) project: Option<String>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    surfaces: Surfaces,
    next_surface: SurfaceId,
    load: Load,
    views: Vec<DirectiveView>,
    conflict_pairs: Vec<ConflictPair>,
    approved_base: Option<ApprovedBase>,
    set: Option<DirectiveSetReply>,
    diff: Option<DirectiveDiff>,
    load_seq: u64,
    applied_seq: u64,
    card: Option<CardInfo>,
    in_flight: HashSet<String>,
    errors: HashMap<String, String>,
    notes: HashMap<String, String>,
    ops: HashMap<String, OperationSlot>,
    /// The toggle's operation id after a transport failure: its own retry
    /// reuses it; a later click is a new operation.
    auto_accept_retry: Option<(bool, String)>,
    /// The toggle's value as the surface last read it from the snapshot.
    auto_accept_seen: Option<bool>,
    hidden_conflicts: HashSet<String>,
    timer: Option<Task<()>>,
    /// One activation observer per window (a pop-out can be the first).
    focus: HashMap<WindowId, Subscription>,
    /// Holds preview data: nothing is read from a host.
    fixture: bool,
}

impl EventEmitter<DirectivesEvent> for DirectivesStore {}

impl Global for Registry {}

#[derive(Default)]
struct Registry {
    stores: HashMap<(gpui::EntityId, String, Option<String>), Entity<DirectivesStore>>,
}

/// The shared store of `(space_id, project)`, created on first use.
pub(crate) fn store_for(
    state: &Entity<AppState>,
    space_id: &str,
    project: Option<&str>,
    cx: &mut App,
) -> Entity<DirectivesStore> {
    let key = (state.entity_id(), space_id.to_owned(), project.map(str::to_owned));
    if let Some(store) = cx.default_global::<Registry>().stores.get(&key) {
        return store.clone();
    }
    let created = {
        let (_, space_id, project) = key.clone();
        let state = state.clone();
        cx.new(move |_| DirectivesStore::new(state, space_id, project))
    };
    cx.default_global::<Registry>().stores.insert(key, created.clone());
    created
}

fn decode<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Result<T, WorkOutlineError> {
    serde_json::from_value(value).map_err(|error| {
        WorkOutlineError::new(WorkOutlineErrorCode::Invalid, format!("malformed reply: {error}"))
    })
}

/// `reviewDirectives`'s reply; an older host's has no `state`.
pub(crate) fn decode_review_reply(value: serde_json::Value) -> Result<ReviewDirectivesReply, WorkOutlineError> {
    if value.is_null() {
        return Ok(ReviewDirectivesReply::default());
    }
    decode(value)
}

pub(crate) fn decode_reply(value: serde_json::Value) -> Result<WorkOutlineMutateReply, WorkOutlineError> {
    if value.is_null() {
        return Ok(WorkOutlineMutateReply::default());
    }
    decode(value)
}

/// `params` as the RPC's JSON, addressed to `target` when the Space is hosted
/// on another device.
pub(crate) fn with_target<T: serde::Serialize>(params: &T, target: Option<&str>) -> serde_json::Value {
    let mut value = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
    if let (Some(target), Some(object)) = (target, value.as_object_mut()) {
        object.insert(
            "targetDeviceId".to_owned(),
            serde_json::Value::String(target.to_owned()),
        );
    }
    value
}

fn real_now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl DirectivesStore {
    pub(crate) fn new(state: Entity<AppState>, space_id: String, project: Option<String>) -> Self {
        Self {
            state,
            space_id,
            project,
            now: Arc::new(real_now),
            surfaces: Arc::default(),
            next_surface: 1,
            load: Load::Idle,
            views: Vec::new(),
            conflict_pairs: Vec::new(),
            approved_base: None,
            set: None,
            diff: None,
            load_seq: 0,
            applied_seq: 0,
            card: None,
            in_flight: HashSet::new(),
            errors: HashMap::new(),
            notes: HashMap::new(),
            ops: HashMap::new(),
            auto_accept_retry: None,
            auto_accept_seen: None,
            hidden_conflicts: HashSet::new(),
            timer: None,
            focus: HashMap::new(),
            fixture: false,
        }
    }

    /// Fill the store with preview data and a fixed clock; it never reads a
    /// host afterwards.
    #[cfg(feature = "snapshot")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn seed_fixture(
        &mut self,
        views: Vec<DirectiveView>,
        diff: DirectiveDiff,
        conflict_pairs: Vec<ConflictPair>,
        approved_base: Option<ApprovedBase>,
        set: DirectiveSetReply,
        now_ms: i64,
        cx: &mut Context<Self>,
    ) {
        self.views = views;
        self.conflict_pairs = conflict_pairs;
        self.diff = Some(diff);
        self.approved_base = approved_base;
        self.set = Some(set);
        self.now = Arc::new(move || now_ms);
        self.load = Load::Ready;
        self.fixture = true;
        cx.notify();
    }

    /// The clock the store and its timer read (tests inject one).
    pub(crate) fn set_clock(&mut self, now: Arc<dyn Fn() -> i64 + Send + Sync>) {
        self.now = now;
    }

    pub(crate) fn now_ms(&self) -> i64 {
        (self.now)()
    }

    // ── reading ──

    /// The rows of the set (a project's set includes the Space-root rows).
    pub(crate) fn views(&self) -> &[DirectiveView] {
        &self.views
    }

    pub(crate) fn load(&self) -> &Load {
        &self.load
    }

    pub(crate) fn approved_base(&self) -> Option<&ApprovedBase> {
        self.approved_base.as_ref()
    }

    /// The latest recorded revision of the set, approved or not.
    pub(crate) fn latest_revision(&self) -> Option<&DirectiveSetRevision> {
        self.set.as_ref().and_then(|set| set.revision.as_ref())
    }

    pub(crate) fn current_hash(&self) -> Option<&str> {
        self.set.as_ref().map(|set| set.current_hash.as_str())
    }

    /// What changed since the approved base (loaded while a surface that
    /// needs it is open).
    pub(crate) fn diff(&self) -> Option<&DirectiveDiff> {
        self.diff.as_ref()
    }

    /// "Which holds?" pairs not hidden for this session.
    pub(crate) fn conflicts(&self) -> Vec<&ConflictPair> {
        self.conflict_pairs
            .iter()
            .filter(|pair| !self.hidden_conflicts.contains(&model::conflict_key(pair)))
            .collect()
    }

    /// Hide a pair for the session only (nothing stores it).
    pub(crate) fn hide_conflict(&mut self, pair: &ConflictPair, cx: &mut Context<Self>) {
        self.hidden_conflicts.insert(model::conflict_key(pair));
        cx.notify();
    }

    pub(crate) fn card_id(&self) -> Option<&str> {
        self.card.as_ref().map(|card| card.id.as_str())
    }

    pub(crate) fn is_busy(&self, key: &str) -> bool {
        self.in_flight.contains(key)
    }

    /// The error text under the row (or batch) `key`.
    pub(crate) fn error(&self, key: &str) -> Option<&str> {
        self.errors.get(key).map(String::as_str)
    }

    /// The result line of `key` (`Found 2`, `Dismissed`).
    pub(crate) fn note(&self, key: &str) -> Option<&str> {
        self.notes.get(key).map(String::as_str)
    }

    pub(crate) fn clear_error(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.errors.remove(key).is_some() {
            cx.notify();
        }
    }

    pub(crate) fn pending_count(&self) -> usize {
        model::partition(&self.views).pending_count()
    }

    /// Whether the host of the Space can retire copies and import.
    pub(crate) fn host_can_retire(&self, cx: &App) -> bool {
        self.host(cx).retire
    }

    fn host(&self, cx: &App) -> Host {
        let state = self.state.read(cx);
        let owner = state
            .space_row(&self.space_id)
            .map(|space| space.device_id.clone())
            .or_else(|| state.local_device_id.clone());
        let local = owner.as_deref().is_none_or(|device| state.is_local_device(device));
        let supports = |capability: &str| {
            owner
                .as_deref()
                .is_some_and(|device| state.device_supports(device, capability))
        };
        Host {
            actions: state.work_outline_actions(),
            target: if local { None } else { owner.clone() },
            ledger: supports(mast_proto::capabilities::DIRECTIVE_LEDGER_V1),
            retire: supports(mast_proto::capabilities::DIRECTIVE_RETIRE_V1),
        }
    }

    // ── surfaces and reload triggers ──

    /// Open a surface. `needs_diff`: it also shows what changed since the
    /// approved base. Reloads, and keeps the deadline timer running until the
    /// returned lease is dropped.
    pub(crate) fn open_surface(&mut self, needs_diff: bool, cx: &mut Context<Self>) -> SurfaceLease {
        let id = self.next_surface;
        self.next_surface += 1;
        if let Ok(mut surfaces) = self.surfaces.lock() {
            surfaces.insert(id, SurfaceInfo { needs_diff });
        }
        self.start_load(false, cx);
        SurfaceLease {
            id,
            surfaces: self.surfaces.clone(),
        }
    }

    fn surface_open(&self, id: SurfaceId) -> bool {
        self.surfaces.lock().is_ok_and(|surfaces| surfaces.contains_key(&id))
    }

    fn any_surface(&self) -> bool {
        self.surfaces.lock().is_ok_and(|surfaces| !surfaces.is_empty())
    }

    fn wants_diff(&self) -> bool {
        self.surfaces
            .lock()
            .is_ok_and(|surfaces| surfaces.values().any(|surface| surface.needs_diff))
    }

    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        self.start_load(false, cx);
    }

    /// The window was focused again: read the ledger once more.
    pub(crate) fn on_window_focus(&mut self, cx: &mut Context<Self>) {
        if self.any_surface() {
            self.start_load(false, cx);
        }
    }

    /// Reload whenever `window` is activated (a surface that owns a window).
    /// Each window is watched once; the store is shared by surfaces in several.
    pub(crate) fn watch_window_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = window.window_handle().window_id();
        if self.focus.contains_key(&id) {
            return;
        }
        let watch = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.on_window_focus(cx);
            }
        });
        self.focus.insert(id, watch);
    }

    /// The toggle's value as the page reads it from the snapshot. A change
    /// there means the last attempt's outcome is known, so its retry id is
    /// not reused by a later click.
    pub(crate) fn note_auto_accept(&mut self, value: bool) {
        if self.auto_accept_seen.replace(value).is_some_and(|seen| seen != value) {
            self.auto_accept_retry = None;
        }
    }

    /// The project's card request (or its absence) as the surface sees it.
    /// A different card reloads: the engine changed the set's counts.
    pub(crate) fn note_card(&mut self, card: Option<CardInfo>, cx: &mut Context<Self>) {
        if self.card == card {
            return;
        }
        self.card = card;
        if self.any_surface() {
            self.start_load(false, cx);
        }
    }

    // ── loading ──

    fn start_load(&mut self, record_base: bool, cx: &mut Context<Self>) {
        if self.fixture {
            return;
        }
        let host = self.host(cx);
        if !host.ledger {
            self.load = Load::HostTooOld(model::OLD_HOST_TEXT.to_owned());
            cx.notify();
            return;
        }
        self.load_seq += 1;
        let seq = self.load_seq;
        if matches!(self.load, Load::Idle | Load::HostTooOld(_)) {
            self.load = Load::Loading;
        }
        let actions = host.actions.clone();
        let target = host.target.clone();
        let list_params = ListDirectivesParams {
            space_id: self.space_id.clone(),
            work_item_id: self.project.clone(),
            status: Some("all".to_owned()),
            topic: None,
        };
        let set_params = GetDirectiveSetParams {
            space_id: self.space_id.clone(),
            project_item_id: self.project.clone(),
            revision_id: None,
        };
        let list_task = actions.call(
            methods::LIST_DIRECTIVES,
            with_target(&list_params, target.as_deref()),
            decode::<ListDirectivesReply>,
        );
        let set_task = actions.call(
            methods::GET_DIRECTIVE_SET,
            with_target(&set_params, target.as_deref()),
            decode::<DirectiveSetReply>,
        );
        let wants_diff = self.wants_diff();
        let space_id = self.space_id.clone();
        let project = self.project.clone();
        cx.spawn(async move |this, cx| {
            let list = list_task.await;
            let set = set_task.await;
            let diff = if wants_diff {
                let base = list
                    .as_ref()
                    .ok()
                    .and_then(|reply| reply.approved_base.as_ref())
                    .map(|base| base.revision_id.clone());
                let params = CompareDirectiveSetsParams {
                    space_id: space_id.clone(),
                    project_item_id: project.clone(),
                    base_revision_id: base,
                    target_revision_id: None,
                };
                Some(
                    actions
                        .call(
                            methods::COMPARE_DIRECTIVE_SETS,
                            with_target(&params, target.as_deref()),
                            decode::<DirectiveDiff>,
                        )
                        .await,
                )
            } else {
                None
            };
            let plan = this
                .update(cx, |this, cx| this.apply_load(seq, list, set, diff, record_base, cx))
                .ok()
                .flatten();
            let Some(plan) = plan else { return };
            Self::record_approved_base(this, actions, target, space_id, project, plan, cx).await;
        })
        .detach();
    }

    fn apply_load(
        &mut self,
        seq: u64,
        list: Result<ListDirectivesReply, WorkOutlineError>,
        set: Result<DirectiveSetReply, WorkOutlineError>,
        diff: Option<Result<DirectiveDiff, WorkOutlineError>>,
        record_base: bool,
        cx: &mut Context<Self>,
    ) -> Option<FollowOn> {
        if seq < self.applied_seq {
            return None;
        }
        self.applied_seq = seq;
        match list {
            Ok(reply) => {
                let project = self.project.as_deref();
                self.views = reply
                    .directives
                    .into_iter()
                    .filter(|view| in_project_set(view, project))
                    .collect();
                self.conflict_pairs = reply.conflict_pairs;
                self.approved_base = reply.approved_base;
                self.load = Load::Ready;
            }
            Err(error) => {
                self.load = if is_unsupported(&error) {
                    Load::HostTooOld(model::OLD_HOST_TEXT.to_owned())
                } else {
                    Load::Failed(model::failure_text(model::classify(&error), &error, None))
                };
            }
        }
        if let Ok(set) = set {
            self.set = Some(set);
        }
        if let Some(Ok(diff)) = diff {
            self.diff = Some(diff);
        }
        self.schedule_timer(cx);
        cx.notify();
        if !record_base || !matches!(self.load, Load::Ready) || self.pending_count() > 0 {
            return None;
        }
        let set = self.set.as_ref()?;
        if set.current_hash.is_empty() {
            return None;
        }
        Some(FollowOn {
            current_hash: set.current_hash.clone(),
            latest: set.revision.clone(),
            base: self.approved_base.clone(),
            current_is_empty: set.current.is_empty(),
        })
    }

    /// Record the set as approved, unless it already equals the approved base.
    /// Best effort: if it never lands the next diff is wider, never wrong.
    async fn record_approved_base(
        this: gpui::WeakEntity<Self>,
        actions: WorkOutlineActions,
        target: Option<String>,
        space_id: String,
        project: Option<String>,
        plan: FollowOn,
        cx: &mut gpui::AsyncApp,
    ) {
        let base_hash = match (&plan.base, &plan.latest) {
            (None, _) => None,
            (Some(base), Some(latest)) if latest.id == base.revision_id => Some(latest.hash.clone()),
            (Some(base), _) => {
                let params = GetDirectiveSetParams {
                    space_id: space_id.clone(),
                    project_item_id: project.clone(),
                    revision_id: Some(base.revision_id.clone()),
                };
                actions
                    .call(
                        methods::GET_DIRECTIVE_SET,
                        with_target(&params, target.as_deref()),
                        decode::<DirectiveSetReply>,
                    )
                    .await
                    .ok()
                    .and_then(|reply| reply.revision)
                    .map(|revision| revision.hash)
            }
        };
        if base_hash.as_deref() == Some(plan.current_hash.as_str()) {
            return;
        }
        if plan.base.is_none() && plan.current_is_empty {
            return;
        }
        // The write goes to this device's registry, which may not hold the
        // host's latest review yet: record only a set that matches the host's.
        if target.is_some() {
            let params = GetDirectiveSetParams {
                space_id: space_id.clone(),
                project_item_id: project.clone(),
                revision_id: None,
            };
            let local = actions
                .call(
                    methods::GET_DIRECTIVE_SET,
                    with_target(&params, None),
                    decode::<DirectiveSetReply>,
                )
                .await;
            if !local.is_ok_and(|reply| reply.current_hash == plan.current_hash) {
                return;
            }
        }
        let params = RecordDirectiveSetRevisionParams {
            space_id,
            project_item_id: project.clone(),
            holder_chat_id: None,
            approved: true,
            operation_id: model::approved_base_op_id(
                project.as_deref(),
                &plan.current_hash,
                plan.base.as_ref(),
            ),
        };
        let recorded = actions
            .mutate(WorkOutlineMutation::RecordDirectiveSetRevision(Box::new(params)))
            .await;
        if recorded.is_ok() {
            this.update(cx, |this, cx| this.start_load(false, cx)).ok();
        }
    }

    /// Record the set as the approved base now (the hand-off dialog's checked
    /// Accept all, when the review had nothing left to approve). Skipped when
    /// a row is still pending or the set already equals the base.
    pub(crate) fn record_base(&mut self, cx: &mut Context<Self>) {
        self.start_load(true, cx);
    }

    fn schedule_timer(&mut self, cx: &mut Context<Self>) {
        self.timer = None;
        if !self.any_surface() {
            return;
        }
        let Some(delay) = model::next_refresh(&self.views, self.now_ms()) else {
            return;
        };
        self.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                if this.any_surface() {
                    this.start_load(false, cx);
                }
            })
            .ok();
        }));
    }

    // ── actions ──

    /// Send one row's decisions (an approve, an edit, a reject, a retire, or
    /// a dropped row's replacers) as one review. `key` is the visible row's
    /// id; the row's buttons stay disabled until the reply.
    pub(crate) fn review_row(
        &mut self,
        surface: SurfaceId,
        key: String,
        decisions: Vec<DirectiveDecision>,
        cx: &mut Context<Self>,
    ) {
        if decisions.is_empty() || self.in_flight.contains(&key) {
            return;
        }
        let inputs = serde_json::to_string(&decisions).unwrap_or_default();
        let operation_id = self.ops.entry(key.clone()).or_default().id_for(&inputs);
        let chunks = vec![ReviewChunk {
            operation_id,
            decisions,
        }];
        self.send_review(surface, key, chunks, false, cx);
    }

    /// Approve exactly `ids` (Accept all, Accept David's only): the ids the
    /// surface showed, never "everything pending now". More than 64 go in
    /// groups of 64, each idempotent. An atomic batch that fails applies
    /// nothing; the store reloads and says how many rows changed.
    pub(crate) fn accept_ids(&mut self, surface: SurfaceId, ids: Vec<String>, cx: &mut Context<Self>) {
        if ids.is_empty() || self.in_flight.contains(BATCH_KEY) {
            return;
        }
        self.send_review(surface, BATCH_KEY.to_owned(), model::accept_chunks(&ids), true, cx);
    }

    fn send_review(
        &mut self,
        surface: SurfaceId,
        key: String,
        chunks: Vec<ReviewChunk>,
        batch: bool,
        cx: &mut Context<Self>,
    ) {
        let total: usize = chunks.iter().map(|chunk| chunk.decisions.len()).sum();
        let _span = tracing::info_span!("directive_review_send", key = %key, batch, decisions = total, chunks = chunks.len())
            .entered();
        let host = self.host(cx);
        if !host.ledger {
            self.errors.insert(key, model::OLD_HOST_TEXT.to_owned());
            cx.notify();
            return;
        }
        self.in_flight.insert(key.clone());
        self.errors.remove(&key);
        self.notes.remove(&key);
        let started = std::time::Instant::now();
        let space_id = self.space_id.clone();
        let project = self.project.clone();
        let review_id = self.card_id().map(str::to_owned);
        let actions = host.actions;
        let target = host.target;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut outcome = Ok(None);
            let mut state = None;
            for chunk in chunks {
                let params = ReviewDirectivesParams {
                    space_id: space_id.clone(),
                    project_item_id: project.clone(),
                    review_id: review_id.clone(),
                    decisions: chunk.decisions,
                    accept_all: None,
                    operation_id: chunk.operation_id,
                };
                let reply = actions
                    .call(
                        methods::REVIEW_DIRECTIVES,
                        with_target(&params, target.as_deref()),
                        decode_review_reply,
                    )
                    .await;
                match reply {
                    // The last chunk's state is the state after them all.
                    Ok(reply) => state = reply.state,
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
            tracing::info!(
                key = %key,
                batch,
                decisions = total,
                ok = outcome.is_ok(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "directive review reply"
            );
            this.update(cx, |this, cx| {
                let _span = tracing::info_span!("directive_review_finish", key = %key, batch).entered();
                let _timer = crate::freeze_watchdog::ui_action("directive_review_finish");
                this.finish_review(surface, key, batch.then_some(total), outcome, state, cx)
            })
            .ok();
        })
        .detach();
    }

    /// The end of a review. A host with D-118 F3 sends the project's state
    /// after the commit: the store applies it at once, with no reload, and
    /// records no approved base (the review recorded it, F4). An open diff
    /// surface still reloads for its comparison. An older host sends no
    /// state: reload and record the base as before.
    fn finish_review(
        &mut self,
        surface: SurfaceId,
        key: String,
        batch: Option<usize>,
        result: Result<Option<String>, WorkOutlineError>,
        state: Option<ReviewedDirectiveState>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = state.filter(|_| result.is_ok()) else {
            self.finish(surface, key, batch, true, result, cx);
            return;
        };
        self.settle(surface, key, batch, result, cx);
        if self.fixture {
            return;
        }
        // A new load sequence: a reload still in flight is older than this
        // state, so its result is dropped.
        self.load_seq += 1;
        let seq = self.load_seq;
        let base = state.list.approved_base.as_ref().map(|base| base.revision_id.clone());
        self.apply_load(seq, Ok(state.list), Ok(state.set), None, false, cx);
        if self.wants_diff() {
            self.load_diff(seq, base, cx);
        }
    }

    /// Only the "what changed" comparison against `base`, for load `seq`
    /// (the rows and set came with a review's reply).
    fn load_diff(&mut self, seq: u64, base: Option<String>, cx: &mut Context<Self>) {
        let host = self.host(cx);
        let params = CompareDirectiveSetsParams {
            space_id: self.space_id.clone(),
            project_item_id: self.project.clone(),
            base_revision_id: base,
            target_revision_id: None,
        };
        let task = host.actions.call(
            methods::COMPARE_DIRECTIVE_SETS,
            with_target(&params, host.target.as_deref()),
            decode::<DirectiveDiff>,
        );
        cx.spawn(async move |this, cx| {
            let diff = task.await;
            this.update(cx, |this, cx| {
                if seq == this.applied_seq
                    && let Ok(diff) = diff
                {
                    this.diff = Some(diff);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The common end of every action: [`Self::settle`], then reload.
    fn finish(
        &mut self,
        surface: SurfaceId,
        key: String,
        batch: Option<usize>,
        record_base: bool,
        result: Result<Option<String>, WorkOutlineError>,
        cx: &mut Context<Self>,
    ) {
        let ok = self.settle(surface, key, batch, result, cx);
        self.start_load(ok && record_base, cx);
    }

    /// Free the key, take the result for the surface that is still open, and
    /// tell subscribers. Returns whether the action succeeded.
    fn settle(
        &mut self,
        surface: SurfaceId,
        key: String,
        batch: Option<usize>,
        result: Result<Option<String>, WorkOutlineError>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.in_flight.remove(&key);
        let current = self.surface_open(surface);
        let ok = result.is_ok();
        match result {
            Ok(note) => {
                if let (true, Some(note)) = (current, note) {
                    self.notes.insert(key.clone(), note);
                }
            }
            Err(error) => {
                if current {
                    let text = model::failure_text(model::classify(&error), &error, batch);
                    self.errors.insert(key.clone(), text);
                }
            }
        }
        cx.emit(DirectivesEvent::Finished { key, ok, surface });
        ok
    }

    /// Resolve a "Which holds?" pair: one review, or a note that the choice
    /// has to be made in Instructions.
    pub(crate) fn choose_conflict(
        &mut self,
        surface: SurfaceId,
        pair: &ConflictPair,
        chosen: Side,
        cx: &mut Context<Self>,
    ) {
        match model::conflict_choice(pair, chosen, &self.views) {
            ConflictChoice::Decisions(decisions) => {
                let key = format!("{CONFLICT_KEY}:{}", model::conflict_key(pair));
                self.review_row(surface, key, decisions, cx);
            }
            ConflictChoice::EditInInstructions => {
                self.notes.insert(
                    format!("{CONFLICT_KEY}:{}", model::conflict_key(pair)),
                    "Edit it in Instructions".to_owned(),
                );
                cx.notify();
            }
        }
    }

    /// Turn "Skip review for changes citing David" on or off. Each click is a
    /// new operation; only a retry of a click that failed in transport reuses
    /// its id, so a delayed retry can never override a later toggle.
    pub(crate) fn set_auto_accept(&mut self, surface: SurfaceId, enabled: bool, cx: &mut Context<Self>) {
        let Some(project) = self.project.clone() else { return };
        if self.in_flight.contains(AUTO_ACCEPT_KEY) {
            return;
        }
        let operation_id = match self.auto_accept_retry.take() {
            Some((value, id)) if value == enabled => id,
            _ => new_operation_id(),
        };
        self.in_flight.insert(AUTO_ACCEPT_KEY.to_owned());
        self.errors.remove(AUTO_ACCEPT_KEY);
        let host = self.host(cx);
        let task = host
            .actions
            .mutate(WorkOutlineMutation::SetDirectiveAutoAccept(Box::new(
                SetDirectiveAutoAcceptParams {
                    work_item_id: project,
                    enabled,
                    operation_id: operation_id.clone(),
                },
            )));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Err(error) = &result
                    && is_transport_failure(error)
                {
                    this.auto_accept_retry = Some((enabled, operation_id));
                }
                this.finish(
                    surface,
                    AUTO_ACCEPT_KEY.to_owned(),
                    None,
                    false,
                    result.map(|_| None),
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    /// "Scan for directives": the scanner writes proposed rows as the system
    /// actor and the reconcile raises the card. Idempotent.
    pub(crate) fn import(&mut self, surface: SurfaceId, cx: &mut Context<Self>) {
        if self.in_flight.contains(IMPORT_KEY) {
            return;
        }
        let host = self.host(cx);
        if !host.retire {
            self.errors.insert(IMPORT_KEY.to_owned(), model::OLD_HOST_TEXT.to_owned());
            cx.notify();
            return;
        }
        self.in_flight.insert(IMPORT_KEY.to_owned());
        self.errors.remove(IMPORT_KEY);
        let device = {
            let state = self.state.read(cx);
            host.target
                .clone()
                .or_else(|| state.local_device_id.clone())
                .and_then(|id| state.device_name(&id).map(str::to_owned))
        };
        let params = ImportDirectivesParams {
            space_id: self.space_id.clone(),
            project_item_id: self.project.clone(),
        };
        let task = host.actions.call(
            methods::IMPORT_DIRECTIVES,
            with_target(&params, host.target.as_deref()),
            decode::<ImportDirectivesReply>,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .map(|reply| Some(model::import_text_on(reply.created.len(), reply.unchanged, device.as_deref())));
            this.update(cx, |this, cx| {
                this.finish(surface, IMPORT_KEY.to_owned(), None, false, result, cx)
            })
            .ok();
        })
        .detach();
    }

    /// Leave copies as they are (`DismissDirectiveCopy`, one call per copy).
    /// The result line is `Dismissed`.
    pub(crate) fn dismiss_copies(&mut self, surface: SurfaceId, copy_ids: Vec<String>, cx: &mut Context<Self>) {
        let Some(key) = model::copy_dismiss_key(&copy_ids) else { return };
        if self.in_flight.contains(&key) {
            return;
        }
        let host = self.host(cx);
        if !host.retire {
            self.errors.insert(key, model::OLD_HOST_TEXT.to_owned());
            cx.notify();
            return;
        }
        self.in_flight.insert(key.clone());
        self.errors.remove(&key);
        let calls: Vec<DismissDirectiveCopyParams> = copy_ids
            .into_iter()
            .map(|copy_id| {
                let operation_id = self.ops.entry(format!("copy:{copy_id}")).or_default().id_for(&copy_id);
                DismissDirectiveCopyParams {
                    copy_id,
                    reason: None,
                    operation_id,
                }
            })
            .collect();
        let actions = host.actions;
        let target = host.target;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut result = Ok(Some("Dismissed".to_owned()));
            for params in calls {
                let reply = actions
                    .call(
                        methods::DISMISS_DIRECTIVE_COPY,
                        with_target(&params, target.as_deref()),
                        decode_reply,
                    )
                    .await;
                if let Err(error) = reply {
                    result = Err(error);
                    break;
                }
            }
            this.update(cx, |this, cx| this.finish(surface, key, None, false, result, cx)).ok();
        })
        .detach();
    }

    /// Drop the owed-update row a retired directive left on a document. The
    /// call goes to the device that hosts the document's ledger: this one
    /// when the document is local, whoever hosts the Space when none is named.
    pub(crate) fn dismiss_owed_update(&mut self, surface: SurfaceId, owed: model::OwedUpdate, cx: &mut Context<Self>) {
        let Some(project) = self.project.clone() else { return };
        let key = model::owed_dismiss_key(&owed);
        if self.in_flight.contains(&key) {
            return;
        }
        let host = self.host(cx);
        let (target, capable) = match owed.device_id.as_deref() {
            Some(device) => {
                let state = self.state.read(cx);
                (
                    (!state.is_local_device(device)).then(|| device.to_owned()),
                    state.device_supports(device, mast_proto::capabilities::DIRECTIVE_RETIRE_V1),
                )
            }
            None => (host.target.clone(), host.retire),
        };
        if !capable {
            self.errors.insert(key, model::OLD_HOST_TEXT.to_owned());
            cx.notify();
            return;
        }
        self.in_flight.insert(key.clone());
        self.errors.remove(&key);
        let params = DismissOwedUpdateParams {
            space_id: self.space_id.clone(),
            project_item_id: project,
            doc_id: owed.doc_id,
            key: owed.key,
        };
        let task = host.actions.call(
            methods::DISMISS_OWED_UPDATE,
            with_target(&params, target.as_deref()),
            decode::<serde_json::Value>,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await.map(|_| Some("Dismissed".to_owned()));
            this.update(cx, |this, cx| this.finish(surface, key, None, false, result, cx)).ok();
        })
        .detach();
    }
}

#[cfg(test)]
#[path = "directives_store_tests.rs"]
mod tests;
